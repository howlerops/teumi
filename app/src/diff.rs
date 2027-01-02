//! The diff screen (`/diff`): a change's rows, one of them selected, and the
//! notes pinned on them until they are sent to the agent.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::chat::shown;
use teumi_view::diff::{diff_notes_message, diff_row_text, DiffKind, DiffRow, DiffView};

/// App copy.
pub const DIFF_TITLE: &str = "diff";
pub const DIFF_READING: &str = "reading the change...";
pub const DIFF_EMPTY: &str = "nothing has changed";
pub const DIFF_CUT: &str = "the rest of this change is too long to show";
pub const DIFF_NOTE_LABEL: &str = "note";
/// Under the rows (terminal).
pub const DIFF_HINT: &str = "n note   d delete note   s send notes   ] [ next, previous file";
pub const DIFF_FORM_HINT: &str = "enter saves the note   esc cancels";
/// The web's controls.
pub const DIFF_DELETE_LABEL: &str = "delete note";
pub const DIFF_SEND_LABEL: &str = "send notes";
pub const DIFF_NEXT_LABEL: &str = "next file";

/// The same screen with a page on it.
pub const PAGE_READING: &str = "reading...";
pub const PAGE_EMPTY: &str = "nothing here";
pub const PAGE_HINT: &str = "] [ next, previous section   esc back";

/// How a line is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffTone {
    File,
    Dim,
    Plain,
    Added,
    Removed,
    Note,
}

/// One line of the screen: a row of the diff, or the note under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// The diff row it is, or is pinned on.
    pub row: usize,
    pub tone: DiffTone,
    pub text: String,
}

/// What the view draws.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffPane {
    pub lines: Arc<Vec<DiffLine>>,
    /// The selected diff row, and its line on the screen.
    pub row: usize,
    pub at: usize,
    /// Moves each time the screen should bring the selected line into view.
    pub scroll: u64,
    /// What the change is, with the number of notes on it.
    pub title: String,
    pub notes: usize,
    /// Text to read, with no notes.
    pub page: bool,
    /// In place of the rows: still reading, nothing changed, or why not.
    pub message: Option<String>,
}

/// The page with each long line on as many rows as it takes: the terminal's
/// rows do not wrap.
fn wrapped(view: &DiffView, cols: usize) -> DiffView {
    let width = cols.saturating_sub(2).max(20);
    let rows = view
        .rows
        .iter()
        .flat_map(|row| {
            // A list item goes on under its text.
            let indent = if row.text.starts_with("- ") { "  " } else { "" };
            wrap(&row.text, width, indent).into_iter().map(|text| DiffRow { text, ..row.clone() })
        })
        .collect();
    DiffView { rows, ..view.clone() }
}

fn wrap(text: &str, width: usize, indent: &str) -> Vec<String> {
    // As it is: the spaces of a table stay.
    if text.chars().count() <= width {
        return vec![text.to_string()];
    }
    let mut out = vec![String::new()];
    for word in text.split(' ') {
        let line = out.last_mut().expect("never empty");
        if line.is_empty() {
            line.push_str(word);
        } else if line.chars().count() + 1 + word.chars().count() <= width {
            line.push(' ');
            line.push_str(word);
        } else {
            out.push(format!("{indent}{word}"));
        }
    }
    out
}

/// The screen's state.
#[derive(Debug, Default)]
pub struct DiffState {
    /// The count of the last diff the screen has seen.
    seen: u64,
    waiting: bool,
    page: bool,
    view: Option<Arc<DiffView>>,
    notes: BTreeMap<usize, String>,
    lines: Arc<Vec<DiffLine>>,
    scroll: u64,
}

impl DiffState {
    /// A new change was asked for: the last one and its notes go.
    pub fn open(&mut self) {
        *self = Self { seen: self.seen, scroll: self.scroll + 1, waiting: true, ..Self::default() };
    }

    /// A page was asked for.
    pub fn open_page(&mut self) {
        self.open();
        self.page = true;
    }

    pub fn close(&mut self) {
        *self = Self { seen: self.seen, scroll: self.scroll, ..Self::default() };
    }

    /// Takes the diff a snapshot holds, once, and only when one was asked for.
    pub fn observe(&mut self, seq: u64, diff: Option<&Arc<DiffView>>) {
        if self.seen == seq {
            return;
        }
        self.seen = seq;
        if self.waiting {
            self.waiting = false;
            self.view = diff.map(|view| {
                if view.page && !crate::chat::WEB_CONTROLS {
                    Arc::new(wrapped(view, crate::chat::term_cols()))
                } else {
                    view.clone()
                }
            });
            self.rebuild();
        }
    }

