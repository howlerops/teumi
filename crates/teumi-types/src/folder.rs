//! Which folder a chat works in.
//!
//! Paths in a log are written from the chat's folder on, so each of them
//! means the folder the chat was in at that place. [`SessionEvent::Moved`]
//! says where it went; a chat that never moved has none.

use crate::SessionEvent;
use serde::{Deserialize, Serialize};

/// The folder kept with a session ([`crate::SessionMeta::folder`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFolder {
    /// Where its last run worked, absolute.
    pub path: String,
    /// The user moved it there (`/move`): it opens there, whatever folder the
    /// window that opens it serves.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
}

/// The folder the conversation in `events`, a whole log, thinks it is in.
/// `None` when it was never told of one.
pub fn told(events: &[SessionEvent]) -> Option<&str> {
    let live = crate::branch::live_flags(events);
    let on = |i: usize| live.as_ref().is_none_or(|on| on[i]);
    let last = events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, event)| match event {
            SessionEvent::Moved { to, .. } if on(i) => Some(to.as_str()),
            _ => None,
        });
    // Rewound to before every move: it is back where the first one began.
    last.or_else(|| {
        events.iter().find_map(|event| match event {
            SessionEvent::Moved { from, .. } => Some(from.as_str()),
            _ => None,
        })
    })
}

/// The folder each event of a whole log was written in; `None` when the chat
/// never moved.
pub fn of_events(events: &[SessionEvent]) -> Option<Vec<&str>> {
    let first = events.iter().find_map(|event| match event {
        SessionEvent::Moved { from, .. } => Some(from.as_str()),
        _ => None,
    })?;
    let mut now = first;
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        if let SessionEvent::Moved { to, .. } = event {
            now = to.as_str();
        }
        out.push(now);
    }
    Some(out)
}

/// The folder the chat was in before the one it is in now.
pub fn before(events: &[SessionEvent]) -> Option<&str> {
    let folders = of_events(events)?;
    let now = folders.last().copied()?;
    let first = events.iter().find_map(|event| match event {
        SessionEvent::Moved { from, .. } => Some(from.as_str()),
        _ => None,
    });
    let mut earlier = folders.into_iter().rev().chain(first);
    earlier.find(|folder| *folder != now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(from: &str, to: &str) -> SessionEvent {
        SessionEvent::Moved {
            from: from.into(),
            to: to.into(),
            text: String::new(),
            note: String::new(),
        }
    }

    fn task() -> SessionEvent {
        SessionEvent::Task {
            text: "t".into(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn each_event_belongs_to_the_folder_of_its_time() {
        assert_eq!(of_events(&[task()]), None);
        assert_eq!(told(&[task()]), None);
        assert_eq!(before(&[task()]), None);
        let log = [task(), moved("/a", "/b"), task(), moved("/b", "/a"), task()];
        assert_eq!(of_events(&log).unwrap(), vec!["/a", "/b", "/b", "/a", "/a"]);
        assert_eq!(told(&log), Some("/a"));
        assert_eq!(before(&log), Some("/b"));
        assert_eq!(before(&log[..2]), Some("/a"));
    }

    #[test]
    fn a_rewind_past_a_move_takes_the_conversation_back_and_not_the_chat() {
        let back = SessionEvent::Rewound {
            at: Some(0),
            files: Vec::new(),
            note: String::new(),
        };
        let log = [task(), moved("/a", "/b"), task(), back];
        assert_eq!(told(&log), Some("/a"));
        assert_eq!(of_events(&log).unwrap().last(), Some(&"/b"));
    }

    #[test]
    fn a_move_reads_back_from_the_log() {
        let line = serde_json::to_string(&moved("/a", "/b")).unwrap();
        assert_eq!(line, r#"{"type":"moved","from":"/a","to":"/b"}"#);
        let back: SessionEvent = serde_json::from_str(&line).unwrap();
        assert!(matches!(back, SessionEvent::Moved { to, .. } if to == "/b"));
    }
}
