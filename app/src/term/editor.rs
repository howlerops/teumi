//! The typing box's text: a caret that moves by character, word and line
//! (wrapped lines too), the shell's editing keys, a cut buffer, undo, long
//! pastes folded to one word, and the sent messages with a search over them.
//!
//! One box shows at a time: the message, or a masked key entry on top of it.
//! Both are kept here ([`with`], [`with_secret`]), and the host is the only
//! one that writes them.

use std::path::PathBuf;
use std::sync::Mutex;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A paste of more lines or characters than this is folded to one word.
const PASTE_LINES: usize = 4;
const PASTE_CHARS: usize = 800;
/// Cuts and edits kept.
const RING: usize = 32;
const UNDO: usize = 200;
/// Sent messages kept in the file, all folders together.
const HISTORY_FILE_MAX: usize = 1_000;

/// What the last key did: a run of the same kind is one undo step, and cuts
/// in a row join.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Did {
    #[default]
    Other,
    Typed,
    Erased,
    Cut,
    Yanked,
}

/// A search through the sent messages (Ctrl+R).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
    pub query: String,
    /// The found message's index, newest first among the matches.
    pub at: Option<usize>,
    /// What stood in the box before.
    before: String,
}

#[derive(Clone, Debug, Default)]
pub struct Editor {
    text: String,
    /// A byte index on a character's edge.
    caret: usize,
    /// The column Up and Down aim for.
    goal: Option<usize>,
    did: Did,
    ring: Vec<String>,
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
    /// Folded pastes: the word in the text, and what it stands for.
    pastes: Vec<(String, String)>,
    pasted: usize,
    pub search: Option<Search>,
    /// The columns the text was last wrapped to.
    cols: usize,
}

/// `text` as visual lines of at most `cols` columns: byte ranges, broken
/// after spaces where one is near. A newline is in no range.
pub fn lines(text: &str, cols: usize) -> Vec<(usize, usize)> {
    let cols = cols.max(2);
    let mut out = Vec::new();
    let mut base = 0;
    for line in text.split('\n') {
        let mut start = 0;
        let mut used = 0;
        let mut space = None;
        for (at, g) in line.grapheme_indices(true) {
            let w = g.width();
            if used + w > cols {
                // At the last space, unless that leaves most of the line empty.
                let cut = space.filter(|s| *s > start && line[start..*s].width() * 3 > cols);
                let cut = cut.unwrap_or(at);
                out.push((base + start, base + cut));
                start = cut;
                used = line[start..at].width();
                space = None;
            }
            used += w;
            if g == " " {
                space = Some(at + 1);
            }
        }
        out.push((base + start, base + line.len()));
        base += line.len() + 1;
    }
    out
}

/// The visual line and column of byte `at`.
pub fn place(text: &str, lines: &[(usize, usize)], at: usize) -> (usize, usize) {
    let y = lines.iter().rposition(|(from, _)| *from <= at).unwrap_or(0);
    let (from, to) = lines.get(y).copied().unwrap_or_default();
    (y, text[from..at.clamp(from, to)].width())
}

/// The byte at column `x` of a line, or its end.
fn byte_at(text: &str, (from, to): (usize, usize), x: usize, last: bool) -> usize {
    let mut used = 0;
    let mut end = from;
    for (at, g) in text[from..to].grapheme_indices(true) {
        if used + g.width() > x {
            return from + at;
        }
        used += g.width();
        end = from + at;
    }
    // The end of a wrapped line is the start of the next one: stay on it.
    if last {
        to
    } else {
        end
    }
}

