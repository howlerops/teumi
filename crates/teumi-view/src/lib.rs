//! teumi-view — shared client view-models (remote-control Phase 1).
//!
//! Every front end (TUI, desktop GUI, mobile app, server-side snapshots)
//! derives the same presentation from the same inputs through this crate,
//! so grouped tool activity and replayed transcripts render identically
//! everywhere. UI-agnostic by design: entries carry plain text a renderer
//! styles, never ratatui `Line`s.
//!
//! Two inputs feed it:
//! - live [`ToolActivity`] streams, folded by [`ActivityTracker`] into the
//!   grouped per-turn tool view (the canonical version of the TUI's
//!   `turn_tools`/`swarm` logic);
//! - persisted [`SessionEvent`] logs, replayed by [`replay`] into
//!   [`TranscriptEntry`] rows for late-joining clients (the store is the
//!   complete source of truth; live-only detail arrives separately as a
//!   protocol snapshot).

pub mod agents;
pub mod diff;
pub mod errors;
pub mod export;
pub mod filekinds;
pub mod gen_ui;
pub mod questions;
pub mod slash;
pub mod steps;
pub mod workflows;
pub mod worksteps;

pub use errors::{error_detail_rows, provider_error_line};

/// The status line's changed-files count: `*3`.
pub fn dirty_label(count: u32) -> String {
    format!("*{count}")
}

/// The status line's turn count: `3 turns` (`1 turn`).
pub fn turns_label(turns: u32) -> String {
    format!("{turns} turn{}", if turns == 1 { "" } else { "s" })
}

/// The status line's tool-call count: `12 tools` (`1 tool`).
pub fn tools_label(calls: u32) -> String {
    format!("{calls} tool{}", if calls == 1 { "" } else { "s" })
}

/// The attach control's label (web; the terminal attaches with Ctrl+V).
pub const ATTACH_LABEL: &str = "attach";

/// Shown once per session when yolo stops because somebody who is not at
/// this machine started to use it (both targets).
pub const GUEST_ASK_NOTE: &str =
    "this session is in use from another device, so it asks before each step now; /mode yolo turns that off";

/// Shown once per user, the first time Teumi runs in yolo mode.
pub const YOLO_FIRST_RUN_NOTE: &str =
    "Teumi runs commands and edits files without asking (yolo mode); /mode ask or --approval-mode ask changes that";

/// The confirmation a `/model <name>` switch shows (both targets).
pub fn model_pinned_note(model: &str) -> String {
    format!("model: {model} (pinned)")
}

/// [`model_pinned_note`] for a switch made while a run is going, which ends
/// on the model it started with.
pub fn model_next_note(model: &str) -> String {
    format!("model: {model} from your next message (pinned)")
}

/// The checkbox rows for a standing plan (shared copy: the TUI backfill,
/// the mobile shell, and the GUI render these verbatim).
pub fn plan_lines(items: &[teumi_types::PlanItem]) -> Vec<String> {
    items
        .iter()
        .map(|item| {
            let mark = match item.status.as_str() {
                "done" => "\u{2713}",
                "active" => "\u{25b8}",
                "blocked" => "\u{2717}",
                _ => "\u{25cb}",
            };
            if item.done_criteria.is_empty() {
                format!("{mark} {}", item.text)
            } else {
                format!("{mark} {} - {}", item.text, item.done_criteria)
            }
        })
        .collect()
}

pub use gen_ui::{
    render_ascii, split_generative_ui, ChartKind, GenField, GenFieldKind, GenPoint, GenSegment,
    GenUi,
};

use serde::{Deserialize, Serialize};
use teumi_types::closing::{ClosingCheck, SELF_CHECK_PREFIX, SPEC_CHECK_PREFIX};
use teumi_types::{AgentState, SessionEvent, ToolActivity, Usage};

/// One grouped tool event for the collapsed tool view (lifted from the
/// TUI's `ToolEvent`; same fields, wire-safe).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolEvent {
    pub name: String,
    /// Output size in bytes (filled at Done).
    pub bytes: Option<u64>,
    pub is_error: bool,
    pub done: bool,
    /// The model's tool-call id, when the activity carried one (clients use
    /// it to find the call's arguments). Absent in older JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// What the call acted on, from its arguments ([`tool_title`]): the
    /// command, path, pattern or address. Absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The first [`TOOL_OUTPUT_KEEP`] lines of the result (a bash result
    /// without its closing `exit code` line). While the call runs: the last
    /// lines it printed so far ([`ActivityTracker::on_output`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<String>,
    /// How many lines the whole result had (same rule as `output`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_lines: u32,
    /// A bash call's exit code, from its result's last line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// When the live call started (epoch ms), to time it at Done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    /// How long the call ran, measured live (absent in a replayed log).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// What an `edit`, `edit_lines` or `write` call changed, as `- ` / `+ `
    /// rows with the rest folded into a `... N more lines` row. Filled by
    /// the client from the call's arguments; empty for other tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
    /// The files the call changed, with their line counts ([`steps`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<steps::FileChange>,
    /// Files it changed that its result counts without a name.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_files: u32,
    /// A bash call's whole command, where `title` is only the start of it:
    /// two long commands may begin alike.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The names of the helpers a `delegate` call starts ([`steps::helpers`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<String>,
    /// The last [`TOOL_TAIL_KEEP`] lines of the result, where they are not
    /// among `output`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tail: Vec<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// How many result lines a [`ToolEvent`] keeps for its preview.
pub const TOOL_OUTPUT_KEEP: usize = 12;

/// How many of a result's last lines it keeps: a test run ends with what
/// failed.
pub const TOOL_TAIL_KEEP: usize = 8;

/// How many of the last lines a running command printed stand under it.
pub const LIVE_OUTPUT_LINES: usize = 5;

/// The lines that stand under a call: none once it is done, when they are the
/// result's and fold under its title.
pub fn live_output(event: &ToolEvent, most: usize) -> &[String] {
    let from = event.output.len().saturating_sub(most);
    if event.done {
        &[]
    } else {
        &event.output[from..]
    }
}

pub use teumi_types::{tool_title, TOOL_TITLE_CHARS};

/// The line that starts a bash result's changed-files section, written by
/// the bash tool above its `exit code` line.
pub const BASH_CHANGES_MARKER: &str = "files changed by this command:";

/// Change rows a bash block keeps; the rest fold into a count row.
pub const BASH_CHANGE_ROWS: usize = 8;

/// A bash result's changed-files section as change rows: `path:line`
/// headers (dim) and `- ` / `+ ` rows, capped at [`BASH_CHANGE_ROWS`].
fn bash_change_rows(section: &[&str]) -> Vec<String> {
    let mut rows: Vec<String> = section
        .iter()
        .map(|l| l.replace('\t', "    ").trim_end().to_string())
        .collect();
    if rows.len() > BASH_CHANGE_ROWS {
        let more = rows.len() - (BASH_CHANGE_ROWS - 1);
        rows.truncate(BASH_CHANGE_ROWS - 1);
        rows.push(format!("\u{2026} {more} more lines"));
    }
    rows
}

/// Fills a finished [`ToolEvent`]'s result fields from the result text:
/// the kept preview lines, the total line count and a bash exit code.
pub fn fill_tool_output(event: &mut ToolEvent, content: &str) {
    let mut lines: Vec<&str> = content.lines().collect();
    if event.name == "bash" {
        if let Some(last) = lines.last() {
            if let Some(code) = last.strip_prefix("exit code: ") {
                event.exit = code.trim().parse().ok();
                lines.pop();
            }
        }
        // The files the command changed (teumi-tools `file_changes`)
        // become the block's change rows, not output.
        if let Some(at) = lines.iter().rposition(|l| *l == BASH_CHANGES_MARKER) {
            if event.changes.is_empty() {
                event.changes = bash_change_rows(&lines[at + 1..]);
            }
            if event.files.is_empty() {
                event.files = steps::section_changes(&lines[at + 1..]);
                event.more_files = steps::section_more(&lines[at + 1..]);
            }
            lines.truncate(at);
        }
    } else if event.name == "replace" && event.files.is_empty() {
        (event.files, event.more_files) = steps::replaced_files(content);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let kept = |lines: &[&str]| -> Vec<String> {
        let shown = |line: &&str| line.replace('\t', "    ").trim_end().to_string();
        lines.iter().map(shown).collect()
    };
    event.output_lines = lines.len() as u32;
    event.output = kept(&lines[..lines.len().min(TOOL_OUTPUT_KEEP)]);
    event.tail = match lines.len() {
        n if n > TOOL_OUTPUT_KEEP => kept(&lines[n - TOOL_TAIL_KEEP..]),
        _ => Vec::new(),
    };
}

/// The last lines of a result, or what a running command printed last. The
/// note that lines were left out (teumi-tools `compress`) is for the model.
pub fn last_output(event: &ToolEvent) -> &[String] {
    let lines = match &event.tail[..] {
        [] => &event.output[..],
        tail => tail,
    };
    let lines = match lines {
        [said @ .., note] if note.starts_with("[teumi trimmed ") => said,
        all => all,
    };
    &lines[lines.len().saturating_sub(TOOL_TAIL_KEEP)..]
}

/// How long a call ran, for a tool block: `340ms`, `2.1s`, `1m 05s`.
pub fn tool_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// The title row of a tool block: the status mark, the tool, what it acted
/// on, then a nonzero exit code and the time it took, e.g.
/// `✓ bash  cargo test · 2.1s` or `✗ bash  cargo test · exit 101 · 9.4s`.
/// A call with no title shows its result size instead.
pub fn tool_block_title(event: &ToolEvent) -> String {
    let mark = if !event.done {
        "\u{25cf}"
    } else if event.is_error || event.exit.is_some_and(|code| code != 0) {
        "\u{2717}"
    } else {
        "\u{2713}"
    };
    let mut row = format!("{mark} {}", event.name);
    match (&event.title, event.bytes) {
        (Some(title), _) => {
            row.push_str("  ");
            row.push_str(title);
        }
        (None, Some(bytes)) if event.done => {
            row.push_str(" \u{2014} ");
            row.push_str(&human_bytes(bytes));
        }
        _ => {}
    }
    if !event.done {
        row.push_str(" \u{2026}");
    }
    if let Some(code) = event.exit.filter(|code| *code != 0) {
        row.push_str(&format!(" \u{b7} exit {code}"));
    }
    if let Some(ms) = event.ms {
        row.push_str(" \u{b7} ");
        row.push_str(&tool_duration(ms));
    }
    row
}

impl ToolEvent {
    /// The row as shown in an expanded panel, e.g. `✓ read — 2.1 KB` or
    /// `● bash …`.
    pub fn summary(&self) -> String {
        if !self.done {
            format!("● {} …", self.name)
        } else {
            let mark = if self.is_error { "✗" } else { "✓" };
            match self.bytes {
                Some(b) => format!("{mark} {} — {}", self.name, human_bytes(b)),
                None => format!("{mark} {}", self.name),
            }
        }
    }
}

/// `2.1 KB`-style byte sizes for tool panels and summaries.
/// The shared marker word on a private (`!!`) shell row. The row is shown
/// in every client but never sent to the model.
pub const PRIVATE_SHELL_MARK: &str = "private";

/// The mark that opens a harness note: a message the harness sent the
/// model (self-check, verification, review, escalation), not words the
/// person or the model wrote.
pub const HARNESS_NOTE_MARK: &str = "\u{21b3} ";

/// The shared row text of a [`TranscriptEntry::User`] entry. Every such
/// entry is the harness talking to the model, so clients show a short dim
/// note instead of the full prompt text. Review findings stay listed, since
/// they say what the model is about to fix.
pub fn harness_note_rows(text: &str) -> Vec<String> {
    let trimmed = text.trim_start();
    let label = if trimmed.starts_with(SELF_CHECK_PREFIX) {
        "self-check: re-reading the task before finishing".to_string()
    } else if trimmed.starts_with(SPEC_CHECK_PREFIX) {
        "spec check: trying the rules that the visible tests miss".to_string()
    } else if trimmed.starts_with("Verification passed") {
        "verification passed".to_string()
    } else if trimmed.starts_with("The verification command failed") {
        "verification failed, the model is fixing it".to_string()
    } else if trimmed.starts_with("Verification failed after") {
        "verification kept failing, escalated for one re-check".to_string()
    } else if trimmed.starts_with("An independent review") {
        "review found issues, the model is fixing them".to_string()
    } else if trimmed.starts_with(teumi_types::PLAN_REVIEW_PREFIX) {
        "plan review: readers found something, the plan is being updated".to_string()
    } else if trimmed.starts_with(teumi_types::goal::GOAL_GO_ON) {
        "goal: not met yet, the agent goes on".to_string()
    } else if trimmed.starts_with(teumi_types::goal::GOAL_OPEN) {
        "goal: the reviewer found something open, the agent goes on".to_string()
    } else if trimmed.starts_with(teumi_types::RETRY_PREFIX) {
        "retrying the last turn".to_string()
    } else if let Some(end) = workflows::ended(trimmed) {
        end
    } else {
        let first = trimmed.lines().next().unwrap_or_default().trim();
        let short: String = first.chars().take(100).collect();
        if short.chars().count() < first.chars().count() {
            format!("{short}...")
        } else {
            short
        }
    };
    let mut rows = vec![format!("{HARNESS_NOTE_MARK}{label}")];
    let lists = trimmed.starts_with("An independent review")
        || trimmed.starts_with(teumi_types::PLAN_REVIEW_PREFIX);
    if lists {
        rows.extend(
            trimmed
                .lines()
                .filter(|line| line.starts_with("- ") || line.starts_with("? "))
                .map(|line| format!("  {line}")),
        );
    }
    rows
}

/// Under a workflow that started, in place of the command's own output.
pub const WORKFLOW_STARTED: &str =
    "Works in the background: /tasks shows its steps, and you hear when it is done.";

/// The shared row text of a shell entry: the `$ <command>` header, then one
/// row per output line. A private entry's header carries
/// [`PRIVATE_SHELL_MARK`]. Every client renders shell rows through this.
pub fn shell_rows(command: &str, lines: &[String], private: bool) -> Vec<String> {
    let header = if private {
        format!("$ {command} [{PRIVATE_SHELL_MARK}]")
    } else if workflows::is_typed(command) {
        command.to_string()
    } else {
        format!("$ {command}")
    };
    std::iter::once(header)
        .chain(lines.iter().cloned())
        .collect()
}

pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Compact token count for the context meter: exact below a thousand,
/// otherwise nearest thousand with a `k` suffix (`74k`, `180k`). Used by
/// every client's context label (`ctx 41% (74k/180k)`).
pub fn compact_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else {
        format!("{}k", n.saturating_add(500) / 1_000)
    }
}

