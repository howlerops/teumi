//! The run loop's side of a goal (see [`crate::goal`]).

use super::*;
use crate::goal::{self, Verdict};

impl Engine {
    /// `/goal` and `/goal off` are answered by the clients, and are no task.
    pub(super) fn check_goal_command(&self, task: &str) -> Result<()> {
        match teumi_types::goal::parse_command(task) {
            Some(GoalCommand::Show | GoalCommand::Clear) => Err(Error::Config(
                "/goal alone and /goal off start no work".into(),
                "type them in a chat, or give the goal: /goal <what is to be true>".into(),
            )),
            _ => Ok(()),
        }
    }

    /// Keep the goal a task sets (`/goal ...`), or the one this engine was
    /// started with, with the session.
    pub(super) fn take_goal(&self, session_id: SessionId, task: &str) {
        let goal = match teumi_types::goal::parse_command(task) {
            Some(GoalCommand::Set(goal)) => Some(goal),
            _ => self.config.goal.clone(),
        };
        if let Some(goal) = goal.filter(|_| self.config.subagent_depth == 0) {
            self.keep_goal(session_id, Some(goal));
        }
    }

    fn keep_goal(&self, session_id: SessionId, goal: Option<String>) {
        if let Err(error) = self.store.save_goal(session_id, goal) {
            tracing::warn!(session = %session_id, %error, "the goal is not kept");
        }
    }

    /// The goal this run works toward. A plain question is answered as one,
    /// and a plan is made without it.
    pub(super) fn goal_of(&self, session_id: SessionId, task: &str) -> Option<GoalWork> {
        if self.config.subagent_depth > 0
            || self.config.phase() != Phase::Build
            || is_plain_question(task)
            || plan_review::is_command(task)
        {
            return None;
        }
        self.store.saved_goal(session_id).map(GoalWork::new)
    }

    /// Tell the model its goal, or that it has none any more, when that is not
    /// what it was last told. Read from the transcript, so that it is told
    /// again after a compaction and in a session opened again.
    pub(super) async fn show_goal(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let mut told = state
            .transcript
            .iter()
            .rev()
            .filter(|m| m.role == Role::User);
        let told = told.find(|m| m.content.starts_with(teumi_types::goal::GOAL_NOTE));
        let told = told.map(|m| m.content.as_str());
        let text = match &state.goal {
            Some(work) => goal::note(&work.text),
            None if told.is_none() || self.store.saved_goal(session_id).is_some() => return Ok(()),
            None => goal::NO_GOAL.to_string(),
        };
        match told == Some(text.as_str()) {
            true => Ok(()),
            false => self.push_harness_message(session_id, text, state).await,
        }
    }

    /// The model ended its turn with `reply`. `true` when it is sent on,
    /// because it neither claims the goal nor says that it needs the user.
    pub(super) async fn goal_goes_on(
        &self,
        session_id: SessionId,
        reply: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let Some(work) = state.goal.as_mut() else {
            return Ok(false);
        };
        // The user can take it off, or change it, while the run is on.
        match self.store.saved_goal(session_id) {
            None => {
                state.goal = None;
                return Ok(false);
            }
            Some(now) if now != work.text => *work = GoalWork::new(now),
            Some(_) => {}
        }
        state.goal_end = None;
        match teumi_types::goal::claim(reply) {
            Some(Claim::Met) => work.claimed = true,
            Some(Claim::Blocked(needs)) => {
                work.claimed = false;
                state.goal_end = Some(GoalEnd::Blocked(needs));
                return Ok(false);
            }
            None => {}
        }
        if work.claimed {
            return Ok(false);
        }
        // A message of the user, or the end of a command, is told first. At
        // the last turn the loop says itself why it stops.
        if self.steer_pending()
            || crate::jobs::has_notices(session_id)
            || state.turns >= self.config.max_turns
        {
            return Ok(true);
        }
        let mark = (state.file_mutations, state.delegated_files.len());
        if let Some(end) = work.next_round(mark, self.config.goal_rounds) {
            state.goal_end = Some(end);
            return Ok(false);
        }
        let open = goal::open_steps(state.current_plan.as_deref().filter(|_| state.plan_is_ours));
        let ask = goal::go_on(&work.text, &open, &crate::jobs::running(session_id));
        self.send_on(session_id, ask, state).await?;
        Ok(true)
    }

