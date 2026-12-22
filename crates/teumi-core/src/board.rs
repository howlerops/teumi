//! The run board (G8, `[pair] intercom`): hub-and-spoke coordination between
//! the lead (the hub) and the partners it delegates to, modelled on the
//! Omnigraph pattern: typed facts, pull cursors, proposals the hub publishes
//! or drops, and structured conflicts. Git stays the record for code.
//!
//! One board per lead run. Entries are typed (`claim`, `release`, `finding`,
//! `decision`, `blocker`, `question`, `answer`), carry an id, a sequence
//! number and an author (`lead`, or a partner seat `p1`, `p2`, ...). They are
//! kept in memory (the source of truth for the run) and appended as JSON
//! lines to `.teumi/run/<run-id>/board.jsonl`. That directory holds a
//! `.gitignore` of `*`, so git never lists the board as a workspace change.
//!
//! Rules:
//! - Partners never get anything pushed. A partner `read`s with a cursor it
//!   owns and receives only PUBLISHED findings and decisions plus the answers
//!   to its own questions; the same cursor returns the same entries.
//! - Findings and decisions a partner posts are proposals until the lead
//!   publishes them (or drops them), so the hub filters the noise.
//! - Claims, blockers and questions reach the lead in one digest per lead
//!   turn ([`Board::digest`]).
//! - A claim belongs to a live partner. Claims end with the partner's item
//!   ([`SeatGuard`] drop), so a file is never held by a finished partner.

use crate::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// The author name of the lead (the hub).
pub const LEAD: &str = "lead";

/// Default `[pair] ask_timeout_secs`.
pub const DEFAULT_ASK_TIMEOUT_SECS: u64 = 120;

/// What a timed-out `ask` returns to the partner.
pub const NO_ANSWER: &str = "no answer, proceed with your best reading and say so in your report";

/// `[pair] intercom`: how partners coordinate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IntercomMode {
    /// No board, no claims, no branches (default).
    #[default]
    Off,
    /// Shared working tree; a file must be claimed before a partner edits it.
    Claims,
    /// Every batch item works in its own git worktree; the engine merges them.
    Branches,
}

impl IntercomMode {
    /// Parses `off`, `claims` or `branches` (ASCII case-insensitive).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "" => Some(Self::Off),
            "claims" => Some(Self::Claims),
            "branches" => Some(Self::Branches),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Claims => "claims",
            Self::Branches => "branches",
        }
    }
}

/// The kind of a board entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Claim,
    Release,
    Finding,
    Decision,
    Blocker,
    Question,
    Answer,
}

impl Kind {
    fn prefix(self) -> char {
        match self {
            Self::Claim => 'c',
            Self::Release => 'r',
            Self::Finding => 'f',
            Self::Decision => 'd',
            Self::Blocker => 'b',
            Self::Question => 'q',
            Self::Answer => 'a',
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Release => "release",
            Self::Finding => "finding",
            Self::Decision => "decision",
            Self::Blocker => "blocker",
            Self::Question => "question",
            Self::Answer => "answer",
        }
    }

    /// Parses a kind a caller may post.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "claim" => Self::Claim,
            "release" => Self::Release,
            "finding" => Self::Finding,
            "decision" => Self::Decision,
            "blocker" => Self::Blocker,
            "question" => Self::Question,
            _ => return None,
        })
    }
}

/// Where a finding or decision stands with the lead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    Proposed,
    Published,
    Dropped,
}

impl EntryState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Published => "published",
            Self::Dropped => "dropped",
        }
    }
}

/// One typed fact on the board.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// `f3`, `q5`, ... (kind letter plus the sequence number).
    pub id: String,
    pub seq: u64,
    /// `lead`, or the partner seat (`p1`).
    pub author: String,
    pub kind: Kind,
    /// `claim` and `release`: the file (relative to the working dir).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// `finding`, `decision`, `blocker`, `question`, `answer`: the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// `finding`: the files it is about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// `finding` and `decision` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<EntryState>,
    /// `answer`: the id of the question it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    /// The sequence number at which a published entry became visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pub_seq: Option<u64>,
    /// `question`: the asker stopped waiting and went on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
}