/// The composer's placeholder, shown while its draft is empty.
pub const COMPOSER_PLACEHOLDER: &str = "Message";

/// The composer's Stop control label, shown while a turn runs on the web
/// host (AGENTS.md: a stop button stands in for the terminal's Esc).
pub const STOP_LABEL: &str = "stop";

/// The composer's Queue control label on the web host: queues the composer
/// text, as Alt+Enter does in the terminal.
pub const QUEUE_LABEL: &str = "queue";

/// The sandbox label shown in every client's settings views: `off`,
/// `seatbelt` (macOS Seatbelt) or `bwrap` (Linux bubblewrap).
pub fn sandbox_label(policy: teumi_types::SandboxPolicy) -> &'static str {
    match policy {
        teumi_types::SandboxPolicy::Off => "off",
        teumi_types::SandboxPolicy::Seatbelt => "seatbelt",
        teumi_types::SandboxPolicy::Bubblewrap => "bwrap",
    }
}

/// Truncate to `max_chars` with an ellipsis (the TUI's historical
/// `short()`; the desktop and CLI shipped byte-identical copies).
pub fn short(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max_chars).collect();
        format!("{cut}\u{2026}")
    }
}

/// Shown once per connection when a client receives a frame it cannot
/// decode (a newer server speaking to an older client). Shared so every
/// client says the same words.
pub const UNDECODABLE_FRAME_NOTICE: &str =
    "received a frame this client version cannot read - some updates may be missing; upgrade teumi";

/// Character cap for the one-line approval summary. Every client calls
/// [`approval_summary`] with this value so the prompt reads the same.
pub const APPROVAL_SUMMARY_MAX: usize = 80;