fn is_word(g: &str) -> bool {
    g.chars().any(|c| c.is_alphanumeric() || c == '_')
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn caret(&self) -> usize {
        self.caret
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn set_cols(&mut self, cols: usize) {
        self.cols = cols;
    }

    /// The text with every folded paste in full: what is sent.
    pub fn full(&self) -> String {
        let mut out = String::new();
        let mut from = 0;
        for (at, to) in self.chips() {
            let word = &self.text[at..to];
            let content = self.pastes.iter().find(|(chip, _)| chip == word);
            out.push_str(&self.text[from..at]);
            out.push_str(content.map_or(word, |(_, content)| content));
            from = to;
        }
        out + &self.text[from..]
    }

    /// The folded pastes in the text, as byte ranges.
    pub fn chips(&self) -> Vec<(usize, usize)> {
        let mut out: Vec<_> = self
            .pastes
            .iter()
            .filter_map(|(word, _)| self.text.find(word).map(|at| (at, at + word.len())))
            .collect();
        out.sort_unstable();
        out
    }

    /// The folded paste the caret stands at, else the last one in the text:
    /// its word, and what it stands for.
    pub fn paste_in_sight(&self) -> Option<(&str, &str)> {
        let chips = self.chips();
        let at_caret = chips.iter().find(|(from, to)| (*from..=*to).contains(&self.caret));
        let (from, to) = at_caret.or(chips.last())?;
        let word = &self.text[*from..*to];
        self.pastes.iter().find(|(chip, _)| chip == word).map(|(word, text)| (&**word, &**text))
    }

    /// Puts a folded paste into the text, to be edited.
    pub fn unfold(&mut self, word: &str) {
        let found = self.pastes.iter().find(|(chip, _)| chip == word);
        let Some((text, at)) = found.and_then(|(_, t)| Some((t.clone(), self.text.find(word)?)))
        else {
            return;
        };
        self.save(Did::Other);
        let text = text.replace('\t', "    ");
        let text: String = text.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
        self.text.replace_range(at..at + word.len(), &text);
        self.caret = at + text.len();
    }

    fn save(&mut self, did: Did) {
        let joins = did == self.did && matches!(did, Did::Typed | Did::Erased);
        if !joins {
            self.undo.push((self.text.clone(), self.caret));
            let excess = self.undo.len().saturating_sub(UNDO);
            self.undo.drain(..excess);
        }
        self.redo.clear();
        self.did = did;
        self.goal = None;
    }

    /// Replaces everything, with the caret at the end.
    pub fn set(&mut self, text: &str) {
        if self.text == text {
            self.caret = text.len();
            return;
        }
        self.save(Did::Other);
        self.text = text.to_string();
        self.caret = self.text.len();
        self.pastes.retain(|(word, _)| self.text.contains(word.as_str()));
    }

    /// Sent or dropped: an empty box with no way back into it but history.
    pub fn clear(&mut self) {
        let ring = std::mem::take(&mut self.ring);
        *self = Self { ring, cols: self.cols, ..Self::default() };
    }

    pub fn insert(&mut self, text: &str) {
        // A new word is a new undo step.
        let did = if text == " " { Did::Other } else { Did::Typed };
        self.save(did);
        self.text.insert_str(self.caret, text);
        self.caret += text.len();
        self.did = Did::Typed;
    }

    /// A pasted block: a long one is folded to a word that stands for it.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let count = text.lines().count();
        self.save(Did::Other);
        let shown = if count > PASTE_LINES || text.chars().count() > PASTE_CHARS {
            self.pasted += 1;
            let word = if count > 1 {
                format!("[Pasted text #{}, {count} lines]", self.pasted)
            } else {
                format!("[Pasted text #{}, {} characters]", self.pasted, text.chars().count())
            };
            self.pastes.push((word.clone(), text));
            word
        } else {
            let text = text.replace('\t', "    ");
            text.chars().filter(|c| *c == '\n' || !c.is_control()).collect()
        };
        self.text.insert_str(self.caret, &shown);
        self.caret += shown.len();
    }

    fn before(&self) -> usize {
        // A folded paste is one step.
        if let Some((from, _)) = self.chips().into_iter().find(|(_, to)| *to == self.caret) {
            return from;
        }
        self.text[..self.caret].grapheme_indices(true).next_back().map_or(0, |(at, _)| at)
    }

    fn after(&self) -> usize {
        if let Some((_, to)) = self.chips().into_iter().find(|(from, _)| *from == self.caret) {
            return to;
        }
        let next = self.text[self.caret..].graphemes(true).next().map_or(0, str::len);
        self.caret + next
    }

    fn word_before(&self) -> usize {
        let mut at = self.caret;
        let mut seen = false;
        for (i, g) in self.text[..self.caret].grapheme_indices(true).rev() {
            if is_word(g) {
                seen = true;
            } else if seen {
                break;
            }
            at = i;
        }
        at
    }

    fn word_after(&self) -> usize {
        let mut seen = false;
        for (i, g) in self.text[self.caret..].grapheme_indices(true) {
            if is_word(g) {
                seen = true;
            } else if seen {
                return self.caret + i;
            }
        }
        self.text.len()
    }

    fn line_start(&self) -> usize {
        self.text[..self.caret].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.caret..].find('\n').map_or(self.text.len(), |at| self.caret + at)
    }

    fn go(&mut self, to: usize) {
        self.caret = to;
        self.goal = None;
        self.did = Did::Other;
    }

    fn erase(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        self.save(Did::Erased);
        self.text.replace_range(from..to, "");
        self.caret = from;
    }

    fn cut(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        let joins = self.did == Did::Cut;
        let gone = self.text[from..to].to_string();
        let forward = from == self.caret;
        self.save(Did::Cut);
        self.text.replace_range(from..to, "");
        self.caret = from;
        match self.ring.last_mut().filter(|_| joins) {
            Some(last) if forward => last.push_str(&gone),
            Some(last) => last.insert_str(0, &gone),
            None => self.ring.push(gone),
        }
        let excess = self.ring.len().saturating_sub(RING);
        self.ring.drain(..excess);
    }

    fn step(&mut self, back: bool) {
        let (from, to) =
            if back { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        if let Some((text, caret)) = from.pop() {
            to.push((std::mem::replace(&mut self.text, text), self.caret));
            self.caret = caret;
        }
        self.did = Did::Other;
        self.goal = None;
    }

    /// Up (-1) or down (1) a visual line. False at the edge.
    fn vertical(&mut self, delta: isize) -> bool {
        let lines = lines(&self.text, self.cols.max(2));
        let (y, x) = place(&self.text, &lines, self.caret);
        let Some(to) = y.checked_add_signed(delta).filter(|to| *to < lines.len()) else {
            return false;
        };
        let x = *self.goal.get_or_insert(x);
        let hard = lines.get(to + 1).is_none_or(|next| next.0 > lines[to].1);
        self.caret = byte_at(&self.text, lines[to], x, hard);
        self.did = Did::Other;
        true
    }

    /// Whether the caret is on the first (up) or the last (down) line.
    pub fn at_edge(&self, up: bool) -> bool {
        let lines = lines(&self.text, self.cols.max(2));
        let (y, _) = place(&self.text, &lines, self.caret);
        if up {
            y == 0
        } else {
            y + 1 == lines.len()
        }
    }

    /// Puts the caret at a cell of the text, by visual line and column.
    pub fn click(&mut self, y: usize, x: usize) {
        let lines = lines(&self.text, self.cols.max(2));
        let y = y.min(lines.len() - 1);
        let hard = lines.get(y + 1).is_none_or(|next| next.0 > lines[y].1);
        let to = byte_at(&self.text, lines[y], x, hard);
        self.go(to);
    }

    /// Handles an editing key by its name. False when it means nothing here.
    pub fn key(&mut self, key: &str, ctrl: bool, alt: bool, shift: bool) -> bool {
        match (key, ctrl, alt) {
            ("Enter", _, _) if shift || alt => self.insert("\n"),
            ("ArrowLeft", false, false) | ("b", true, false) => {
                let to = self.before();
                self.go(to);
            }
            ("ArrowRight", false, false) | ("f", true, false) => {
                let to = self.after();
                self.go(to);
            }
            ("ArrowLeft", _, _) | ("b", false, true) => {
                let to = self.word_before();
                self.go(to);
            }
            ("ArrowRight", _, _) | ("f", false, true) => {
                let to = self.word_after();
                self.go(to);
            }
            ("Home", _, _) | ("a", true, false) => {
                let to = self.line_start();
                self.go(to);
            }
            ("End", _, _) | ("e", true, false) => {
                let to = self.line_end();
                self.go(to);
            }
            ("ArrowUp", _, _) => {
                if !self.vertical(-1) {
                    self.go(0);
                }
            }
            ("ArrowDown", _, _) => {
                if !self.vertical(1) {
                    self.go(self.text.len());
                }
            }
            ("Backspace", false, false) | ("h", true, false) => {
                self.erase(self.before(), self.caret)
            }
            ("Delete", false, false) | ("d", true, false) => self.erase(self.caret, self.after()),
            ("Backspace", _, _) | ("w", true, false) => self.cut(self.word_before(), self.caret),
            ("Delete", _, _) | ("d", false, true) => self.cut(self.caret, self.word_after()),
            ("k", true, false) => {
                let end = self.line_end();
                // At the end of a line, the break itself goes.
                let to = if end == self.caret { self.after() } else { end };
                self.cut(self.caret, to);
            }
            ("u", true, false) => {
                let start = self.line_start();
                let from = if start == self.caret { self.before() } else { start };
                self.cut(from, self.caret);
            }
            ("y", true, false) => {
                if let Some(text) = self.ring.last().cloned() {
                    self.save(Did::Yanked);
                    self.text.insert_str(self.caret, &text);
                    self.caret += text.len();
                }
            }
            // The cut before the one just put back.
            ("y", false, true) if self.did == Did::Yanked && self.ring.len() > 1 => {
                self.step(true);
                self.ring.rotate_right(1);
                return self.key("y", true, false, false);
            }
            ("z" | "_" | "/", true, false) => self.step(true),
            ("z", false, true) | ("Z", true, _) => self.step(false),
            (_, false, false) if key.graphemes(true).count() == 1 => self.insert(key),
            _ => return false,
        }
        true
    }
}

