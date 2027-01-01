//! Teumi's own look at a small job before it ends (see [`crate::doubts`]):
//! one question to the model when there is something to ask, none otherwise.

use super::*;
use crate::corners::Corner;
use crate::doubts::{self, Size, Work};

/// What the look has settled for this run.
#[derive(Debug, Default)]
pub(super) struct Look {
    /// The other checks of the model have nothing left to ask.
    pub settled: bool,
    /// But for the rules a changed file states.
    pub rules_open: bool,
    /// More code changed than the look can judge.
    large: bool,
    /// The model was asked, which happens once.
    asked: bool,
}

/// What came of one look.
enum Looked {
    /// Left to the other checks. `true`: so much code changed that one of
    /// them has to ask.
    Left(bool),
    Judged(Size, Vec<String>, Vec<Corner>),
}

impl Engine {
    /// Look at what a small job did, and ask the model about what gives
    /// reason to doubt. `true` when the run goes on.
    pub(super) async fn look_round(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        if state.look.asked {
            return Ok(false);
        }
        state.look = Look::default();
        // A plan, a goal, work of others and a spec have checks of their own.
        if !self.config.look_first
            || !self.config.self_check_on_finish
            || self.config.phase() != Phase::Build
            || state.goal.is_some()
            || state.goal_end.is_some()
            || state.plan_is_ours
            || state.delegated_work
            || !state.delegated_files.is_empty()
            || state.self_check_sent
            || state.corners_sent
            || state.spec_check_sent
            || !self.has_room_for_a_check(state)
        {
            return Ok(false);
        }
        let events = self.rewound_events(session_id).await?;
        let seen = seen_since(&state.transcript, task);
        let (dir, facts) = (self.config.working_dir.clone(), state.run_facts.clone());
        let (task, answer) = (task.to_string(), state.answer.clone());
        let own_words = state.own_words.clone();
        // What was not tried is no question where Teumi runs the project's
        // check itself, nor after one small write.
        let tried = state.passing_check_since_mutation
            || self.tools.get("verify").is_some()
            || one_small_write(&task, state);
        let corners = self.config.catch_corners;
        let may_have_written = state.mutated_this_run;
        // It reads the files the run changed.
        let looked = tokio::task::spawn_blocking(move || {
            let changed = crate::rewind::changed_since_last_prompt(&events, &dir);
            let size = Size::of(&changed);
            let work = Work {
                task: &task,
                answer: &answer,
                dir: &dir,
                changed: &changed,
                facts: &facts,
                tried,
                seen: &seen,
            };
            if !size.is_small() || doubts::has_spec(&own_words, &changed) {
                return Looked::Left(size.is_large());
            }
            let doubts = doubts::find(&work);
            let shortcuts = match corners {
                true => crate::corners::find(&events, &dir, &facts.commands),
                false => Vec::new(),
            };
            // What it cannot judge is asked about as ever: settings, and a
            // change that is not in the project's files or that git does not
            // tell of.
            let unseen =
                may_have_written && changed.is_empty() && crate::git_head::git_dir(&dir).is_none();
            let judged = !unseen
                && changed.iter().all(|(path, ..)| doubts::can_judge(path))
                && !facts
                    .commands
                    .iter()
                    .any(|c| doubts::changes_system(c, &dir));
            let found = !doubts.is_empty() || !shortcuts.is_empty();
            match judged || found {
                true => Looked::Judged(size, doubts, shortcuts),
                false => Looked::Left(false),
            }
        });
        let (size, doubts, shortcuts) = match looked.await {
            Ok(Looked::Judged(size, doubts, shortcuts)) => (size, doubts, shortcuts),
            Ok(Looked::Left(large)) => {
                state.look.large = large;
                return Ok(false);
            }
            Err(_) => return Ok(false),
        };
        state.look.settled = true;
        if doubts.is_empty() && shortcuts.is_empty() {
            state.look.rules_open = size.code >= doubts::RULES_LINES;
            return Ok(false);
        }
        state.look.asked = true;
        tracing::info!(
            doubts = doubts.len(),
            shortcuts = shortcuts.len(),
            "last look"
        );
        let ask = doubts::message(&doubts, &shortcuts);
        self.closing_check(session_id, state, ask).await?;
        Ok(true)
    }
}

impl Engine {
    /// The last word on a large job that no other check has asked about: its
    /// tests pass, and say nothing of what the request names and they do not.
    pub(super) async fn large_round(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        if !state.look.large
            || state.self_check_sent
            || state.corners_sent
            || state.spec_check_sent
            || !self.has_room_for_a_check(state)
            || self.reviewer_runs(task, state).await
        {
            return Ok(false);
        }
        state.self_check_sent = true;
        state.self_check_turn_pending = true;
        let ask = self_check_message(false, None);
        self.closing_check(session_id, state, ask).await?;
        Ok(true)
    }
}

/// What the model wrote, called and was shown since the user asked for `task`.
fn seen_since(transcript: &[Message], task: &str) -> String {
    let asks = |m: &Message| m.role == Role::User && m.content.contains(task);
    let start = transcript.iter().rposition(asks);
    let since = transcript.iter().skip(start.map_or(0, |at| at + 1));
    let mut seen = String::new();
    for message in since {
        seen.push_str(&message.content);
        seen.push('\n');
        for call in &message.tool_calls {
            seen.push_str(&call.arguments.to_string());
            seen.push('\n');
        }
    }
    seen
}