/// Replace control characters and bidi overrides/isolates with `?` so a
/// tool call cannot hide or reorder text on an approval prompt.
pub fn sanitize_display(s: &str) -> String {
    s.chars()
        .map(|c| {
            let bidi = matches!(
                c,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            );
            if c.is_control() || bidi {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// `text` with nothing in it a terminal would act on: tabs become four
/// spaces (as in tool output), and escape sequences and the other control
/// characters go; line breaks stay. A raw tab in a painted row moves the
/// terminal's cursor on while the painter counts one column, so the rest
/// of the row lands beside its cells and is never cleaned up.
pub fn terminal_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(|c: char| c.is_control() && c != '\n') {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push(c),
            '\t' => out.push_str("    "),
            // CSI: `ESC [`, then everything up to its final byte.
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                while let Some(&next) = chars.peek() {
                    if next == '\n' {
                        break; // cut short: keep the line break
                    }
                    chars.next();
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            // OSC: `ESC ]` up to BEL or `ESC \`.
            '\u{1b}' if chars.peek() == Some(&']') => {
                while let Some(&next) = chars.peek() {
                    if next == '\n' {
                        break;
                    }
                    chars.next();
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        chars.next_if_eq(&'\\');
                        break;
                    }
                }
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.into()
}

/// The call that stands for the use of the user's screen: what a run asks for
/// before its first one (`teumi_core::screen::ASK`).
pub const USE_SCREEN: &str = "use_screen";

/// The call that stands for the question whether the fix of a mistake that
/// comes back is remembered (`teumi_core::lessons::ASK`).
pub const SAVE_LESSON: &str = "save_lesson";

/// Whether the question about this call has a yes and a no and nothing wider:
/// there is nothing that "all" or "this session" could stand for.
pub fn yes_or_no(tool: &str) -> bool {
    matches!(tool, USE_SCREEN | SAVE_LESSON)
}

/// The one-line approval prompt text (AGENTS.md D7): the essential
/// argument first (`bash` -> the command, `write`/`edit` -> the path,
/// anything else -> compact JSON), sanitized, capped at `max` chars. A
/// truncated summary ends with ` [+N chars]` where N is the hidden count.
pub fn approval_summary(name: &str, args: &serde_json::Value, max: usize) -> String {
    let essential = match name {
        "bash" => args.get("command").and_then(serde_json::Value::as_str),
        "write" | "edit" | "edit_lines" => args.get("path").and_then(serde_json::Value::as_str),
        SAVE_LESSON => args.get("lesson").and_then(serde_json::Value::as_str),
        _ => None,
    };
    let screen = (name == USE_SCREEN).then(|| {
        let field = |key: &str| args.get(key).and_then(serde_json::Value::as_str);
        let first = field("first").unwrap_or("");
        let with = field("with").unwrap_or("");
        format!("through {with}, first {first} {}", args["arguments"])
    });
    // A sweep shows what it will do: `s/pattern/replacement/ [glob] [path]`.
    let sweep = (name == "replace").then(|| {
        let field = |key: &str| args.get(key).and_then(serde_json::Value::as_str);
        let mut text = format!(
            "s/{}/{}/",
            field("pattern").unwrap_or(""),
            field("replacement").unwrap_or("")
        );
        for key in ["glob", "path"] {
            if let Some(value) = field(key) {
                text.push_str(&format!(" {key}={value}"));
            }
        }
        if args.get("dry_run").and_then(serde_json::Value::as_bool) == Some(true) {
            text.push_str(" (dry run)");
        }
        text
    });
    let raw = match (sweep.or(screen), essential) {
        (Some(text), _) => text,
        (None, Some(text)) => text.to_string(),
        (None, None) => serde_json::to_string(args).unwrap_or_default(),
    };
    let clean = sanitize_display(&raw);
    let total = clean.chars().count();
    if total <= max {
        clean
    } else {
        let head: String = clean.chars().take(max).collect();
        format!("{head} [+{} chars]", total - max)
    }
}

/// Cache-hit percentage for usage: `100 * cached / input`, clamped to
/// `0..=100`. `Usage.input_tokens` already includes cache reads and writes
/// (E3), so `cached` is a subset of it and no addition is needed. `None`
/// when `input` is zero, so clients keep omitting the figure before any
/// tokens exist (the "absent before any tokens" contract).
pub fn cache_hit_pct(usage: &teumi_types::Usage) -> Option<f64> {
    if usage.input_tokens == 0 {
        return None;
    }
    let pct = 100.0 * usage.cached_input_tokens as f64 / usage.input_tokens as f64;
    Some(pct.clamp(0.0, 100.0))
}

/// One subagent row of the swarm view (serde-safe: epoch millis instead
/// of `Instant`, so every client renders the same elapsed clock).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmRow {
    pub id: String,
    pub label: String,
    pub turns: u32,
    pub tokens: u64,
    pub last_tool: Option<String>,
    /// What that tool acts on ([`tool_title`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_title: Option<String>,
    /// `None` = still running.
    pub done: Option<bool>,
    /// When the row appeared (epoch ms; elapsed-time rendering). Absent on
    /// rows of an older peer's snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    /// How long it ran, once it is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// Lifecycle state (PROTOCOL_V2 section 4). Rows from older peers have
    /// none and read as running; see [`SwarmRow::effective_state`].
    #[serde(default)]
    pub state: AgentState,
    /// The agent the row runs (`general`, `explore`, ...), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The subagent that started this one; `None` for a child of the main
    /// run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The child's own session, once known (to open its transcript).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The first line of the child's task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

/// The state word a swarm row shows (shared by every client). `running`
/// and `done` keep their historic text.
pub fn agent_state_word(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "running",
        AgentState::WaitingApproval => "waiting approval",
        AgentState::Done => "done",
        AgentState::Failed => "failed",
        AgentState::Killed => "killed",
    }
}

/// The Notify / toast / last-note text for a finished background sub-agent
/// (PROTOCOL_V2 section 4): `sub-agent <label> finished` or `... failed`.
pub fn agent_finished_text(label: &str, ok: bool) -> String {
    let verdict = if ok { "finished" } else { "failed" };
    format!("{AGENT_NOTIFY_PREFIX}{label} {verdict}")
}

/// How [`agent_finished_text`] starts, so a client can tell a sub-agent's end
/// from an event that waits for the user.
pub const AGENT_NOTIFY_PREFIX: &str = "sub-agent ";

/// Wall-clock epoch milliseconds (elapsed-time rendering without
/// `Instant`, which is not serde-safe).
#[cfg(not(target_arch = "wasm32"))]
pub fn now_epoch_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// Wall-clock epoch milliseconds from the browser clock: std `SystemTime`
/// panics on wasm32-unknown-unknown, and the web viewer calls this on
/// every tool start.
#[cfg(target_arch = "wasm32")]
pub fn now_epoch_ms() -> Option<u64> {
    let ms = js_sys::Date::now();
    (ms.is_finite() && ms >= 0.0).then_some(ms as u64)
}

impl SwarmRow {
    /// How long it ran, or has run at `now`; `None` when nobody knows.
    pub fn ran_ms(&self, now: Option<u64>) -> Option<u64> {
        let live = self.done.is_none();
        let so_far = || Some(now?.saturating_sub(self.started_ms?));
        self.ms.or_else(|| live.then(so_far).flatten())
    }

    /// The state the row shows. A row from an older peer carries no state,
    /// so its `done` flag decides between done and failed.
    pub fn effective_state(&self) -> AgentState {
        match (self.state, self.done) {
            (AgentState::Running, Some(true)) => AgentState::Done,
            (AgentState::Running, Some(false)) => AgentState::Failed,
            (state, _) => state,
        }
    }

    /// The display row, e.g. `⏵ [reviewer] done · 3 turns · 1.2k tok ·
    /// last: read`.
    pub fn summary(&self) -> String {
        format!(
            "⏵ [{}] {} · {} turns · {} tok · last: {}",
            self.label,
            agent_state_word(self.effective_state()),
            self.turns,
            self.tokens,
            self.last_tool.as_deref().unwrap_or("-")
        )
    }
}

/// Folds a live [`ToolActivity`] stream into the grouped per-turn tool
/// view: `turn_tools` is the expandable panel's content, `subagents` the
/// live swarm rows. Servers embed this behind the fan-out hub so every
/// attached client's grouped view matches the TUI's exactly.
#[derive(Clone, Debug, Default)]
pub struct ActivityTracker {
    pub turn_tools: Vec<ToolEvent>,
    pub subagents: Vec<SwarmRow>,
    /// The subagents of the turns before, oldest first. One that works on
    /// after its turn stays up to date here.
    pub past: Vec<SwarmRow>,
    /// The MCP server through which the run controls the user's screen now.
    pub screen: Option<String>,
}

/// Subagents of ended turns that stay at hand.
pub const PAST_AGENTS: usize = 100;

impl ActivityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The row of subagent `id`, of this turn or an earlier one.
    fn agent_mut(&mut self, id: &str) -> Option<&mut SwarmRow> {
        let mut rows = self.subagents.iter_mut().chain(&mut self.past);
        rows.find(|row| row.id == id)
    }

    /// The turn is over: its subagents join the ones before, so that what
    /// they did can still be read. The oldest that ended go first when there
    /// are more than [`PAST_AGENTS`].
    pub fn keep_agents(&mut self) {
        let rows = std::mem::take(&mut self.subagents);
        self.past
            .retain(|past| !rows.iter().any(|row| row.id == past.id));
        self.past.extend(rows);
        while self.past.len() > PAST_AGENTS {
            let ended = self.past.iter().position(|row| row.done.is_some());
            self.past.remove(ended.unwrap_or(0));
        }
    }

    /// Apply one tool-activity event (canonical Start/Done grouping and
    /// swarm-row updates).
    pub fn on_tool(&mut self, activity: &ToolActivity) {
        match activity {
            ToolActivity::Start { name, call_id, .. } => {
                self.turn_tools.push(ToolEvent {
                    name: name.clone(),
                    call_id: call_id.clone(),
                    started_ms: now_epoch_ms(),
                    ..ToolEvent::default()
                });
            }
            ToolActivity::Done {
                name,
                is_error,
                bytes,
                call_id,
                output: _,
            } => {
                if let Some(event) = self
                    .turn_tools
                    .iter_mut()
                    .rev()
                    .find(|e| e.name.as_str() == name.as_str() && !e.done)
                {
                    event.done = true;
                    // What it printed on the way; the result is in the log.
                    event.output.clear();
                    event.output_lines = 0;
                    event.is_error = *is_error;
                    event.bytes = Some(*bytes as u64);
                    event.ms = event
                        .started_ms
                        .zip(now_epoch_ms())
                        .map(|(start, now)| now.saturating_sub(start));
                    if event.call_id.is_none() {
                        event.call_id = call_id.clone();
                    }
                } else {
                    self.turn_tools.push(ToolEvent {
                        name: name.clone(),
                        bytes: Some(*bytes as u64),
                        is_error: *is_error,
                        done: true,
                        call_id: call_id.clone(),
                        ..ToolEvent::default()
                    });
                }
            }
            ToolActivity::SubagentStarted {
                id,
                label,
                agent,
                parent_id,
                task,
            } => {
                self.subagents.push(SwarmRow {
                    id: id.clone(),
                    label: label.clone(),
                    turns: 0,
                    tokens: 0,
                    last_tool: None,
                    last_title: None,
                    done: None,
                    started_ms: now_epoch_ms(),
                    ms: None,
                    state: AgentState::Running,
                    agent: agent.clone(),
                    parent_id: parent_id.clone(),
                    session_id: None,
                    task: task.clone(),
                });
            }
            ToolActivity::SubagentProgress {
                id,
                turns,
                tokens,
                last_tool,
                last_title,
                session_id,
                ..
            } => {
                if let Some(row) = self.agent_mut(id) {
                    row.turns = row.turns.max(*turns);
                    row.tokens = row.tokens.max(*tokens);
                    row.last_tool = last_tool.clone();
                    row.last_title = last_title.clone();
                    if session_id.is_some() {
                        row.session_id = session_id.clone();
                    }
                }
            }
            ToolActivity::SubagentFinished {
                id,
                tokens,
                turns,
                is_error,
                session_id,
                ..
            } => {
                if let Some(row) = self.agent_mut(id) {
                    if session_id.is_some() {
                        row.session_id = session_id.clone();
                    }
                    row.turns = row.turns.max(*turns);
                    row.tokens = row.tokens.max(*tokens);
                    row.ms = row.ms.or_else(|| {
                        let start = row.started_ms?;
                        Some(now_epoch_ms()?.saturating_sub(start))
                    });
                    row.done = Some(!*is_error);
                    // A kill is sticky: its finish keeps the killed state.
                    if row.state != AgentState::Killed {
                        row.state = if *is_error {
                            AgentState::Failed
                        } else {
                            AgentState::Done
                        };
                    }
                }
            }
            ToolActivity::SubagentState { id, state, .. } => {
                if let Some(row) = self.agent_mut(id) {
                    // Only a live row changes state; a settled one keeps its
                    // finish.
                    if row.done.is_none() {
                        row.state = *state;
                        if *state == AgentState::Killed {
                            row.done = Some(false);
                        }
                    }
                }
            }
            // Background settlement is a push (AgentFinished), not a row change.
            ToolActivity::BackgroundFinished { .. } | ToolActivity::Job { .. } => {}
            ToolActivity::Screen { server } => self.screen = server.clone(),
        }
    }

    /// What the running call `call_id` printed last, its last
    /// [`TOOL_OUTPUT_KEEP`] lines. False when no such call runs.
    pub fn on_output(&mut self, call_id: &str, text: &str) -> bool {
        let mut live = self.turn_tools.iter_mut().rev();
        let Some(event) = live.find(|e| !e.done && e.call_id.as_deref() == Some(call_id)) else {
            return false;
        };
        let lines: Vec<&str> = text.lines().collect();
        let last = &lines[lines.len().saturating_sub(TOOL_OUTPUT_KEEP)..];
        event.output = last.iter().map(|l| terminal_text(l).into_owned()).collect();
        event.output_lines = event.output.len() as u32;
        true
    }

    /// The live strip payload: latest event summary + in-flight count.
    pub fn live_strip(&self) -> Option<(String, usize)> {
        let latest = self.turn_tools.last()?.summary();
        Some((latest, self.turn_tools.len()))
    }

    /// `⏺ 21 tools · glob ×9 · read ×8 …` — counts, biggest first.
    pub fn turn_summary_line(&self) -> Option<String> {
        if self.turn_tools.is_empty() {
            return None;
        }
        Some(tool_summary_line(&self.turn_tools))
    }

    /// The committed swarm block (one header + one row per agent), once per
    /// turn: the agents go to [`ActivityTracker::past`]. Empty when none ran.
    pub fn take_swarm_summary(&mut self) -> Vec<String> {
        if self.subagents.is_empty() {
            return Vec::new();
        }
        let mut lines = vec![agents::agent_block_header(&self.subagents)];
        lines.extend(agents::agent_tree(&self.subagents, now_epoch_ms()));
        self.keep_agents();
        lines
    }

    /// Reset the per-turn view (turn ended; events already committed).
    pub fn clear_turn(&mut self) {
        self.turn_tools.clear();
    }
}

/// `⏺ 21 tools · glob ×9 · read ×8 …` — counts, biggest first (canonical
/// version of the TUI's committed per-turn summary line).
pub fn tool_summary_line(events: &[ToolEvent]) -> String {
    let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for event in events {
        *counts.entry(event.name.as_str()).or_default() += 1;
    }
    let mut parts: Vec<(usize, &str)> = counts.into_iter().map(|(n, c)| (c, n)).collect();
    parts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let total: usize = parts.iter().map(|(c, _)| *c).sum();
    if total == 1 {
        return format!("⏺ 1 tool · {}", parts[0].1);
    }
    let shown: Vec<String> = parts
        .iter()
        .take(4)
        .map(|(c, n)| {
            if *c > 1 {
                format!("{n} ×{c}")
            } else {
                n.to_string()
            }
        })
        .collect();
    let mut line = format!("⏺ {total} tools · {}", shown.join(" · "));
    if parts.len() > 4 {
        line.push_str(" · …");
    }
    line
}

/// How the note on the end of a `/loop` begins; clients keep it on the screen.
pub const LOOP_DONE: &str = "loop done";
/// The same, for a loop that ended without its goal.
pub const LOOP_ENDED: &str = "loop ended";

/// One model call inside a user turn, for the turn footer and the detail
/// panel.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnCall {
    pub model: String,
    pub usage: Usage,
    /// How long the provider call took (the trace's latency).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// The call's estimated cost; absent or zero when no price is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// The per-turn footer under a finished user turn, e.g.
/// `7.3s · 19k tok · cache 55% · $0.08 this turn`. The time and the cost
/// are left out when unknown (an unpriced model reports $0).
pub fn turn_footer(usage: &Usage, elapsed_ms: Option<u64>, cost_usd: Option<f64>) -> String {
    let mut parts = Vec::new();
    if let Some(ms) = elapsed_ms {
        parts.push(tool_duration(ms));
    }
    parts.push(format!("{} tok", turn_tokens(usage.total())));
    if let Some(pct) = cache_hit_pct(usage) {
        parts.push(format!("cache {pct:.0}%"));
    }
    let mut line = parts.join(" \u{b7} ");
    if let Some(cost) = cost_usd.filter(|c| *c > 0.0) {
        line.push_str(&format!(" \u{b7} {}", cost_label(cost)));
    }
    line.push_str(" this turn");
    line
}

/// A turn's token count: exact below a thousand, one decimal to ten
/// thousand (`1.1k`), then whole thousands (`19k`).
fn turn_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        compact_tokens(n)
    }
}

/// A dollar estimate: `$0.08`, and `<$0.01` below a cent.
pub fn cost_label(cost: f64) -> String {
    if cost < 0.005 {
        "<$0.01".to_string()
    } else if cost < 10.0 {
        format!("${cost:.2}")
    } else {
        format!("${cost:.0}")
    }
}

/// The detail panel's rows for a turn's model calls: a title, then one row
/// per call (`model · tokens · cache · time · cost`).
pub fn turn_call_rows(calls: &[TurnCall]) -> Vec<String> {
    if calls.is_empty() {
        return Vec::new();
    }
    let noun = if calls.len() == 1 { "call" } else { "calls" };
    let mut rows = vec![format!("{} model {noun} this turn", calls.len())];
    for call in calls {
        let mut parts = vec![
            call.model.clone(),
            format!("{} tok", turn_tokens(call.usage.total())),
        ];
        if let Some(pct) = cache_hit_pct(&call.usage) {
            parts.push(format!("cache {pct:.0}%"));
        }
        if let Some(ms) = call.latency_ms {
            parts.push(tool_duration(ms));
        }
        if let Some(cost) = call.cost_usd.filter(|c| *c > 0.0) {
            parts.push(cost_label(cost));
        }
        rows.push(format!("    {}", parts.join(" \u{b7} ")));
    }
    rows
}

/// One replayed transcript row (renderer-agnostic: plain text + semantics).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptEntry {
    /// The user's task text (the `❯ echo` row).
    Task { text: String },
    /// The `Task` before was said to a run at work: it goes on with the turn.
    /// No client shows a row for it.
    Steered,
    /// A user message that is not the task echo.
    User { text: String },
    /// Assistant output text.
    Assistant { text: String },
    /// A turn's grouped tool activity: the collapsed summary line plus the
    /// events behind the expandable panel.
    ToolSummary {
        line: String,
        events: Vec<ToolEvent>,
    },
    /// A committed subagent-swarm block.
    Swarm { lines: Vec<String> },
    /// A `!` / `!!` shell command the user ran (not a model tool call).
    /// `lines` are the output lines; `private` marks a `!!` command that
    /// never reaches the model ([`shell_rows`] is the shared row text).
    Shell {
        command: String,
        lines: Vec<String>,
        is_error: bool,
        private: bool,
    },
    /// Model-selection note.
    Model { model: String, reason: String },
    /// One user turn's usage footer: every model call of the turn summed
    /// (`usage`), the last model that ran, how long the turn took when the
    /// client could tell, its estimated cost when the server priced it, and
    /// each call's own figures (the detail panel lists them).
    Usage {
        model: String,
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        calls: Vec<TurnCall>,
    },
    /// Compaction note.
    Compaction {
        summary: String,
        summarized_events: u32,
    },
    /// The standing plan (measurable subtasks; every write replaces the
    /// whole plan). UIs render checkbox rows; the latest plan is the
    /// run's tracked state.
    Plan { items: Vec<teumi_types::PlanItem> },
    /// A generative-UI widget parsed from a ```teumi-ui fenced block in
    /// an assistant answer (table, chart, form). The GUI renders native
    /// widgets; the TUI renders the ASCII projection.
    GenerativeUi { ui: crate::gen_ui::GenUi },
    /// An independent reviewer verdict (H4a). `summary` is the one-line
    /// verdict ([`review_summary`]); `findings` are the expandable rows
    /// ([`finding_line`]).
    Review {
        verdict: teumi_types::ReviewVerdict,
        summary: String,
        findings: Vec<String>,
    },
    /// What the turn above changed on disk, taken together
    /// ([`steps::closing_diff`]).
    Changes {
        files: Vec<teumi_types::ChangedFile>,
    },
    /// A one-line note that is not a model turn: the session was handed to
    /// another host ([`handoff_note`]).
    Note { text: String },
}

/// The shared wording stem for a handed-off session (C6c). Every client shows
/// the note built by [`handoff_note`], never its own words.
pub const HANDOFF_NOTE: &str = "session handed off to another host";

/// The handoff transcript note: `session handed off to another host (ref)`,
/// or `... to <host> (ref)` when the export named the target.
pub fn handoff_note(to: Option<&str>, carrier_ref: &str) -> String {
    match to {
        Some(host) => format!("{HANDOFF_NOTE} to {host} ({carrier_ref})"),
        None => format!("{HANDOFF_NOTE} ({carrier_ref})"),
    }
}