static MESSAGE: Mutex<Option<Editor>> = Mutex::new(None);
static SECRET: Mutex<Option<Editor>> = Mutex::new(None);

/// The message box.
pub fn with<R>(f: impl FnOnce(&mut Editor) -> R) -> R {
    let mut slot = MESSAGE.lock().unwrap_or_else(|e| e.into_inner());
    f(slot.get_or_insert_with(Editor::default))
}

/// The masked entry (a key or a secret's value), while one is open.
pub fn with_secret<R>(f: impl FnOnce(&mut Editor) -> R) -> R {
    let mut slot = SECRET.lock().unwrap_or_else(|e| e.into_inner());
    f(slot.get_or_insert_with(Editor::default))
}

/// The masked entry closed: nothing of it is kept.
pub fn drop_secret() {
    *SECRET.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Where the sent messages are kept between runs, and the folder this window
/// works in: Up recalls that folder's.
static HISTORY_FILE: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);

/// Whether a line may hold a key, which no file of ours keeps.
fn private(text: &str) -> bool {
    ["/auth", "/secret", "/login", "!!"].iter().any(|start| text.trim_start().starts_with(start))
}

fn read_history(path: &std::path::Path) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
}

/// Keeps the sent messages in `path` and returns the ones sent from
/// `folder`, oldest first.
pub fn open_history(path: PathBuf, folder: &str) -> Vec<String> {
    let kept = read_history(&path);
    let out = kept.iter().filter(|(dir, _)| dir == folder).map(|(_, text)| text.clone()).collect();
    if kept.len() > HISTORY_FILE_MAX {
        let newest = &kept[kept.len() - HISTORY_FILE_MAX / 2..];
        let lines: Vec<String> =
            newest.iter().filter_map(|e| serde_json::to_string(e).ok()).collect();
        let _ = std::fs::write(&path, lines.join("\n") + "\n");
    }
    *HISTORY_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some((path, folder.to_string()));
    out
}

