//! The conversation inside an append-only session log.
//!
//! A rewind never deletes: it appends [`SessionEvent::Rewound`], which says
//! "go on from how things stood before event `at`". So a log is a tree: every
//! event follows the one that was current when it was written, a rewind makes
//! an earlier event current again, and what was left stays reachable (a later
//! rewind can go back to it). Everything that shows or sends the
//! conversation reads [`live_events`], never the raw log.

use crate::SessionEvent;
use std::borrow::Cow;

/// The tree of one log, by event index.
struct Tree {
    /// The event each one follows.
    parent: Vec<Option<usize>>,
    /// The current event just before each one was written.
    before: Vec<Option<usize>>,
    /// The current event now.
    tip: Option<usize>,
}

fn tree(events: &[SessionEvent]) -> Tree {
    let mut out = Tree {
        parent: Vec::with_capacity(events.len()),
        before: Vec::with_capacity(events.len()),
        tip: None,
    };
    for event in events {
        out.before.push(out.tip);
        let parent = match event {
            // An index past the log so far cannot come from a rewind; it
            // changes nothing.
            SessionEvent::Rewound { at: Some(at), .. } => usize::try_from(*at)
                .ok()
                .and_then(|at| out.before.get(at).copied())
                .unwrap_or(out.tip),
            _ => out.tip,
        };
        out.parent.push(parent);
        out.tip = Some(out.parent.len() - 1);
    }
    out
}

impl Tree {
    /// Marks the events from the start of the log to `tip`.
    fn mark(&self, tip: Option<usize>, on: &mut [bool]) {
        let mut next = tip;
        while let Some(i) = next {
            // The rest is already marked.
            if std::mem::replace(&mut on[i], true) {
                break;
            }
            next = self.parent[i];
        }
    }
}

/// Which events the conversation holds now, by index; `None` when all of
/// them do (the session was never rewound).
pub fn live_flags(events: &[SessionEvent]) -> Option<Vec<bool>> {
    if !events
        .iter()
        .any(|e| matches!(e, SessionEvent::Rewound { at: Some(_), .. }))
    {
        return None;
    }
    let tree = tree(events);
    let mut on = vec![false; events.len()];
    tree.mark(tree.tip, &mut on);
    Some(on)
}

/// The conversation as it stands: the events rewinds left are out.
pub fn live_events(events: &[SessionEvent]) -> Cow<'_, [SessionEvent]> {
    match live_flags(events) {
        None => Cow::Borrowed(events),
        Some(on) => Cow::Owned(keep(events, &on)),
    }
}

/// The marked events. A kept rewind forgets its index, which names a place
/// in the whole log and none in this list: reading the result again changes
/// nothing.
pub fn keep(events: &[SessionEvent], on: &[bool]) -> Vec<SessionEvent> {
    events
        .iter()
        .zip(on)
        .filter(|(_, on)| **on)
        .map(|(event, _)| match event {
            SessionEvent::Rewound { files, note, .. } => SessionEvent::Rewound {
                at: None,
                files: files.clone(),
                note: note.clone(),
            },
            other => other.clone(),
        })
        .collect()
}

/// A part of the conversation a rewind left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftBranch {
    /// Rewinding to this index goes back to the end of the branch.
    pub at: u64,
    /// Its own events (those the conversation does not hold), oldest first.
    pub events: Vec<usize>,
}

/// Where the rewind at `index` began: a rewind that put files back first
/// recorded what each held, one `Checkpoint` per file. Going back to before
/// those restores the files too.
fn before_rewind(events: &[SessionEvent], index: usize) -> usize {
    let files = match &events[index] {
        SessionEvent::Rewound { files, .. } => files.len(),
        _ => 0,
    };
    let start = index.saturating_sub(files);
    if events[start..index]
        .iter()
        .all(|e| matches!(e, SessionEvent::Checkpoint { .. }))
    {
        start
    } else {
        index
    }
}