/// The one-line reviewer verdict shared by every client: `review: pass`,
/// `review: skipped`, or `review: needs fix - N findings` (`1 finding`
/// singular).
pub fn review_summary(verdict: teumi_types::ReviewVerdict, finding_count: usize) -> String {
    use teumi_types::ReviewVerdict;
    match verdict {
        ReviewVerdict::Pass => "review: pass".to_string(),
        ReviewVerdict::Skipped => "review: skipped".to_string(),
        ReviewVerdict::NeedsFix => {
            let noun = if finding_count == 1 {
                "finding"
            } else {
                "findings"
            };
            format!("review: needs fix - {finding_count} {noun}")
        }
    }
}

/// One reviewer finding row: `p1 path:line - text`. The `path:line` part is
/// omitted when absent (`p1 - text`); the line alone is never shown without
/// its path.
pub fn finding_line(finding: &teumi_types::Finding) -> String {
    let code = finding.severity.code().to_ascii_lowercase();
    let location = match (&finding.path, finding.line) {
        (Some(path), Some(line)) => format!("{path}:{line} - "),
        (Some(path), None) => format!("{path} - "),
        (None, _) => "- ".to_string(),
    };
    format!("{code} {location}{}", finding.text)
}

/// Rebuild the display transcript from a session's persisted event log —
/// what a late-joining client renders before live events resume. Live-only
/// detail (in-flight streaming, the current tool strip, pending approvals)
/// is NOT here; it arrives as a protocol snapshot alongside this replay.
///
/// Tool names are recovered from the preceding assistant message's
/// `tool_calls` (`ToolResult` events carry only `call_id`); unrecoverable
/// calls render as `tool`. `TurnTrace`/`Checkpoint` are observability and
/// produce no display rows, matching the TUI.
/// Incremental replay: the exact fold of [`replay`], one event at a time.
/// GUI clients hold one of these and feed it live events so a streamed
/// frame never re-replays the whole log (the desktop pins folder == full
/// replay with a parity test).
#[derive(Debug, Default)]
pub struct ReplayFolder {
    entries: Vec<TranscriptEntry>,
    // call_id -> tool name from the most recent assistant message.
    call_names: std::collections::HashMap<String, String>,
    // The calls of the most recent assistant message, in its order.
    call_order: Vec<String>,
    // call_id -> the call's title (`tool_title`), same lifetime.
    call_titles: std::collections::HashMap<String, String>,
    /// The whole commands of the calls whose title is cut.
    call_commands: std::collections::HashMap<String, String>,
    call_helpers: std::collections::HashMap<String, Vec<String>>,
    turn_tools: Vec<ToolEvent>,
    // A closing check's reply that only confirms folds into a harness note.
    closing: ClosingCheck,
    // The model of the last `Model` row, so a row lands only on a change.
    shown_model: Option<String>,
    // The open user turn's model calls, summed into one footer row when
    // the turn ends (its terminal trace, or the next task).
    calls: Vec<TurnCall>,
}

impl ReplayFolder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop all folded state (snapshot resets, session switches).
    pub fn reset(&mut self) {
        self.entries.clear();
        self.call_names.clear();
        self.call_titles.clear();
        self.call_commands.clear();
        self.call_helpers.clear();
        self.turn_tools.clear();
        self.closing = ClosingCheck::default();
        self.shown_model = None;
        self.calls.clear();
    }

    /// Forget the folded rows and the tool naming, but not the turn state
    /// (the last shown model, the open turn's calls, a pending self-check
    /// reply): a live client resets the naming at every tool boundary and
    /// the turn goes on.
    pub fn reset_naming(&mut self) {
        self.entries.clear();
        self.call_names.clear();
        self.call_titles.clear();
        self.call_commands.clear();
        self.call_helpers.clear();
        self.turn_tools.clear();
    }

    /// Closes the open turn when its run ended without a terminal trace
    /// (the live `TurnDone`, an interrupted run): the held tools and the
    /// turn footer land. Returns what landed.
    pub fn finish_turn(&mut self) -> &[TranscriptEntry] {
        let start = self.entries.len();
        self.flush_tools();
        self.flush_turn();
        &self.entries[start..]
    }

    /// Fold one event; returns the entries it produced (zero or more).
    /// A run of `ToolResult` events accumulates and only lands as ONE
    /// `ToolSummary` row when a boundary event arrives (or on
    /// `into_entries`) - exactly like full-log `replay`, so a live fold
    /// and a re-attach replay always agree.
    pub fn push(&mut self, event: &SessionEvent) -> &[TranscriptEntry] {
        let start = self.entries.len();
        self.fold_event(event);
        &self.entries[start..]
    }

    /// Reads an event that is on screen already, for what the next ones mean.
    pub fn follow(&mut self, event: &SessionEvent) {
        self.closing.read(event);
    }

    /// Fold one event into the accumulator, then flush any tools the event
    /// boundary closes. `push` returns exactly what this appended.
    fn fold_event(&mut self, event: &SessionEvent) {
        let confirmed = self.closing.read(event);
        match event {
            SessionEvent::Task { text, .. } => {
                self.flush_tools();
                self.flush_turn();
                // A background command woke the session, or `/retry` ran the
                // last request again: the harness speaks, not the user.
                self.entries.push(
                    if text.starts_with(teumi_types::JOB_NOTICE_PREFIX)
                        || text.starts_with(teumi_types::RETRY_PREFIX)
                    {
                        TranscriptEntry::User { text: text.clone() }
                    } else {
                        // `/skill-name` shows as typed, without the skill.
                        TranscriptEntry::Task {
                            text: teumi_types::typed_task(text).to_string(),
                        }
                    },
                );
            }
            SessionEvent::UserShell {
                command,
                output,
                is_error,
                private,
            } => {
                self.flush_tools();
                // A workflow that started: its own words, not how it runs.
                let typed = workflows::typed(command).filter(|_| !*is_error);
                self.entries.push(TranscriptEntry::Shell {
                    lines: match &typed {
                        Some(_) => vec![WORKFLOW_STARTED.to_string()],
                        None => output.lines().map(str::to_string).collect(),
                    },
                    command: typed.unwrap_or_else(|| command.clone()),
                    is_error: *is_error,
                    private: *private,
                });
            }
            SessionEvent::Plan { items } => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Plan {
                    items: items.clone(),
                });
            }
            SessionEvent::Message { message, .. } => match message.role {
                // The plan has rows of its own.
                teumi_types::Role::User if teumi_types::is_plan_note(&message.content) => {}
                teumi_types::Role::User => {
                    self.flush_tools();
                    // What a `/subtask` answers is for the user as well.
                    let (note, answer) = match message.content.split_once("\n\n") {
                        Some(parts)
                            if teumi_types::SUBTASK_NOTICE_PREFIXES
                                .iter()
                                .any(|prefix| parts.0.starts_with(prefix)) =>
                        {
                            parts
                        }
                        _ => (message.content.as_str(), ""),
                    };
                    self.entries
                        .push(TranscriptEntry::User { text: note.into() });
                    if !answer.is_empty() {
                        self.entries.push(TranscriptEntry::Assistant {
                            text: answer.into(),
                        });
                    }
                }
                teumi_types::Role::Assistant => {
                    self.flush_tools();
                    if confirmed {
                        let line = message.content.trim();
                        let text = match line.starts_with("spec check") {
                            true => line.to_string(),
                            false => format!("self-check: {line}"),
                        };
                        self.entries.push(TranscriptEntry::User { text });
                        return;
                    }
                    self.call_order.clear();
                    for call in &message.tool_calls {
                        self.call_order.push(call.id.clone());
                        self.call_names.insert(call.id.clone(), call.name.clone());
                        if let Some(title) = tool_title(&call.name, &call.arguments) {
                            self.call_titles.insert(call.id.clone(), title);
                        }
                        if let Some(command) = steps::whole_command(&call.name, &call.arguments) {
                            self.call_commands.insert(call.id.clone(), command);
                        }
                        let helpers = steps::helpers(&call.name, &call.arguments);
                        if !helpers.is_empty() {
                            self.call_helpers.insert(call.id.clone(), helpers);
                        }
                    }
                    if !message.content.is_empty() {
                        // Generative-UI split: ```teumi-ui blocks become
                        // native-widget entries; the surrounding prose
                        // stays as assistant text.
                        let said = teumi_types::goal::without_claim(&message.content);
                        for segment in gen_ui::split_generative_ui(&said) {
                            match segment {
                                gen_ui::GenSegment::Text(text) => {
                                    self.entries.push(TranscriptEntry::Assistant { text });
                                }
                                gen_ui::GenSegment::Ui(ui) => {
                                    self.entries.push(TranscriptEntry::GenerativeUi { ui });
                                }
                            }
                        }
                    }
                }
                teumi_types::Role::Tool => {
                    // Tool results ride the tool summary via their
                    // companion ToolResult events, not as rows.
                }
            },
            SessionEvent::ToolResult { call_id, outcome } => {
                let name = self
                    .call_names
                    .get(call_id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string());
                let mut event = ToolEvent {
                    name,
                    bytes: Some(outcome.content.len() as u64),
                    is_error: outcome.is_error,
                    done: true,
                    call_id: Some(call_id.clone()),
                    title: self.call_titles.get(call_id).cloned(),
                    command: self.call_commands.get(call_id).cloned(),
                    helpers: self.call_helpers.get(call_id).cloned().unwrap_or_default(),
                    ..ToolEvent::default()
                };
                fill_tool_output(&mut event, &outcome.content);
                // The log has results as the calls ended; they are shown as
                // the calls were made.
                let nth = |id: Option<&String>| {
                    let order = &self.call_order;
                    id.and_then(|id| order.iter().position(|call| call == id))
                };
                let this = nth(event.call_id.as_ref());
                let later = |done: &&ToolEvent| nth(done.call_id.as_ref()) > this;
                let after = match this {
                    Some(_) => self.turn_tools.iter().rev().take_while(later).count(),
                    None => 0,
                };
                self.turn_tools.insert(self.turn_tools.len() - after, event);
            }
            SessionEvent::ModelSelected { model, reason, .. } => {
                self.flush_tools();
                // A row only when the model changed (or on a sign-in
                // fallback, which always warns).
                let changed = self.shown_model.as_deref() != Some(model.as_str());
                if changed || reason.contains("tier fallback") {
                    self.entries.push(TranscriptEntry::Model {
                        model: model.clone(),
                        reason: reason.clone(),
                    });
                }
                self.shown_model = Some(model.clone());
            }
            // Counted in the session's total, not in a turn's line.
            SessionEvent::Usage { model, .. } if teumi_types::is_side_usage(model) => {}
            SessionEvent::Usage { model, usage } => {
                self.flush_tools();
                self.calls.push(TurnCall {
                    model: model.clone(),
                    usage: *usage,
                    ..TurnCall::default()
                });
            }
            SessionEvent::Compaction {
                summary,
                summarized_events,
            } => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Compaction {
                    summary: summary.clone(),
                    summarized_events: *summarized_events,
                });
            }
            SessionEvent::Review {
                verdict, findings, ..
            } => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Review {
                    verdict: *verdict,
                    summary: review_summary(*verdict, findings.len()),
                    findings: findings.iter().map(finding_line).collect(),
                });
            }
            SessionEvent::HandedOff {
                to, carrier_ref, ..
            } => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Note {
                    text: handoff_note(to.as_deref(), carrier_ref),
                });
            }
            // For whoever continues the log, not for whoever reads it.
            SessionEvent::ToolStarted { .. }
            | SessionEvent::CommandStarted { .. }
            | SessionEvent::LongMessagesCut { .. }
            | SessionEvent::Unknown(_) => {}
            SessionEvent::Steered {} => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Steered);
            }
            // A team stage note: one transcript note, shown as written.
            SessionEvent::Progress { text } => {
                self.flush_tools();
                self.entries
                    .push(TranscriptEntry::Note { text: text.clone() });
            }
            SessionEvent::OutputDropped { call_ids } => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Note {
                    text: dropped_note(call_ids.len()),
                });
            }
            SessionEvent::Moved { to, text, .. } => {
                self.flush_tools();
                self.flush_turn();
                self.entries.push(TranscriptEntry::Note {
                    text: match text.is_empty() {
                        true => moved_note(to),
                        false => text.clone(),
                    },
                });
            }
            SessionEvent::Rewound { files, .. } => {
                self.flush_tools();
                self.flush_turn();
                self.entries.push(TranscriptEntry::Note {
                    text: rewound_note(files),
                });
            }
            // A per-call trace prices and times the call just counted; the
            // run's terminal record closes the turn's footer.
            SessionEvent::TurnTrace {
                turn,
                latency_ms,
                cost_usd,
                verifier: None,
                failure_label,
                ..
            } => match failure_label {
                None => {
                    if let Some(call) = self.calls.last_mut() {
                        call.latency_ms = *latency_ms;
                        call.cost_usd = *cost_usd;
                    }
                }
                Some(label) => {
                    self.flush_tools();
                    self.flush_turn();
                    if let Some(text) = limit_note(label, *turn) {
                        self.entries.push(TranscriptEntry::Note { text });
                    }
                }
            },
            SessionEvent::Changes { files } => {
                self.flush_tools();
                self.entries.push(TranscriptEntry::Changes {
                    files: files.clone(),
                });
            }
            SessionEvent::TurnTrace { .. } | SessionEvent::Checkpoint { .. } => {}
        }
    }

    /// Lands the open turn's footer row: its calls summed. Nothing when the
    /// turn made no model call.
    fn flush_turn(&mut self) {
        let calls = std::mem::take(&mut self.calls);
        let Some(last) = calls.last() else {
            return;
        };
        let mut usage = Usage::default();
        let mut latency = 0u64;
        let mut cost = 0.0f64;
        for call in &calls {
            usage.input_tokens += call.usage.input_tokens;
            usage.output_tokens += call.usage.output_tokens;
            usage.cached_input_tokens += call.usage.cached_input_tokens;
            latency += call.latency_ms.unwrap_or(0);
            cost += call.cost_usd.unwrap_or(0.0);
        }
        self.entries.push(TranscriptEntry::Usage {
            model: last.model.clone(),
            usage,
            // Model time only: a replay has no clock. A live client
            // replaces it with the turn's wall time.
            elapsed_ms: (latency > 0).then_some(latency),
            cost_usd: (cost > 0.0).then_some(cost),
            calls: calls.clone(),
        });
    }

    /// Flush accumulated tool events into one summary row when the event
    /// boundary closes the run of tool activity.
    fn flush_tools(&mut self) {
        if self.turn_tools.is_empty() {
            return;
        }
        let line = tool_summary_line(&self.turn_tools);
        self.entries.push(TranscriptEntry::ToolSummary {
            line,
            events: std::mem::take(&mut self.turn_tools),
        });
    }

    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    pub fn into_entries(mut self) -> Vec<TranscriptEntry> {
        // Same terminal flush as replay's final line.
        if !self.turn_tools.is_empty() {
            self.flush_tools();
        }
        self.entries
    }
}