    /// The model claims the goal, and the run's own checks are through: a
    /// reviewer in a fresh context looks. `true` when it found something open
    /// and the run goes on.
    pub(super) async fn goal_check(
        &self,
        session_id: SessionId,
        asked: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let Some(work) = state.goal.as_ref().filter(|work| work.claimed) else {
            return Ok(false);
        };
        let (text, rounds) = (work.text.clone(), work.rounds);
        // The verify command still fails, so there is nothing to ask.
        if state.mutated_this_run && state.verify_rounds >= MAX_VERIFY_ROUNDS {
            let open = vec!["the verify command still fails".to_string()];
            state.goal_end = Some(GoalEnd::Rounds(rounds.max(1), open));
            return Ok(false);
        }
        let verdict = match self.has_room_for_a_check(state) {
            true => self.judge_goal(session_id, &text, asked, state).await?,
            false => Verdict::Unclear,
        };
        let open = match verdict {
            Verdict::Open(open) => open,
            Verdict::Met => {
                state.goal_end = Some(GoalEnd::Met);
                return Ok(false);
            }
            Verdict::Unclear => {
                state.goal_end = Some(GoalEnd::Unchecked);
                return Ok(false);
            }
        };
        let mark = (state.file_mutations, state.delegated_files.len());
        let most = self.config.goal_rounds;
        if let Some(work) = state.goal.as_mut() {
            work.claimed = false;
            work.open = open.clone();
            if let Some(end) = work.next_round(mark, most) {
                state.goal_end = Some(end);
                return Ok(false);
            }
        }
        // What it does now is checked as well.
        state.verify_rounds = 0;
        self.send_on(session_id, goal::not_met(&text, &open), state)
            .await?;
        Ok(true)
    }

    async fn judge_goal(
        &self,
        session_id: SessionId,
        text: &str,
        asked: &str,
        state: &mut RunLoopState,
    ) -> Result<Verdict> {
        let changed = review::changed_paths(&self.raw_review_diff().await);
        let prompt = goal::judge_prompt(
            text,
            asked,
            state.current_plan.as_deref().filter(|_| state.plan_is_ours),
            &state.run_facts,
            &changed,
            &state.answer,
        );
        let reviewer = self.reader_model(asked);
        let label = "goal check";
        let Some((model, persona)) =
            self.reader_persona(asked, &reviewer, goal::JUDGE_SYSTEM, goal::JUDGE_MAX_TURNS)
        else {
            return Ok(Verdict::Unclear);
        };
        let owner = crate::subagent::ChildOwner::for_session(Some(session_id));
        let handle = self.spawn_handle(state);
        let tools = &review::INDEPENDENT_REVIEWER_TOOLS;
        let budget = self.budget_left(state).min(goal::JUDGE_MAX_TOKENS);
        // Boxed: a whole engine loop (a recursive future).
        let report = Box::pin(crate::subagent::reader_child(
            owner, &handle, label, &prompt, &persona, tools, budget,
        ))
        .await;
        let Some((brief, model)) = self
            .charge_reader(session_id, report, &model, state)
            .await?
        else {
            return Ok(Verdict::Unclear);
        };
        let verdict = goal::read_verdict(&brief);
        let (told, open) = match &verdict {
            Verdict::Met => (ReviewVerdict::Pass, &[][..]),
            Verdict::Open(open) => (ReviewVerdict::NeedsFix, &open[..]),
            Verdict::Unclear => (ReviewVerdict::Skipped, &[][..]),
        };
        self.record_review(session_id, told, goal::findings(open), &model)
            .await?;
        Ok(verdict)
    }

    /// The run ends: say how the goal stands, and take a met one off.
    pub(super) async fn settle_goal(&self, session_id: SessionId, state: &mut RunLoopState) {
        if state.goal.is_none() {
            return;
        }
        state.answer = teumi_types::goal::without_claim(&state.answer);
        let Some(end) = &state.goal_end else { return };
        if end.is_over() {
            self.keep_goal(session_id, None);
        }
        self.tell_people(session_id, teumi_types::goal::end_note(end))
            .await;
    }

    /// A line for people alone, in the log. A failure costs the run nothing.
    pub(super) async fn tell_people(&self, session_id: SessionId, text: String) {
        let event = SessionEvent::Progress { text };
        if let Err(error) = self.store.append(session_id, &event).await {
            tracing::warn!(session = %session_id, %error, "a note is not kept");
        }
    }
}