/// Every branch that was left and holds a message or a change to a file,
/// newest first.
/// One left twice (gone back to, then left again) is listed once, at its
/// last end.
pub fn left_branches(events: &[SessionEvent]) -> Vec<LeftBranch> {
    let Some(mut seen) = live_flags(events) else {
        return Vec::new();
    };
    let tree = tree(events);
    let mut out = Vec::new();
    for (at, event) in events.iter().enumerate().rev() {
        if !matches!(event, SessionEvent::Rewound { at: Some(_), .. }) {
            continue;
        }
        let mut own = Vec::new();
        let mut next = tree.before[at];
        while let Some(i) = next {
            if std::mem::replace(&mut seen[i], true) {
                break;
            }
            own.push(i);
            next = tree.parent[i];
        }
        own.reverse();
        if own.iter().any(|&i| {
            matches!(
                events[i],
                SessionEvent::Task { .. } | SessionEvent::Checkpoint { .. }
            )
        }) {
            out.push(LeftBranch {
                at: before_rewind(events, at) as u64,
                events: own,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    fn back(at: u64) -> SessionEvent {
        SessionEvent::Rewound {
            at: Some(at),
            files: Vec::new(),
            note: String::new(),
        }
    }

    fn texts(events: &[SessionEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Task { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_log_without_a_rewind_is_the_conversation() {
        let events = vec![task("a"), task("b")];
        assert!(matches!(live_events(&events), Cow::Borrowed(_)));
        assert!(left_branches(&events).is_empty());
        // Files put back, conversation kept.
        let events = vec![
            task("a"),
            SessionEvent::Rewound {
                at: None,
                files: vec!["x".into()],
                note: String::new(),
            },
        ];
        assert!(live_flags(&events).is_none());
    }

    #[test]
    fn a_rewind_leaves_a_branch_and_a_second_one_can_return_to_it() {
        // a b c, back to before b, d.
        let mut events = vec![task("a"), task("b"), task("c"), back(1), task("d")];
        assert_eq!(texts(&live_events(&events)), ["a", "d"]);
        // Reading what is left again changes nothing.
        let live = live_events(&events).into_owned();
        assert_eq!(texts(&live_events(&live)), ["a", "d"]);
        let left = left_branches(&events);
        assert_eq!(left.len(), 1);
        assert_eq!(
            left[0],
            LeftBranch {
                at: 3,
                events: vec![1, 2]
            }
        );
        // Return to the end of that branch: b and c are back, d is left.
        events.extend([back(left[0].at), task("e")]);
        assert_eq!(texts(&live_events(&events)), ["a", "b", "c", "e"]);
        let left = left_branches(&events);
        assert_eq!(left.len(), 1);
        assert_eq!(texts(&[events[left[0].events[1]].clone()]), ["d"]);
        events.push(back(left[0].at));
        assert_eq!(texts(&live_events(&events)), ["a", "d"]);
    }

    #[test]
    fn returning_to_a_branch_starts_before_the_files_the_rewind_put_back() {
        let kept = SessionEvent::Checkpoint {
            path: "x".into(),
            prior_content_b64: None,
            event_index: 3,
            uncaptured: false,
        };
        let mut events = vec![
            task("a"),
            kept,
            SessionEvent::Rewound {
                at: Some(0),
                files: vec!["x".into()],
                note: String::new(),
            },
        ];
        let left = left_branches(&events);
        assert_eq!(left[0].at, 1);
        events.push(back(1));
        assert_eq!(texts(&live_events(&events)), ["a"]);
    }

    #[test]
    fn rewinding_twice_to_the_same_place_and_to_the_start() {
        let events = vec![task("a"), back(0), task("b"), back(0), task("c")];
        assert_eq!(texts(&live_events(&events)), ["c"]);
        let left = left_branches(&events);
        assert_eq!(left.len(), 2, "newest first");
        assert_eq!(left[0].at, 3);
        assert_eq!(left[1].at, 1);
        // An index past the log is ignored.
        let events = vec![task("a"), back(99), task("b")];
        assert_eq!(texts(&live_events(&events)), ["a", "b"]);
    }
}