/// Full-log replay into display entries. This is the ONLY place the
/// display-level transcript fold lives (repo law): grouping (tool runs ->
/// one summary row), assistant-message generative-UI splitting, and the
/// `TranscriptEntry` shapes all come from here, and every client replays
/// the same way.
///
/// (moved doc: see [`ReplayFolder`] for the incremental form)
pub fn replay(events: &[SessionEvent]) -> Vec<TranscriptEntry> {
    let mut folder = ReplayFolder::new();
    for event in teumi_types::branch::live_events(events).iter() {
        folder.push(event);
    }
    folder.into_entries()
}

/// [`replay`] of the log of a session that is NOT mid-run: a last turn that
/// never wrote its terminal trace (an interrupted or failed run, an older
/// log) still gets its footer.
pub fn replay_idle(events: &[SessionEvent]) -> Vec<TranscriptEntry> {
    let mut folder = ReplayFolder::new();
    for event in teumi_types::branch::live_events(events).iter() {
        folder.push(event);
    }
    folder.finish_turn();
    folder.into_entries()
}

/// The transcript line for output taken out of the context (`/context drop`).
pub fn dropped_note(calls: usize) -> String {
    let s = if calls == 1 { "" } else { "s" };
    format!(
        "the agent no longer reads the output of {calls} old tool call{s}; it is still shown here"
    )
}

/// What stands under the answer of a run that the stuck check stopped
/// (`stuck_check`).
pub const STUCK_NOTE: &str = "Paused: the agent went round in circles, also after Teumi asked it \
    what it would do differently. Tell it how to go on, or write \"go on\" to let it try again.";

/// The limit that a run stopped at, to follow "stopped".
pub fn limit_reached(stop_label: &str, turns: u32) -> Option<String> {
    match stop_label {
        "max_turns" => Some(format!("after {turns} turns, the most one message gets")),
        "budget_exhausted" => Some("at the most tokens one message gets".to_string()),
        "spend_cap" => Some("at the most money one message may cost".to_string()),
        _ => None,
    }
}

/// What to tell the user about a run that Teumi stopped, which otherwise looks
/// like one that is done. For clients that show no more than the model's words.
pub fn stop_note(stop_label: &str, turns: u32) -> Option<String> {
    if stop_label == "stuck" {
        return Some(STUCK_NOTE.to_string());
    }
    let limit = limit_reached(stop_label, turns)?;
    Some(format!(
        "Stopped {limit}. The work may not be done: write \"go on\" and it continues."
    ))
}

/// The same as a transcript row, where the summary's answer already tells of a
/// stop at the spend cap.
pub fn limit_note(stop_label: &str, turns: u32) -> Option<String> {
    stop_note(stop_label, turns).filter(|_| stop_label != "spend_cap")
}

/// The transcript row of a move (`/move`).
pub fn moved_note(to: &str) -> String {
    format!("this chat works in {to} now")
}

/// The transcript row of a rewind: where the conversation goes on from is
/// plain from the rows above it, so it names the files.
pub fn rewound_note(files: &[String]) -> String {
    const SHOWN: usize = 5;
    match files.len() {
        0 => "rewound".to_string(),
        n => {
            let mut names = files[..n.min(SHOWN)].join(", ");
            if n > SHOWN {
                names.push_str(&format!(" and {} more", n - SHOWN));
            }
            format!("rewound; files put back: {names}")
        }
    }
}

/// Sum every `Usage` event in a log (the cumulative token total a resumed
/// client should show).
pub fn usage_totals(events: &[SessionEvent]) -> Usage {
    let mut total = Usage::default();
    for event in events {
        if let SessionEvent::Usage { usage, .. } = event {
            total.input_tokens += usage.input_tokens;
            total.output_tokens += usage.output_tokens;
            total.cached_input_tokens += usage.cached_input_tokens;
        }
    }
    total
}

/// Bytes that output trimming kept out of model context for one tool
/// result: the `bash` tool reports `meta.compression.raw_bytes` (what the
/// model would have read) and `sent_bytes` (what it did read). 0 when the
/// result was not trimmed or carries no such report.
pub fn trimmed_bytes(outcome: &teumi_types::ToolOutcome) -> u64 {
    let Some(report) = outcome.meta.as_ref().and_then(|m| m.get("compression")) else {
        return 0;
    };
    let field = |key: &str| report.get(key).and_then(serde_json::Value::as_u64);
    match (field("raw_bytes"), field("sent_bytes")) {
        (Some(raw), Some(sent)) => raw.saturating_sub(sent),
        _ => 0,
    }
}

/// [`trimmed_bytes`] summed over a log, and how many results it trimmed.
pub fn trimmed_totals(events: &[SessionEvent]) -> (u64, u32) {
    let mut bytes = 0u64;
    let mut count = 0u32;
    for event in events {
        if let SessionEvent::ToolResult { outcome, .. } = event {
            let saved = trimmed_bytes(outcome);
            if saved > 0 {
                bytes += saved;
                count += 1;
            }
        }
    }
    (bytes, count)
}

/// Rough tokens for a byte count of command output (4 bytes a token), the
/// same estimate the context meter uses before a provider reports usage.
pub fn bytes_to_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(4)
}

/// The status-line part for trimming savings: `trimmed ~12k tok`, or
/// `None` before anything was trimmed.
pub fn trimmed_label(bytes: u64) -> Option<String> {
    (bytes > 0).then(|| format!("trimmed ~{} tok", compact_tokens(bytes_to_tokens(bytes))))
}

#[cfg(test)]
mod trim_stat_tests {
    use super::*;
    use serde_json::json;
    use teumi_types::ToolOutcome;

    fn result(meta: Option<serde_json::Value>) -> SessionEvent {
        let mut outcome = ToolOutcome::ok("x");
        outcome.meta = meta;
        SessionEvent::ToolResult {
            call_id: "c".into(),
            outcome,
        }
    }