impl Entry {
    /// The sequence at which a partner may see this entry, if it ever may.
    fn visible_seq(&self) -> Option<u64> {
        match (self.kind, self.state) {
            (Kind::Finding | Kind::Decision, Some(EntryState::Published)) => self.pub_seq,
            (Kind::Answer, _) => Some(self.seq),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Author {
    label: String,
    live: bool,
}

struct Inner {
    run_id: String,
    root: PathBuf,
    file: Option<PathBuf>,
    seq: u64,
    entries: Vec<Entry>,
    authors: BTreeMap<String, Author>,
    next_partner: u32,
    /// file -> holder; only live partners hold claims.
    claims: BTreeMap<String, String>,
    /// Entries up to this sequence were already shown in a digest.
    digest_seq: u64,
}

/// A run's board. See the module docs.
pub struct Board {
    inner: Mutex<Inner>,
    notify: tokio::sync::Notify,
}

fn short(text: &str, max: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        return one;
    }
    let mut cut: String = one.chars().take(max.saturating_sub(3)).collect();
    cut.push_str("...");
    cut
}

impl Board {
    /// A fresh, empty board for a run in `root` (the lead's working dir).
    pub fn new(root: &Path) -> Arc<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let run_id: String = uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect();
        Arc::new(Self {
            inner: Mutex::new(Inner {
                file: None,
                run_id,
                root,
                seq: 0,
                entries: Vec::new(),
                authors: BTreeMap::new(),
                next_partner: 1,
                claims: BTreeMap::new(),
                digest_seq: 0,
            }),
            notify: tokio::sync::Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The run id (names the board's directory).
    pub fn run_id(&self) -> String {
        self.lock().run_id.clone()
    }

    /// `<root>/.teumi/run/<run-id>/board.jsonl` (created on the first entry).
    pub fn path(&self) -> PathBuf {
        let g = self.lock();
        board_path(&g)
    }

    /// Registers a partner and returns its seat name (`p1`, `p2`, ...).
    pub fn register_partner(&self, label: &str) -> String {
        let mut g = self.lock();
        let id = format!("p{}", g.next_partner);
        g.next_partner += 1;
        g.authors.insert(
            id.clone(),
            Author {
                label: short(label, 48),
                live: true,
            },
        );
        id
    }

    /// The partner `author` finished: its claims end (one `release` entry per
    /// file) and it is no longer live.
    pub fn finish_partner(&self, author: &str) {
        let mut g = self.lock();
        if let Some(a) = g.authors.get_mut(author) {
            a.live = false;
        }
        let files: Vec<String> = g
            .claims
            .iter()
            .filter(|(_, holder)| holder.as_str() == author)
            .map(|(file, _)| file.clone())
            .collect();
        for file in files {
            g.claims.remove(&file);
            let entry = new_entry(&mut g, author, Kind::Release, |e| e.file = Some(file));
            append_entry(&mut g, &entry);
        }
        drop(g);
        self.notify.notify_waiters();
    }

    /// `p2 (Fix parser)`: how a holder is named in messages.
    fn describe(g: &Inner, author: &str) -> String {
        match g.authors.get(author) {
            Some(a) if !a.label.is_empty() => format!("{author} ({})", a.label),
            _ => author.to_string(),
        }
    }

    /// The partners that are live, as `p1 (label)`.
    pub fn live_partners(&self) -> Vec<String> {
        let g = self.lock();
        g.authors
            .iter()
            .filter(|(_, a)| a.live)
            .map(|(id, _)| Self::describe(&g, id))
            .collect()
    }

    /// `path` relative to the run's root (the form claims use).
    pub fn rel(&self, path: &Path) -> String {
        let root = self.lock().root.clone();
        rel_to(&root, path)
    }

    /// Posts a finding. A partner's is a proposal; the lead's is published.
    pub fn post_finding(&self, author: &str, text: &str, files: Vec<String>) -> Entry {
        self.post_proposal(author, Kind::Finding, text, files)
    }

    /// Posts a decision (see [`Board::post_finding`]).
    pub fn post_decision(&self, author: &str, text: &str) -> Entry {
        self.post_proposal(author, Kind::Decision, text, Vec::new())
    }

    fn post_proposal(&self, author: &str, kind: Kind, text: &str, files: Vec<String>) -> Entry {
        let mut g = self.lock();
        let lead = author == LEAD;
        let entry = new_entry(&mut g, author, kind, |e| {
            e.text = Some(text.trim().to_string());
            e.files = files;
            if lead {
                e.state = Some(EntryState::Published);
                e.pub_seq = Some(e.seq);
            } else {
                e.state = Some(EntryState::Proposed);
            }
        });
        append_entry(&mut g, &entry);
        entry
    }

    /// Posts a blocker (goes to the lead's digest).
    pub fn post_blocker(&self, author: &str, text: &str) -> Entry {
        let mut g = self.lock();
        let entry = new_entry(&mut g, author, Kind::Blocker, |e| {
            e.text = Some(text.trim().to_string());
        });
        append_entry(&mut g, &entry);
        entry
    }

    /// Posts a question without waiting (the answer comes back through
    /// `read`).
    pub fn post_question(&self, author: &str, text: &str) -> Entry {
        let mut g = self.lock();
        let entry = new_entry(&mut g, author, Kind::Question, |e| {
            e.text = Some(text.trim().to_string());
        });
        append_entry(&mut g, &entry);
        entry
    }

    /// Claims `file` for `author`. `Ok(None)` when it already held it,
    /// `Ok(Some(entry))` for a new claim, `Err(holder)` when another live
    /// partner holds it and `exclusive` is set (advisory claims never fail).
    pub fn claim(
        &self,
        author: &str,
        file: &str,
        exclusive: bool,
    ) -> Result<Option<Entry>, String> {
        let file = file.trim().trim_start_matches("./").to_string();
        let mut g = self.lock();
        match g.claims.get(&file).cloned() {
            Some(holder) if holder == author => return Ok(None),
            Some(holder) if exclusive => return Err(Self::describe(&g, &holder)),
            _ => {}
        }
        g.claims.insert(file.clone(), author.to_string());
        let entry = new_entry(&mut g, author, Kind::Claim, |e| e.file = Some(file));
        append_entry(&mut g, &entry);
        Ok(Some(entry))
    }

    /// Releases `author`'s claim on `file`; `None` when it held none.
    pub fn release(&self, author: &str, file: &str) -> Option<Entry> {
        let file = file.trim().trim_start_matches("./").to_string();
        let mut g = self.lock();
        if g.claims.get(&file).map(String::as_str) != Some(author) {
            return None;
        }
        g.claims.remove(&file);
        let entry = new_entry(&mut g, author, Kind::Release, |e| e.file = Some(file));
        append_entry(&mut g, &entry);
        Some(entry)
    }

    /// The claims-mode gate for a partner's write to `path`: an unclaimed
    /// file is claimed for `author`, a file `author` holds passes, a file
    /// another live partner holds is refused with the holder named.
    pub fn check_write(&self, author: &str, path: &Path) -> Result<(), String> {
        let file = self.rel(path);
        match self.claim(author, &file, true) {
            Ok(_) => Ok(()),
            Err(holder) => Err(format!(
                "`{file}` is claimed by {holder}; edit your own files, post a `question` or \
                 `blocker` on the board, or leave it to the lead"
            )),
        }
    }

    /// After a partner's `bash` changed files (found by the existing change
    /// detection): auto-claims the free ones and, for each one another live
    /// partner holds, posts a blocker and returns a warning line.
    pub fn note_written(&self, author: &str, paths: &[PathBuf]) -> Vec<String> {
        let mut warnings = Vec::new();
        for path in paths {
            let file = self.rel(path);
            if let Err(holder) = self.claim(author, &file, true) {
                let text = format!("{author} wrote {file} through bash while {holder} holds it");
                self.post_blocker(author, &text);
                warnings.push(format!(
                    "`{file}` is claimed by {holder}, and this command already wrote it; \
                     tell the lead with a `blocker` if your change must stay"
                ));
            }
        }
        warnings
    }

    /// Publishes proposals. One result per id: `Ok` also for an entry that
    /// was already published; `Err` names why an id cannot be published.
    pub fn publish(&self, ids: &[String]) -> Vec<(String, Result<(), String>)> {
        self.set_state(ids, EntryState::Published)
    }

    /// Drops proposals (a published entry can be dropped too).
    pub fn drop_entries(&self, ids: &[String]) -> Vec<(String, Result<(), String>)> {
        self.set_state(ids, EntryState::Dropped)
    }

    fn set_state(&self, ids: &[String], state: EntryState) -> Vec<(String, Result<(), String>)> {
        let mut g = self.lock();
        let mut out = Vec::new();
        for id in ids {
            let id = id.trim().to_string();
            let Some(index) = g.entries.iter().position(|e| e.id == id) else {
                out.push((id, Err("no such entry".to_string())));
                continue;
            };
            let kind = g.entries[index].kind;
            if !matches!(kind, Kind::Finding | Kind::Decision) {
                out.push((id, Err(format!("a {} is not a proposal", kind.as_str()))));
                continue;
            }
            if g.entries[index].state == Some(state) {
                out.push((id, Ok(())));
                continue;
            }
            g.seq += 1;
            let seq = g.seq;
            let entry = &mut g.entries[index];
            entry.state = Some(state);
            if state == EntryState::Published {
                entry.pub_seq = Some(seq);
            }
            let line = serde_json::json!({
                "state": {"id": entry.id, "state": state.as_str(), "seq": seq}
            });
            append_line(&mut g, &line.to_string());
            out.push((id, Ok(())));
        }
        out
    }

    /// The lead answers a question. An answered question keeps its first
    /// answer.
    pub fn answer(&self, question_id: &str, text: &str) -> Result<Entry, String> {
        let question_id = question_id.trim();
        let mut g = self.lock();
        if !g
            .entries
            .iter()
            .any(|e| e.id == question_id && e.kind == Kind::Question)
        {
            return Err(format!("no question `{question_id}`"));
        }
        if g.entries
            .iter()
            .any(|e| e.kind == Kind::Answer && e.question_id.as_deref() == Some(question_id))
        {
            return Err(format!("`{question_id}` is already answered"));
        }
        let entry = new_entry(&mut g, LEAD, Kind::Answer, |e| {
            e.text = Some(text.trim().to_string());
            e.question_id = Some(question_id.to_string());
        });
        append_entry(&mut g, &entry);
        drop(g);
        self.notify.notify_waiters();
        Ok(entry)
    }

    /// The answer to question `question_id`, once there is one.
    pub fn answer_to(&self, question_id: &str) -> Option<String> {
        let g = self.lock();
        g.entries
            .iter()
            .find(|e| e.kind == Kind::Answer && e.question_id.as_deref() == Some(question_id))
            .and_then(|e| e.text.clone())
    }

    fn mark_timed_out(&self, question_id: &str) {
        let mut g = self.lock();
        if let Some(q) = g.entries.iter_mut().find(|e| e.id == question_id) {
            q.timed_out = true;
        }
    }

    /// Posts a question and waits for the lead's answer, up to `timeout`.
    /// Returns the question id and the answer (`None` = nobody answered; the
    /// question stays open on the board for the lead).
    pub async fn ask(
        &self,
        author: &str,
        text: &str,
        timeout: Duration,
    ) -> (String, Option<String>) {
        let question = self.post_question(author, text);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(answer) = self.answer_to(&question.id) {
                return (question.id, Some(answer));
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let answer = self.answer_to(&question.id);
                if answer.is_none() {
                    self.mark_timed_out(&question.id);
                }
                return (question.id, answer);
            }
        }
    }

    /// What a partner sees after `since`: published findings and decisions,
    /// and the answers to its own questions, with the cursor to pass next.
    /// The same `since` returns the same entries until something new becomes
    /// visible, and nothing is ever skipped.
    pub fn read_since(&self, author: &str, since: u64) -> (u64, Vec<Entry>) {
        let g = self.lock();
        let own_questions: Vec<&str> = g
            .entries
            .iter()
            .filter(|e| e.kind == Kind::Question && e.author == author)
            .map(|e| e.id.as_str())
            .collect();
        let entries = g
            .entries
            .iter()
            .filter(|e| e.visible_seq().is_some_and(|v| v > since))
            .filter(|e| match e.kind {
                Kind::Answer => e
                    .question_id
                    .as_deref()
                    .is_some_and(|q| own_questions.contains(&q)),
                _ => true,
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut entries = entries;
        entries.sort_by_key(|e| e.visible_seq().unwrap_or(e.seq));
        (g.seq, entries)
    }

    /// The lead's view: every entry created after `since` (claims, releases
    /// and dropped entries included), with the cursor.
    pub fn read_all(&self, since: u64) -> (u64, Vec<Entry>) {
        let g = self.lock();
        let entries = g
            .entries
            .iter()
            .filter(|e| e.seq > since)
            .cloned()
            .collect();
        (g.seq, entries)
    }

    /// The files claimed now, grouped as `p1: a.rs b.rs`.
    pub fn claims_line(&self) -> Option<String> {
        let g = self.lock();
        claims_line(&g)
    }

    /// The compact digest of what partners posted since the last digest, or
    /// `None` when nothing needs the lead. Unanswered questions are listed
    /// with it (older ones too) and never repeated on their own.
    pub fn digest(&self) -> Option<String> {
        let mut g = self.lock();
        let since = g.digest_seq;
        g.digest_seq = g.seq;
        let fresh: Vec<&Entry> = g
            .entries
            .iter()
            .filter(|e| e.seq > since && e.author != LEAD)
            .collect();
        let answered = |g: &Inner, id: &str| {
            g.entries
                .iter()
                .any(|e| e.kind == Kind::Answer && e.question_id.as_deref() == Some(id))
        };
        let mut lines = Vec::new();
        // New claims, one line per partner.
        let mut claimed: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in &fresh {
            if e.kind == Kind::Claim {
                if let Some(file) = e.file.as_deref() {
                    if g.claims.get(file).map(String::as_str) == Some(e.author.as_str()) {
                        claimed.entry(e.author.as_str()).or_default().push(file);
                    }
                }
            }
        }
        if !claimed.is_empty() {
            let parts: Vec<String> = claimed
                .iter()
                .map(|(author, files)| format!("{author} {}", files.join(" ")))
                .collect();
            lines.push(format!("claims: {}", parts.join("; ")));
        }
        for e in &fresh {
            let text = short(e.text.as_deref().unwrap_or(""), 240);
            match e.kind {
                Kind::Blocker => lines.push(format!("blocker {} {}: {text}", e.id, e.author)),
                Kind::Finding | Kind::Decision if e.state == Some(EntryState::Proposed) => {
                    let files = if e.files.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", e.files.join(" "))
                    };
                    lines.push(format!(
                        "proposed {} {} {} {text}{files}",
                        e.kind.as_str(),
                        e.id,
                        e.author
                    ));
                }
                Kind::Question if !answered(&g, &e.id) => {
                    lines.push(format!("question {} {}: {text}", e.id, e.author));
                }
                _ => {}
            }
        }
        if lines.is_empty() {
            return None;
        }
        // Older questions still waiting for an answer.
        for e in g
            .entries
            .iter()
            .filter(|e| e.kind == Kind::Question && e.seq <= since && !answered(&g, &e.id))
        {
            let note = if e.timed_out {
                " (its partner gave up waiting)"
            } else {
                ""
            };
            lines.push(format!(
                "still open: question {} {}: {}{note}",
                e.id,
                e.author,
                short(e.text.as_deref().unwrap_or(""), 240)
            ));
        }
        let live: Vec<String> = g
            .authors
            .iter()
            .filter(|(_, a)| a.live)
            .map(|(id, _)| Self::describe(&g, id))
            .collect();
        let head = if live.is_empty() {
            "[board digest]".to_string()
        } else {
            format!("[board digest] live: {}", live.join(", "))
        };
        Some(format!(
            "{head}\n{}\nboard tool: publish <ids>, drop <ids>, answer <question_id> <text>.",
            lines.join("\n")
        ))
    }

    /// One entry as a line: `f3 p1 finding (proposed): text [files]`.
    pub fn render(&self, entry: &Entry) -> String {
        let text = short(entry.text.as_deref().unwrap_or(""), 600);
        let mut line = format!("{} {} {}", entry.id, entry.author, entry.kind.as_str());
        match entry.kind {
            Kind::Claim | Kind::Release => {
                line.push(' ');
                line.push_str(entry.file.as_deref().unwrap_or(""));
            }
            Kind::Answer => {
                line.push_str(&format!(
                    " to {}: {text}",
                    entry.question_id.as_deref().unwrap_or("?")
                ));
            }
            _ => {
                if let Some(state) = entry.state {
                    line.push_str(&format!(" ({})", state.as_str()));
                }
                line.push_str(&format!(": {text}"));
                if !entry.files.is_empty() {
                    line.push_str(&format!(" [{}]", entry.files.join(" ")));
                }
            }
        }
        line
    }
}

/// Ends a partner's seat when dropped: its claims are released, whether the
/// item finished, failed or was aborted.
pub struct SeatGuard {
    board: Arc<Board>,
    author: String,
}

impl Drop for SeatGuard {
    fn drop(&mut self) {
        self.board.finish_partner(&self.author);
    }
}

/// A partner's seat on a board.
#[derive(Clone)]
pub struct Seat {
    pub board: Arc<Board>,
    pub author: String,
}

impl Seat {
    /// A guard that releases this seat's claims when dropped.
    pub fn guard(&self) -> SeatGuard {
        SeatGuard {
            board: Arc::clone(&self.board),
            author: self.author.clone(),
        }
    }
}

/// The per-process home of the lead's boards: one per lead session, replaced
/// at the start of each run (a board is per run).
pub struct Intercom {
    pub mode: IntercomMode,
    pub ask_timeout: Duration,
    boards: Mutex<HashMap<Option<SessionId>, Arc<Board>>>,
}

impl Intercom {
    pub fn new(mode: IntercomMode, ask_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            mode,
            ask_timeout,
            boards: Mutex::new(HashMap::new()),
        })
    }

    fn boards(&self) -> MutexGuard<'_, HashMap<Option<SessionId>, Arc<Board>>> {
        self.boards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A new board for `session`'s run (the old one is dropped).
    pub fn begin_run(&self, session: Option<SessionId>, root: &Path) -> Arc<Board> {
        let board = Board::new(root);
        self.boards().insert(session, Arc::clone(&board));
        board
    }

    /// `session`'s board, created when the run did not start one.
    pub fn board_for(&self, session: Option<SessionId>, root: &Path) -> Arc<Board> {
        let mut boards = self.boards();
        Arc::clone(boards.entry(session).or_insert_with(|| Board::new(root)))
    }

    /// `session`'s board when one exists.
    pub fn existing(&self, session: Option<SessionId>) -> Option<Arc<Board>> {
        self.boards().get(&session).cloned()
    }
}

/// What an engine carries for the board: the shared home, and (for a
/// partner's engine) its seat.
#[derive(Clone)]
pub struct IntercomCtx {
    pub hub: Arc<Intercom>,
    /// `Some` in a partner's engine, `None` for the lead.
    pub seat: Option<Seat>,
}

impl IntercomCtx {
    pub fn lead(hub: Arc<Intercom>) -> Self {
        Self { hub, seat: None }
    }

    pub fn mode(&self) -> IntercomMode {
        self.hub.mode
    }

    /// The author name of this engine on the board.
    pub fn author(&self) -> &str {
        self.seat.as_ref().map_or(LEAD, |s| s.author.as_str())
    }

    /// The board this engine reads and writes.
    pub fn board(&self, session: Option<SessionId>, root: &Path) -> Arc<Board> {
        match &self.seat {
            Some(seat) => Arc::clone(&seat.board),
            None => self.hub.board_for(session, root),
        }
    }
}

fn rel_to(root: &Path, path: &Path) -> String {
    // Canonicalize what exists (a new file: its parent), so `/var` and
    // `/private/var` spell one place.
    let resolved =
        std::fs::canonicalize(path).unwrap_or_else(|_| match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => std::fs::canonicalize(parent)
                .map(|p| p.join(name))
                .unwrap_or_else(|_| path.to_path_buf()),
            _ => path.to_path_buf(),
        });
    resolved
        .strip_prefix(root)
        .unwrap_or(&resolved)
        .to_string_lossy()
        .replace('\\', "/")
}

fn claims_line(g: &Inner) -> Option<String> {
    let mut by_author: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (file, holder) in &g.claims {
        by_author.entry(holder.as_str()).or_default().push(file);
    }
    if by_author.is_empty() {
        return None;
    }
    Some(
        by_author
            .iter()
            .map(|(author, files)| format!("{author} {}", files.join(" ")))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn new_entry(g: &mut Inner, author: &str, kind: Kind, fill: impl FnOnce(&mut Entry)) -> Entry {
    g.seq += 1;
    let mut entry = Entry {
        id: format!("{}{}", kind.prefix(), g.seq),
        seq: g.seq,
        author: author.to_string(),
        kind,
        file: None,
        text: None,
        files: Vec::new(),
        state: None,
        question_id: None,
        pub_seq: None,
        timed_out: false,
    };
    fill(&mut entry);
    g.entries.push(entry.clone());
    entry
}

fn board_path(g: &Inner) -> PathBuf {
    board_path_of(&g.root, &g.run_id)
}

fn append_entry(g: &mut Inner, entry: &Entry) {
    if let Ok(line) = serde_json::to_string(entry) {
        append_line(g, &line);
    }
}

/// Appends one line to the board file, creating its directory (with a
/// `.gitignore` that hides the whole directory from git) on first use. A
/// write that fails is logged and skipped: the in-memory board is the source
/// of truth for the run.
fn append_line(g: &mut Inner, line: &str) {
    use std::io::Write;
    let path = g
        .file
        .get_or_insert_with(|| board_path_of(&g.root, &g.run_id));
    let Some(dir) = path.parent() else {
        return;
    };
    if !dir.exists() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            tracing::debug!(error = %e, "board directory not created");
            return;
        }
        let _ = std::fs::write(dir.join(".gitignore"), "*\n");
    }
    let result = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&*path)
        .and_then(|mut f| writeln!(f, "{line}"));
    if let Err(e) = result {
        tracing::debug!(error = %e, "board entry not written");
    }
}

fn board_path_of(root: &Path, run_id: &str) -> PathBuf {
    crate::brand::project_dir(root)
        .join("run")
        .join(run_id)
        .join("board.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> (tempfile::TempDir, Arc<Board>) {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new(dir.path());
        (dir, board)
    }

    fn ids(entries: &[Entry]) -> Vec<String> {
        entries.iter().map(|e| e.id.clone()).collect()
    }

    #[test]
    fn mode_parses_the_three_values() {
        assert_eq!(IntercomMode::parse("off"), Some(IntercomMode::Off));
        assert_eq!(IntercomMode::parse("Claims"), Some(IntercomMode::Claims));
        assert_eq!(
            IntercomMode::parse(" branches "),
            Some(IntercomMode::Branches)
        );
        assert_eq!(IntercomMode::parse("yes"), None);
    }

    #[test]
    fn a_partner_reads_only_published_entries_after_its_cursor() {
        let (_dir, board) = board();
        let p1 = board.register_partner("one");
        let p2 = board.register_partner("two");
        let f = board.post_finding(&p1, "parse() drops the last row", vec!["a.rs".into()]);
        let d = board.post_decision(&p1, "use u64 ids");
        assert_eq!(f.state, Some(EntryState::Proposed));
        // Nothing is published yet: the other partner sees nothing.
        let (cursor, seen) = board.read_since(&p2, 0);
        assert!(seen.is_empty(), "{seen:?}");
        // The lead publishes the finding and drops the decision.
        let published = board.publish(std::slice::from_ref(&f.id));
        assert!(published[0].1.is_ok());
        assert!(board.drop_entries(std::slice::from_ref(&d.id))[0].1.is_ok());
        let (cursor2, seen) = board.read_since(&p2, cursor);
        assert_eq!(
            ids(&seen),
            vec![f.id.clone()],
            "published after the first read"
        );
        assert!(cursor2 > cursor);
        // Pull is idempotent: the same cursor gives the same answer, the new
        // cursor gives nothing.
        let (_, again) = board.read_since(&p2, cursor);
        assert_eq!(ids(&again), ids(&seen));
        let (cursor3, none) = board.read_since(&p2, cursor2);
        assert!(none.is_empty());
        assert_eq!(cursor3, cursor2);
        // The dropped decision never appears, from any cursor.
        let (_, all) = board.read_since(&p2, 0);
        assert_eq!(ids(&all), vec![f.id]);
    }

    #[test]
    fn publishing_twice_changes_nothing_and_unknown_ids_are_reported() {
        let (_dir, board) = board();
        let p1 = board.register_partner("one");
        let f = board.post_finding(&p1, "x", Vec::new());
        board.publish(std::slice::from_ref(&f.id));
        let (cursor, _) = board.read_since(&p1, 0);
        let again = board.publish(&[f.id.clone(), "f99".into()]);
        assert!(again[0].1.is_ok());
        assert!(again[1].1.is_err());
        let (cursor2, _) = board.read_since(&p1, 0);
        assert_eq!(cursor, cursor2, "a repeated publish moves no cursor");
        let blocker = board.post_blocker(&p1, "stuck");
        assert!(board.publish(&[blocker.id]).remove(0).1.is_err());
    }

    #[test]
    fn answers_reach_only_the_asker() {
        let (_dir, board) = board();
        let p1 = board.register_partner("one");
        let p2 = board.register_partner("two");
        let q = board.post_question(&p1, "tie-break order?");
        let a = board.answer(&q.id, "by name").unwrap();
        assert!(board.answer(&q.id, "again").is_err(), "first answer wins");
        let (_, mine) = board.read_since(&p1, 0);
        assert_eq!(ids(&mine), vec![a.id]);
        let (_, theirs) = board.read_since(&p2, 0);
        assert!(theirs.is_empty());
    }

    #[test]
    fn claims_refuse_a_second_live_holder_and_end_with_the_item() {
        let (_dir, board) = board();
        let p1 = board.register_partner("one");
        let p2 = board.register_partner("two");
        assert!(board.claim(&p1, "src/a.rs", true).unwrap().is_some());
        assert!(
            board.claim(&p1, "src/a.rs", true).unwrap().is_none(),
            "idempotent"
        );
        let refused = board.claim(&p2, "src/a.rs", true).unwrap_err();
        assert!(refused.starts_with("p1 (one)"), "{refused}");
        // Advisory claims never fail.
        assert!(board.claim(&p2, "src/a.rs", false).is_ok());
        board.finish_partner(&p1);
        assert!(
            board.claims_line().is_none_or(|l| !l.contains("p1")),
            "p1's claims ended"
        );
    }

    #[test]
    fn finishing_a_partner_frees_its_files() {
        let (_dir, board) = board();
        let p1 = board.register_partner("one");
        let p2 = board.register_partner("two");
        board.claim(&p1, "b.rs", true).unwrap();
        board.finish_partner(&p1);
        assert!(board.claim(&p2, "b.rs", true).unwrap().is_some());
        assert_eq!(board.live_partners(), vec!["p2 (two)".to_string()]);
    }

    #[tokio::test]
    async fn ask_returns_the_answer_or_times_out() {
        let (_dir, board) = board();
        let p1 = board.register_partner("one");
        let waiting = {
            let board = Arc::clone(&board);
            let p1 = p1.clone();
            tokio::spawn(
                async move { board.ask(&p1, "which order?", Duration::from_secs(5)).await },
            )
        };
        // Wait for the question to appear, then answer it.
        let question = loop {
            let (_, entries) = board.read_all(0);
            if let Some(q) = entries.into_iter().find(|e| e.kind == Kind::Question) {
                break q;
            }
            tokio::task::yield_now().await;
        };
        board.answer(&question.id, "ascending").unwrap();
        let (qid, answer) = waiting.await.unwrap();
        assert_eq!(qid, question.id);
        assert_eq!(answer.as_deref(), Some("ascending"));

        let (qid, none) = board.ask(&p1, "again?", Duration::from_millis(30)).await;
        assert!(none.is_none());
        let digest = board.digest().expect("digest");
        assert!(digest.contains(&qid), "{digest}");
        let (_, entries) = board.read_all(0);
        assert!(entries.iter().any(|e| e.id == qid && e.timed_out));
    }

    #[test]
    fn the_digest_is_compact_once_and_lists_open_questions() {
        let (_dir, board) = board();
        assert!(board.digest().is_none());
        let p1 = board.register_partner("fix parser");
        board.claim(&p1, "a.rs", true).unwrap();
        board.post_blocker(&p1, "needs the schema");
        let q = board.post_question(&p1, "which tie-break?");
        board.post_finding(&p1, "helper is shared", vec!["util.rs".into()]);
        let digest = board.digest().expect("first digest");
        assert!(digest.contains("live: p1 (fix parser)"), "{digest}");
        assert!(digest.contains("claims: p1 a.rs"), "{digest}");
        assert!(digest.contains("blocker"), "{digest}");
        assert!(
            digest.contains(&format!("question {} p1", q.id)),
            "{digest}"
        );
        assert!(digest.contains("proposed finding"), "{digest}");
        assert!(board.digest().is_none(), "nothing new, nothing sent");
        // A new entry brings the still-open question along.
        board.post_blocker(&p1, "second");
        let again = board.digest().unwrap();
        assert!(again.contains("still open: question"), "{again}");
        // The lead's own entries are not echoed back.
        board.post_decision(LEAD, "ship it");
        assert!(board.digest().is_none());
    }

    #[test]
    fn the_board_file_lives_in_a_directory_git_ignores() {
        let (dir, board) = board();
        let p1 = board.register_partner("one");
        board.post_blocker(&p1, "x");
        let path = board.path();
        assert!(
            path.starts_with(dir.path().canonicalize().unwrap()),
            "{path:?}"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"kind\":\"blocker\""), "{text}");
        let ignore = std::fs::read_to_string(path.parent().unwrap().join(".gitignore")).unwrap();
        assert_eq!(ignore.trim(), "*");
    }
}