/// Adds a sent message to the file (readable by the user only).
pub fn keep(text: &str) {
    let slot = HISTORY_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((path, folder)) = slot.as_ref().filter(|_| !private(text)) else {
        return;
    };
    let Ok(line) = serde_json::to_string(&(folder, text)) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    if let Ok(mut file) = options.open(path) {
        let _ = std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes());
    }
}

impl Editor {
    /// Ctrl+R: opens the search, or goes one match further back.
    pub fn search_step(&mut self, history: &[String]) {
        match &mut self.search {
            None => {
                self.search = Some(Search { before: self.text.clone(), ..Search::default() });
            }
            Some(search) => {
                let next = search.at.map_or(0, |at| at + 1);
                if found(history, &search.query, next).is_some() {
                    search.at = Some(next);
                }
            }
        }
        self.show_found(history);
    }

    fn show_found(&mut self, history: &[String]) {
        let Some(search) = self.search.clone() else { return };
        if let Some(text) = search.at.and_then(|at| found(history, &search.query, at)) {
            self.text = text.to_string();
        } else {
            self.text = search.before;
        }
        self.caret = self.text.len();
    }

    /// A key while the search is open. True when the search took it; Enter
    /// keeps what was found, Esc brings back what stood there.
    pub fn search_key(&mut self, key: &str, chord: bool, history: &[String]) -> bool {
        let Some(search) = &mut self.search else { return false };
        match key {
            "Escape" => {
                self.text = std::mem::take(&mut search.before);
                self.caret = self.text.len();
                self.search = None;
            }
            "Backspace" => {
                search.query.pop();
                search.at = (!search.query.is_empty()).then_some(0);
                self.show_found(history);
            }
            "r" if chord => self.search_step(history),
            _ if !chord && key.chars().count() == 1 => {
                search.query.push_str(key);
                search.at = Some(0);
                self.show_found(history);
            }
            // Enter and Tab keep it to be edited; any other key does too, and
            // then does its own work.
            _ => {
                self.search = None;
                return matches!(key, "Enter" | "Tab");
            }
        }
        true
    }
}