    #[test]
    fn a_replay_leaves_out_what_a_rewind_left() {
        let task = |text: &str| SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        };
        let events = vec![
            task("one"),
            task("two"),
            SessionEvent::Rewound {
                at: Some(1),
                files: vec!["a.rs".into()],
                note: String::new(),
            },
            task("three"),
        ];
        let rows: Vec<String> = replay(&events)
            .iter()
            .map(|entry| match entry {
                TranscriptEntry::Task { text } | TranscriptEntry::Note { text } => text.clone(),
                other => panic!("unexpected row {other:?}"),
            })
            .collect();
        assert_eq!(rows, ["one", "rewound; files put back: a.rs", "three"]);
        let many: Vec<String> = (0..7).map(|n| format!("f{n}")).collect();
        assert_eq!(
            rewound_note(&many),
            "rewound; files put back: f0, f1, f2, f3, f4 and 2 more"
        );
        assert_eq!(rewound_note(&[]), "rewound");
    }

    #[test]
    fn savings_come_from_the_compression_report_only() {
        let events = vec![
            result(Some(
                json!({"compression": {"filter": "cargo test", "raw_bytes": 40_000, "sent_bytes": 2_000}}),
            )),
            result(Some(json!({"memory_hits": [1]}))),
            result(None),
            result(Some(
                json!({"compression": {"raw_bytes": 100, "sent_bytes": 900}}),
            )),
        ];
        assert_eq!(trimmed_totals(&events), (38_000, 1));
        assert_eq!(trimmed_label(38_000).as_deref(), Some("trimmed ~10k tok"));
        assert_eq!(trimmed_label(0), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use teumi_types::{Message, ToolCall, ToolOutcome};

    #[test]
    fn compact_tokens_is_exact_below_a_thousand_and_rounds_to_k() {
        assert_eq!(compact_tokens(0), "0");
        assert_eq!(compact_tokens(999), "999");
        assert_eq!(compact_tokens(1_000), "1k");
        assert_eq!(compact_tokens(1_499), "1k");
        assert_eq!(compact_tokens(1_500), "2k");
        assert_eq!(compact_tokens(74_000), "74k");
        assert_eq!(compact_tokens(180_000), "180k");
    }

    #[test]
    fn shared_control_labels_are_the_web_copy() {
        assert_eq!(STOP_LABEL, "stop");
        assert_eq!(QUEUE_LABEL, "queue");
    }

    #[test]
    fn cache_hit_pct_is_cached_over_input() {
        let usage = teumi_types::Usage {
            input_tokens: 1000,
            output_tokens: 10,
            cached_input_tokens: 250,
        };
        assert_eq!(cache_hit_pct(&usage), Some(25.0));
    }

    #[test]
    fn cache_hit_pct_is_absent_without_input_and_clamped() {
        let empty = teumi_types::Usage::default();
        assert_eq!(cache_hit_pct(&empty), None);
        // Corrupt data (cached > input) must not report more than 100%.
        let corrupt = teumi_types::Usage {
            input_tokens: 10,
            output_tokens: 0,
            cached_input_tokens: 40,
        };
        assert_eq!(cache_hit_pct(&corrupt), Some(100.0));
    }

    fn done(name: &str, bytes: u64, is_error: bool) -> ToolActivity {
        ToolActivity::Done {
            call_id: None,
            name: name.to_string(),
            is_error,
            bytes: bytes as usize,
            output: None,
        }
    }

    #[test]
    fn groups_start_then_done_in_place() {
        let mut t = ActivityTracker::new();
        t.on_tool(&ToolActivity::Start {
            call_id: None,
            arguments: None,
            name: "read".into(),
        });
        t.on_tool(&ToolActivity::Start {
            call_id: None,
            arguments: None,
            name: "bash".into(),
        });
        t.on_tool(&done("read", 2150, false));
        assert_eq!(t.turn_tools.len(), 2);
        assert_eq!(t.turn_tools[0].summary(), "✓ read — 2.1 KB");
        assert_eq!(t.turn_tools[1].summary(), "● bash …");
        assert_eq!(
            t.live_strip(),
            Some(("● bash …".to_string(), 2)),
            "strip shows the latest event"
        );
    }

    #[test]
    fn done_without_start_is_still_shown() {
        let mut t = ActivityTracker::new();
        t.on_tool(&done("grep", 10, false));
        assert_eq!(t.turn_tools.len(), 1);
        assert!(t.turn_tools[0].done);
    }

    #[test]
    fn summary_line_counts_and_orders() {
        let mut t = ActivityTracker::new();
        for _ in 0..9 {
            t.on_tool(&ToolActivity::Start {
                call_id: None,
                arguments: None,
                name: "glob".into(),
            });
            t.on_tool(&done("glob", 1, false));
        }
        for _ in 0..8 {
            t.on_tool(&ToolActivity::Start {
                call_id: None,
                arguments: None,
                name: "read".into(),
            });
            t.on_tool(&done("read", 1, false));
        }
        let line = t.turn_summary_line().unwrap();
        assert_eq!(line, "⏺ 17 tools · glob ×9 · read ×8");
    }

    #[test]
    fn summary_line_singular_and_overflow() {
        let single = tool_summary_line(&[ToolEvent {
            name: "read".into(),
            bytes: Some(1),
            is_error: false,
            done: true,
            call_id: None,
            ..Default::default()
        }]);
        assert_eq!(single, "⏺ 1 tool · read");

        let mut events: Vec<ToolEvent> = (0..6)
            .map(|i| ToolEvent {
                name: format!("t{i}"),
                bytes: Some(1),
                is_error: false,
                done: true,
                call_id: None,
                ..Default::default()
            })
            .collect();
        events.push(ToolEvent {
            name: "t0".into(),
            bytes: Some(1),
            is_error: false,
            done: true,
            call_id: None,
            ..Default::default()
        });
        let line = tool_summary_line(&events);
        assert!(
            line.ends_with(" · …"),
            "more than 4 names appends an ellipsis"
        );
        assert!(line.starts_with("⏺ 7 tools · t0 ×2"));
    }

    #[test]
    fn swarm_rows_track_lifecycle() {
        let mut t = ActivityTracker::new();
        t.on_tool(&ToolActivity::SubagentStarted {
            id: "a1".into(),
            label: "explore".into(),
            agent: None,
            parent_id: None,
            task: None,
        });
        t.on_tool(&ToolActivity::SubagentProgress {
            id: "a1".into(),
            label: "explore".into(),
            turns: 2,
            tokens: 500,
            last_tool: Some("grep".into()),
            last_title: Some("limiter".into()),
            session_id: None,
        });
        assert_eq!(t.subagents[0].last_title.as_deref(), Some("limiter"));
        t.on_tool(&ToolActivity::SubagentFinished {
            id: "a1".into(),
            label: "explore".into(),
            tokens: 700,
            turns: 3,
            is_error: false,
            session_id: None,
        });
        assert_eq!(t.subagents.len(), 1);
        assert_eq!(t.subagents[0].done, Some(true));
        assert_eq!(t.subagents[0].tokens, 700);
        assert_eq!(t.subagents[0].turns, 3);
        let lines = t.take_swarm_summary();
        assert_eq!(lines.len(), 2, "header + one row");
        assert_eq!(lines[0], "⎇ 1 agent · 1 done · 700 tok");
        assert!(
            lines[1].starts_with("✓ explore · done · 3 turns · 700 tok"),
            "{}",
            lines[1]
        );
        assert!(t.take_swarm_summary().is_empty(), "cleared after commit");
        assert_eq!(t.past.len(), 1, "and still at hand");
        assert!(t.past[0].ms.is_some(), "how long it ran does not grow");
    }

    #[test]
    fn a_subagent_that_outlives_its_turn_stays_up_to_date() {
        let mut t = ActivityTracker::new();
        let start = |t: &mut ActivityTracker, id: String| {
            t.on_tool(&ToolActivity::SubagentStarted {
                id,
                label: "subtask".into(),
                agent: None,
                parent_id: None,
                task: None,
            })
        };
        start(&mut t, "long".into());
        for n in 0..PAST_AGENTS + 5 {
            start(&mut t, n.to_string());
            t.on_tool(&ToolActivity::SubagentFinished {
                id: n.to_string(),
                label: "subtask".into(),
                tokens: 1,
                turns: 1,
                is_error: false,
                session_id: None,
            });
        }
        t.keep_agents();
        assert!(t.subagents.is_empty());
        assert_eq!(t.past.len(), PAST_AGENTS);
        assert_eq!(t.past[0].id, "long", "one at work is never let go");
        assert_eq!(t.past[1].id, "6", "the oldest that ended went");
        t.on_tool(&ToolActivity::SubagentState {
            id: "long".into(),
            label: "subtask".into(),
            state: AgentState::Killed,
        });
        assert_eq!(t.past[0].effective_state(), AgentState::Killed);
    }

    #[test]
    fn swarm_rows_show_waiting_approval_and_killed_states() {
        let mut t = ActivityTracker::new();
        t.on_tool(&ToolActivity::SubagentStarted {
            id: "k1".into(),
            label: "delegate".into(),
            agent: None,
            parent_id: None,
            task: None,
        });
        t.on_tool(&ToolActivity::SubagentState {
            id: "k1".into(),
            label: "delegate".into(),
            state: AgentState::WaitingApproval,
        });
        assert!(t.subagents[0].summary().contains("] waiting approval "));
        t.on_tool(&ToolActivity::SubagentState {
            id: "k1".into(),
            label: "delegate".into(),
            state: AgentState::Running,
        });
        assert_eq!(t.subagents[0].state, AgentState::Running, "the ask settled");
        assert!(t.subagents[0].summary().contains("] running "));

        t.on_tool(&ToolActivity::SubagentState {
            id: "k1".into(),
            label: "delegate".into(),
            state: AgentState::Killed,
        });
        t.on_tool(&ToolActivity::SubagentFinished {
            id: "k1".into(),
            label: "delegate".into(),
            tokens: 1_050,
            turns: 1,
            is_error: true,
            session_id: None,
        });
        assert_eq!(t.subagents[0].state, AgentState::Killed, "a kill is sticky");
        assert!(t.subagents[0].summary().contains("] killed "));

        t.on_tool(&ToolActivity::SubagentStarted {
            id: "f1".into(),
            label: "persona".into(),
            agent: None,
            parent_id: None,
            task: None,
        });
        t.on_tool(&ToolActivity::SubagentFinished {
            id: "f1".into(),
            label: "persona".into(),
            tokens: 0,
            turns: 0,
            is_error: true,
            session_id: None,
        });
        assert!(t.subagents[1].summary().contains("] failed "));
    }

    #[test]
    fn background_settlement_is_not_a_row_change() {
        let mut t = ActivityTracker::new();
        t.on_tool(&ToolActivity::SubagentStarted {
            id: "b1".into(),
            label: "delegate".into(),
            agent: None,
            parent_id: None,
            task: None,
        });
        t.on_tool(&ToolActivity::BackgroundFinished {
            id: "b1".into(),
            label: "delegate".into(),
            ok: true,
            brief: "done".into(),
        });
        assert_eq!(t.subagents[0].done, None, "the push is not the finish");
        assert_eq!(t.subagents[0].state, AgentState::Running);
    }

    #[test]
    fn rows_from_older_peers_read_their_done_flag_and_shared_words_hold() {
        let row = SwarmRow {
            id: "o".into(),
            label: "explore".into(),
            turns: 2,
            tokens: 9,
            last_tool: None,
            done: Some(true),
            started_ms: None,
            state: AgentState::Running,
            ..SwarmRow::default()
        };
        assert!(row.summary().contains("] done "));
        let failed = SwarmRow {
            done: Some(false),
            ..row.clone()
        };
        assert!(failed.summary().contains("] failed "));
        assert_eq!(
            agent_state_word(AgentState::WaitingApproval),
            "waiting approval"
        );
        assert_eq!(
            agent_finished_text("delegate", true),
            "sub-agent delegate finished"
        );
        assert_eq!(
            agent_finished_text("persona", false),
            "sub-agent persona failed"
        );
    }

    fn fixture_events() -> Vec<SessionEvent> {
        let tool_call = ToolCall {
            id: "call-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        };
        let mut assistant = Message::assistant("looking at the file");
        assistant.tool_calls = vec![tool_call];
        vec![
            SessionEvent::Task {
                text: "read a.rs".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message: assistant,
            },
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome::ok("file contents here"),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("it says hi"),
            },
            SessionEvent::ModelSelected {
                model: "m1".into(),
                reason: "default".into(),
                action: None,
                context_tokens: None,
            },
            SessionEvent::Usage {
                model: "m1".into(),
                usage: Usage {
                    input_tokens: 100,
                    output_tokens: 10,
                    cached_input_tokens: 40,
                },
            },
            SessionEvent::TurnTrace {
                turn: 1,
                harness_version: "test".into(),
                provider: "mock".into(),
                model: "m1".into(),
                prompt_hash: None,
                latency_ms: None,
                cost_usd: None,
                usage: None,
                verifier: None,
                failure_label: None,
                tool_timings: Vec::new(),
            },
        ]
    }

    #[test]
    fn replay_builds_display_entries_from_a_log() {
        let entries = replay_idle(&fixture_events());
        let kinds: Vec<&str> = entries
            .iter()
            .map(|e| match e {
                TranscriptEntry::Task { .. } => "task",
                TranscriptEntry::User { .. } => "user",
                TranscriptEntry::Assistant { .. } => "assistant",
                TranscriptEntry::ToolSummary { .. } => "tools",
                TranscriptEntry::Swarm { .. } => "swarm",
                TranscriptEntry::Shell { .. } => "shell",
                TranscriptEntry::Model { .. } => "model",
                TranscriptEntry::Usage { .. } => "usage",
                TranscriptEntry::Compaction { .. } => "compaction",
                TranscriptEntry::GenerativeUi { .. } => "gen_ui",
                TranscriptEntry::Plan { .. } => "plan",
                TranscriptEntry::Review { .. } => "review",
                TranscriptEntry::Changes { .. } => "changes",
                TranscriptEntry::Note { .. } => "note",
                TranscriptEntry::Steered => "steered",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["task", "assistant", "tools", "assistant", "model", "usage"],
            "TurnTrace is skipped; tool results collapse into one summary"
        );
        match &entries[2] {
            TranscriptEntry::ToolSummary { line, events } => {
                assert_eq!(line, "⏺ 1 tool · read");
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].name, "read", "name recovered from tool_calls");
                assert_eq!(events[0].bytes, Some("file contents here".len() as u64));
            }
            other => panic!("expected tool summary, got {other:?}"),
        }
    }

    #[test]
    fn replay_survives_unresolved_call_ids() {
        let events = vec![SessionEvent::ToolResult {
            call_id: "ghost".into(),
            outcome: ToolOutcome::err("nope"),
        }];
        let entries = replay(&events);
        match &entries[0] {
            TranscriptEntry::ToolSummary { events, .. } => {
                assert_eq!(events[0].name, "tool");
                assert!(events[0].is_error);
            }
            other => panic!("expected tool summary, got {other:?}"),
        }
    }

    #[test]
    fn usage_totals_sums_usage_events() {
        let total = usage_totals(&fixture_events());
        assert_eq!(total.input_tokens, 100);
        assert_eq!(total.output_tokens, 10);
        assert_eq!(total.cached_input_tokens, 40);
    }

    #[test]
    fn view_types_roundtrip_json() {
        let entry = TranscriptEntry::ToolSummary {
            line: "⏺ 1 tool · read".into(),
            events: vec![ToolEvent {
                name: "read".into(),
                bytes: Some(10),
                is_error: false,
                done: true,
                call_id: None,
                ..Default::default()
            }],
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"kind\":\"tool_summary\""));
        let back: TranscriptEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back, entry);
    }

    #[test]
    fn approval_summary_leads_with_the_essential_argument() {
        // bash: the command itself, not a JSON wrapper around it.
        let s = approval_summary("bash", &json!({"command": "cargo test"}), 80);
        assert_eq!(s, "cargo test");
        // write / edit: the path.
        for tool in ["write", "edit"] {
            let s = approval_summary(tool, &json!({"path": "src/a.rs", "content": "x"}), 80);
            assert!(s.starts_with("src/a.rs"), "{tool}: {s}");
        }
        // Anything else: compact JSON of the whole call.
        let s = approval_summary("grep", &json!({"pattern": "todo"}), 80);
        assert_eq!(s, r#"{"pattern":"todo"}"#);
        // A bash call with no string command falls back to compact JSON.
        let s = approval_summary("bash", &json!({"cmd": 3}), 80);
        assert_eq!(s, r#"{"cmd":3}"#);
    }

    #[test]
    fn approval_summary_shows_what_a_replace_sweep_will_do() {
        let args = serde_json::json!({
            "pattern": "oldName", "replacement": "newName", "glob": "*.ts", "dry_run": true
        });
        assert_eq!(
            approval_summary("replace", &args, 200),
            "s/oldName/newName/ glob=*.ts (dry run)"
        );
    }

    #[test]
    fn approval_summary_marks_truncation_with_the_hidden_count() {
        let long = "x".repeat(100);
        let s = approval_summary("bash", &json!({ "command": long }), 20);
        assert_eq!(s, format!("{} [+80 chars]", "x".repeat(20)));
        // Exactly at the cap is not truncated: no marker.
        let fits = "y".repeat(20);
        assert_eq!(
            approval_summary("bash", &json!({ "command": fits.clone() }), 20),
            fits
        );
        // The marker counts chars, not bytes.
        let multi = "\u{e9}".repeat(30);
        let s = approval_summary("write", &json!({ "path": multi }), 10);
        assert!(s.ends_with(" [+20 chars]"), "{s}");
    }

    #[test]
    fn approval_summary_replaces_control_and_bidi_characters() {
        let s = approval_summary("bash", &json!({"command": "ls\u{1b}[2J\u{202e}rm"}), 80);
        assert_eq!(s, "ls?[2J?rm");
        assert!(!s.contains('\u{1b}') && !s.contains('\u{202e}'));
        let s = approval_summary("write", &json!({"path": "a\u{2066}b\nc"}), 80);
        assert_eq!(s, "a?b?c");
    }

    #[test]
    fn approval_max_is_the_one_shared_cap() {
        assert_eq!(APPROVAL_SUMMARY_MAX, 80);
    }

    #[test]
    fn sandbox_label_words_are_shared() {
        use teumi_types::SandboxPolicy;
        assert_eq!(sandbox_label(SandboxPolicy::Off), "off");
        assert_eq!(sandbox_label(SandboxPolicy::Seatbelt), "seatbelt");
        assert_eq!(sandbox_label(SandboxPolicy::Bubblewrap), "bwrap");
    }

    fn finding(
        severity: teumi_types::Severity,
        path: Option<&str>,
        line: Option<u32>,
        text: &str,
    ) -> teumi_types::Finding {
        teumi_types::Finding {
            severity,
            path: path.map(String::from),
            line,
            text: text.into(),
        }
    }

    #[test]
    fn review_summary_has_three_shapes() {
        use teumi_types::ReviewVerdict;
        assert_eq!(review_summary(ReviewVerdict::Pass, 0), "review: pass");
        assert_eq!(review_summary(ReviewVerdict::Skipped, 0), "review: skipped");
        assert_eq!(
            review_summary(ReviewVerdict::NeedsFix, 1),
            "review: needs fix - 1 finding"
        );
        assert_eq!(
            review_summary(ReviewVerdict::NeedsFix, 3),
            "review: needs fix - 3 findings"
        );
    }

    #[test]
    fn finding_line_omits_absent_location() {
        use teumi_types::Severity;
        assert_eq!(
            finding_line(&finding(
                Severity::P1,
                Some("src/a.rs"),
                Some(7),
                "off by one"
            )),
            "p1 src/a.rs:7 - off by one"
        );
        assert_eq!(
            finding_line(&finding(Severity::P2, Some("src/a.rs"), None, "no line")),
            "p2 src/a.rs - no line"
        );
        assert_eq!(
            finding_line(&finding(Severity::P0, None, None, "general concern")),
            "p0 - general concern"
        );
    }

    #[test]
    fn replay_folds_review_events_in_log_order() {
        use teumi_types::{ReviewVerdict, Severity};
        let events = vec![
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("done"),
            },
            SessionEvent::Review {
                verdict: ReviewVerdict::NeedsFix,
                findings: vec![finding(Severity::P1, Some("a.rs"), Some(2), "bad")],
                model: "rev".into(),
            },
            SessionEvent::Review {
                verdict: ReviewVerdict::Pass,
                findings: Vec::new(),
                model: "rev".into(),
            },
            SessionEvent::Review {
                verdict: ReviewVerdict::Skipped,
                findings: Vec::new(),
                model: "rev".into(),
            },
        ];
        let entries = replay(&events);
        let reviews: Vec<(&str, &str, Vec<String>)> = entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Review {
                    verdict,
                    summary,
                    findings,
                } => Some((
                    match verdict {
                        ReviewVerdict::Pass => "pass",
                        ReviewVerdict::NeedsFix => "needs_fix",
                        ReviewVerdict::Skipped => "skipped",
                    },
                    summary.as_str(),
                    findings.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            reviews,
            vec![
                (
                    "needs_fix",
                    "review: needs fix - 1 finding",
                    vec!["p1 a.rs:2 - bad".to_string()]
                ),
                ("pass", "review: pass", Vec::new()),
                ("skipped", "review: skipped", Vec::new()),
            ]
        );
        assert!(matches!(entries[0], TranscriptEntry::Assistant { .. }));
        assert_eq!(
            entries.len(),
            4,
            "one row per Review event after the message"
        );
    }
}

#[cfg(test)]
mod turn_meta_tests {
    use super::*;
    use teumi_types::Usage;

    fn selected(model: &str) -> SessionEvent {
        SessionEvent::ModelSelected {
            model: model.into(),
            reason: "default".into(),
            action: None,
            context_tokens: None,
        }
    }

    fn usage_of(model: &str, input: u64, output: u64, cached: u64) -> SessionEvent {
        SessionEvent::Usage {
            model: model.into(),
            usage: Usage {
                input_tokens: input,
                output_tokens: output,
                cached_input_tokens: cached,
            },
        }
    }

    fn trace(latency: u64, cost: f64) -> SessionEvent {
        SessionEvent::TurnTrace {
            turn: 1,
            harness_version: "t".into(),
            provider: "p".into(),
            model: "m".into(),
            prompt_hash: None,
            latency_ms: Some(latency),
            cost_usd: Some(cost),
            usage: None,
            verifier: None,
            failure_label: None,
            tool_timings: Vec::new(),
        }
    }

    fn stop() -> SessionEvent {
        SessionEvent::TurnTrace {
            turn: 2,
            harness_version: "t".into(),
            provider: String::new(),
            model: String::new(),
            prompt_hash: None,
            latency_ms: None,
            cost_usd: None,
            usage: None,
            verifier: None,
            failure_label: Some("end_turn".into()),
            tool_timings: Vec::new(),
        }
    }

    fn task(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn a_run_that_stopped_at_a_limit_says_so_and_a_finished_one_does_not() {
        let ended = |label: &str| {
            let mut last = stop();
            if let SessionEvent::TurnTrace {
                turn,
                failure_label,
                ..
            } = &mut last
            {
                (*turn, *failure_label) = (40, Some(label.into()));
            }
            replay_idle(&[task("do it"), last])
                .into_iter()
                .find_map(|entry| match entry {
                    TranscriptEntry::Note { text } => Some(text),
                    _ => None,
                })
        };
        assert_eq!(
            ended("max_turns").as_deref(),
            Some(
                "Stopped after 40 turns, the most one message gets. The work may not be done: \
                 write \"go on\" and it continues."
            )
        );
        assert!(ended("budget_exhausted").is_some_and(|note| note.contains("tokens")));
        assert_eq!(ended("stuck").as_deref(), Some(STUCK_NOTE));
        assert_eq!(ended("end_turn"), None);
        // This one is part of the answer already.
        assert_eq!(ended("spend_cap"), None);
    }

    #[test]
    fn a_turn_with_many_calls_gets_one_footer_and_one_model_row() {
        let events = vec![
            task("a"),
            selected("m1"),
            usage_of("m1", 100, 20, 50),
            trace(1000, 0.01),
            selected("m1"),
            usage_of("m1", 200, 30, 100),
            trace(2500, 0.02),
            stop(),
            task("b"),
            selected("m1"),
            usage_of("m1", 10, 5, 0),
            trace(500, 0.0),
            stop(),
        ];
        let entries = replay(&events);
        let kinds: Vec<&str> = entries
            .iter()
            .map(|e| match e {
                TranscriptEntry::Task { .. } => "task",
                TranscriptEntry::Model { .. } => "model",
                TranscriptEntry::Usage { .. } => "usage",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["task", "model", "usage", "task", "usage"],
            "{entries:?}"
        );
        let TranscriptEntry::Usage {
            usage,
            elapsed_ms,
            cost_usd,
            calls,
            ..
        } = &entries[2]
        else {
            panic!("usage row");
        };
        assert_eq!(usage.total(), 350);
        assert_eq!(*elapsed_ms, Some(3500));
        assert!((cost_usd.unwrap() - 0.03).abs() < 1e-9);
        assert_eq!(calls.len(), 2);
        // An unpriced turn carries no cost.
        let TranscriptEntry::Usage { cost_usd, .. } = &entries[4] else {
            panic!("usage row")
        };
        assert_eq!(*cost_usd, None);
    }

    #[test]
    fn a_model_change_shows_a_row_and_a_live_fold_agrees_with_the_replay() {
        let events = vec![
            task("a"),
            selected("m1"),
            usage_of("m1", 1, 1, 0),
            stop(),
            task("b"),
            selected("m2"),
            usage_of("m2", 1, 1, 0),
            stop(),
        ];
        let whole = replay(&events);
        let models: Vec<&str> = whole
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Model { model, .. } => Some(model.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(models, ["m1", "m2"]);
        let mut folder = ReplayFolder::new();
        let mut live = Vec::new();
        for event in &events {
            live.extend(folder.push(event).to_vec());
        }
        assert_eq!(live, whole);
    }

    #[test]
    fn a_log_cut_mid_run_holds_its_footer_until_the_run_ends() {
        let events = vec![task("a"), selected("m"), usage_of("m", 5, 5, 0)];
        assert!(!replay(&events)
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Usage { .. })));
        assert!(replay_idle(&events)
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Usage { .. })));
    }

    #[test]
    fn an_unfinished_turn_closes_on_the_next_task_or_finish_turn() {
        let mut folder = ReplayFolder::new();
        for event in [task("a"), selected("m"), usage_of("m", 5, 5, 0)] {
            folder.push(&event);
        }
        let landed = folder.finish_turn().to_vec();
        assert!(matches!(landed.as_slice(), [TranscriptEntry::Usage { .. }]));
        assert!(
            folder.finish_turn().is_empty(),
            "closing twice adds nothing"
        );
    }

    #[test]
    fn the_footer_and_the_call_rows_read_plainly() {
        let usage = Usage {
            input_tokens: 15_000,
            output_tokens: 4_000,
            cached_input_tokens: 8_250,
        };
        assert_eq!(
            turn_footer(&usage, Some(7300), Some(0.0812)),
            "7.3s \u{b7} 19k tok \u{b7} cache 55% \u{b7} $0.08 this turn"
        );
        assert_eq!(
            turn_footer(&usage, None, Some(0.0)),
            "19k tok \u{b7} cache 55% this turn"
        );
        assert_eq!(cost_label(0.001), "<$0.01");
        assert_eq!(cost_label(12.4), "$12");
        let calls = vec![TurnCall {
            model: "m".into(),
            usage,
            latency_ms: Some(2100),
            cost_usd: Some(0.05),
        }];
        assert_eq!(
            turn_call_rows(&calls),
            [
                "1 model call this turn",
                "    m \u{b7} 19k tok \u{b7} cache 55% \u{b7} 2.1s \u{b7} $0.05"
            ]
        );
    }
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[test]
    fn shell_rows_show_header_then_output_with_the_private_marker() {
        let lines = vec!["hello".to_string(), "exit code: 0".to_string()];
        assert_eq!(
            shell_rows("echo hello", &lines, false),
            vec!["$ echo hello", "hello", "exit code: 0"]
        );
        assert_eq!(
            shell_rows("echo hello", &lines, true),
            vec!["$ echo hello [private]", "hello", "exit code: 0"]
        );
        assert_eq!(shell_rows("true", &[], false), vec!["$ true"]);
    }

    #[test]
    fn replay_folds_a_handed_off_fact_into_one_note() {
        let events = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::HandedOff {
                to: None,
                at: teumi_types::Timestamp::now(),
                carrier_ref: "refs/heads/modron/handoff/x".into(),
            },
        ];
        let entries = replay(&events);
        assert_eq!(
            entries.last(),
            Some(&TranscriptEntry::Note {
                text: "session handed off to another host (refs/heads/modron/handoff/x)".into(),
            })
        );
        // Team stage notes replay as transcript notes, in log order, and
        // flush no tool rows of their own.
        let events = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Progress {
                text: "team plan: 2 item(s)".into(),
            },
            SessionEvent::Progress {
                text: "round 1 started: 2 item(s)".into(),
            },
        ];
        assert_eq!(
            replay(&events)[1..],
            [
                TranscriptEntry::Note {
                    text: "team plan: 2 item(s)".into(),
                },
                TranscriptEntry::Note {
                    text: "round 1 started: 2 item(s)".into(),
                },
            ]
        );
        assert_eq!(
            handoff_note(Some("laptop"), "r"),
            "session handed off to another host to laptop (r)"
        );
    }

    #[test]
    fn replay_turns_a_user_shell_event_into_a_shell_entry() {
        let events = vec![
            SessionEvent::UserShell {
                command: "ls".into(),
                output: "a.rs\nb.rs\n".into(),
                is_error: false,
                private: false,
            },
            SessionEvent::UserShell {
                command: "cat .env".into(),
                output: "SECRET=1".into(),
                is_error: true,
                private: true,
            },
        ];
        let entries = replay(&events);
        assert_eq!(
            entries,
            vec![
                TranscriptEntry::Shell {
                    command: "ls".into(),
                    lines: vec!["a.rs".into(), "b.rs".into()],
                    is_error: false,
                    private: false,
                },
                TranscriptEntry::Shell {
                    command: "cat .env".into(),
                    lines: vec!["SECRET=1".into()],
                    is_error: true,
                    private: true,
                },
            ]
        );
    }

    #[test]
    fn results_are_shown_as_the_calls_were_made_not_as_they_ended() {
        let mut asks = teumi_types::Message::assistant("");
        let call = |id: &str| teumi_types::ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": id}),
        };
        asks.tool_calls = ["c1", "c2", "c3"].map(call).to_vec();
        let mut events = vec![SessionEvent::Message {
            parent_id: None,
            message: asks,
        }];
        for id in ["c3", "c1", "c2"] {
            events.push(SessionEvent::ToolStarted { call_id: id.into() });
            events.push(SessionEvent::ToolResult {
                call_id: id.into(),
                outcome: teumi_types::ToolOutcome::ok("x"),
            });
        }
        let entries = replay(&events);
        let [TranscriptEntry::ToolSummary { events, .. }] = &entries[..] else {
            panic!("one group: {entries:?}");
        };
        let ids: Vec<_> = events.iter().filter_map(|e| e.call_id.as_deref()).collect();
        assert_eq!(ids, ["c1", "c2", "c3"]);
    }

    #[test]
    fn a_subtasks_answer_reads_as_one_and_side_costs_make_no_turn() {
        let said = |text: &str| SessionEvent::Message {
            parent_id: None,
            message: teumi_types::Message::user(text),
        };
        let used = |model: &str| SessionEvent::Usage {
            model: model.into(),
            usage: Usage::default(),
        };
        let entries = replay(&[
            used("btw (m)"),
            used("subtask (m)"),
            said("[subtask finished] add tests\n\nAdded two.\n\nBoth pass."),
        ]);
        assert!(
            matches!(&entries[..], [TranscriptEntry::User { text }, TranscriptEntry::Assistant { text: answer }]
                if text == "[subtask finished] add tests" && answer == "Added two.\n\nBoth pass."),
            "{entries:?}"
        );
    }

    #[test]
    fn old_task_encoded_shell_text_still_replays_as_a_task() {
        let text = "Shell command run by the user with `!` (not a model tool call):\n$ ls\nx";
        let entries = replay(&[SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }]);
        assert!(matches!(&entries[..], [TranscriptEntry::Task { .. }]));
    }

    #[test]
    fn a_background_command_that_wakes_the_session_is_not_the_users_words() {
        let text = format!("{} finished] Go on.", teumi_types::JOB_NOTICE_PREFIX);
        let entries = replay(&[SessionEvent::Task {
            text: text.clone(),
            attachments: Vec::new(),
        }]);
        assert!(matches!(&entries[..], [TranscriptEntry::User { text: t }] if *t == text));
    }
}