    pub fn len(&self) -> usize {
        self.view.as_ref().map_or(0, |v| v.rows.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn takes_notes(&self) -> bool {
        !self.page && !self.is_empty()
    }

    pub fn has_notes(&self) -> bool {
        !self.notes.is_empty()
    }

    /// The question before the notes go unsent.
    pub fn drop_question(&self) -> String {
        match self.notes.len() {
            1 => "drop the note you have not sent? y / n".to_string(),
            n => format!("drop the {n} notes you have not sent? y / n"),
        }
    }

    pub fn note(&self, row: usize) -> &str {
        self.notes.get(&row).map(String::as_str).unwrap_or_default()
    }

    /// Pins a note on a row; an empty one takes it off.
    pub fn set_note(&mut self, row: usize, note: &str) {
        if self.page {
            return;
        }
        let note = note.trim();
        if note.is_empty() {
            self.notes.remove(&row);
        } else if row < self.len() {
            self.notes.insert(row, note.to_string());
        }
        self.rebuild();
    }

    /// The selection moved.
    pub fn reveal(&mut self) {
        self.scroll += 1;
    }

    /// The file row `delta` files away from `row` (the ends stay).
    pub fn file_from(&self, row: usize, delta: isize) -> usize {
        let Some(view) = &self.view else { return row };
        let mut files = view.rows.iter().enumerate().filter(|(_, r)| r.kind == DiffKind::File);
        let found =
            if delta > 0 { files.find(|(i, _)| *i > row) } else { files.rfind(|(i, _)| *i < row) };
        found.map_or(row, |(i, _)| i)
    }

    /// The message that hands the notes to the agent; `None` with no notes.
    pub fn message(&self) -> Option<String> {
        let view = self.view.as_ref()?;
        let notes: Vec<_> = self
            .notes
            .iter()
            .filter_map(|(row, note)| Some((view.rows.get(*row)?, note.as_str())))
            .collect();
        (!notes.is_empty()).then(|| diff_notes_message(&view.title, &notes))
    }

    pub fn pane(&self, row: usize, error: Option<&str>) -> DiffPane {
        let title = self.view.as_ref().map(|v| v.title.clone()).unwrap_or_default();
        let notes = self.notes.len();
        DiffPane {
            lines: self.lines.clone(),
            row,
            // The notes above it push it down.
            at: row + self.notes.range(..row).count(),
            scroll: self.scroll,
            page: self.page,
            title: match notes {
                0 if self.page => title,
                0 => format!("{DIFF_TITLE}: {title}"),
                1 => format!("{DIFF_TITLE}: {title}   1 note"),
                n => format!("{DIFF_TITLE}: {title}   {n} notes"),
            },
            notes,
            message: match (self.waiting, self.is_empty()) {
                (true, _) => {
                    let reading = if self.page { PAGE_READING } else { DIFF_READING };
                    Some(error.unwrap_or(reading).to_string())
                }
                (false, true) => Some(if self.page { PAGE_EMPTY } else { DIFF_EMPTY }.to_string()),
                (false, false) => None,
            },
        }
    }

    fn rebuild(&mut self) {
        let mut lines = Vec::new();
        if let Some(view) = &self.view {
            for (row, line) in view.rows.iter().enumerate() {
                lines.push(DiffLine {
                    row,
                    tone: match line.kind {
                        DiffKind::File => DiffTone::File,
                        DiffKind::Hunk | DiffKind::Info => DiffTone::Dim,
                        DiffKind::Context | DiffKind::Text => DiffTone::Plain,
                        DiffKind::Added => DiffTone::Added,
                        DiffKind::Removed => DiffTone::Removed,
                    },
                    text: shown(&diff_row_text(line)),
                });
                if let Some(note) = self.notes.get(&row) {
                    lines.push(DiffLine {
                        row,
                        tone: DiffTone::Note,
                        text: format!("      \u{2514} {note}"),
                    });
                }
            }
            if view.cut {
                let row = view.rows.len().saturating_sub(1);
                lines.push(DiffLine { row, tone: DiffTone::Dim, text: DIFF_CUT.to_string() });
            }
        }
        self.lines = Arc::new(lines);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{route_key, Key, KeyFacts, Routed, UiAction};
    use crate::nav::{Nav, NavStep, Screen};
    use teumi_mobile_core::ViewModelSnapshot;

    const DIFF: &str = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1,2 +1,2 @@
-old
+new\u{1b}[2J
 end
diff --git a/b.rs b/b.rs
--- a/b.rs
+++ b/b.rs
@@ -1 +1 @@
-x
+y
";

    fn read(nav: &mut Nav, seq: u64, diff: &str) {
        nav.observe(&ViewModelSnapshot {
            diff: Some(Arc::new(DiffView {
                title: "uncommitted changes".into(),
                rows: teumi_view::diff::diff_rows(diff),
                cut: false,
                page: false,
            })),
            diff_seq: seq,
            ..Default::default()
        });
    }

    /// The step a key on the diff screen means, performed.
    fn press(nav: &mut Nav, key: Key) -> Vec<UiAction> {
        let facts = KeyFacts {
            screen: nav.top(),
            form_open: nav.form_open(),
            confirming: nav.confirming(),
            ..Default::default()
        };
        match route_key(key, false, false, facts, "") {
            Routed::Nav(step) => nav.apply(step),
            _ => Vec::new(),
        }
    }

    fn write(nav: &mut Nav, text: &str) {
        assert!(press(nav, Key::Char('n')).is_empty());
        for c in text.chars() {
            press(nav, Key::Char(c));
        }
        press(nav, Key::Enter);
    }

    #[test]
    fn notes_are_pinned_edited_removed_and_sent() {
        let mut nav = Nav::default();
        assert_eq!(nav.apply(NavStep::OpenDiff("main".into())), [UiAction::Diff("main".into())]);
        assert_eq!(nav.view().diff.message.as_deref(), Some(DIFF_READING));
        assert!(press(&mut nav, Key::Char('n')).is_empty());
        assert!(!nav.form_open(), "nothing to pin a note on yet");

        read(&mut nav, 1, DIFF);
        let pane = nav.view().diff;
        assert_eq!((pane.lines.len(), pane.message), (9, None));
        assert!(!pane.lines[3].text.contains('\u{1b}') || crate::chat::WEB_CONTROLS);

        for _ in 0..3 {
            press(&mut nav, Key::Down);
        }
        write(&mut nav, "why new?");
        press(&mut nav, Key::Char(']'));
        let pane = nav.view().diff;
        assert_eq!((pane.row, pane.at, pane.notes), (5, 6, 1), "the note takes a line");
        assert_eq!(pane.lines[4].tone, DiffTone::Note);
        write(&mut nav, "drop");
        press(&mut nav, Key::Char('d'));
        assert_eq!(nav.view().diff.notes, 1);
        press(&mut nav, Key::Char('['));
        assert_eq!(nav.view().diff.row, 0);

        // Leaving asks first: the note would be lost.
        press(&mut nav, Key::Escape);
        assert!(nav.confirming());
        press(&mut nav, Key::Char('n'));
        assert_eq!(nav.top(), Screen::Diff);

        let sent = press(&mut nav, Key::Char('s'));
        let [UiAction::Send(message)] = &sent[..] else { panic!("{sent:?}") };
        assert!(message.contains("`a.rs:1`: why new?"), "{message}");
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn a_second_diff_starts_over_and_leaving_drops_the_notes_on_yes() {
        let mut nav = Nav::default();
        nav.apply(NavStep::OpenDiff(String::new()));
        read(&mut nav, 1, DIFF);
        write(&mut nav, "x");
        press(&mut nav, Key::Escape);
        let yes = press(&mut nav, Key::Char('y'));
        assert_eq!(yes, [UiAction::Nav(NavStep::DiffLeave)]);
        nav.apply(NavStep::DiffLeave);
        assert_eq!(nav.top(), Screen::Chat);

        nav.apply(NavStep::OpenDiff(String::new()));
        read(&mut nav, 1, DIFF);
        assert_eq!(nav.view().diff.message.as_deref(), Some(DIFF_READING), "that is the old one");
        read(&mut nav, 2, "");
        assert_eq!(nav.view().diff.message.as_deref(), Some(DIFF_EMPTY));
        assert_eq!(nav.view().diff.notes, 0);
    }

    #[cfg(terminal)]
    #[test]
    fn a_page_wraps_scrolls_by_section_and_takes_no_notes() {
        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot::default());
        let kind = teumi_protocol::PageKind::ReleaseNotes;
        assert_eq!(nav.apply(NavStep::OpenPage(kind)), [UiAction::Page(kind)]);
        assert_eq!(nav.view().diff.message.as_deref(), Some(PAGE_READING));
        let long = "word ".repeat(60);
        let text = format!("# v2\n- {long}\n# v1\nold");
        nav.observe(&ViewModelSnapshot {
            diff_seq: 1,
            diff: Some(Arc::new(DiffView {
                title: "release notes".into(),
                rows: teumi_view::diff::page_rows(&text),
                page: true,
                ..DiffView::default()
            })),
            ..ViewModelSnapshot::default()
        });
        let pane = nav.view().diff;
        assert_eq!((pane.title.as_str(), pane.page), ("release notes", true));
        assert!(pane.lines.len() > 5, "the long line wraps");
        assert!(pane.lines[2].text.starts_with("  word"), "{:?}", pane.lines[2]);
        nav.apply(NavStep::DiffFile(1));
        assert_eq!(nav.view().diff.lines[nav.view().diff.at].text, "v1");
        nav.apply(NavStep::OpenForm(crate::nav::FormKind::DiffNote));
        assert!(nav.view().form.is_none());
        assert!(nav.apply(NavStep::DiffSend).is_empty());
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
    }
}
