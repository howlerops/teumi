//! The run loop's side of a plan: its review (see [`crate::plan_review`]), and
//! what an approved one means for the checks at the end of the work.

use super::*;
use crate::plan_review::{Points, READERS, READER_MAX_TOKENS, READER_MAX_TURNS, READER_TOOLS};
use std::fmt::Write as _;
use teumi_types::{PlanItem, PLAN_SUFFIX};

/// Messages of the user that say what a plan was made for.
const REQUESTS: usize = 3;
/// Bytes of each that a reader is shown.
const REQUEST_BYTES: usize = 6_000;

impl Engine {
    /// What was asked for, as the closing checks and the reviewers are told
    /// it. The words that start an approved plan say nothing of the work, so
    /// for one it is the request behind it, with the plan the user said yes to.
    pub(super) async fn request_behind(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<String> {
        state.own_words = without_suffix(task);
        if let Some(GoalCommand::Set(goal)) = teumi_types::goal::parse_command(task) {
            state.own_words.clone_from(&goal);
            return Ok(goal);
        }
        let approved = task.starts_with(APPROVED_PLAN_TASK);
        let yes = self.config.phase() == Phase::Build
            && (approved || leaves_plan_phase(&state.transcript));
        if !yes {
            return Ok(without_suffix(task));
        }
        // A plan that is done was made for something else: the planning ended
        // in questions, and the plan is still to come.
        let plan = state.current_plan.clone();
        let plan = plan.filter(|plan| approved || !goal::open_steps(Some(plan)).is_empty());
        // One that is there had its review before the user said yes.
        state.plan_is_ours = plan.is_some();
        state.plan_reviewed = plan.is_some();
        let events = self.rewound_events(session_id).await?;
        let mut asked = requests(&events, true);
        if asked.is_empty() {
            // A session handed over knows the request from its summary.
            let summary = events.iter().rev().find_map(|event| match event {
                SessionEvent::Compaction { summary, .. } => Some(summary),
                _ => None,
            });
            let Some(summary) = summary else {
                return Ok(without_suffix(task));
            };
            asked = review::cut_bytes(summary, REQUEST_BYTES);
        } else {
            state.own_words = format!("{asked}\n\n{}", without_suffix(task));
        }
        if let Some(plan) = plan {
            let _ = write!(
                asked,
                "\n\nThe plan made for it:\n{}",
                goal::plan_lines(&plan)
            );
        }
        let _ = write!(asked, "\n\nThe user then said: {}", task.trim());
        Ok(asked)
    }

    /// Have the plan reviewed before anything is built from it, once. `true`
    /// when the model has something to do with what was found.
    pub(super) async fn plan_review_round(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let setting = self.config.plan_review;
        if setting == PlanReview::Off
            || self.config.subagent_depth > 0
            || state.plan_reviewed
            || !state.plan_is_ours
            || !self.has_room_for_a_check(state)
        {
            return Ok(false);
        }
        let Some(plan) = state.current_plan.clone() else {
            return Ok(false);
        };
        if setting == PlanReview::Auto && plan_review::is_simple(&plan) {
            return Ok(false);
        }
        let planning = self.config.phase() == Phase::Plan;
        // The work has begun: too late for a look at the plan alone.
        if !planning && (state.file_mutations > 0 || state.delegated_work) {
            return Ok(false);
        }
        state.plan_reviewed = true;
        let events = self.rewound_events(session_id).await?;
        // The user answered a question, and the plan was reviewed before that.
        if planning && reviewed_before(&events) {
            return Ok(false);
        }
        match self
            .read_plan(session_id, &events, &plan, "", state)
            .await?
        {
            Some(points) if !points.is_empty() => {
                let message = points.message(planning);
                self.send_on(session_id, message, state).await?;
                Ok(true)
            }
            found => {
                self.tell_people(session_id, nothing(found.is_some())).await;
                Ok(false)
            }
        }
    }

    /// `/review plan`. `false` when that is all there is to do.
    pub(super) async fn review_plan_by_hand(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let answer = match state.current_plan.clone() {
            None => "There is no plan to review yet. /plan and what you want makes one.".into(),
            Some(plan) => {
                state.plan_reviewed = true;
                let events = self.rewound_events(session_id).await?;
                let about = task
                    .split_whitespace()
                    .skip(2)
                    .collect::<Vec<_>>()
                    .join(" ");
                let found = self
                    .read_plan(session_id, &events, &plan, &about, state)
                    .await?;
                match found {
                    Some(points) if !points.is_empty() => {
                        let message = points.message(true);
                        self.send_on(session_id, message, state).await?;
                        return Ok(true);
                    }
                    found => nothing(found.is_some()),
                }
            }
        };
        // No model said it, so nothing streamed it.
        if let Some(sink) = &self.config.on_delta {
            sink(crate::StreamDelta::Text(answer.clone()));
            sink(crate::StreamDelta::Done);
        }
        let message = Message::assistant(answer.clone());
        let event = SessionEvent::Message {
            parent_id: None,
            message,
        };
        self.store.append(session_id, &event).await?;
        state.answer = answer;
        Ok(false)
    }

    /// The readers, side by side. `None` when none of them came back.
    async fn read_plan(
        &self,
        session_id: SessionId,
        events: &[SessionEvent],
        plan: &[PlanItem],
        about: &str,
        state: &mut RunLoopState,
    ) -> Result<Option<Points>> {
        let asked = requests(events, false);
        let prompt = plan_review::prompt(&asked, plan, about);
        let reviewer = self.reader_model(&asked);
        let mut handle = self.spawn_handle(state);
        // They run at once, so each gets its share of what may still be spent.
        let share = READERS.len() as f64;
        if let Some(cap) = self.config.max_cost_usd {
            let left = (cap - state.spend_usd).max(0.0);
            handle.config.spent_usd = cap - left / share;
        }
        let budget = (self.budget_left(state) / READERS.len() as u64).min(READER_MAX_TOKENS);
        let mut readers = Vec::new();
        for reader in &READERS {
            let system = reader.system();
            match self.reader_persona(&asked, &reviewer, &system, READER_MAX_TURNS) {
                Some((model, persona)) => readers.push((reader.name, model, persona)),
                None => return Ok(None),
            }
        }
        tracing::info!(
            readers = readers.len(),
            "plan review: readers in fresh contexts"
        );
        let runs = readers.iter().map(|(name, _, persona)| {
            let owner = crate::subagent::ChildOwner::for_session(Some(session_id));
            // Boxed: a whole engine loop each (a recursive future).
            Box::pin(crate::subagent::reader_child(
                owner,
                &handle,
                name,
                &prompt,
                persona,
                &READER_TOOLS,
                budget,
            ))
        });
        let reports = futures::future::join_all(runs).await;
        let mut points: Option<Points> = None;
        for (report, (_, model, _)) in reports.into_iter().zip(&readers) {
            if let Some((brief, _)) = self.charge_reader(session_id, report, model, state).await? {
                points.get_or_insert_with(Points::default).add(&brief);
            }
        }
        Ok(points)
    }

    /// Send the run back, once, to the steps of its plan that are open though
    /// it is about to end. `true` when it goes on.
    pub(super) async fn open_steps_round(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let changed = state.ran_file_mutation || !state.delegated_files.is_empty();
        if state.open_steps_sent
            || !state.plan_is_ours
            || !changed
            || self.config.phase() != Phase::Build
            || !self.config.self_check_on_finish
            || state.goal_end.is_some()
            || !self.has_room_for_a_check(state)
        {
            return Ok(false);
        }
        let open = goal::open_steps(state.current_plan.as_deref());
        if open.is_empty() {
            return Ok(false);
        }
        let ask = open_steps_message(&open);
        state.open_steps_sent = true;
        // The message asks for the same look at the task.
        state.self_check_sent = true;
        self.closing_check(session_id, state, ask).await?;
        Ok(true)
    }

    /// Which model reads with fresh eyes: the reviewer, the `critic` role, or
    /// the lead's own (an empty model).
    pub(super) fn reader_model(&self, task: &str) -> crate::ReviewerConfig {
        let set = self.config.reviewer.clone();
        set.or_else(|| self.critic_reviewer(task))
            .unwrap_or_default()
    }

    pub(super) fn budget_left(&self, state: &RunLoopState) -> u64 {
        let cap = self.config.max_total_tokens;
        cap.saturating_sub(state.total.total())
    }
}

fn nothing(ran: bool) -> String {
    match ran {
        true => plan_review::nothing_found(),
        false => plan_review::failed(),
    }
}

fn without_suffix(task: &str) -> String {
    let task = task.trim();
    task.strip_suffix(PLAN_SUFFIX)
        .unwrap_or(task)
        .trim_end()
        .to_string()
}

/// Whether the last the model was told of its phase is that it plans, so that
/// this run is the one that builds.
pub(super) fn leaves_plan_phase(transcript: &[Message]) -> bool {
    let plans = |text: &str| text.contains(PLAN_PHASE_LINE) || text.contains(PLAN_PHASE_ASK);
    let notes = transcript.iter().rev().filter(|m| m.role == Role::User);
    let mut notes = notes
        .map(|m| m.content.as_str())
        .filter(|text| teumi_types::is_plan_note(text));
    notes
        .find(|text| plans(text) || text.contains(BUILD_PHASE_LINE))
        .is_some_and(plans)
}

/// The messages a plan was made for: from the one that asked for the plan on,
/// else the last few. `before`: without the newest, which says yes to it.
fn requests(events: &[SessionEvent], before: bool) -> String {
    let mut texts: Vec<&str> = Vec::new();
    for event in events {
        if let SessionEvent::Task { text, .. } = event {
            texts.push(text);
        }
    }
    if before {
        texts.pop();
    }
    texts.retain(|text| !plan_review::is_command(text) && !text.starts_with(APPROVED_PLAN_TASK));
    let start = texts.iter().rposition(|text| text.contains(PLAN_SUFFIX));
    let start = start.unwrap_or(texts.len().saturating_sub(REQUESTS));
    let kept = texts[start..].iter();
    let kept = kept.map(|text| review::cut_bytes(&without_suffix(text), REQUEST_BYTES));
    kept.collect::<Vec<_>>().join("\n\n")
}

/// Whether the plan that is being made was reviewed already.
fn reviewed_before(events: &[SessionEvent]) -> bool {
    for event in events.iter().rev() {
        match event {
            SessionEvent::Task { text, .. }
                if text.contains(PLAN_SUFFIX) || text.starts_with(APPROVED_PLAN_TASK) =>
            {
                return false;
            }
            SessionEvent::Progress { text } if text.starts_with(plan_review::PREFIX) => {
                return true
            }
            SessionEvent::Message { message, .. }
                if message.role == Role::User
                    && message.content.starts_with(plan_review::PREFIX) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}