#[cfg(test)]
mod harness_note_tests {
    use super::*;

    fn msg(role: teumi_types::Role, text: &str) -> SessionEvent {
        SessionEvent::Message {
            parent_id: None,
            message: teumi_types::Message {
                role,
                content: text.into(),
                ..teumi_types::Message::user("")
            },
        }
    }

    #[test]
    fn the_plan_shown_to_the_model_is_no_row_of_its_own() {
        let entries = replay(&[
            msg(teumi_types::Role::Assistant, "Working."),
            msg(
                teumi_types::Role::User,
                "Current plan:\n[active] fix the limiter",
            ),
            msg(teumi_types::Role::User, "Phase: build (over)."),
        ]);
        assert!(
            matches!(&entries[..], [TranscriptEntry::Assistant { .. }]),
            "{entries:?}"
        );
    }

    #[test]
    fn a_one_line_reply_to_the_self_check_is_a_note_not_an_answer() {
        let entries = replay(&[
            msg(teumi_types::Role::Assistant, "Done: the CLI works."),
            msg(
                teumi_types::Role::User,
                "Before finishing: silently re-check.",
            ),
            msg(teumi_types::Role::Assistant, "All requirements verified."),
        ]);
        assert!(matches!(
            entries.last(),
            Some(TranscriptEntry::User { text }) if text == "self-check: All requirements verified."
        ));
        // The same for the spec check, also when it ran a script first.
        let mut script = teumi_types::Message::assistant("");
        script.tool_calls = vec![teumi_types::ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "python3 /tmp/spec.py"}),
        }];
        let entries = replay(&[
            msg(teumi_types::Role::Assistant, "Done: the CLI works."),
            msg(teumi_types::Role::User, "Spec check: list the rules."),
            SessionEvent::Message {
                parent_id: None,
                message: script,
            },
            msg(
                teumi_types::Role::Assistant,
                "spec checks: 3 rules, all pass",
            ),
        ]);
        assert!(matches!(
            entries.last(),
            Some(TranscriptEntry::User { text }) if text == "spec checks: 3 rules, all pass"
        ));
        // A multi-line reply (a mismatch was found) stays an answer.
        let entries = replay(&[
            msg(
                teumi_types::Role::User,
                "Before finishing: silently re-check.",
            ),
            msg(
                teumi_types::Role::Assistant,
                "Fixed the port.\nAlso the name.",
            ),
        ]);
        assert!(matches!(
            entries.last(),
            Some(TranscriptEntry::Assistant { .. })
        ));
    }

    #[test]
    fn the_self_check_nudge_becomes_one_short_note() {
        let nudge = "Before finishing: re-read the ORIGINAL task instruction and list every \
                     concrete requirement it names. Fix any mismatch you find, then finish.";
        assert_eq!(
            harness_note_rows(nudge),
            vec![format!(
                "{HARNESS_NOTE_MARK}self-check: re-reading the task before finishing"
            )]
        );
    }

    #[test]
    fn review_feedback_keeps_its_findings() {
        let text = "An independent review of your changes found these issues. Fix them, \
                    then finish; the review runs again:\n- P1 src/a.rs:3 - wrong port";
        assert_eq!(
            harness_note_rows(text),
            vec![
                format!("{HARNESS_NOTE_MARK}review found issues, the model is fixing them"),
                "  - P1 src/a.rs:3 - wrong port".to_string(),
            ]
        );
    }

    #[test]
    fn other_harness_text_shows_its_first_line_only() {
        let rows = harness_note_rows("Verification passed:\nall 12 tests ok");
        assert_eq!(
            rows,
            vec![format!("{HARNESS_NOTE_MARK}verification passed")]
        );
        let rows = harness_note_rows("something new\nsecond line");
        assert_eq!(rows, vec![format!("{HARNESS_NOTE_MARK}something new")]);
    }
}

