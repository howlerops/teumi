//! The harness's last looks at finished work, and what the reply to one is.
//!
//! A run that is about to end may be asked to look once more. When nothing
//! is wrong, the model says so in a line, and that line is no answer: the
//! summary it wrote before is. The engine and every reader of a log go by
//! this one rule, so a person, a script and an editor get the same answer.

use crate::{Message, Role, SessionEvent};

/// How the self-check begins. Clients know the message by it.
pub const SELF_CHECK_PREFIX: &str = "Before finishing:";
/// How the spec check begins.
pub const SPEC_CHECK_PREFIX: &str = "Spec check:";

/// How the look at shortcuts begins. A reply to it is for the user.
pub const SHORTCUTS_PREFIX: &str = "Before you finish:";

/// Whether a text says no more than that all is well: empty, or one short
/// line.
pub fn is_short_ack(text: &str) -> bool {
    let text = text.trim();
    text.lines().count() <= 1 && text.chars().count() <= 200
}

/// Follows one closing check, from its message to the reply without a tool
/// call that ends it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClosingCheck {
    open: bool,
    /// A short reply to this one only confirms. The look at shortcuts asks
    /// for a reason, which is for the user.
    confirms: bool,
    changed: bool,
}

impl ClosingCheck {
    /// The harness sent `text`, a closing check.
    pub fn start(text: &str) -> Self {
        let text = text.trim_start();
        Self {
            open: true,
            confirms: text.starts_with(SELF_CHECK_PREFIX) || text.starts_with(SPEC_CHECK_PREFIX),
            changed: false,
        }
    }

    /// Whether a message of the harness is a closing check.
    pub fn is_one(text: &str) -> bool {
        [SELF_CHECK_PREFIX, SPEC_CHECK_PREFIX, SHORTCUTS_PREFIX]
            .iter()
            .any(|prefix| text.trim_start().starts_with(prefix))
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The check led to a change in the project.
    pub fn changed(&mut self) {
        self.changed = true;
    }

    /// Whether a short reply now would only confirm.
    pub fn may_confirm(&self) -> bool {
        self.open && self.confirms && !self.changed
    }

    /// Whether `message` ends the check with a mere "all is well".
    pub fn confirmed_by(&self, message: &Message) -> bool {
        self.may_confirm() && message.tool_calls.is_empty() && is_short_ack(&message.content)
    }

    /// The run's answer once `reply` has ended the check. `before` is the
    /// answer from before the check.
    pub fn answer(&self, before: &str, reply: &str) -> String {
        let (before, reply) = (before.trim_end(), reply.trim());
        if before.trim().is_empty() {
            return reply.to_string();
        }
        if reply.is_empty() || (self.may_confirm() && is_short_ack(reply)) {
            return before.to_string();
        }
        if reply.contains(before.trim()) {
            return reply.to_string();
        }
        // After a change the check asks for the whole summary again. A reply
        // of one line, or much shorter than the summary, tells only of the change.
        let whole = self.changed
            && !is_short_ack(reply)
            && reply.chars().count() * 2 >= before.chars().count();
        if whole {
            return reply.to_string();
        }
        format!("{before}\n\n{reply}")
    }

    /// Reads a log, event by event. `true` for a message that only confirms:
    /// it is no answer, and the one before it stands.
    pub fn read(&mut self, event: &SessionEvent) -> bool {
        match event {
            SessionEvent::Task { .. } => *self = Self::default(),
            SessionEvent::Checkpoint { .. } => self.changed(),
            SessionEvent::Message { message, .. } if message.role == Role::User => {
                let check = Self::start(&message.content);
                if check.confirms {
                    *self = check;
                }
            }
            SessionEvent::Message { message, .. }
                if message.role == Role::Assistant && message.tool_calls.is_empty() =>
            {
                let confirmed = self.confirmed_by(message) && !message.content.trim().is_empty();
                *self = Self::default();
                return confirmed;
            }
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUMMARY: &str =
        "Added `find` to the directory, with a test.\n\nAn unknown address gives None.";

    fn said(message: Message) -> SessionEvent {
        SessionEvent::Message {
            parent_id: None,
            message,
        }
    }

    #[test]
    fn a_confirmation_never_takes_the_answers_place() {
        for prefix in [SELF_CHECK_PREFIX, SPEC_CHECK_PREFIX] {
            let check = ClosingCheck::start(&format!("{prefix} look again"));
            assert_eq!(check.answer(SUMMARY, "Everything matches."), SUMMARY);
            assert_eq!(check.answer(SUMMARY, ""), SUMMARY);
            assert_eq!(check.answer("", "All is well."), "All is well.");
        }
    }

    #[test]
    fn a_change_is_told_with_the_whole_job() {
        let mut check = ClosingCheck::start("Before finishing: look again");
        check.changed();
        let fix = "Fixed the port.";
        assert_eq!(check.answer(SUMMARY, fix), format!("{SUMMARY}\n\n{fix}"));
        let whole = "Added `find`, with a test.\n\nAn unknown address raises an error.";
        assert_eq!(check.answer(SUMMARY, whole), whole);
    }

    #[test]
    fn what_more_a_check_has_to_say_is_added() {
        let check = ClosingCheck::start("Spec check: list the rules");
        let more = "Two rules contradict each other:\n- ties\n- order";
        assert_eq!(check.answer(SUMMARY, more), format!("{SUMMARY}\n\n{more}"));
        // Said again, it stands once.
        assert_eq!(check.answer(SUMMARY, SUMMARY), SUMMARY);
        // The look at shortcuts asks why something stays, however short.
        let check = ClosingCheck::start("Before you finish: these places");
        let why = "The stub stays: the task asked for it.";
        assert_eq!(check.answer(SUMMARY, why), format!("{SUMMARY}\n\n{why}"));
    }

    #[test]
    fn a_log_tells_a_confirmation_from_an_answer() {
        let mut call = Message::assistant("Let me look.");
        call.tool_calls = vec![crate::ToolCall {
            id: "1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
        }];
        let changed = SessionEvent::Checkpoint {
            path: "a.rs".into(),
            prior_content_b64: None,
            event_index: 1,
            uncaptured: false,
        };
        let read = |events: &[SessionEvent]| {
            let mut check = ClosingCheck::default();
            events.iter().map(|e| check.read(e)).collect::<Vec<_>>()
        };
        let nudge = || said(Message::user("Before finishing: look again"));
        let ok = || said(Message::assistant("Everything matches."));
        assert_eq!(read(&[ok()]), [false]);
        assert_eq!(read(&[nudge(), ok(), ok()]), [false, true, false]);
        // It looked at something first.
        assert_eq!(
            read(&[nudge(), said(call.clone()), ok()]),
            [false, false, true]
        );
        // It changed something, or the user spoke meanwhile.
        assert_eq!(
            read(&[nudge(), said(call), changed, ok()]),
            [false, false, false, false]
        );
        let task = SessionEvent::Task {
            text: "Is it done?".into(),
            attachments: Vec::new(),
        };
        assert_eq!(read(&[nudge(), task, ok()]), [false, false, false]);
    }
}