/// The `at`th match of `query` in `history`, newest first, each text once.
fn found<'a>(history: &'a [String], query: &str, at: usize) -> Option<&'a str> {
    let needle = query.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    history
        .iter()
        .rev()
        .filter(|text| !needle.is_empty() && text.to_lowercase().contains(&needle))
        .filter(|text| seen.insert(text.as_str()))
        .nth(at)
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Editor {
        let mut e = Editor { cols: 20, ..Editor::default() };
        for c in text.chars() {
            if c == '\n' {
                e.key("Enter", false, false, true);
            } else {
                e.key(&c.to_string(), false, false, false);
            }
        }
        e
    }
    fn ctrl(e: &mut Editor, key: &str) {
        assert!(e.key(key, true, false, false), "{key}");
    }

    #[test]
    fn lines_break_at_spaces_and_cover_every_byte() {
        let text = "one two three four\nfive";
        let got: Vec<&str> = lines(text, 9).into_iter().map(|(a, b)| &text[a..b]).collect();
        assert_eq!(got, ["one two ", "three ", "four", "five"]);
        assert_eq!(lines("", 9), [(0, 0)]);
        assert_eq!(lines("abcdefgh", 3).len(), 3);
        assert_eq!(lines("\u{4f60}\u{597d}\u{4f60}", 4).len(), 2);
    }

    #[test]
    fn the_shell_keys_move_and_cut() {
        let mut e = typed("fix the login page");
        ctrl(&mut e, "w");
        assert_eq!(e.text(), "fix the login ");
        ctrl(&mut e, "w");
        assert_eq!(e.text(), "fix the ");
        ctrl(&mut e, "a");
        assert_eq!(e.caret(), 0);
        ctrl(&mut e, "y");
        assert_eq!(e.text(), "login pagefix the ", "cuts in a row join");
        ctrl(&mut e, "k");
        assert_eq!(e.text(), "login page");
        ctrl(&mut e, "u");
        assert_eq!(e.text(), "");
        e.key("y", true, false, false);
        e.key("y", false, true, false);
        assert_eq!(e.text(), "fix the login page"[..0].to_string() + "login page", "one before");
    }

    #[test]
    fn undo_goes_back_a_word_and_forth_again() {
        let mut e = typed("one two");
        ctrl(&mut e, "z");
        assert_eq!(e.text(), "one");
        ctrl(&mut e, "z");
        assert_eq!(e.text(), "");
        e.key("z", false, true, false);
        e.key("z", false, true, false);
        assert_eq!(e.text(), "one two");
    }

    #[test]
    fn up_and_down_keep_their_column_over_wrapped_lines() {
        let mut e = typed("a long first line that wraps\nshort\nanother line here");
        e.key("ArrowUp", false, false, false);
        assert_eq!(&e.text()[..e.caret()], "a long first line that wraps\nshort");
        e.key("ArrowUp", false, false, false);
        assert!(!e.at_edge(true), "the first line wraps: one more row above");
        e.key("ArrowUp", false, false, false);
        assert!(e.at_edge(true));
        e.key("ArrowUp", false, false, false);
        assert_eq!(e.caret(), 0);
    }

    #[test]
    fn a_long_paste_is_one_word_that_is_sent_whole() {
        let mut e = typed("see ");
        let log = "a\nb\nc\nd\ne\nf";
        e.paste(log);
        assert_eq!(e.text(), "see [Pasted text #1, 6 lines]");
        assert_eq!(e.full(), format!("see {log}"));
        e.key("Backspace", false, false, false);
        assert_eq!(e.text(), "see ", "it goes in one step");
        e.paste("x\ty");
        assert_eq!(e.text(), "see x    y");
    }

    #[test]
    fn a_click_puts_the_caret_under_the_pointer() {
        let mut e = typed("one\ntwo three");
        e.click(1, 4);
        assert_eq!(e.caret(), 8);
        e.click(9, 99);
        assert_eq!(e.caret(), e.text().len());
        e.click(0, 99);
        assert_eq!(e.caret(), 3);
    }

    #[test]
    fn the_search_finds_older_messages_and_esc_gives_the_draft_back() {
        let sent: Vec<String> = ["fix login", "add tests", "fix logout"].map(String::from).to_vec();
        let mut e = typed("draft");
        e.search_step(&sent);
        for c in ["f", "i", "x"] {
            assert!(e.search_key(c, false, &sent));
        }
        assert_eq!(e.text(), "fix logout");
        e.search_key("r", true, &sent);
        assert_eq!(e.text(), "fix login");
        e.search_key("Escape", false, &sent);
        assert_eq!((e.text(), e.search.is_none()), ("draft", true));
        e.search_step(&sent);
        e.search_key("a", false, &sent);
        assert!(e.search_key("Enter", false, &sent), "Enter keeps it, and does not send");
        assert_eq!(e.text(), "add tests");
    }

    #[test]
    fn the_file_keeps_each_folder_apart_and_never_a_key() {
        let dir = std::env::temp_dir().join(format!("teumi-history-{}", std::process::id()));
        let path = dir.join("history.jsonl");
        assert!(open_history(path.clone(), "/a").is_empty());
        keep("fix\nit");
        keep("/auth openai sk-123");
        assert_eq!(open_history(path.clone(), "/b"), Vec::<String>::new());
        keep("other");
        assert_eq!(open_history(path.clone(), "/a"), ["fix\nit"]);
        assert!(!std::fs::read_to_string(&path).unwrap_or_default().contains("sk-123"));
        *HISTORY_FILE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = std::fs::remove_dir_all(dir);
    }
}