#[cfg(test)]
mod tool_block_tests {
    use super::*;

    #[test]
    fn terminal_text_drops_what_a_terminal_would_act_on() {
        assert!(matches!(
            terminal_text("a b\nc"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            terminal_text("\tif x {\n\t\ty\r\n}"),
            "    if x {\n        y\n}"
        );
        assert_eq!(
            terminal_text("\u{1b}[1;31mred\u{1b}[0m \u{7}bell"),
            "red bell"
        );
        assert_eq!(
            terminal_text("\u{1b}]8;;https://x\u{1b}\\link\u{1b}]8;;\u{7}!"),
            "link!"
        );
        assert_eq!(terminal_text("cut \u{1b}[12\nnext"), "cut \nnext");
        assert_eq!(
            terminal_text("\u{26a0}\u{fe0f} kept"),
            "\u{26a0}\u{fe0f} kept"
        );
    }
    use serde_json::json;

    #[test]
    fn a_title_names_what_the_call_acted_on() {
        assert_eq!(
            tool_title("bash", &json!({"command": "cargo test -p teumi-view"})).as_deref(),
            Some("cargo test -p teumi-view")
        );
        assert_eq!(
            tool_title("bash", &json!({"command": "cd app\ncargo build"})).as_deref(),
            Some("cd app...")
        );
        assert_eq!(
            tool_title("read", &json!({"path": "src/lib.rs"})).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            tool_title("grep", &json!({"pattern": "fn main", "path": "crates"})).as_deref(),
            Some("fn main in crates")
        );
        assert_eq!(tool_title("plan", &json!({"items": []})), None);
        let long = "x".repeat(200);
        let title = tool_title("bash", &json!({ "command": long })).unwrap();
        assert_eq!(title.chars().count(), TOOL_TITLE_CHARS + 3);
    }

    #[test]
    fn a_bash_result_keeps_its_exit_code_apart_from_its_output() {
        let mut event = ToolEvent {
            name: "bash".into(),
            ..ToolEvent::default()
        };
        let body: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        fill_tool_output(&mut event, &format!("{body}\nexit code: 101"));
        assert_eq!(event.exit, Some(101));
        assert_eq!(event.output_lines, 20);
        assert_eq!(event.output.len(), TOOL_OUTPUT_KEEP);
        assert_eq!(event.output[0], "line 1");
    }

    #[test]
    fn a_bash_result_s_changed_files_become_change_rows() {
        let mut event = ToolEvent {
            name: "bash".into(),
            ..ToolEvent::default()
        };
        let section: String = (1..=6).map(|i| format!("- old {i}\n+ new {i}\n")).collect();
        fill_tool_output(
            &mut event,
            &format!("done\n{BASH_CHANGES_MARKER}\na.txt:1 (+6 -6)\n{section}exit code: 0"),
        );
        assert_eq!(event.exit, Some(0));
        assert_eq!(event.output, vec!["done"]);
        assert_eq!(event.output_lines, 1);
        assert_eq!(event.changes.len(), BASH_CHANGE_ROWS);
        assert_eq!(event.changes[0], "a.txt:1 (+6 -6)");
        assert_eq!(event.changes[1], "- old 1");
        assert_eq!(event.changes.last().unwrap(), "\u{2026} 6 more lines");
    }

    #[test]
    fn a_block_title_shows_the_command_exit_and_time() {
        let mut event = ToolEvent {
            name: "bash".into(),
            done: true,
            bytes: Some(10),
            title: Some("cargo test".into()),
            ms: Some(9_400),
            ..ToolEvent::default()
        };
        assert_eq!(
            tool_block_title(&event),
            "\u{2713} bash  cargo test \u{b7} 9.4s"
        );
        event.exit = Some(101);
        assert_eq!(
            tool_block_title(&event),
            "\u{2717} bash  cargo test \u{b7} exit 101 \u{b7} 9.4s"
        );
        let read = ToolEvent {
            name: "read".into(),
            done: true,
            bytes: Some(2150),
            ..ToolEvent::default()
        };
        assert_eq!(tool_block_title(&read), "\u{2713} read \u{2014} 2.1 KB");
        let live = ToolEvent {
            name: "grep".into(),
            ..ToolEvent::default()
        };
        assert_eq!(tool_block_title(&live), "\u{25cf} grep \u{2026}");
    }

    #[test]
    fn durations_read_in_plain_units() {
        assert_eq!(tool_duration(340), "340ms");
        assert_eq!(tool_duration(2_140), "2.1s");
        assert_eq!(tool_duration(65_000), "1m 05s");
    }

    #[test]
    fn replay_carries_the_title_and_output_into_the_summary() {
        let call = teumi_types::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
        };
        let mut message = teumi_types::Message::assistant("");
        message.tool_calls = vec![call];
        let log = vec![
            SessionEvent::Message {
                parent_id: None,
                message,
            },
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome: teumi_types::ToolOutcome {
                    content: "a.rs\nb.rs\nexit code: 0".into(),
                    is_error: false,
                    usage: None,
                    meta: None,
                    pictures: Vec::new(),
                },
            },
        ];
        let entries = replay(&log);
        let Some(TranscriptEntry::ToolSummary { events, .. }) = entries.last() else {
            panic!("no summary: {entries:?}");
        };
        assert_eq!(events[0].title.as_deref(), Some("ls"));
        assert_eq!(events[0].output, vec!["a.rs", "b.rs"]);
        assert_eq!(events[0].exit, Some(0));
    }
}

#[cfg(test)]
mod status_label_tests {
    use super::*;

    #[test]
    fn counts_are_singular_at_one() {
        assert_eq!(turns_label(0), "0 turns");
        assert_eq!(turns_label(1), "1 turn");
        assert_eq!(tools_label(12), "12 tools");
        assert_eq!(tools_label(1), "1 tool");
    }

    #[test]
    fn the_last_lines_of_a_command_are_what_it_printed() {
        let said = |lines: usize, note: &str| {
            let text: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
            let mut event = ToolEvent {
                name: "bash".into(),
                ..ToolEvent::default()
            };
            fill_tool_output(&mut event, &format!("{text}{note}\nexit code: 1"));
            last_output(&event).to_vec()
        };
        let note = "[teumi trimmed 6 of 9 lines of cargo build output; rerun with raw: true]";
        assert_eq!(said(2, note), ["line 1", "line 2"]);
        assert_eq!(said(40, note).last().unwrap(), "line 40");
        assert_eq!(said(40, "line 41").len(), TOOL_TAIL_KEEP);
    }
}
