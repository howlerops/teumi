//! The mobile view-model: one serde-friendly projection of a session that
//! a native shell (nsh TSX) or a future Swift/Kotlin bridge renders by
//! polling. All strings a screen shows are produced here, from the same
//! teumi-view primitives the TUI and desktop use — per the AGENTS.md
//! parity contract, no client formats anything locally.
//!
//! Folding rules (one defined effect per protocol event):
//! - `Snapshot` resets: `replay(snapshot.events)` replaces history, the
//!   live half seeds streaming buffers, the tool tracker, the pending
//!   approval, and cumulative usage.
//! - `Delta::Text` appends `streaming_text`; `Delta::Reasoning` appends
//!   `streaming_reasoning` only when `show_reasoning` is on (invariant 5:
//!   reasoning streams only when the user opted in). Buffers commit to
//!   history at `TurnDone` and clear (uncommitted) on abort/failure —
//!   TUI streaming parity.
//! - `Event` frames append committed rows by folding through
//!   [`teumi_view::ReplayFolder`] one push at a time (see `FoldState`).
//! - `Tool` frames feed [`teumi_view::ActivityTracker`] (the live strip).
//! - `ApprovalRequested` joins a FIFO queue; the view shows the front.
//!   `ApprovalResolved` removes its request id wherever it sits in the
//!   queue; answering removes the front. A `Snapshot` replaces the queue
//!   with the snapshot's own pending approval; a disconnect clears it.
//!   Config changes are label updates for future turns only.
//! - `Steered` queues a pending steer echo; the persisted `Task` event with
//!   the same text removes it; turn end and a Snapshot clear the rest.
//! - `QueueChanged` replaces the queue; `ContextChanged` sets the context
//!   gauge; `PlanProposed` opens the plan block (lines from
//!   `teumi_view::plan_lines`), `PlanDecided` clears it. A Snapshot sets
//!   the plan block from `LiveState.plan_pending`, with the newest plan of the log.
//! - `ConfigChanged` `phase` sets the phase label, `rules` replaces the
//!   rule list; a Snapshot sets all of them from `LiveState`.
//!
//! Usage accounting: cumulative usage grows from persisted `Usage` events
//! (`usage_totals` arithmetic) and resets to the snapshot's live value on
//! attach, so a reconnect never double-counts. `TurnDone` summaries do
//! not add usage (the server's `Usage` events already covered the turn).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use teumi_protocol::{
    AccountKind, AccountWire, ApprovalModeWire, ConfigPatch, ContextGaugeWire, Decision, LiveState,
    ModelWire, PendingApproval, PersonaWire, PlanDecision, RuleWire, SessionMetaWire, TaskFileStat,
    WireRunSummary,
};
use teumi_types::{Effort, Phase, PlanItem, Role, SessionEvent, ToolActivity, ToolCall, Usage};
use teumi_view::worksteps::{Turn, TurnEnd, Turns};
use teumi_view::{
    compact_tokens, replay, ActivityTracker, ReplayFolder, SwarmRow, ToolEvent, TranscriptEntry,
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Parity constants — the exact shared words (AGENTS.md UI/UX parity contract)
// ---------------------------------------------------------------------------

/// Feedback as it would be posted, and the issues that may say it already.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackView {
    pub title: String,
    pub body: String,
    pub matches: Vec<teumi_protocol::FeedbackMatch>,
    /// Teumi can post it; otherwise a pick opens the browser.
    pub can_post: bool,
    pub note: String,
}

/// How often a turn that a dead server cut off goes on by itself, in a row,
/// without a finished step; and how often in all since the user's message.
const GOES_ON_STUCK: usize = 2;
const GOES_ON_IN_ALL: usize = 5;

/// Whether the last turn went on so often that the user decides now. Counted
/// from the log, so it also holds when the app starts again in between.
fn went_on_enough(events: &[SessionEvent]) -> bool {
    let (mut stuck, mut in_all, mut answers, mut stepped) = (0, 0, 0, false);
    for event in events.iter().rev() {
        match event {
            // A second answer of the model: the calls of the first are done.
            SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
                answers += 1;
                stepped |= answers > 1;
            }
            SessionEvent::Task { text, .. } if text.starts_with(teumi_types::RETRY_PREFIX) => {
                in_all += 1;
                stuck += usize::from(!stepped);
                answers = 0;
            }
            SessionEvent::Task { .. } => break,
            _ => {}
        }
    }
    stuck >= GOES_ON_STUCK || in_all >= GOES_ON_IN_ALL
}

/// The settings changed in a session, in order. A change that sets nothing
/// a later one leaves alone is dropped; two that overlap in part are both
/// kept, because their order matters (a persona brings its own model).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigChanges {
    session: Option<Uuid>,
    patches: Vec<ConfigPatch>,
}

impl ConfigChanges {
    /// Records a change the server announced for `session`.
    pub fn record(&mut self, session: Option<Uuid>, patch: &ConfigPatch) {
        if self.session != session {
            *self = Self {
                session,
                patches: Vec::new(),
            };
        }
        let patch = ConfigPatch {
            // Facts about the project and the session, not settings.
            forget_command: None,
            remembered: None,
            secrets: None,
            serving: None,
            ..patch.clone()
        };
        let fields = Self::fields(&patch);
        if fields.is_empty() {
            return;
        }
        self.patches
            .retain(|old| !Self::fields(old).is_subset(&fields));
        self.patches.push(patch);
    }

    /// The changes of `session`; none when they are another session's.
    pub fn of(&self, session: Option<Uuid>) -> Vec<ConfigPatch> {
        if session.is_some() && self.session == session {
            self.patches.clone()
        } else {
            Vec::new()
        }
    }

    /// The settings a patch sets. Clearing the effort sets the effort.
    fn fields(patch: &ConfigPatch) -> std::collections::BTreeSet<String> {
        let Ok(serde_json::Value::Object(map)) = serde_json::to_value(patch) else {
            return Default::default();
        };
        map.into_iter()
            .map(|(name, _)| name.trim_start_matches("clear_").to_string())
            .collect()
    }
}

/// Decision labels for the approval sheet, in protocol order. The shared
/// words (AGENTS.md invariant 1, `allow once / allow all / allow <tool> for
/// session / deny`), same as the desktop's `decision_label`; the TUI's strip
/// adds key hints (`y = allow once · a = allow for this run · s = allow the
/// tool for the session · n/Esc = deny`) which are TUI presentation only —
/// keys differ per the divergence table. The tool-specific label of
/// `AllowTool` comes from [`allow_tool_label`].
pub const DECISION_LABELS: [(Decision, &str); 4] = [
    (Decision::AllowOnce, Decision::AllowOnce.label()),
    (Decision::AllowAll, Decision::AllowAll.label()),
    (Decision::AllowTool, Decision::AllowTool.label()),
    (Decision::Deny, Decision::Deny.label()),
];

/// The hint under a pending approval's options: any other text typed in the
/// composer denies the call and steers the model with it. Shared by both
/// targets.
pub const APPROVAL_STEER_HINT: &str = "type to deny and steer";

/// The per-tool session allow's label on an approval for `tool`:
/// `allow bash for session`.
pub fn allow_tool_label(tool: &str) -> String {
    format!("allow {tool} for session")
}

/// The line under a proposed plan's options: how to answer with a note.
/// The plan key decides only on an empty composer, so a note that begins
/// with its letter starts with a space (the note is sent trimmed).
pub const PLAN_NOTE_HINT: &str =
    "type a note and press enter to revise (start with a space if it begins with y)";

/// `  ... N more`: the closing row of a list cut to fit (the live todo
/// list, the terminal's plan block).
pub fn more_row(hidden: usize) -> String {
    format!("  \u{2026} {hidden} more")
}

/// What an approval of `call` can add to the project's remembered commands
/// (`have`), as an option; `None` when nothing. The label names every entry
/// that would run unasked from now on, except a whole command, which the
/// strip already shows.
fn allow_command_option(call: &ToolCall, have: &[String]) -> Option<DecisionOption> {
    if call.name != "bash" {
        return None;
    }
    let command = call.arguments.get("command")?.as_str()?;
    let entries = teumi_types::remember::offer(have, command)?;
    let (whole, named): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| teumi_types::remember::is_exact(entry));
    let mut names = named;
    match whole.len() {
        0 => {}
        1 if names.is_empty() => names.push("this exact command".into()),
        _ => names.push("the rest exactly".into()),
    }
    Some(DecisionOption {
        decision: Decision::AllowCommand,
        label: teumi_view::sanitize_display(&format!(
            "always allow {} in this project",
            names.join(", ")
        )),
    })
}

/// The plan decision labels for the plan decision block, in protocol
/// order. Shared words for every client (the plan block is the approval
/// surface's sibling: `approve` flips to build, `revise` plans again).
pub const PLAN_DECISION_LABELS: [(PlanDecision, &str); 2] = [
    (PlanDecision::Approve, "approve"),
    (PlanDecision::Revise, "revise"),
];

pub const PLAN_DROPPED_NOTE: &str = "stopped planning: your next message starts work right away";

/// What an answer to a proposed plan does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanStep {
    /// Start working, in this approval mode when it is another than now.
    Approve(Option<ApprovalModeWire>),
    /// Plan again, with what the user types.
    Revise,
    /// Leave the plan phase and start nothing.
    Stop,
}

/// The answers under a proposed plan, the first one for the usual yes. A yes
/// says how it works from then on: the status line shows only `plans first`
/// until the plan is decided.
pub fn plan_answers(mode: Option<ApprovalModeWire>) -> [(&'static str, PlanStep); 4] {
    use ApprovalModeWire::{ApproveAll, Ask, Deny};
    let asks = |mode| {
        (
            "Yes, and ask before edits and commands",
            PlanStep::Approve(mode),
        )
    };
    let alone = |mode| ("Yes, and work without asking", PlanStep::Approve(mode));
    let (first, second) = match mode.unwrap_or(Ask) {
        ApproveAll => (alone(None), asks(Some(Ask))),
        Ask => (asks(None), alone(Some(ApproveAll))),
        // It could carry nothing out.
        Deny => (asks(Some(Ask)), alone(Some(ApproveAll))),
    };
    [
        first,
        second,
        ("No, plan it again", PlanStep::Revise),
        ("No, stop planning", PlanStep::Stop),
    ]
}

/// The reasoning-effort label for the status line (`effort high`): empty
/// when unset, so the shell shows nothing for the provider default.
pub fn effort_label(effort: Option<Effort>) -> String {
    effort.map(|e| e.label().to_string()).unwrap_or_default()
}

/// The run-phase label for the status line and settings (`plan` / `build`).
pub fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Plan => "plan",
        Phase::Build => "build",
    }
}

/// The status text while a turn runs (the old TUI's input box title
/// "working (esc to interrupt)", crates/modron-tui/src/lib.rs:3771).
pub const RUNNING_HINT: &str = "esc to interrupt";

/// The running spinner frames: the old TUI's calculus spinner
/// (crates/modron-tui/src/lib.rs:904, SPINNER_WORKING: partial, nabla,
/// delta, nabla). Escapes keep the source ASCII.
pub const SPINNER_FRAMES: [&str; 4] = ["\u{2202}", "\u{2207}", "\u{2206}", "\u{2207}"];

/// Clock ticks each idle hint holds before the next one shows (the old TUI
/// rotated on `spinner_tick / 8`, crates/modron-tui/src/lib.rs:3832).
pub const IDLE_HINT_TICKS: u64 = 8;

/// The idle hints, shown in the empty composer and rotated (the old TUI's
/// HINTS, crates/modron-tui/src/lib.rs:3821-3830; same words).
pub const IDLE_HINTS: [&str; 8] = [
    "type a task (or / for commands)\u{2026}",
    "try /model \u{2014} switch models mid-session",
    "try /auth \u{2014} sign in or reuse existing logins",
    "try @file \u{2014} attach a file to the task",
    "try !command \u{2014} run shell passthrough",
    "try /tasks \u{2014} check background subagents",
    "try /fork \u{2014} branch the session to explore",
    "try ctrl+t \u{2014} expand the tool activity panel",
];

/// The spinner frame for a clock tick.
pub fn spinner_frame(tick: u64) -> &'static str {
    SPINNER_FRAMES[(tick % SPINNER_FRAMES.len() as u64) as usize]
}

/// The idle hint for a clock tick.
pub fn idle_hint(tick: u64) -> &'static str {
    IDLE_HINTS[((tick / IDLE_HINT_TICKS) % IDLE_HINTS.len() as u64) as usize]
}

/// The welcome banner's tagline (the old TUI's banner, crates/modron-tui/src/run.rs:541-575).
pub const WELCOME_TAGLINE: &str = "a token-efficient Rust coding agent";

/// The welcome banner's key hints. The app's keys: Shift+Enter adds a line
/// and Alt+Enter queues (the old banner said alt+enter newline).
pub const WELCOME_KEYS: &str =
    "enter send \u{b7} shift+enter newline \u{b7} pgup/pgdn scroll \u{b7} esc interrupt";

/// The welcome's first-run row: where to set the look and find the keys.
/// The terminal shows it until a theme is saved.
pub const WELCOME_FIRST_RUN: &str =
    "new here? /theme picks a look (dark, light or system) \u{b7} /help lists every key and command";

/// The welcome banner rows for a blank session: the app name and version,
/// the tagline, and the model with the key hints. The app passes its own
/// version.
pub fn welcome_lines(model: &str, version: &str) -> Vec<String> {
    welcome_lines_in(model, version, None)
}

/// [`welcome_lines`] with the folder the session runs in, as its own row
/// under the model (`in ~/code/teumi`). Before the first snapshot names a
/// model the model part is left out, so the row never reads `model  ·`.
pub fn welcome_lines_in(model: &str, version: &str, folder: Option<&str>) -> Vec<String> {
    let keys = if model.trim().is_empty() {
        format!("  {WELCOME_KEYS}")
    } else {
        format!("  {}  \u{b7}  {WELCOME_KEYS}", welcome_model_line(model))
    };
    let mut lines = vec![
        String::new(),
        welcome_title(version),
        format!("  {WELCOME_TAGLINE}"),
        String::new(),
        keys,
    ];
    if let Some(folder) = folder.filter(|f| !f.trim().is_empty()) {
        lines.push(format!("  in {folder}"));
    }
    lines.push(String::new());
    lines
}

/// A folder for display: the home directory shown as `~`.
pub fn display_folder(path: &str, home: Option<&str>) -> String {
    match home.filter(|h| !h.is_empty() && *h != "/") {
        Some(home) if path == home => "~".to_string(),
        Some(home) => match path.strip_prefix(home) {
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => path.to_string(),
        },
        None => path.to_string(),
    }
}

/// The last part of the current session's folder (`teumi` for
/// `/home/me/src/teumi`), from its row in the session list; `None` before
/// the list arrives or for a session the server reports no folder for.
pub fn session_folder_name(vm: &SessionViewModel) -> Option<String> {
    let id = vm.session_id?;
    let dir = vm
        .sessions
        .iter()
        .find(|m| m.id == id)?
        .working_dir
        .as_deref()?;
    let trimmed = dir.trim_end_matches(['/', '\\']);
    let name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    (!name.is_empty()).then(|| name.to_string())
}

/// The welcome's title (the app name and version), shared by the terminal's
/// banner and the web's welcome state.
pub fn welcome_title(version: &str) -> String {
    format!("\u{2726} teumi v{version}")
}

/// The model's name while the router picks one for each turn: no single
/// name would be true for the next one.
pub const MODEL_AUTO_NAME: &str = "auto";
/// The same on the status line, where no label stands beside it.
pub const MODEL_AUTO_LABEL: &str = "auto model";

/// The welcome's model line (the model's name, the shared word `model`).
pub fn welcome_model_line(model: &str) -> String {
    format!("model {model}")
}

/// The theme names the app offers (`/theme`, the Settings theme row and the
/// picker). The Oculus palette ships dark and light; "system" follows the
/// terminal's or browser's appearance. Custom themes from the old TUI
/// (crates/modron-tui/src/theme.rs) are not carried over.
pub const THEME_DARK_NAME: &str = "oculus dark";
pub const THEME_LIGHT_NAME: &str = "oculus light";
pub const THEME_SYSTEM_NAME: &str = "system";

/// The percentage at which the context gauge warns: the old TUI's compaction
/// trigger (crates/modron-tui/src/lib.rs, `status_spans`: `pct >= 80`).
pub const CONTEXT_WARNING_PCT: u64 = 80;

/// The marker the gauge appends to its percentage once it reaches
/// [`CONTEXT_WARNING_PCT`] (`ctx 85%!`), the old status line's `!`
/// (crates/modron-tui/src/lib.rs, `status_spans`). Shown on every client's
/// status line and `/context` note for as long as the gauge stays there.
pub const CONTEXT_WARNING_MARK: &str = "!";

/// The context meter label (`ctx 41% (74k/180k)`). Empty when the gauge
/// is absent or its window is zero (no meaningful percentage), so the
/// shell hides the meter. At or above the warning percentage the marker
/// follows the percentage (`ctx 85%! (153k/180k)`).
pub fn context_label(gauge: Option<ContextGaugeWire>) -> String {
    match gauge {
        Some(ContextGaugeWire { used, window }) if window > 0 => {
            // Rounded percentage, computed in integers.
            let pct = used.saturating_mul(100).saturating_add(window / 2) / window;
            let mark = if pct >= CONTEXT_WARNING_PCT {
                CONTEXT_WARNING_MARK
            } else {
                ""
            };
            format!(
                "ctx {pct}%{mark} ({}/{})",
                compact_tokens(used),
                compact_tokens(window)
            )
        }
        _ => String::new(),
    }
}

/// The status line's word while autocompaction is off.
pub const AUTO_COMPACT_OFF_LABEL: &str = "auto-compact off";

/// The status-line part while the agent has the user's screen.
pub const SCREEN_LABEL: &str = "using your screen";

/// The status-line part while `bash` output trimming is off (`/trim off`).
pub const TRIM_OFF_LABEL: &str = "output trim off";

/// Adds the `/trim` setting to the `/context` compaction line once the
/// server has reported it: `... · output trim on`.
pub fn with_trim_note(note: String, trim_output: Option<bool>) -> String {
    let Some(on) = trim_output else {
        return note;
    };
    let part = if on { "output trim on" } else { TRIM_OFF_LABEL };
    if note.is_empty() {
        part.to_string()
    } else {
        format!("{note} \u{b7} {part}")
    }
}

/// The `/context` line on compaction: the cap, then either
/// `auto-compact off` or where autocompaction fires and how many tokens are
/// left before it (`limit 180k · auto-compact at 80% (144k), 70k to go`).
/// The trigger is a fraction of the meter's window (the model's window
/// when smaller than the cap), or of the cap before the meter is known.
/// Empty until the server reports its settings.
pub fn compaction_note(
    gauge: Option<ContextGaugeWire>,
    limit: Option<u64>,
    auto_compact: Option<bool>,
    threshold: Option<f64>,
) -> String {
    let Some(limit) = limit else {
        return String::new();
    };
    let mut note = format!("limit {}", compact_tokens(limit));
    match (auto_compact, threshold) {
        (Some(false), _) => note.push_str(&format!(" \u{b7} {AUTO_COMPACT_OFF_LABEL}")),
        (_, Some(frac)) => {
            let window = gauge.map(|g| g.window).filter(|w| *w > 0).unwrap_or(limit);
            let at = (window as f64 * frac).round() as u64;
            let pct = (frac * 100.0).round() as u64;
            note.push_str(&format!(
                " \u{b7} auto-compact at {pct}% ({})",
                compact_tokens(at)
            ));
            if let Some(gauge) = gauge {
                let left = at.saturating_sub(gauge.used);
                if left == 0 {
                    note.push_str(", before the next turn");
                } else {
                    note.push_str(&format!(", {} to go", compact_tokens(left)));
                }
            }
        }
        _ => {}
    }
    note
}

/// The longest goal the status area shows, in characters (cut with `short`).
pub const GOAL_MAX_CHARS: usize = 60;

/// The standing goal for the status area (`[goal: ship it]`, the old TUI's
/// dim row). Empty when no goal is set, so the shell hides the row.
pub fn goal_label(goal: &str) -> String {
    let goal = goal.trim();
    if goal.is_empty() {
        String::new()
    } else {
        format!("[goal: {}]", teumi_view::short(goal, GOAL_MAX_CHARS))
    }
}

/// The `/context` note: the context gauge (`ctx 41% (74k/180k)`, empty when
/// unknown), the session's cumulative tokens and cache hit rate, worded as
/// the status line words them.
pub fn context_note(
    context: &str,
    tokens: u64,
    cache_pct: Option<f64>,
    compaction: &str,
) -> String {
    let gauge = if context.is_empty() {
        "ctx window unknown"
    } else {
        context
    };
    let mut note = format!("context: {gauge} \u{b7} {tokens} tok");
    if let Some(pct) = cache_pct {
        note.push_str(&format!(" \u{b7} cache {pct:.0}%"));
    }
    if !compaction.is_empty() {
        note.push_str(&format!(" \u{b7} {compaction}"));
    }
    note
}

/// The approval mode label for the status line (`ask`/`yolo`/`deny`,
/// default `ask`), delegating to the shared protocol label.
pub fn approval_mode_label(mode: Option<ApprovalModeWire>) -> &'static str {
    mode.unwrap_or(ApprovalModeWire::Ask).label()
}

/// The sandbox label for the settings views (`off` / `seatbelt` /
/// `bwrap`), delegating to the shared teumi-view label.
pub fn sandbox_label(policy: teumi_types::SandboxPolicy) -> &'static str {
    teumi_view::sandbox_label(policy)
}

/// Connection-state words for the mobile header.
pub fn connection_label(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connected => "connected",
        ConnectionState::Connecting => "connecting",
        ConnectionState::Disconnected => "disconnected",
    }
}

/// The word while the app's driver is retrying a dropped link. The core does
/// not reconnect on its own (a drop leaves `Disconnected`); the driver does,
/// on a backoff, and says so through `reconnecting`. Both targets show this
/// word from the snapshot's `connection_label`.
pub const RECONNECTING_LABEL: &str = "reconnecting";
/// The banner's button while the driver retries: try the link now, not at
/// the next backoff step.
pub const RETRY_NOW_LABEL: &str = "retry now";

/// The connection word for a snapshot: `reconnecting` while the driver is
/// retrying and the link is not up, else the core's word.
pub fn retrying_label(state: &ConnectionState, reconnecting: bool) -> &'static str {
    if reconnecting && *state != ConnectionState::Connected {
        RECONNECTING_LABEL
    } else {
        connection_label(state)
    }
}

// ---------------------------------------------------------------------------
// Sessions and settings copy (the NSH app's screens and any later shell)
// ---------------------------------------------------------------------------

/// Navigation and screen words.
pub const SESSIONS_LABEL: &str = "sessions";
pub const SETTINGS_LABEL: &str = "settings";
pub const NEW_SESSION_LABEL: &str = "new session";
pub const SESSIONS_EMPTY_LABEL: &str = "no sessions yet";
pub const SESSIONS_NO_MATCH_LABEL: &str = "no sessions match";
pub const FILTER_LABEL: &str = "filter";
/// The chat bar's title (the app's name), the send control's word and the
/// session id's word in the bar's details row (web, UX-2).
pub const CHAT_TITLE_LABEL: &str = "teumi";
pub const SEND_LABEL: &str = "send";
pub const SESSION_DETAIL_LABEL: &str = "session";
/// The running/idle words, for a session row and the status surface.
pub const RUNNING_LABEL: &str = "running";
pub const IDLE_LABEL: &str = "idle";
/// The word on a pinned session's row.
pub const PINNED_LABEL: &str = "pinned";
/// The pin control on a session row, by whether the session is pinned.
pub const PIN_LABEL: &str = "pin";
pub const UNPIN_LABEL: &str = "unpin";
/// Lineage words on a forked session's row (Program V4): "forked from
/// <short id> at turn <n>". Shared by the app targets and `teumi sessions`.
pub const FORKED_FROM_LABEL: &str = "forked from";
pub const FORK_AT_TURN_LABEL: &str = "at turn";
/// Settings row labels, in screen order.
pub const SETTING_MODEL_LABEL: &str = "model";
pub const SETTING_PROVIDER_LABEL: &str = "provider";
pub const SETTING_APPROVAL_LABEL: &str = "approval mode";
pub const SETTING_PHASE_LABEL: &str = "phase";
pub const SETTING_EFFORT_LABEL: &str = "effort";
pub const SETTING_SANDBOX_LABEL: &str = "sandbox";
pub const SETTING_CONTEXT_LABEL: &str = "context";
pub const SETTING_RULES_LABEL: &str = "rules";
pub const SETTING_COMPACT_LABEL: &str = "compact";
/// Shown as the value of an unset effort, and of an empty rule list.
pub const EFFORT_UNSET_LABEL: &str = "unset";
/// The settings rows of the four model roles (H7c), in protocol order, and
/// the value of a role no model is named for (the router picks).
pub const ROLE_PLAN_LABEL: &str = "plan model";
pub const ROLE_SUBAGENT_LABEL: &str = "subagent model";
pub const ROLE_CRITIC_LABEL: &str = "critic model";
pub const ROLE_SUMMARY_LABEL: &str = "summary model";
pub const ROLE_UNSET_LABEL: &str = "router";

/// The four model roles as (label, model id) rows, unset ones as
/// [`ROLE_UNSET_LABEL`] (the settings list, every client).
pub fn model_role_rows(roles: &teumi_types::ModelRoles) -> Vec<(String, String)> {
    [
        (ROLE_PLAN_LABEL, &roles.plan),
        (ROLE_SUBAGENT_LABEL, &roles.subagent),
        (ROLE_CRITIC_LABEL, &roles.critic),
        (ROLE_SUMMARY_LABEL, &roles.summary),
    ]
    .into_iter()
    .map(|(label, model)| {
        let value = model
            .clone()
            .unwrap_or_else(|| ROLE_UNSET_LABEL.to_string());
        (label.to_string(), value)
    })
    .collect()
}

/// The form controls of the list screens (web buttons; the terminal names
/// the keys in its form hint).
pub const FORM_SAVE_LABEL: &str = "save";
pub const FORM_CANCEL_LABEL: &str = "cancel";

/// The note after an image is staged (`label` is its chip text).
pub fn attached_note(label: &str) -> String {
    format!("attached {label} (goes with your next message)")
}
/// Shown when a staged image is removed.
pub const ATTACH_REMOVED_NOTE: &str = "image removed";
/// Ctrl+V notes: nothing on the clipboard, and (web, which cannot read it)
/// where a text paste goes instead.
pub const CLIPBOARD_EMPTY_NOTE: &str = "clipboard is empty";
pub const CLIPBOARD_TEXT_NOTE: &str =
    "clipboard has text, not an image: paste it with the terminal";
pub const RULES_NONE_LABEL: &str = "none";
/// Settings rows added with the pickers and the removable lists.
pub const SETTING_THEME_LABEL: &str = "theme";
pub const SETTING_AGENT_LABEL: &str = "agent";
pub const SETTING_ALLOW_LABEL: &str = "allow";
pub const SETTING_DENY_LABEL: &str = "deny";
pub const SETTING_SECRETS_LABEL: &str = "secrets";
/// What the masked field for a secret's value says.
pub const SECRET_VALUE_HINT: &str = "commands get this value, the agent never sees it";
pub const SECRET_VALUE_PLACEHOLDER: &str = "paste the value";
/// The answer to `/secret NAME value`.
pub const SECRET_INLINE_NOTE: &str =
    "type only the name: /secret NAME opens a field that hides the value";
pub const SETTING_REMEMBERED_LABEL: &str = "allowed commands";
/// The picker row shown when the server lists no personas (the shared word
/// for an empty list, as the rules row uses).
pub const PICKER_NONE_LABEL: &str = "none";
/// The agent picker's first row: it clears the persona (`set_config` with an
/// empty name), back to the default prompt. Marked current when no persona is
/// set.
pub const PERSONA_CLEAR_LABEL: &str = "no persona";
/// The style picker's first row, and the name that means "no style".
pub const STYLE_DEFAULT: &str = "default";
const STYLE_DEFAULT_SUMMARY: &str = "Teumi's own way of answering.";
/// The titles of the `/style` and `/skills` pickers.
pub const STYLE_TITLE: &str = "output style";
pub const SKILLS_TITLE: &str = "skills";
pub const SYNC_TITLE: &str = "from your other coding agents";
pub const SYNC_ALL_LABEL: &str = "Bring in all that is new";
const SYNC_HINT: &str =
    "Nothing is copied: a change over there counts here too, and keys stay where they are.";
const SYNC_NONE: &str = "No other coding agent has anything here.";
const SYNC_LOOKING: &str = "Looking at your other coding agents...";
pub(crate) const SYNC_WORKING: &str = "On it...";
/// The running label and status part of a held session (`/pause`).
pub const PAUSED_LABEL: &str = "paused";
/// Above the side conversation (`/btw`).
pub const SIDE_TITLE: &str = "side question \u{b7} not part of the conversation";
/// Under a side question that waits for its answer.
pub const SIDE_WAITING: &str = "thinking...";
/// The control that closes the side conversation.
pub const SIDE_CLOSE_LABEL: &str = "back to the conversation";
/// The refusal of a second question before the first is answered.
pub const SIDE_BUSY: &str = "the last question still waits for its answer";
/// The titles of the two `/rewind` pickers.
pub const REWIND_TITLE: &str = "rewind to before";
pub const REWIND_WHAT_TITLE: &str = "what goes back";
/// The line above the `/rewind` rows.
const REWIND_HINT: &str =
    "Newest first. A rewind can be undone: what you leave stays in this list.";
const REWIND_EMPTY: &str = "nothing to go back to yet";
/// The rows of the second picker, after the first one's row was picked.
pub const REWIND_BOTH_LABEL: &str = "conversation and files";
pub const REWIND_TALK_LABEL: &str = "conversation only, keep the files as they are";
pub const REWIND_FILES_LABEL: &str = "files only, keep the conversation";
/// What Enter does in `/skills` (the picker's note, after the totals).
const SKILLS_HINT: &str =
    "Enter hides one from the model or shows it again; /name runs it either way.";
/// Appended to a skill whose own file keeps it from the model.
const SKILL_FILE_HIDDEN: &str = "for you only, says its file";
/// The web control that removes the row it sits on.
pub const REMOVE_LABEL: &str = "remove";

/// The inline confirmation before a settings row is removed. `line` is the
/// row's shared text (`rules: allow read`, `allow: bash`).
pub fn remove_confirm_text(line: &str) -> String {
    format!("remove {line}? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The permission rules without the one at `index`, as the wire rules a
/// `ConfigPatch.rules` takes (it replaces the whole set). Each snapshot line
/// is `effect spec`: the first space splits the two. None when `index` is not
/// a row.
pub fn rules_without(lines: &[String], index: usize) -> Option<Vec<RuleWire>> {
    if index >= lines.len() {
        return None;
    }
    Some(
        lines
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, line)| {
                let (effect, spec) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                RuleWire {
                    effect: effect.to_string(),
                    spec: spec.to_string(),
                }
            })
            .collect(),
    )
}

/// A tool allow or deny list without the exact entry `tool`, in its order.
pub fn tools_without(list: &[String], tool: &str) -> Vec<String> {
    list.iter()
        .filter(|entry| entry.as_str() != tool)
        .cloned()
        .collect()
}

// Packet C3f: the shared words of the slash commands, help, the model
// picker, confirmations and the sub-agent screen. Every client shows these.

/// Shown for a slash command the table does not know.
pub const SLASH_UNKNOWN_LABEL: &str = "unknown command - try /help";
/// The popup's about line for a project command or a skill with no
/// description of its own.
pub const PROJECT_COMMAND_ABOUT: &str = "project command";
/// Shown for `/remote-control` with no bridge URL; the usage follows.
pub const SLASH_NEEDS_ARG_PREFIX: &str = "use ";
/// The title of the help screen and its two section headings.
pub const HELP_TITLE: &str = "help";
pub const HELP_KEYS_HEADING: &str = "keys";
pub const HELP_COMMANDS_HEADING: &str = "slash commands";
/// The model picker: row roles and the empty state.
pub const MODELS_EMPTY_LABEL: &str = "no models listed yet";
pub const MODEL_ROLE_CURRENT: &str = "current";
pub const MODEL_ROLE_CHEAP: &str = "recommended cheap";
pub const MODEL_ROLE_STRONG: &str = "recommended strong";
pub const MODEL_ROLE_FALLBACK: &str = "fallback";
/// Confirmation answers (the inline `y / n` line).
pub const CONFIRM_YES_LABEL: &str = "y";
pub const CONFIRM_NO_LABEL: &str = "n";
/// The sub-agent screen: its controls and states.
pub const AGENT_KILL_LABEL: &str = "kill";
/// Opens an ended sub-agent's own session (its full transcript).
pub const AGENT_OPEN_LABEL: &str = "open transcript";
pub const AGENT_STEER_PLACEHOLDER: &str = "steer this agent";
pub const AGENT_ENDED_LABEL: &str = "ended";
pub const AGENT_NONE_LABEL: &str = "no agent";
/// Shown when a session call runs with no session attached.
pub const NO_SESSION_LABEL: &str = "nothing here yet: send a message first";
/// The sessions screen's delete control (Packet C3f).
pub const DELETE_LABEL: &str = "delete";

/// The app's own server, in the connection line (`started by teumi-app`).
pub const OWN_SERVER_NOTE: &str = "started by teumi-app";
/// Owner sign-in and the portal's session list (Packet C4g).
pub const SIGN_IN_LABEL: &str = "sign in";
pub const SIGN_OUT_LABEL: &str = "sign out";
pub const SIGN_IN_PLACEHOLDER: &str = "owner token";
/// The sign-in screen's one explanatory line (web): where the token comes from.
pub const SIGN_IN_HINT: &str = "the owner token is the OWNER_TOKEN set on the bridge.";
/// The web header's back control (the same action as Esc).
pub const BACK_LABEL: &str = "back";
pub const WRONG_TOKEN_LABEL: &str = "wrong token";
pub const TOO_MANY_ATTEMPTS_LABEL: &str = "too many attempts";
pub const SIGN_IN_FAILED_LABEL: &str = "sign-in failed";
pub const REFRESH_LABEL: &str = "refresh";
pub const ONLINE_LABEL: &str = "online";
pub const OFFLINE_LABEL: &str = "offline";
pub const UNTITLED_LABEL: &str = "untitled";
/// Invite links for the connected session (owner only).
pub const SHARE_LABEL: &str = "share";
pub const VIEWER_LABEL: &str = "viewer";
pub const APPROVER_LABEL: &str = "approver";
pub const COPY_LABEL: &str = "copy";
pub const COPIED_LABEL: &str = "copied";
pub const REVOKE_LABEL: &str = "revoke";
pub const NO_INVITES_LABEL: &str = "no invites";

// Web push (the Settings row of the web host; the terminal never shows it).
pub const PUSH_LABEL: &str = "notify this device";
pub const PUSH_ON_LABEL: &str = "on";
pub const PUSH_OFF_LABEL: &str = "off";
pub const PUSH_UNAVAILABLE_LABEL: &str = "unavailable";
pub const PUSH_HOME_SCREEN_HINT: &str = "on iPhone, add this page to the Home Screen first";
pub const PUSH_BLOCKED_LABEL: &str = "notifications are blocked for this site";
pub const PUSH_NOT_ALLOWED_LABEL: &str = "notifications were not allowed";
pub const PUSH_FAILED_LABEL: &str = "could not change notifications";

/// Parity D2: the credentials screen (`/auth`, and the Settings auth row).
/// The row label and the first-run hint are the old TUI's words
/// (crates/modron-tui/src/lib.rs, the auth manager and the idle hints).
pub const SETTING_AUTH_LABEL: &str = "auth";
pub const AUTH_TITLE_LABEL: &str = "auth";
/// The provider status the core reports for a provider with no credentials
/// (crates/teumi-protocol AuthProviderWire.status).
pub const AUTH_NOT_CONFIGURED: &str = "not configured";
/// Shown on the first run when no provider is signed in (the old TUI's
/// idle hint, lib.rs HINTS, with an ASCII dash).
pub const AUTH_FIRST_RUN_HINT: &str = "try /auth: sign in or reuse existing logins";
pub const AUTH_NO_PROVIDERS_LABEL: &str = "no providers listed yet";

/// First-run setup (both targets): two steps, the provider and then the
/// default model. The step lines head the credentials and the models screens
/// while setup runs; the server's one-line reason (`ProviderSetupWire`) sits
/// under the first.
pub const SETUP_STEPS: u8 = 2;
pub const SETUP_PROVIDER_HINT: &str =
    "enter signs in or opens the key field - esc skips (settings has the rest)";
pub const SETUP_MODEL_HINT: &str =
    "enter picks it and starts the chat - esc keeps the recommended model";

/// The heading of a setup step: `set up teumi - step 1 of 2: choose a
/// provider`.
pub fn setup_step_line(step: u8, provider: Option<&str>) -> String {
    let what = match (step, provider) {
        (1, _) => "choose a provider".to_string(),
        (_, Some(provider)) => format!("pick the default model for {provider}"),
        (_, None) => "pick the default model".to_string(),
    };
    format!("set up teumi - step {step} of {SETUP_STEPS}: {what}")
}
/// The terminal's key on a credentials row whose provider has a sign-in
/// another tool holds (`ProviderSetupWire::reusable`): reuse it.
pub const AUTH_REUSE_KEY: &str = "u";

/// The reuse action on such a row: `u reuse the Claude Code sign-in` (the
/// terminal's hint), and the web's button.
pub fn auth_reuse_hint(source: &str) -> String {
    format!("{AUTH_REUSE_KEY} reuse the {source} sign-in")
}
pub const AUTH_ROW_REUSE_LABEL: &str = "reuse sign-in";

/// The setup line naming the sign-ins other tools hold, one per provider:
/// `found your Claude Code sign-in (anthropic) - u on its row reuses it`.
/// `None` when there are none.
pub fn setup_reuse_line(reusable: &[teumi_protocol::ReusableSigninWire]) -> Option<String> {
    if reusable.is_empty() {
        return None;
    }
    let found = reusable
        .iter()
        .map(|r| format!("your {} sign-in ({})", r.source, r.provider))
        .collect::<Vec<_>>()
        .join(" and ");
    let rows = if reusable.len() == 1 {
        "its row"
    } else {
        "a row"
    };
    Some(format!(
        "found {found} - {AUTH_REUSE_KEY} on {rows} reuses it"
    ))
}

/// Row hints: an OAuth-capable provider signs in through the browser on the
/// server; a key-only provider takes a pasted key (old TUI AuthMethod labels).
pub const AUTH_SIGN_IN_HINT: &str = "sign in (browser)";
pub const AUTH_KEY_HINT: &str = "paste an API key";
pub const AUTH_KEY_SAVE_HINT: &str = "enter save - esc back";
pub const AUTH_KEY_PLACEHOLDER: &str = "paste an API key";
pub const AUTH_WAITING_LABEL: &str = "esc goes back to the list";
pub const AUTH_CODE_LABEL: &str = "code";
pub const AUTH_VISIT_LABEL: &str = "browser didn't open? visit";
/// The terminal's key for the key entry on a credentials row (`k`, any row).
pub const AUTH_KEY_KEY: &str = "k";
/// The web's two actions on an OAuth-capable row (buttons): sign in through
/// the browser, or paste an API key. A key-only row has the key action alone.
pub const AUTH_ROW_SIGN_IN_LABEL: &str = "sign in";
pub const AUTH_ROW_KEY_LABEL: &str = "api key";

/// Several accounts at one provider: the first is used, the others are its
/// backups. The terminal's key that adds one on a credentials row, and the
/// web's buttons for it and for the order.
pub const AUTH_BACKUP_KEY: &str = "b";
pub const AUTH_ROW_BACKUP_SIGN_IN_LABEL: &str = "add a backup sign-in";
pub const AUTH_ROW_BACKUP_KEY_LABEL: &str = "add a backup key";
pub const AUTH_ROW_FIRST_LABEL: &str = "use first";
pub const AUTH_BACKUP_KEY_HINT: &str = "paste one more API key, used when the first can't be";

/// What a credentials row can do with one account of several.
pub fn account_row_hint(account: &AccountWire) -> String {
    let enter = match (account.expired, account.number) {
        (true, _) if account.kind == AccountKind::SignIn => "enter sign in again \u{00b7} ",
        (_, 1) => "",
        _ => "enter use it first \u{00b7} ",
    };
    format!("{enter}d remove \u{00b7} {AUTH_BACKUP_KEY} add a backup")
}

/// The confirmation before one account of several is signed out of.
pub fn account_remove_confirm_text(account: &AccountWire) -> String {
    let what = match account.kind {
        AccountKind::SignIn => "sign out of",
        AccountKind::Key => "remove key",
    };
    let label = &account.label;
    format!("{what} {label}? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The same before all of them go.
pub fn credentials_remove_confirm_text(label: &str, count: usize) -> String {
    format!("remove all {count} {label} credentials? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The core's provider status for a stored subscription sign-in and for a
/// key in the environment (crates/teumi-protocol AuthProviderWire.status).
pub const AUTH_STATUS_SUBSCRIPTION: &str = "subscription (oauth)";
pub const AUTH_STATUS_API_KEY: &str = "api key";

/// One credentials row's state, from the core's status and the live
/// sign-in progress for that provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthState {
    NotSetUp,
    Subscription,
    ApiKey,
    SigningIn,
    Failed,
    /// A credential the core reports in words this client does not know
    /// (shown verbatim); like the core, anything but "not configured"
    /// counts as set up.
    Other,
}

impl AuthState {
    /// The row's mark: a tick when it works, a ring when nothing is set up,
    /// a dot while the browser sign-in runs, a cross when it failed.
    pub fn mark(self) -> &'static str {
        match self {
            AuthState::Subscription | AuthState::ApiKey | AuthState::Other => "\u{2713}",
            AuthState::NotSetUp => "\u{25cb}",
            AuthState::SigningIn => "\u{25cf}",
            AuthState::Failed => "\u{2717}",
        }
    }

    /// The theme token the mark takes.
    pub fn token(self) -> &'static str {
        match self {
            AuthState::Subscription | AuthState::ApiKey | AuthState::Other => "success",
            AuthState::NotSetUp => "muted-foreground",
            AuthState::SigningIn => "warning",
            AuthState::Failed => "destructive",
        }
    }

    pub fn signed_in(self) -> bool {
        matches!(
            self,
            AuthState::Subscription | AuthState::ApiKey | AuthState::Other
        )
    }
}

/// The state of provider `id` with core status `status`. A sign-in running
/// for that provider wins over the stored status; a finished one counts as
/// signed in until the refreshed rows arrive.
pub fn auth_state(id: &str, status: &str, progress: Option<&OAuthProgressView>) -> AuthState {
    let stored = match status {
        AUTH_NOT_CONFIGURED => AuthState::NotSetUp,
        AUTH_STATUS_SUBSCRIPTION => AuthState::Subscription,
        AUTH_STATUS_API_KEY => AuthState::ApiKey,
        _ => AuthState::Other,
    };
    match progress
        .filter(|p| p.provider == id)
        .map(|p| p.stage.as_str())
    {
        Some("failed") => AuthState::Failed,
        Some("done") if !stored.signed_in() => AuthState::Subscription,
        Some("done") | None => stored,
        Some(_) => AuthState::SigningIn,
    }
}

/// The words for a row's state (a status this client does not know is
/// shown as the core sent it).
pub fn auth_state_text(state: AuthState, status: &str) -> String {
    match state {
        AuthState::NotSetUp => "not set up".into(),
        AuthState::Subscription => "signed in with your subscription".into(),
        AuthState::ApiKey => "API key saved".into(),
        AuthState::SigningIn => "signing in...".into(),
        AuthState::Failed => "sign-in failed".into(),
        AuthState::Other => status.to_string(),
    }
}

/// The terminal's keys on the selected credentials row, named for what
/// each does on that row's state: Enter is the row's default (sign in
/// through the browser for an OAuth provider, else the key entry), `k`
/// opens the key entry and `d` signs out of a working row.
pub fn auth_row_hint(oauth_capable: bool, state: AuthState) -> String {
    let signed_in = state.signed_in();
    let mut keys = Vec::new();
    if oauth_capable {
        keys.push(match state {
            AuthState::Subscription => "enter sign in again".to_string(),
            AuthState::Failed => "enter try again".to_string(),
            _ => "enter sign in with the browser".to_string(),
        });
        keys.push(if state == AuthState::ApiKey {
            format!("{AUTH_KEY_KEY} replace the API key")
        } else {
            format!("{AUTH_KEY_KEY} use an API key instead")
        });
    } else if signed_in {
        keys.push("enter replace the API key".to_string());
    } else {
        keys.push(format!("enter {AUTH_KEY_HINT}"));
    }
    if signed_in {
        keys.push("d sign out".to_string());
    }
    keys.join(" \u{00b7} ")
}

/// The sign-in panel under the provider rows while a browser sign-in runs
/// or just ended. `label` is the provider's one name (its row label). The
/// token or key never appears: a finished sign-in only says it worked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthPanel {
    pub title: String,
    /// The outcome or the next step, and its theme token.
    pub status: String,
    pub status_token: &'static str,
    /// While waiting: the device code to type in the browser, if any.
    pub code: Option<String>,
    /// While waiting: the address to open when no browser window appeared.
    pub url: Option<String>,
    /// The keys that apply now (empty when there is nothing to press).
    pub hint: String,
}

pub fn auth_panel(progress: &OAuthProgressView, label: &str) -> AuthPanel {
    match progress.stage.as_str() {
        "done" => AuthPanel {
            title: format!("Signed in to {label}"),
            status: format!("\u{2713} {label} is ready to use"),
            status_token: "success",
            code: None,
            url: None,
            hint: String::new(),
        },
        "failed" => AuthPanel {
            title: format!("Sign-in to {label} failed"),
            status: format!("\u{2717} {}", progress.message),
            status_token: "destructive",
            code: None,
            url: None,
            hint: format!("enter try again \u{00b7} {AUTH_KEY_KEY} use an API key instead"),
        },
        _ => AuthPanel {
            title: format!("Signing in to {label}"),
            status: if progress.user_code.is_some() {
                "enter the code below in the browser window that opened".into()
            } else {
                "approve the sign-in in the browser window that opened".into()
            },
            status_token: "foreground",
            code: progress
                .user_code
                .as_ref()
                .map(|c| format!("{AUTH_CODE_LABEL}: {c}")),
            url: progress
                .url
                .as_ref()
                .map(|u| format!("{AUTH_VISIT_LABEL} {u}")),
            hint: AUTH_WAITING_LABEL.to_string(),
        },
    }
}

/// Usage lines for the task commands (copy, not prompt text).
pub const PLAN_USAGE: &str = "use /plan <task>";
pub const AGENT_USAGE: &str = "use /agent <name>";
/// The canned task text (the PLAN suffix, plan_task) has one home in
/// teumi-view's slash module. Re-exported under the same names so the app keeps compiling.
pub use teumi_view::slash::{plan_task, PLAN_SUFFIX};

/// Parity D2: app copy moved here so every client shares it. The Ctrl+T
/// note with no tool rows, the scrolled-up marker, and the second-Ctrl+C
/// hint of the terminal host (crates/modron-tui shows the same words).
pub const NO_TOOLS_NOTE: &str = "no tool activity yet";
pub const NEW_OUTPUT_BELOW_LABEL: &str = "new output below - end to follow";
pub const CTRL_C_QUIT_HINT: &str = "press ctrl+c again to quit";

/// The scrollback hint while the transcript is scrolled up, from the number
/// of lines above the view (0 is the top of the session). The terminal
/// (crates/modron-tui/src/lib.rs:3325-3329) and the app share these words.
pub fn scrolled_up_hint(lines_above: usize) -> String {
    if lines_above == 0 {
        "\u{2191} top of session \u{00b7} pgdn scroll \u{00b7} esc live".to_string()
    } else {
        format!("\u{2191} {lines_above} lines above \u{00b7} pgup/pgdn scroll \u{00b7} esc live")
    }
}

/// One credentials row after its mark: the provider's name and its state,
/// e.g. `Anthropic (Claude)  signed in with your subscription`.
pub fn auth_row_line(label: &str, state: AuthState, status: &str) -> String {
    format!("{label}  {}", auth_state_text(state, status))
}

/// Whether a provider status counts as signed in (anything but the core's
/// not-configured word).
pub fn auth_is_signed_in(status: &str) -> bool {
    status != AUTH_NOT_CONFIGURED
}

/// The inline confirmation for deleting a session.
pub fn delete_confirm_text(title: &str) -> String {
    format!("delete {title}? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The inline confirmation before a provider's saved credentials are removed
/// (`auth_remove`). `label` is the provider's shared label.
pub fn credential_remove_confirm_text(label: &str) -> String {
    format!("remove {label} credentials? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The inline confirmation for killing a sub-agent.
pub fn kill_confirm_text(label: &str) -> String {
    format!("{AGENT_KILL_LABEL} {label}? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The smallest interval an automation may fire at, in minutes. Mirrors
/// `MIN_INTERVAL_MINUTES` in `crates/teumi-server/src/automations.rs`: the
/// server clamps on load and refuses a smaller interval on add. Clients check
/// the form against this before sending; the server stays the authority, and
/// its refusal arrives as the snapshot's last error.
pub const AUTOMATION_MIN_INTERVAL_MINUTES: u32 = 5;
pub const AUTOMATION_ADD_LABEL: &str = "new automation";
pub const AUTOMATION_NAME_LABEL: &str = "name";
pub const AUTOMATION_PROMPT_LABEL: &str = "prompt";
pub const AUTOMATION_INTERVAL_LABEL: &str = "every (minutes)";
pub const AUTOMATION_NEVER_RUN_LABEL: &str = "never";
pub const AUTOMATION_FORM_HINT: &str = "tab next field - enter save - esc cancel";
pub const AUTOMATION_FIELDS_NEEDED: &str = "name, prompt and interval are needed";
pub const AUTOMATION_INTERVAL_NOT_A_NUMBER: &str = "interval must be a whole number of minutes";

/// One automation row: `name - every N min - last run TIME` (`never` before
/// its first run). The time is [`short_time`] of the server's stamp.
pub fn automation_row(automation: &teumi_protocol::AutomationWire) -> String {
    let last = automation
        .last_run
        .as_deref()
        .map(short_time)
        .unwrap_or_else(|| AUTOMATION_NEVER_RUN_LABEL.to_string());
    format!(
        "{} \u{b7} every {} min \u{b7} last run {last}",
        automation.name, automation.interval_minutes
    )
}

/// The form's interval check: a whole number of minutes at or above
/// [`AUTOMATION_MIN_INTERVAL_MINUTES`]. Returns the refusal copy, None when
/// the text is acceptable.
pub fn automation_interval_error(text: &str) -> Option<String> {
    match text.trim().parse::<u32>() {
        Err(_) => Some(AUTOMATION_INTERVAL_NOT_A_NUMBER.to_string()),
        Ok(minutes) if minutes < AUTOMATION_MIN_INTERVAL_MINUTES => Some(format!(
            "interval must be at least {AUTOMATION_MIN_INTERVAL_MINUTES} minutes"
        )),
        Ok(_) => None,
    }
}

pub const TASKS_TITLE_LABEL: &str = "beside this chat";
pub const TASKS_EMPTY_LABEL: &str = "nothing runs beside this chat";
pub const TASKS_NO_MATCH_LABEL: &str = "nothing fits that";
pub const TASK_NEW_LABEL: &str = "new task";
pub const TASK_TITLE_LABEL: &str = "title";
pub const TASK_MERGE_LABEL: &str = "merge";
pub const TASK_FORM_HINT: &str = "enter create - esc cancel";
pub const TASK_NO_BRANCH_LABEL: &str = "no branch";
pub const TASK_TITLE_NEEDED: &str = "a task needs a title";

/// One task row: `title - branch - running|idle`. A task is a session with
/// a branch; `running` is the session's task state (the caller reads it).
pub fn task_row(meta: &SessionMetaWire, running: bool) -> String {
    let title = if meta.title.trim().is_empty() {
        UNTITLED_LABEL.to_string()
    } else {
        meta.title.clone()
    };
    let branch = meta
        .task_branch
        .as_deref()
        .filter(|b| !b.is_empty())
        .unwrap_or(TASK_NO_BRANCH_LABEL);
    let state = if running { RUNNING_LABEL } else { IDLE_LABEL };
    format!("{title} \u{b7} {branch} \u{b7} {state}")
}

pub const JOB_STOP_LABEL: &str = "stop";
pub const JOB_NO_OUTPUT_LABEL: &str = "no output yet";
/// The first line of a job's output when earlier output was left out.
pub const JOB_OUTPUT_CUT_LABEL: &str = "... earlier output is in the log";
/// Characters of a command line a job row shows.
const JOB_COMMAND_CHARS: usize = 80;
/// Settled commands the tasks screen lists.
const JOB_SETTLED_ROWS: usize = 3;
/// Lines of a job's output the tasks screen shows.
pub const JOB_OUTPUT_LINES: usize = 12;

/// One background-command row of the tasks screen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRowView {
    /// What `stop_job` and `job_output` name.
    pub id: String,
    /// The command line, cut, for the stop confirmation.
    pub command: String,
    /// `$ cargo test - running` ([`job_row`]).
    pub text: String,
    pub running: bool,
}

/// The end of a background command's output, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobOutputView {
    pub id: String,
    pub lines: Vec<String>,
}

impl JobOutputView {
    pub fn new(id: String, text: &str, cut: bool) -> Self {
        let all: Vec<String> = text
            .trim_end()
            .lines()
            // A progress bar redraws its line: only the last state counts.
            .map(|line| line.rsplit('\r').find(|s| !s.is_empty()).unwrap_or(""))
            .map(teumi_view::sanitize_display)
            .collect();
        let skip = all.len().saturating_sub(JOB_OUTPUT_LINES);
        let mut lines = Vec::new();
        if cut || skip > 0 {
            lines.push(JOB_OUTPUT_CUT_LABEL.to_string());
        }
        lines.extend(all.into_iter().skip(skip));
        if lines.is_empty() {
            lines.push(JOB_NO_OUTPUT_LABEL.to_string());
        }
        Self { id, lines }
    }
}

fn job_runs(job: &teumi_types::BackgroundJob) -> bool {
    job.state == teumi_types::JobState::Running
}

/// The status line's count of running commands: `2 in background`.
pub fn jobs_running_label(running: usize) -> String {
    format!("{running} in background")
}

/// What the status line says of an armed `/loop` or `/schedule`.
pub fn wake_label(wake: &teumi_protocol::WakeWire) -> String {
    if wake.rounds > 0 {
        return format!("loop {} of {}", wake.round, wake.rounds);
    }
    let at = teumi_view::sanitize_display(&wake.at);
    format!("next run {}", if at.is_empty() { "scheduled" } else { &at })
}

fn job_command(job: &teumi_types::BackgroundJob) -> String {
    let typed = teumi_view::workflows::typed(&job.command);
    let line = typed.as_ref().unwrap_or(&job.command);
    let line = teumi_view::sanitize_display(&line.trim().replace('\n', " "));
    if line.chars().count() <= JOB_COMMAND_CHARS {
        return line;
    }
    let cut: String = line.chars().take(JOB_COMMAND_CHARS).collect();
    format!("{cut}...")
}

/// One background command: `$ command - running`, `- exit 1 after 42s`,
/// `- stopped after 42s`, `- ended by a signal after 42s`.
pub fn job_row(job: &teumi_types::BackgroundJob) -> String {
    use teumi_types::JobState;
    let how = match job.state {
        JobState::Running => None,
        JobState::Exited { code: Some(0) } => Some("finished".to_string()),
        JobState::Exited { code: Some(code) } => Some(format!("exit {code}")),
        JobState::Exited { code: None } => Some("ended by a signal".to_string()),
        JobState::Stopped => Some("stopped".to_string()),
    };
    let state = match how {
        None => RUNNING_LABEL.to_string(),
        Some(how) => {
            let ended = job.ended_unix.unwrap_or(job.started_unix);
            format!("{how} after {}s", ended.saturating_sub(job.started_unix))
        }
    };
    let command = job_command(job);
    // What was typed with a slash is no shell command.
    let prompt = match teumi_view::workflows::typed(&job.command) {
        Some(_) => "",
        None => "$ ",
    };
    format!("{prompt}{command} \u{b7} {state}")
}

fn job_rows(jobs: &[teumi_types::BackgroundJob]) -> Vec<JobRowView> {
    let mut rows: Vec<JobRowView> = jobs
        .iter()
        .rev()
        .map(|job| JobRowView {
            id: job.id.clone(),
            command: job_command(job),
            text: job_row(job),
            running: job_runs(job),
        })
        .collect();
    // Stable: newest first within each half. Every running one, and the
    // last few that ended, so they never crowd out the task sessions.
    rows.sort_by_key(|row| !row.running);
    let running = rows.iter().filter(|row| row.running).count();
    rows.truncate(running + JOB_SETTLED_ROWS);
    rows
}

/// The stop confirmation of a background command.
pub fn stop_job_confirm_text(command: &str) -> String {
    format!("{JOB_STOP_LABEL} `{command}`? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The confirmation before this chat's `/loop` or `/schedule` is taken off.
pub fn stop_wake_confirm_text(looped: bool) -> String {
    let what = if looped { "the loop" } else { "the schedule" };
    format!("{JOB_STOP_LABEL} {what}? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The latest `task_status` answer kept per task session: what the task
/// summary line needs (the branch and running state stay on the meta row).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusRecord {
    pub ahead: u64,
    pub files: Vec<TaskFileStat>,
}

/// One task row for the tasks screen: the [`task_row`] text plus the
/// summary from the task's latest status (empty until one arrives).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRowView {
    pub session_id: Uuid,
    /// `title - branch - running|idle` ([`task_row`]).
    pub text: String,
    /// `ahead 3 - 5 files (+120 -14)` ([`task_status_summary`]), or empty
    /// when no `task_status` answer has arrived for this task.
    pub summary: String,
}

/// The task summary line: commits ahead of the base, the changed-file
/// count and the summed added/deleted lines. Only what the status carries.
pub fn task_status_summary(ahead: u64, files: &[TaskFileStat]) -> String {
    let added: u64 = files.iter().fold(0, |sum, f| sum.saturating_add(f.added));
    let deleted: u64 = files.iter().fold(0, |sum, f| sum.saturating_add(f.deleted));
    let count = if files.len() == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", files.len())
    };
    format!("ahead {ahead} - {count} (+{added} -{deleted})")
}

/// The persona picker's one-line text: `name - summary`, or the name alone
/// when the persona has no summary. An agent defined in a file or the
/// config names where, so a project's own agents stand out from the
/// built-in ones: `reviewer - Review diffs. (.claude/agents)`.
pub fn persona_row_text(persona: &PersonaWire) -> String {
    let mut text = if persona.summary.is_empty() {
        persona.name.clone()
    } else {
        format!("{} - {}", persona.name, persona.summary)
    };
    if let Some(source) = persona
        .source
        .as_deref()
        .filter(|s| *s != AGENT_SOURCE_BUILTIN)
    {
        text.push_str(&format!(" ({source})"));
    }
    text
}

/// The `source` the core sends for its built-in agents (rows leave it out).
pub const AGENT_SOURCE_BUILTIN: &str = "built-in";

/// One persona picker row. `current` is the session's persona name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaRowView {
    pub name: String,
    /// `name - summary` ([`persona_row_text`]).
    pub text: String,
    pub current: bool,
}

/// The style picker's rows: `default` first, then the server's.
pub fn style_rows(
    styles: &[teumi_protocol::StyleWire],
    current: Option<&str>,
) -> Vec<PersonaRowView> {
    let default = PersonaRowView {
        name: STYLE_DEFAULT.to_string(),
        text: format!("{STYLE_DEFAULT} - {STYLE_DEFAULT_SUMMARY}"),
        current: current.is_none(),
    };
    let rows = styles.iter().map(|style| {
        let wire = PersonaWire {
            name: style.name.clone(),
            model: None,
            summary: style.summary.clone(),
            source: Some(style.source.clone()),
        };
        persona_row(&wire, current)
    });
    std::iter::once(default).chain(rows).collect()
}

/// What a client says when the style changes.
pub fn style_note(style: Option<&str>) -> String {
    format!(
        "output style: {}, from the next message",
        style.unwrap_or(STYLE_DEFAULT)
    )
}

/// What a client says after `/fork`. The server's note has the two ids, which
/// say nothing to a person.
pub fn fork_note(text: &str) -> Option<String> {
    let ids = text.strip_prefix("forked ")?.split_once(" -> ")?;
    let bare = |id: &str| !id.contains(char::is_whitespace);
    (bare(ids.0) && bare(ids.1))
        .then(|| "copied this chat: /sessions has the copy, and you stay in this one".into())
}

/// What a client says when a setting changed that its status line shows late,
/// in passing or not at all. A model and a style have words of their own, and
/// going from an approved plan to the work is what the user just said yes to.
pub fn setting_note(vm: &SessionViewModel, patch: &ConfigPatch) -> Option<String> {
    // The run in progress keeps the settings it started with.
    let when = if vm.running {
        ", from your next message"
    } else {
        ""
    };
    let next = ", from the next message";
    // What it may do counts for that run too, once the step it is at is over.
    let at_once = if vm.running {
        ", from its next step"
    } else {
        ""
    };
    // Where a plan waits, its card says how it works after a yes.
    if vm.plan_pending.is_some() {
        return None;
    }
    // Out of the plan phase into a mode: the mode says more.
    let phase = patch.phase;
    if let Some(phase) = phase.filter(|_| patch.approval_mode.is_none()) {
        return match phase {
            Phase::Plan => Some(format!(
                "plans first and changes nothing until you say so{at_once}; /build ends it"
            )),
            Phase::Build => Some(format!("starts working right away again{at_once}")),
        };
    }
    if let Some(mode) = patch.approval_mode {
        let does = match mode {
            ApprovalModeWire::Ask => "asks before it edits files or runs commands",
            ApprovalModeWire::ApproveAll => "works without asking",
            ApprovalModeWire::Deny => "only reads",
        };
        let when = match phase.unwrap_or(vm.phase) {
            Phase::Plan => ", once it is done planning",
            Phase::Build => at_once,
        };
        return Some(format!("{does}{when}"));
    }
    if patch.clear_effort || patch.effort.is_some() {
        let effort = patch.effort.filter(|_| !patch.clear_effort);
        let effort = effort.map_or("the model's own", |effort| effort.label());
        return Some(format!("thinking effort: {effort}{next}"));
    }
    if let Some(policy) = patch.sandbox {
        return Some(match policy {
            teumi_types::SandboxPolicy::Off => {
                format!("sandbox off: commands can reach the whole computer{when}")
            }
            on => format!(
                "sandbox {}: commands stay in this folder{when}",
                sandbox_label(on)
            ),
        });
    }
    if let Some(persona) = &patch.persona {
        return Some(match persona.as_str() {
            "" => format!("no persona{next}"),
            name => format!("works as {name}{next}"),
        });
    }
    if let Some(goal) = &patch.goal {
        return match (goal.trim(), vm.goal.trim()) {
            // `/goal <text>` is a message, and one that is met is told of at
            // the end of the work: both say so in the conversation.
            _ if vm.running => None,
            ("", "") => Some("no goal is set: /goal and what must be true at the end".into()),
            ("", was) => Some(format!("goal taken off: {was}")),
            _ => Some("goal set: work goes on until it is true, /goal off ends it".into()),
        };
    }
    None
}

/// One `/skills` row. `shown` = the model sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRowView {
    pub name: String,
    /// `name - 25 tok each request, 1k when used - summary (source)`.
    pub text: String,
    pub shown: bool,
    /// Whether hiding it is the user's to change (its file does not).
    pub can_toggle: bool,
}

pub fn skill_row(skill: &teumi_protocol::SkillWire) -> SkillRowView {
    let used = teumi_view::compact_tokens(skill.body_tokens);
    let cost = if skill.hidden_by_file {
        format!("{SKILL_FILE_HIDDEN}, {used} tok when used")
    } else if skill.hidden {
        format!("hidden, {used} tok when used")
    } else {
        format!(
            "{} tok each request, {used} when used",
            teumi_view::compact_tokens(skill.prompt_tokens)
        )
    };
    let mut text = format!("{} - {cost}", skill.name);
    if !skill.summary.is_empty() {
        text.push_str(&format!(" - {}", skill.summary));
    }
    if skill.source != AGENT_SOURCE_BUILTIN {
        text.push_str(&format!(" ({})", skill.source));
    }
    SkillRowView {
        name: skill.name.clone(),
        text,
        shown: !skill.hidden,
        can_toggle: !skill.hidden_by_file,
    }
}

/// One `/sync` row: something another coding agent has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRowView {
    pub id: String,
    /// `Codex: 12 skills - release, triage`.
    pub text: String,
    /// All of it is here.
    pub on: bool,
    pub can_toggle: bool,
}

/// The `/sync` rows: all that is new in one, the sign-ins that servers wait
/// for, then each by itself.
pub fn sync_rows(rows: &[teumi_protocol::SyncRow]) -> Vec<SyncRowView> {
    use teumi_protocol::SyncState;
    let new = || rows.iter().filter(|row| row.is_new());
    let all = new().next().is_some().then(|| {
        let what = teumi_protocol::sync_total(new().map(|row| row.text.as_str()));
        SyncRowView {
            id: "all".into(),
            text: format!("{SYNC_ALL_LABEL} - {what}"),
            on: false,
            can_toggle: true,
        }
    });
    let waits = || rows.iter().filter(|row| !row.sign_in.is_empty());
    let count = waits().count();
    let sign_in_all = (count > 1).then(|| SyncRowView {
        id: teumi_protocol::SYNC_LOGIN.into(),
        text: format!("Sign in to all {count} servers - one after another in your browser"),
        on: false,
        can_toggle: true,
    });
    let sign_ins = waits().map(|row| SyncRowView {
        id: format!("{}{}", teumi_protocol::SYNC_LOGIN, row.sign_in),
        text: format!("Sign in to {} - opens your browser", row.sign_in),
        on: false,
        can_toggle: true,
    });
    let one = |row: &teumi_protocol::SyncRow| {
        let detail = match row.detail.as_str() {
            "" => String::new(),
            detail => format!(" - {detail}"),
        };
        SyncRowView {
            id: row.id.clone(),
            text: format!("{}: {}{detail}", row.from, row.text),
            on: row.state == SyncState::On,
            can_toggle: !matches!(row.state, SyncState::Fixed | SyncState::No),
        }
    };
    all.into_iter()
        .chain(sign_in_all)
        .chain(sign_ins)
        .chain(rows.iter().map(one))
        .collect()
}

/// The line above the `/sync` rows: what the last change did, or what this is.
pub fn sync_note(rows: Option<&[teumi_protocol::SyncRow]>, said: &str) -> String {
    match rows {
        _ if !said.is_empty() => {
            let mut chars = said.chars();
            let first = chars.next().into_iter().flat_map(char::to_uppercase);
            first.chain(chars).collect()
        }
        None => SYNC_LOOKING.into(),
        Some([]) => SYNC_NONE.into(),
        Some(_) => SYNC_HINT.into(),
    }
}

/// One `/rewind` row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindRowView {
    /// What `RemoteClient::rewind` takes.
    pub at: u64,
    /// `the message - 2 files changed since`, or `left: ... (3 messages)`.
    pub text: String,
    /// Files changed since then: with none there is nothing to choose.
    pub files: u32,
}

pub fn rewind_row(point: &teumi_protocol::RewindPointWire) -> RewindRowView {
    let mut text = match point.branch {
        None => point.text.clone(),
        Some(0) => format!("left: a change after {}", point.text),
        Some(1) => format!("left: {} (1 message)", point.text),
        Some(n) => format!("left: {} ({n} messages)", point.text),
    };
    match point.files {
        0 => {}
        1 => text.push_str(" - 1 file changed since"),
        n => text.push_str(&format!(" - {n} files changed since")),
    }
    RewindRowView {
        at: point.at,
        text,
        files: point.files,
    }
}

/// The line above the `/rewind` rows; empty until the server answers.
pub fn rewind_note(points: Option<&[teumi_protocol::RewindPointWire]>) -> String {
    match points {
        None => String::new(),
        Some([]) => REWIND_EMPTY.to_string(),
        Some(_) => REWIND_HINT.to_string(),
    }
}

/// The line above the `/skills` rows: what they cost together, and the key.
/// Empty until the server answers.
pub fn skills_note(skills: &[teumi_protocol::SkillWire]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let shown = skills.iter().filter(|s| !s.hidden).count();
    let tokens: u64 = skills.iter().map(|s| s.prompt_tokens).sum();
    format!(
        "{} skills, the model sees {shown}: about {} tokens in every request. {SKILLS_HINT}",
        skills.len(),
        teumi_view::compact_tokens(tokens)
    )
}

/// One persona picker row for `persona`, marked current when its name is
/// the session's current persona.
pub fn persona_row(persona: &PersonaWire, current: Option<&str>) -> PersonaRowView {
    PersonaRowView {
        name: persona.name.clone(),
        text: persona_row_text(persona),
        current: current == Some(persona.name.as_str()),
    }
}

/// The inline confirmation for merging a task's branch into its base.
pub fn merge_confirm_text(branch: &str) -> String {
    format!("merge {branch} into its base? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The save-as-default copy (the model picker's web control and the
/// terminal's hint line). Shared so every client words it the same way.
pub const SAVE_DEFAULT_LABEL: &str = "save as default";
pub const SAVE_DEFAULT_KEY: &str = "shift+s";
pub const SAVE_DEFAULT_HINT: &str = "shift+s: save the highlighted model as the default";

/// A composer queue chip: `[n] text`, n counted from 1 (the next to run).
pub fn queue_chip(position: usize, text: &str) -> String {
    format!("[{position}] {text}")
}

/// A steer echo: the dim `> text` row for a steer accepted but not yet
/// persisted as a task.
pub fn steer_echo(text: &str) -> String {
    format!("> {text}")
}

/// The connection line: the state word, the address, and the note (when
/// set), joined with the middle dot.
pub fn connection_address_label(state: &str, address: &str, note: &str) -> String {
    if note.is_empty() {
        format!("{state} \u{b7} {address}")
    } else {
        format!("{state} \u{b7} {address} \u{b7} {note}")
    }
}

/// The start-up failure when `--continue` finds no session on the server.
pub fn no_session_to_continue(address: &str) -> String {
    format!("no session to continue on {address}: start one with teumi-app-tui --new")
}

/// An ISO 8601 timestamp as `YYYY-MM-DD HH:MM` (UTC as the server sent it);
/// anything else is returned unchanged.
pub fn short_time(iso: &str) -> String {
    match (iso.get(..10), iso.get(11..16)) {
        (Some(day), Some(time)) if iso.as_bytes().get(10) == Some(&b'T') => {
            format!("{day} {time}")
        }
        _ => iso.to_string(),
    }
}

/// One portal sessions row: the title (`untitled` when blank), the host
/// label, the online or offline word, and the last heartbeat time.
pub fn portal_session_row(title: &str, host_label: &str, online: bool, updated_at: &str) -> String {
    let (title, subtitle) = portal_session_parts(title, host_label, online, updated_at);
    format!("{title} \u{b7} {subtitle}")
}

/// The two parts of a portal row: the title, and the subtitle (host, online
/// or offline word, last heartbeat time). `portal_session_row` joins them with
/// the middle dot, so the terminal's line and the web's two lines share words.
pub fn portal_session_parts(
    title: &str,
    host_label: &str,
    online: bool,
    updated_at: &str,
) -> (String, String) {
    let title = if title.trim().is_empty() {
        UNTITLED_LABEL
    } else {
        title
    };
    let state = if online { ONLINE_LABEL } else { OFFLINE_LABEL };
    let mut subtitle = format!("{host_label} \u{b7} {state}");
    if !updated_at.is_empty() {
        subtitle.push_str(" \u{b7} ");
        subtitle.push_str(&short_time(updated_at));
    }
    (title.to_string(), subtitle)
}

/// Cloud runs (web, owner only; PLAN 10.10): the Cloud screen's words.
pub const CLOUD_LABEL: &str = "cloud";
pub const CLOUD_ACCOUNTS_LABEL: &str = "github accounts";
pub const CLOUD_ACCOUNTS_EMPTY_LABEL: &str = "no github accounts yet";
pub const CLOUD_ACCOUNT_ADD_LABEL: &str = "add account";
pub const CLOUD_TOKEN_PLACEHOLDER: &str = "paste a GitHub access token";
pub const CLOUD_TOKEN_HINT: &str = "github token";
pub const CLOUD_RUN_LABEL: &str = "new run";
pub const CLOUD_ACCOUNT_PICK_LABEL: &str = "account";
pub const CLOUD_NO_ACCOUNT_LABEL: &str = "add a GitHub account first";
pub const CLOUD_REPO_PICK_LABEL: &str = "choose a repo";
pub const CLOUD_BRANCH_LABEL: &str = "branch";
pub const CLOUD_START_LABEL: &str = "start run";
pub const CLOUD_RUNS_LABEL: &str = "runs";
pub const CLOUD_RUNS_EMPTY_LABEL: &str = "no runs yet";
pub const CLOUD_STOP_LABEL: &str = "stop";
pub const CLOUD_WAKE_LABEL: &str = "wake";
pub const CLOUD_OPEN_LABEL: &str = "open";
pub const CLOUD_NOT_CONFIGURED_LABEL: &str = "the bridge has no cloud runner yet";
pub const CLOUD_FAILED_LABEL: &str = "cloud request failed";
pub const CLOUD_REPOS_EMPTY_LABEL: &str = "no repos match";
pub const CLOUD_PRIVATE_LABEL: &str = "private";
pub const CLOUD_PUBLIC_LABEL: &str = "public";
pub const RUN_STARTING_LABEL: &str = "starting";
pub const RUN_RUNNING_LABEL: &str = "running";
pub const RUN_SLEEPING_LABEL: &str = "sleeping";
pub const RUN_STOPPED_LABEL: &str = "stopped";
pub const RUN_FAILED_LABEL: &str = "failed";
/// The credentials rows whose key is in the owner's vault (web, owner).
pub const VAULT_SAVED_LABEL: &str = "saved in the vault";
pub const VAULT_NOTE_LABEL: &str = "the key is stored for your cloud hosts";
pub const VAULT_SAVE_FAILED_LABEL: &str = "could not save the key";

/// The inline confirmation for removing a linked GitHub account.
pub fn cloud_account_remove_text(login: &str) -> String {
    format!("remove {login}? {CONFIRM_YES_LABEL} / {CONFIRM_NO_LABEL}")
}

/// The words for a run's state from the bridge's state word. An unknown
/// state shows as the bridge sent it.
pub fn run_state_label(state: &str) -> String {
    match state {
        "starting" => RUN_STARTING_LABEL,
        "running" => RUN_RUNNING_LABEL,
        "sleeping" => RUN_SLEEPING_LABEL,
        "stopped" => RUN_STOPPED_LABEL,
        "failed" => RUN_FAILED_LABEL,
        other => return other.to_string(),
    }
    .to_string()
}

/// A refused GitHub token: GitHub's status when the bridge sent one. The
/// token itself is never shown.
pub fn token_refused_line(github_status: Option<u16>) -> String {
    match github_status {
        Some(status) => format!("GitHub refused the token (status {status})"),
        None => "GitHub refused the token".to_string(),
    }
}

/// One linked account row: the login and its kind (`token`, `oauth`).
pub fn account_line(login: &str, kind: &str) -> String {
    if kind.is_empty() {
        login.to_string()
    } else {
        format!("{login} \u{b7} {kind}")
    }
}

/// One repo picker row: the full name, private or public, and the last push.
pub fn repo_line(full_name: &str, private: bool, pushed_at: &str) -> String {
    let visibility = if private {
        CLOUD_PRIVATE_LABEL
    } else {
        CLOUD_PUBLIC_LABEL
    };
    if pushed_at.is_empty() {
        format!("{full_name} \u{b7} {visibility}")
    } else {
        format!(
            "{full_name} \u{b7} {visibility} \u{b7} {}",
            short_time(pushed_at)
        )
    }
}

/// One run row: `repo · branch · state (· reason) · started`.
pub fn run_line(repo: &str, branch: &str, state: &str, reason: &str, created_at: &str) -> String {
    let mut row = format!("{repo} \u{b7} {branch} \u{b7} {}", run_state_label(state));
    if !reason.trim().is_empty() {
        row.push_str(" \u{b7} ");
        row.push_str(reason.trim());
    }
    if !created_at.is_empty() {
        row.push_str(" \u{b7} ");
        row.push_str(&short_time(created_at));
    }
    row
}

/// One invite row: its role and when it expires.
pub fn invite_row(role: &str, expires_at: &str) -> String {
    format!("{role} \u{b7} expires {}", short_time(expires_at))
}

/// The web push row's line: the label and its value (`notify this device: on`).
pub fn push_line(value: &str) -> String {
    format!("{PUSH_LABEL}: {value}")
}

/// One sessions-list row: the title (the short id when untitled), the
/// running/idle word and the message count. Shells show it verbatim.
/// One model-picker row (the `models` answer, as the picker shows it).
/// `current` marks the session's model; `available` gates selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRowView {
    pub id: String,
    pub provider: String,
    /// `id - provider - 1000k ctx` (the window is omitted when unknown).
    pub text: String,
    pub available: bool,
    pub current: bool,
}

/// What `/model <text>` means against the picker's rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelMatch {
    /// One model: its id.
    One(String),
    /// Several signed-in models match: the picker opens on them.
    Many,
    /// None does. The text goes to the server as typed: a local or custom
    /// provider serves models the catalog does not list.
    Unknown,
}

/// Whether a model matches the typed words: each of them is part of its name
/// or its provider, in any order. No words match every model.
pub fn model_matches(id: &str, provider: &str, words: &str) -> bool {
    let text = format!("{id} {provider}").to_lowercase();
    words
        .to_lowercase()
        .split_whitespace()
        .all(|word| text.contains(word))
}

/// The model `/model <text>` names: an exact name, else the newest signed-in
/// model of the family the word names (`opus`), else the only signed-in model
/// that matches the words. Each row is `(id, provider, signed in)`.
pub fn find_model<'a>(
    rows: impl Iterator<Item = (&'a str, &'a str, bool)> + Clone,
    words: &str,
) -> ModelMatch {
    let exact = rows
        .clone()
        .find(|(id, ..)| id.eq_ignore_ascii_case(words.trim()));
    if let Some((id, ..)) = exact {
        return ModelMatch::One(id.to_string());
    }
    let usable = rows.clone().filter(|(.., usable)| *usable);
    if let Some(id) = teumi_types::model_names::newest_of_family(usable.map(|(id, ..)| id), words) {
        return ModelMatch::One(id.to_string());
    }
    let mut hits =
        rows.filter(|(id, provider, usable)| *usable && model_matches(id, provider, words));
    match (hits.next(), hits.next()) {
        (Some((only, ..)), None) => ModelMatch::One(only.to_string()),
        (Some(_), Some(_)) => ModelMatch::Many,
        (None, _) => ModelMatch::Unknown,
    }
}

/// The picker's one-line text for a catalog model. The context window
/// goes through the shared token formatter (`compact_tokens`).
pub fn model_row_text(model: &ModelWire) -> String {
    match model.context_window {
        Some(window) => format!(
            "{} - {} - {} ctx",
            model.id,
            model.provider,
            compact_tokens(window)
        ),
        None => format!("{} - {}", model.id, model.provider),
    }
}

/// One picker row. `current` is the session's model and provider (an
/// empty provider matches on the model name alone).
pub fn model_row(model: &ModelWire, current_model: &str, current_provider: &str) -> ModelRowView {
    ModelRowView {
        id: model.id.clone(),
        provider: model.provider.clone(),
        text: model_row_text(model),
        available: model.available,
        current: model.id == current_model
            && (current_provider.is_empty() || model.provider == current_provider),
    }
}

pub fn session_row(meta: &SessionMetaWire, running: bool) -> String {
    let title = if meta.title.trim().is_empty() {
        meta.id.to_string().chars().take(8).collect()
    } else {
        meta.title.clone()
    };
    let state = if running { RUNNING_LABEL } else { IDLE_LABEL };
    let mut row = format!(
        "{title} \u{b7} {state} \u{b7} {} messages",
        meta.message_count
    );
    if meta.pinned {
        row.push_str(" \u{b7} ");
        row.push_str(PINNED_LABEL);
    }
    if let Some(origin) = &meta.forked_from {
        row.push_str(" \u{b7} ");
        row.push_str(&fork_origin_text(origin.session_id, origin.turn));
    }
    row
}

/// "forked from <short id> at turn <n>": the lineage line for a forked
/// session. The short id is the first 8 characters, as an untitled row shows.
/// Takes the parent id and the turn so the CLI can call it from core types.
pub fn fork_origin_text(parent: Uuid, turn: u32) -> String {
    let short: String = parent.to_string().chars().take(8).collect();
    format!("{FORKED_FROM_LABEL} {short} {FORK_AT_TURN_LABEL} {turn}")
}

/// What Shift+Tab changes: work without asking, ask first, plan first, only
/// read, and round again. While a plan waits it stays: the two ways to work
/// after a yes take turns.
pub fn mode_step(
    mode: Option<ApprovalModeWire>,
    phase: Phase,
    plan_waits: bool,
) -> teumi_protocol::ConfigPatch {
    use ApprovalModeWire::{ApproveAll, Ask, Deny};
    let mode = mode.unwrap_or(Ask);
    let (mode, phase) = match (mode, phase) {
        (ApproveAll, _) if plan_waits => (Some(Ask), None),
        _ if plan_waits => (Some(ApproveAll), None),
        (_, Phase::Plan) => (Some(Deny), Some(Phase::Build)),
        (Ask, Phase::Build) => (None, Some(Phase::Plan)),
        (mode, Phase::Build) => (Some(approval_mode_next(Some(mode))), None),
    };
    teumi_protocol::ConfigPatch {
        approval_mode: mode,
        phase,
        ..Default::default()
    }
}

/// What picking one way to work changes (`/mode ask`, a row of the mode
/// picker): planning is one of those ways, so it ends. While a plan waits for
/// an answer it stays, and the pick is how the work goes after a yes.
pub fn mode_pick(
    mode: ApprovalModeWire,
    phase: Phase,
    plan_waits: bool,
) -> teumi_protocol::ConfigPatch {
    teumi_protocol::ConfigPatch {
        approval_mode: Some(mode),
        phase: (phase == Phase::Plan && !plan_waits).then_some(Phase::Build),
        ..Default::default()
    }
}

/// The next approval mode in the settings cycle: yolo, ask, deny, yolo. The
/// step from yolo (the default) is to ask, not past it to deny.
pub fn approval_mode_next(mode: Option<ApprovalModeWire>) -> ApprovalModeWire {
    match mode.unwrap_or(ApprovalModeWire::Ask) {
        ApprovalModeWire::ApproveAll => ApprovalModeWire::Ask,
        ApprovalModeWire::Ask => ApprovalModeWire::Deny,
        ApprovalModeWire::Deny => ApprovalModeWire::ApproveAll,
    }
}

/// The next reasoning effort: unset, low, medium, high, xhigh, max, unset.
pub fn effort_next(effort: Option<Effort>) -> Option<Effort> {
    match effort {
        None => Some(Effort::Low),
        Some(Effort::Low) => Some(Effort::Medium),
        Some(Effort::Medium) => Some(Effort::High),
        Some(Effort::High) => Some(Effort::Xhigh),
        Some(Effort::Xhigh) => Some(Effort::Max),
        Some(Effort::Max) => None,
    }
}

/// The other run phase: build and plan swap.
pub fn phase_next(phase: Phase) -> Phase {
    match phase {
        Phase::Build => Phase::Plan,
        Phase::Plan => Phase::Build,
    }
}

/// The next sandbox policy: off, seatbelt, bwrap, off.
pub fn sandbox_next(policy: teumi_types::SandboxPolicy) -> teumi_types::SandboxPolicy {
    use teumi_types::SandboxPolicy as S;
    match policy {
        S::Off => S::Seatbelt,
        S::Seatbelt => S::Bubblewrap,
        S::Bubblewrap => S::Off,
    }
}

/// One pre-rendered transcript row for shells that cannot call Rust
/// helpers: the shared copy verbatim.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderedRow {
    /// The `TranscriptEntry` this row renders (typed consumers re-derive).
    pub entry: TranscriptEntry,
    /// The shared-format strings to display (usually one line).
    pub lines: Vec<String>,
}

/// The change an approval would make, as diff rows for the approval prompt:
/// `- ` for removed text and `+ ` for added text (edit, edit_lines, write),
/// at most `max` rows, the last one saying how many more there are. A bash
/// command that the one-line summary would cut shows whole as `$ ` rows.
/// Other tools have no preview (their one-line summary already says it).
pub fn approval_preview(tool: &str, args: &serde_json::Value, max: usize) -> Vec<String> {
    change_rows(tool, args, max, false)
}

/// The approval's args summary cuts a command at this many characters.
const SUMMARY_COMMAND_CHARS: usize = 80;

/// [`approval_preview`]'s rows; `short_commands` also shows a bash command
/// that the one-line summary already shows whole (the tool panel has no
/// summary of its arguments).
fn change_rows(
    tool: &str,
    args: &serde_json::Value,
    max: usize,
    short_commands: bool,
) -> Vec<String> {
    let field = |name: &str| args.get(name).and_then(|v| v.as_str()).unwrap_or("");
    let mark = |prefix: &'static str, text: &str| -> Vec<String> {
        text.lines()
            .map(|l| format!("{prefix}{}", l.replace('\t', "    ")))
            .collect()
    };
    let mut rows = match tool {
        "edit" => {
            let mut rows = mark("- ", field("old_string"));
            rows.extend(mark("+ ", field("new_string")));
            rows
        }
        "edit_lines" => {
            let start = args.get("start_line").and_then(|v| v.as_u64()).unwrap_or(0);
            let end = args
                .get("end_line")
                .and_then(|v| v.as_u64())
                .unwrap_or(start);
            let mut rows = vec![if start == end {
                format!("- line {start}")
            } else {
                format!("- lines {start}-{end}")
            }];
            rows.extend(mark("+ ", field("new_text")));
            rows
        }
        "write" => mark("+ ", field("content")),
        teumi_view::USE_SCREEN => {
            let first = format!("{} {}", field("first"), args["arguments"]);
            vec![
                "It sees what is on the screen, and can click and type there as you.".into(),
                "Rewind does not take that back.".into(),
                format!(
                    "Through {}, until this run ends. Esc stops it.",
                    field("with")
                ),
                format!("First: {}", teumi_view::sanitize_display(&first)),
            ]
        }
        // The whole command, when the summary would cut it.
        "bash" => {
            let command = field("command");
            let cut = command.contains('\n') || command.chars().count() > SUMMARY_COMMAND_CHARS;
            if short_commands || cut {
                mark("$ ", command)
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    if max > 0 && rows.len() > max {
        let more = rows.len() - (max - 1);
        rows.truncate(max - 1);
        rows.push(format!("\u{2026} {more} more lines"));
    }
    rows
}

/// Rows of a file change a committed tool block shows (the rest folds).
pub const TOOL_CHANGE_ROWS: usize = 8;

/// What a committed edit, edit_lines or write call changed, as `- ` / `+ `
/// rows capped at [`TOOL_CHANGE_ROWS`]. Empty for any other tool.
pub fn tool_changes(tool: &str, args: &serde_json::Value) -> Vec<String> {
    match tool {
        "edit" | "edit_lines" | "write" => change_rows(tool, args, TOOL_CHANGE_ROWS, false),
        _ => Vec::new(),
    }
}

/// Fills each successful file-changing event's `changes` from its call's
/// arguments.
pub(crate) fn fill_changes(events: &mut [ToolEvent], calls: &BTreeMap<String, ToolCall>) {
    for event in events
        .iter_mut()
        .filter(|e| e.changes.is_empty() && !e.is_error)
    {
        if let Some(call) = event.call_id.as_ref().and_then(|id| calls.get(id)) {
            event.changes = tool_changes(&call.name, &call.arguments);
            if event.files.is_empty() {
                event.files = teumi_view::steps::call_change(&call.name, &call.arguments)
                    .into_iter()
                    .collect();
            }
        }
    }
}

/// Columns of the raw error text in the detail panel.
const ERROR_DETAIL_WIDTH: usize = 96;

/// Rows of change shown under each tool in the detail panel.
pub const TOOL_PREVIEW_ROWS: usize = 4;

/// The indent of a change row under its tool in the detail panel.
pub const TOOL_PREVIEW_INDENT: &str = "    ";

/// The tool detail panel's rows: each tool's summary, then what the call
/// changed (the approval preview: `- `/`+ ` rows for an edit or write, the
/// `$ ` command for bash), indented and capped at [`TOOL_PREVIEW_ROWS`].
/// A call whose arguments are not known yet shows its summary alone.
pub fn tool_detail_rows(events: &[ToolEvent], calls: &BTreeMap<String, ToolCall>) -> Vec<String> {
    let mut rows = Vec::with_capacity(events.len());
    for event in events {
        let event = titled(event, calls);
        rows.push(teumi_view::tool_block_title(&event));
        if let Some(call) = event.call_id.as_ref().and_then(|id| calls.get(id)) {
            rows.extend(
                // The title shows a short command; a cut one shows whole.
                change_rows(&call.name, &call.arguments, TOOL_PREVIEW_ROWS, false)
                    .into_iter()
                    .map(|row| format!("{TOOL_PREVIEW_INDENT}{row}")),
            );
        }
        // The kept result lines: the panel is where a block's folded
        // output opens up.
        rows.extend(
            event
                .output
                .iter()
                .map(|line| format!("{TOOL_PREVIEW_INDENT}{line}")),
        );
        let hidden = (event.output_lines as usize).saturating_sub(event.output.len());
        if hidden > 0 {
            rows.push(format!("{TOOL_PREVIEW_INDENT}\u{2026} {hidden} more lines"));
        }
    }
    rows
}

/// The event with its title filled from the call's arguments when the
/// event itself carries none (a live call: its Start frame names only the
/// tool).
pub fn titled(event: &ToolEvent, calls: &BTreeMap<String, ToolCall>) -> ToolEvent {
    let mut event = event.clone();
    if event.title.is_none() {
        event.title = event
            .call_id
            .as_ref()
            .and_then(|id| calls.get(id))
            .and_then(|call| teumi_view::tool_title(&call.name, &call.arguments));
    }
    if let Some(call) = event.call_id.as_ref().and_then(|id| calls.get(id)) {
        if event.command.is_none() {
            event.command = teumi_view::steps::whole_command(&call.name, &call.arguments);
        }
        if event.helpers.is_empty() {
            event.helpers = teumi_view::steps::helpers(&call.name, &call.arguments);
        }
    }
    event
}

/// The most items the live todo list shows; with more, the finished ones
/// fold into one `✓ n done` row.
pub const TODO_MAX_ITEMS: usize = 6;

/// The command a `/guided-goal` interview ended on, which the user starts
/// themself: the last line of its latest answer, when that is one.
pub fn goal_command(history: &[RenderedRow]) -> Option<String> {
    let interview = |row: &RenderedRow| matches!(&row.entry, TranscriptEntry::Task { text } if text.starts_with("/guided-goal"));
    let answer = history.iter().rev().find_map(|row| match &row.entry {
        TranscriptEntry::Assistant { text } => Some(text),
        _ => None,
    })?;
    // A model may put it into a code block all the same.
    let line = answer
        .trim_end()
        .trim_end_matches('`')
        .trim_end()
        .lines()
        .next_back()?
        .trim();
    let command = ["/loop ", "/goal "].iter().any(|c| line.starts_with(c));
    if !command || !history.iter().any(interview) {
        return None;
    }
    // The cut above took the backtick that closes `until`.
    let open = line.matches('`').count() % 2 == 1;
    Some(format!("{line}{}", if open { "`" } else { "" }))
}

/// The live todo list for the composer: the newest plan the model wrote
/// with its `plan` tool, as a `Plan n/m` title then one row per item (the
/// shared marks of `teumi_view::plan_lines`, without the done criteria).
/// Shown while the plan has unfinished items and either belongs to the
/// latest task or a run is going; a finished plan leaves once the run ends.
pub fn todo_rows(history: &[RenderedRow], running: bool) -> Vec<String> {
    let task = history
        .iter()
        .rposition(|row| matches!(row.entry, TranscriptEntry::Task { .. }));
    let Some((at, items)) =
        history
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, row)| match &row.entry {
                TranscriptEntry::Plan { items } => Some((at, items)),
                _ => None,
            })
    else {
        return Vec::new();
    };
    let done = items.iter().filter(|item| item.status == "done").count();
    let current = task.is_none_or(|task| at > task);
    if items.is_empty() || (done == items.len() && !running) || !(current || running) {
        return Vec::new();
    }
    let mut rows = vec![format!("Plan {done}/{}", items.len())];
    let row = |item: &teumi_types::PlanItem| {
        let mark = match item.status.as_str() {
            "done" => "\u{2713}",
            "active" => "\u{25b8}",
            "blocked" => "\u{2717}",
            _ => "\u{25cb}",
        };
        format!("  {mark} {}", item.text)
    };
    if items.len() <= TODO_MAX_ITEMS {
        rows.extend(items.iter().map(row));
    } else {
        rows.push(format!("  \u{2713} {done} done"));
        rows.extend(
            items
                .iter()
                .filter(|item| item.status != "done")
                .take(TODO_MAX_ITEMS - 1)
                .map(row),
        );
        let left = items.len() - done;
        if left > TODO_MAX_ITEMS - 1 {
            rows.push(more_row(left - (TODO_MAX_ITEMS - 1)));
        }
    }
    rows
}

/// The router's reason in plain words, for the model row. The stored reason
/// stays machine-readable (scores, thresholds and tier names are routing
/// training data); the transcript shows why in a few words. A reason this
/// does not know is shown as written.
pub fn plain_route_reason(reason: &str) -> String {
    let mut rest = reason.trim();
    // A forced model (`--provider` with `--model`, pair mode's lead, an
    // agent's own model, a role) still carries the router's verdict after
    // the dash, but the router did not choose it: say who did. A label the
    // table does not know (`pinned by --model`, `set in config`,
    // `pair lead`, from `ForcedSelector::pin_labeled`) names itself.
    if let Some((label, _)) = rest.split_once(": forced model ") {
        return match label {
            "pin" => "pinned",
            "persona" => "set by the agent",
            "role" => "set for this role",
            named => named,
        }
        .to_string();
    }
    // Wrappers that only say which router decided: the inner reason is the
    // one worth reading.
    loop {
        let wrapped =
            rest.starts_with("learned: margin below") || rest.starts_with("async-router:");
        match rest.split_once(" \u{2192} ") {
            Some((_, inner)) if wrapped => rest = inner.trim(),
            _ => break,
        }
    }
    let lower = rest.to_ascii_lowercase();
    let plain = if lower.starts_with("pinned by ") {
        // A pin without a router verdict (`pinned by /model`) names itself.
        let end = rest.find(':').unwrap_or(rest.len());
        return rest[..end].trim().to_string();
    } else if lower.starts_with("budget pressure") {
        "budget nearly spent"
    } else if lower.starts_with("config override") {
        "set in config"
    } else if lower.starts_with("tier fallback") {
        "fallback after a sign-in error"
    } else if lower.starts_with("escalation:") {
        "stepped up after checks failed"
    } else if lower.starts_with("review:") {
        "independent review"
    } else if lower.contains("strong is the ceiling") {
        "context is larger than any model"
    } else if lower.contains("stepped up to strong tier") {
        "long context"
    } else if lower.ends_with("cheap tier") {
        "quick task"
    } else if lower.ends_with("strong tier") {
        "harder task"
    } else {
        return rest.to_string();
    };
    plain.to_string()
}

/// The mark that opens a route warning.
pub const WARNING_MARK: &str = "\u{26a0} ";

/// The warning a model switch deserves, when the router fell back because
/// the chosen model's provider refused its sign-in: which model failed,
/// where, what runs instead and how to fix it. `None` for every other
/// route reason (those stay a quiet `model:` note).
pub fn route_warning(model: &str, reason: &str) -> Option<String> {
    let at = reason.find("tier fallback")?;
    let detail = reason[at..]
        .split_once("): ")
        .map(|(_, rest)| rest.trim())?;
    let (failed_model, failed_provider) = detail.split_once(" failed auth on ")?;
    Some(format!(
        "{WARNING_MARK}{failed_model} could not sign in to {failed_provider}, so this turn uses \
         {model}. Sign in to {failed_provider} again in Settings > Providers."
    ))
}

/// Render one committed transcript row with the shared words: task echo
/// (`❯` prefix), assistant/user text, tool summary lines, swarm rows, the
/// TUI's token/cache usage arithmetic, model and compaction notes.
pub fn entry_lines(entry: &TranscriptEntry) -> Vec<String> {
    match entry {
        TranscriptEntry::Task { text } => vec![format!("❯ {text}")],
        TranscriptEntry::Note { text } => vec![text.clone()],
        TranscriptEntry::Steered => Vec::new(),
        TranscriptEntry::User { text } => teumi_view::harness_note_rows(text),
        TranscriptEntry::Assistant { text } => vec![text.clone()],
        TranscriptEntry::ToolSummary { line, .. } => vec![line.clone()],
        TranscriptEntry::Swarm { lines } => lines.clone(),
        // `$ <command>` then the output rows, through the shared formatter.
        TranscriptEntry::Shell {
            command,
            lines,
            private,
            ..
        } => teumi_view::shell_rows(command, lines, *private),
        TranscriptEntry::Model { model, reason } => match route_warning(model, reason) {
            Some(warning) => vec![warning],
            None => vec![format!("model: {model} ({})", plain_route_reason(reason))],
        },
        // One footer per finished user turn (every model call summed).
        TranscriptEntry::Usage {
            usage,
            elapsed_ms,
            cost_usd,
            ..
        } => vec![teumi_view::turn_footer(usage, *elapsed_ms, *cost_usd)],
        TranscriptEntry::Compaction {
            summary,
            summarized_events,
        } => vec![format!("compacted {summarized_events} events: {summary}")],
        TranscriptEntry::GenerativeUi { ui } => teumi_view::render_ascii(ui),
        TranscriptEntry::Plan { items } => teumi_view::plan_lines(items),
        TranscriptEntry::Changes { files } => teumi_view::steps::closing_lines(files)
            .into_iter()
            .map(|(_, line)| line)
            .collect(),
        // Reviewer verdict: the shared one-line summary, then the shared
        // finding rows (same words as every client).
        TranscriptEntry::Review {
            summary, findings, ..
        } => std::iter::once(summary.clone())
            .chain(findings.iter().map(|f| format!("  {f}")))
            .collect(),
        // Generative widgets render as ASCII on text surfaces (same
        // projection the TUI uses).
    }
}

// ---------------------------------------------------------------------------
// Pending approval view
// ---------------------------------------------------------------------------

/// The approval awaiting a decision, pre-summarized for the sheet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingApprovalView {
    pub request_id: String,
    /// Tool name.
    pub tool: String,
    /// One-line summary: `teumi_view::approval_summary` (essential
    /// argument first, `[+N chars]` when truncated), shared with the TUI
    /// and desktop.
    pub args_summary: String,
    /// Full parsed arguments for the detail sheet.
    pub arguments: serde_json::Value,
    /// The full call as sanitized compact JSON, for the sheet's expandable
    /// block (never truncated; bidi/control characters replaced).
    pub arguments_text: String,
    /// The decisions with their shared labels, protocol order.
    pub options: Vec<DecisionOption>,
    /// Unix milliseconds when the server auto-denies this request; `None`
    /// when it never times out ([`approval_deadline_note`]).
    #[serde(default)]
    pub deadline_ms: Option<u64>,
}

/// The approval strip's time-left note, shown only in the last minute
/// (`auto-denies in 42s`); `None` when no deadline applies or it is far off.
/// Shared by both targets.
pub fn approval_deadline_note(deadline_ms: Option<u64>, now_ms: u64) -> Option<String> {
    let left_ms = deadline_ms?.saturating_sub(now_ms);
    (left_ms <= 60_000).then(|| format!("auto-denies in {}s", left_ms.div_ceil(1000)))
}

/// One selectable decision on the approval sheet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOption {
    pub decision: Decision,
    /// Shared label (`allow once` / `allow all` / `deny`).
    pub label: String,
}

impl PendingApprovalView {
    pub fn new(request_id: String, call: &ToolCall) -> Self {
        Self::for_agent(request_id, call, None)
    }

    /// H3b: a delegated child's ask shows as `[agent] <summary>`; the
    /// top-level run's own calls (`agent: None`) keep the bare summary.
    pub fn for_agent(request_id: String, call: &ToolCall, agent: Option<&str>) -> Self {
        let full = serde_json::to_string(&call.arguments).unwrap_or_default();
        let summary = teumi_view::approval_summary(
            &call.name,
            &call.arguments,
            teumi_view::APPROVAL_SUMMARY_MAX,
        );
        Self {
            request_id,
            tool: call.name.clone(),
            args_summary: match agent {
                Some(agent) => format!("[{agent}] {summary}"),
                None => summary,
            },
            arguments: call.arguments.clone(),
            arguments_text: teumi_view::sanitize_display(&full),
            options: DECISION_LABELS
                .iter()
                // A yes to the screen is for the run, and for nothing else.
                .filter(|(d, _)| {
                    call.name != teumi_view::USE_SCREEN
                        || matches!(d, Decision::AllowOnce | Decision::Deny)
                })
                .map(|(d, label)| DecisionOption {
                    decision: *d,
                    label: match d {
                        Decision::AllowTool => allow_tool_label(&call.name),
                        Decision::AllowOnce if call.name == teumi_view::USE_SCREEN => {
                            "allow for this run".into()
                        }
                        _ => (*label).to_string(),
                    },
                })
                .collect(),
            deadline_ms: None,
        }
    }

    /// Offer, or stop offering, to remember this call's command: `have` is
    /// what the server remembers for the project, `None` when it cannot.
    /// The option sits before the last one, which stays deny.
    fn offer_command(&mut self, have: Option<&[String]>) {
        self.options
            .retain(|o| o.decision != Decision::AllowCommand);
        let call = ToolCall {
            id: String::new(),
            name: self.tool.clone(),
            arguments: self.arguments.clone(),
        };
        if let Some(option) = have.and_then(|have| allow_command_option(&call, have)) {
            let last = self.options.len().saturating_sub(1);
            self.options.insert(last, option);
        }
    }
}

/// A remembered command as settings lists it.
pub fn remembered_label(entry: &str) -> String {
    teumi_view::sanitize_display(&teumi_types::remember::label(entry))
}

/// A new list of remembered commands: what the waiting approvals offer
/// follows it.
pub(crate) fn set_remembered(vm: &mut SessionViewModel, remembered: Option<Vec<String>>) {
    vm.remembered = remembered;
    for pending in &mut vm.pending_approvals {
        pending.offer_command(vm.remembered.as_deref());
    }
}

/// One selectable decision on the plan block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDecisionOption {
    pub decision: PlanDecision,
    /// Shared label (`approve` / `revise`).
    pub label: String,
}

/// A proposed plan awaiting a decision (`PlanProposed`), pre-rendered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPlanView {
    /// The plan as checkbox rows (`teumi_view::plan_lines`). Empty when
    /// the plan came from a Snapshot: its `LiveState` carries only the
    /// pending flag, not the items.
    pub lines: Vec<String>,
    /// The two decisions with their shared labels, protocol order.
    pub options: [PlanDecisionOption; 2],
}

impl PendingPlanView {
    pub fn new(items: &[PlanItem]) -> Self {
        Self {
            lines: teumi_view::plan_lines(items),
            options: PLAN_DECISION_LABELS.map(|(decision, label)| PlanDecisionOption {
                decision,
                label: label.to_string(),
            }),
        }
    }
}

/// OAuth sign-in progress surfaced to remote clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthProgressView {
    pub provider: String,
    pub stage: String,
    pub message: String,
    pub url: Option<String>,
    pub user_code: Option<String>,
}

// ---------------------------------------------------------------------------
// Connection state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
}

/// A provider retry the session is waiting out (from a `Retrying` delta).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryNotice {
    /// Retries so far, from 1.
    pub retry: u32,
    /// The backoff before this retry, in milliseconds.
    pub wait_ms: u64,
    /// Why the last attempt failed (`anthropic rate limited (429)`);
    /// empty when the server did not say.
    #[serde(default)]
    pub reason: String,
}

/// The running word while a provider retry is pending: `retrying (2),
/// waiting 3s: anthropic rate limited (429)`. The wait rounds up to whole
/// seconds, then minutes past 60s; the reason follows when there is one.
pub fn retry_label(notice: &RetryNotice) -> String {
    let secs = notice.wait_ms.div_ceil(1000).max(1);
    let wait = if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    };
    if notice.reason.is_empty() {
        format!("retrying ({}), waiting {wait}", notice.retry)
    } else {
        format!(
            "retrying ({}), waiting {wait}: {}",
            notice.retry, notice.reason
        )
    }
}

// ---------------------------------------------------------------------------
// View model + snapshot
// ---------------------------------------------------------------------------

/// The side conversation (`/btw`). This client holds all of it: the server
/// and the session's conversation keep nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SideChat {
    /// The session it asks about.
    pub session: Option<Uuid>,
    /// It is on screen in place of the transcript.
    pub open: bool,
    /// The question that waits for its answer.
    pub waiting: Option<String>,
    /// What was asked and answered; it goes along with the next question.
    pub turns: Vec<teumi_types::SideTurn>,
}

/// What a client shows of an open [`SideChat`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SideView {
    pub rows: Vec<RenderedRow>,
    pub waiting: bool,
}

impl SideChat {
    /// Start over when it was about another session.
    pub(crate) fn about(&mut self, session: Uuid) {
        if self.session != Some(session) {
            *self = Self {
                session: Some(session),
                ..Self::default()
            };
        }
    }

    fn view(&self) -> Option<SideView> {
        let asked = |text: &str| rendered_row(&TranscriptEntry::Task { text: text.into() });
        self.open.then(|| SideView {
            rows: self
                .turns
                .iter()
                .flat_map(|turn| {
                    let text = turn.answer.clone();
                    [
                        asked(&turn.question),
                        rendered_row(&TranscriptEntry::Assistant { text }),
                    ]
                })
                .chain(self.waiting.as_deref().map(asked))
                .collect(),
            waiting: self.waiting.is_some(),
        })
    }
}

/// What one sub-agent did, as far as this client has read it (its page asks
/// for more while it works).
#[derive(Clone, Debug, Default)]
pub struct AgentLog {
    /// The agent's own session.
    pub agent: Uuid,
    /// The part of its log read so far, and how many events that is.
    events: Vec<SessionEvent>,
    pub count: u64,
    /// An answer is on its way.
    pub waiting: bool,
    pub view: AgentLogView,
}

/// What a client shows of an [`AgentLog`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentLogView {
    /// The agent's own session.
    pub agent: Uuid,
    /// Its conversation: what it was asked, its steps, what it said.
    pub rows: Vec<RenderedRow>,
    /// The calls that have no result yet.
    pub now: Vec<ToolEvent>,
    /// The first answer has come.
    pub read: bool,
}

impl AgentLog {
    pub(crate) fn of(agent: Uuid) -> Self {
        Self {
            agent,
            view: AgentLogView {
                agent,
                ..AgentLogView::default()
            },
            ..Self::default()
        }
    }

    /// Take the events after the first `after`; ones that do not go on from
    /// what is here are dropped, and the next answer starts over.
    pub(crate) fn add(&mut self, after: u64, count: u64, events: Vec<SessionEvent>) {
        self.waiting = false;
        if after != self.count {
            self.count = 0;
            self.events.clear();
            return;
        }
        let first = !self.view.read;
        self.view.read = true;
        self.count = count;
        if events.is_empty() && !first {
            return;
        }
        self.events.extend(events);
        for event in &mut self.events {
            if let SessionEvent::Task { text, .. } = event {
                *text = teumi_types::agent_task(text).to_string();
            }
        }
        let mut calls: BTreeMap<String, ToolCall> = BTreeMap::new();
        let mut open: Vec<String> = Vec::new();
        for event in &self.events {
            match event {
                SessionEvent::Message { message, .. } => {
                    open.clear();
                    for call in &message.tool_calls {
                        calls.insert(call.id.clone(), call.clone());
                        open.push(call.id.clone());
                    }
                }
                SessionEvent::ToolResult { call_id, .. } => {
                    open.retain(|id| id != call_id);
                }
                SessionEvent::TurnTrace { .. } | SessionEvent::Task { .. } => open.clear(),
                _ => {}
            }
        }
        let mut entries = teumi_view::replay_idle(&self.events);
        for entry in &mut entries {
            if let TranscriptEntry::ToolSummary { events, .. } = entry {
                fill_changes(events, &calls);
            }
        }
        self.view.rows = entries.iter().map(rendered_row).collect();
        cap_rows(&mut self.view.rows);
        self.view.now = open
            .iter()
            .filter_map(|id| calls.get(id))
            .map(|call| {
                let event = ToolEvent {
                    name: call.name.clone(),
                    call_id: Some(call.id.clone()),
                    ..ToolEvent::default()
                };
                titled(&event, &calls)
            })
            .collect();
        fill_changes(&mut self.view.now, &calls);
    }
}

/// The changed lines of one file, as the panel's page shows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FilePage {
    pub path: String,
    /// `None` until the answer is there.
    pub file: Option<teumi_view::filekinds::WorkFile>,
    pub lines: Vec<teumi_view::filekinds::WorkLine>,
    /// Lines left out at the end.
    pub more: u32,
    /// Why there is no answer.
    pub error: String,
}

/// What the client knows of the steps of a session's turns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkView {
    /// The turns, oldest first. Nothing is cut here as `history` is.
    pub turns: Vec<Arc<Turn>>,
    /// What the server said that a turn's steps changed, by the turn's id
    /// ([`Turn::id`]).
    pub work: BTreeMap<String, Arc<teumi_view::filekinds::Work>>,
    /// The file that is being read.
    pub file: Option<Arc<FilePage>>,
    /// The server does not say (an older one, or this client only watches):
    /// the calls' own names and counts have to do.
    pub off: bool,
    /// Goes up with every snapshot, which drops what was answered: whoever
    /// asked asks again.
    pub epoch: u64,
}

/// The foldable session view behind the client's mutex. `history` is the
/// committed transcript; `new_entries` is the drain queue for polling UIs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionViewModel {
    pub session_id: Option<Uuid>,
    pub connection: ConnectionState,
    pub server_version: String,
    pub running: bool,
    /// The provider retry in progress: set by a `Retrying` delta, cleared
    /// by the turn's next delta, tool frame or event, and whenever the
    /// session goes idle. Shown in place of the `running` word.
    #[serde(default)]
    pub retry: Option<RetryNotice>,
    /// The model of the current run's latest model turn (its last
    /// `ModelSelected`), whatever chose it; a new task clears it. The status
    /// line shows it while the run is live: the model that writes the answer,
    /// not a helper's (a partner, a sub-agent, a reviewer has its own row).
    /// Idle, and before the first turn, it shows the model the next turn
    /// starts on, so a `/model` switch shows at once.
    #[serde(default)]
    pub turn_model: Option<String>,
    /// The current run's tool calls by call id (tool name and arguments),
    /// from the persisted assistant messages; a new task clears them. The
    /// tool panel uses them to show what each call changed.
    #[serde(default, skip)]
    pub tool_calls: BTreeMap<String, ToolCall>,
    pub streaming_text: String,
    pub streaming_reasoning: String,
    /// Whether streamed reasoning surfaces at all (AGENTS.md streaming
    /// invariant 5: reasoning streams only when the user opted in — the
    /// TUI's `/reasoning` and the desktop's reasoning chip, default off).
    /// While off, the fold drops reasoning deltas and the snapshot seeds
    /// an empty buffer.
    pub show_reasoning: bool,
    /// Live grouped tool strip (`ToolEvent::summary()` rows).
    pub turn_tools: Vec<ToolEvent>,
    /// Live swarm rows.
    pub subagents: Vec<SwarmRow>,
    /// The last committed tool group's events (the TUI's `tool_log` tail):
    /// what the tool detail panel shows once the live turn has no tools.
    /// Set by [`commit`] on every `ToolSummary`, replaced by a Snapshot.
    #[serde(default)]
    pub last_tool_turn: Vec<ToolEvent>,
    /// Approvals awaiting a decision, oldest first. The view shows the
    /// front; see the module docs for the queue rules.
    pub pending_approvals: VecDeque<PendingApprovalView>,
    /// Inbound frames this client could not decode (counted, not shown).
    pub undecodable_frames: u64,
    pub cumulative_usage: Usage,
    /// The model and provider the next turn starts on, as the server says.
    pub model: String,
    pub provider: String,
    /// The router picks a model for each turn; `model` is no promise then.
    #[serde(default)]
    pub model_auto: bool,
    pub goal: String,
    pub approval_mode: Option<ApprovalModeWire>,
    /// Sandbox for tool execution (the last config patch; the settings
    /// views cycle it).
    pub sandbox: teumi_types::SandboxPolicy,
    /// Tool allow/deny lists (the last config patches).
    pub allow_tools: Vec<String>,
    /// The commands remembered for the session's project; `None` when the
    /// server remembers none, and no approval then offers to.
    pub remembered: Option<Vec<String>>,
    /// The names of the session's secrets.
    pub secrets: Vec<String>,
    pub deny_tools: Vec<String>,
    /// Messages held for the next run, front first (`QueueChanged`
    /// replaces it; a Snapshot seeds it from `LiveState.queued`).
    pub queued: Vec<String>,
    /// Steered texts accepted but not yet persisted as a task echo. Each
    /// is removed when its persisted `Task` event arrives; turn end and
    /// a Snapshot clear the lot.
    pub pending_steers: Vec<String>,
    /// A proposed plan awaiting a decision (`PlanProposed` sets it,
    /// `PlanDecided` clears it).
    pub plan_pending: Option<PendingPlanView>,
    /// The run phase for future runs (`ConfigPatch.phase`, snapshot).
    /// Defaults to `build`.
    pub phase: Phase,
    /// The reasoning effort for future turns (`ConfigPatch.effort` /
    /// `clear_effort`, snapshot). `None` = provider default, no label.
    pub effort: Option<Effort>,
    /// The context occupancy (`ContextChanged`, snapshot); `None` hides
    /// the meter.
    pub context: Option<ContextGaugeWire>,
    /// Changed paths in the working tree (`WorkspaceChanged`, snapshot);
    /// `None` until counted, and for a directory that is not a git repo.
    #[serde(default)]
    pub workspace_dirty: Option<u32>,
    /// Background shell commands (`JobsChanged`, snapshot), oldest first.
    pub jobs: Vec<teumi_types::BackgroundJob>,
    /// The armed `/loop` or `/schedule` (`WakeChanged`, snapshot).
    #[serde(default)]
    pub wake: Option<teumi_protocol::WakeWire>,
    /// The last `JobOutput` answer.
    pub job_output: Option<JobOutputView>,
    /// The per-turn context cap (`max_input_tokens`), the autocompaction
    /// switch and its trigger fraction (snapshot, `ConfigChanged`). `None`
    /// until the server reports them (an older server never does).
    #[serde(default)]
    pub context_limit: Option<u64>,
    #[serde(default)]
    pub auto_compact: Option<bool>,
    #[serde(default)]
    pub compact_threshold: Option<f64>,
    /// Whether the server trims noisy command output (`/trim`); `None` until
    /// it reports it (an older server never does).
    #[serde(default)]
    pub trim_output: Option<bool>,
    /// Bytes of command output that trimming kept out of model context this
    /// session (from each `ToolResult`'s compression report).
    #[serde(default)]
    pub trimmed_bytes: u64,
    /// Permission rules in evaluation order (`ConfigPatch.rules`,
    /// snapshot).
    pub rules: Vec<RuleWire>,
    /// The named model roles in force (`ConfigPatch.roles`,
    /// `LiveState.roles`); an unset role is the router's choice.
    #[serde(default)]
    pub roles: teumi_types::ModelRoles,
    /// Rows the cap dropped from the front of `history` since the last
    /// snapshot replaced it (`ViewModelSnapshot::history_dropped`).
    #[serde(default)]
    pub history_dropped: u64,
    /// Sessions list (answers to `list_sessions`).
    pub sessions: Vec<SessionMetaWire>,
    /// Scheduled automations (answers to `list_automations`; settings
    /// views render these).
    pub automations: Vec<teumi_protocol::AutomationWire>,
    /// Provider auth rows (answers to `auth_providers`; the settings
    /// providers card renders these).
    pub providers: Vec<teumi_protocol::AuthProviderWire>,
    /// The server runs with no usable provider (answers to `auth_providers`
    /// carry it; absent once a credential made one usable): clients open
    /// first-run setup on it.
    pub provider_setup: Option<teumi_protocol::ProviderSetupWire>,
    /// The router's default-model picture (answers to
    /// `router_defaults_req`; the settings defaults card renders it).
    pub router_defaults: Option<teumi_protocol::RouterDefaults>,
    /// The model catalog (answers to `models_req`), in the server's order.
    pub models: Vec<ModelWire>,
    /// The configured personas (answers to `personas_req`), in server order.
    #[serde(default)]
    pub personas: Vec<PersonaWire>,
    /// Project command names from the welcome (`.claude/commands`), sorted.
    /// Empty from servers that predate them: every unknown `/word` is then a
    /// local notice (see `teumi_protocol::Payload::Welcome`).
    #[serde(default)]
    pub project_commands: Vec<teumi_protocol::CommandWire>,
    /// Those of the server's folder. A session that was moved to another one
    /// has its own in `project_commands` (`LiveState.commands`).
    #[serde(default)]
    pub server_commands: Vec<teumi_protocol::CommandWire>,
    #[serde(default)]
    pub own_commands: bool,
    /// Where the session works (`LiveState.folder`).
    #[serde(default)]
    pub folder: Option<String>,
    /// The output styles (they arrive with the personas), in server order.
    #[serde(default)]
    pub styles: Vec<teumi_protocol::StyleWire>,
    /// The session's output style (`LiveState.style`, `ConfigPatch`).
    #[serde(default)]
    pub style: Option<String>,
    /// The skills (answers to `skills_req`), in server order.
    #[serde(default)]
    pub skills: Vec<teumi_protocol::SkillWire>,
    /// What the user's other coding agents have (`/sync`; `None` until the
    /// server answers), and what the last change did or why it did not.
    pub sync: Option<Vec<teumi_protocol::SyncRow>>,
    pub sync_said: String,
    /// The rules the agent hears when it breaks them (`/rules`; `None` until
    /// the server answers), and the one that waits for the user's yes.
    pub house_rules: Option<Vec<teumi_protocol::HouseRule>>,
    pub rule_draft: Option<teumi_protocol::HouseRule>,
    /// Where the session can go back to (answers to `rewind_points_req`);
    /// `None` until the answer to the latest request arrives.
    #[serde(default)]
    pub rewind_points: Option<Vec<teumi_protocol::RewindPointWire>>,
    #[serde(default)]
    pub side: SideChat,
    /// The sub-agent whose work is being read.
    #[serde(skip)]
    pub agent_log: Option<AgentLog>,
    /// The turns for the panel, and what their steps changed.
    #[serde(skip)]
    pub turns: Turns,
    #[serde(skip)]
    pub work: WorkView,
    /// The sub-agents of turns that ended, oldest first.
    #[serde(default)]
    pub past_agents: Vec<SwarmRow>,
    /// The MCP server that the run uses the user's screen through.
    #[serde(default)]
    pub screen: Option<String>,
    /// See [`ViewModelSnapshot::diff`].
    #[serde(skip)]
    pub diff: Option<std::sync::Arc<teumi_view::diff::DiffView>>,
    #[serde(default)]
    pub diff_seq: u64,
    /// The session is held (`/pause`).
    #[serde(default)]
    pub paused: bool,
    /// The feedback that waits for the user's pick (`feedback_draft`).
    #[serde(default)]
    pub feedback: Option<FeedbackView>,
    /// What `ConfigChanged` changed in this session, for a restart.
    #[serde(default)]
    pub config_changes: ConfigChanges,
    /// The session's current persona (`LiveState.persona`, `ConfigPatch`).
    #[serde(default)]
    pub persona: Option<String>,
    /// The latest `task_status` answer per task session.
    #[serde(default)]
    pub task_statuses: BTreeMap<Uuid, TaskStatusRecord>,
    /// Whether the last turn ran to its end; `None` while one runs or before
    /// the first. `/retry` acts only on a turn that did not.
    #[serde(default)]
    pub turn_finished: Option<bool>,
    /// The snapshots folded so far: a new one is the state on the server.
    #[serde(default)]
    pub snapshots: u64,
    /// The last turn was gone on with as often as is right without the user
    /// (see [`went_on_enough`]).
    #[serde(default)]
    pub went_on_enough: bool,
    /// Last seen server seq for this session (reconnect resumes past it).
    pub last_seq: u64,
    pub turns_completed: u32,
    pub tool_calls_total: u32,
    /// Last `Error` frame or disconnect cause (transient toast material).
    pub last_error: Option<String>,
    /// The error the last turn ended with, and its session. It says what
    /// became of the turn, so it holds until the next one starts.
    #[serde(skip)]
    pub turn_error: Option<(Option<Uuid>, String)>,
    /// Last `Note` frame text (slash-command results).
    pub last_note: Option<String>,
    /// Counts the notes that answer something, so the same words twice (two
    /// copies of one answer) read as a new note.
    #[serde(default)]
    pub note_seq: u64,
    pub oauth: Option<OAuthProgressView>,
    /// Committed transcript, in order, pre-rendered: the shared strings
    /// are produced once at commit time ([`commit`]), so a snapshot
    /// ([`ViewModelSnapshot::from_vm`], polled 4x/sec by the shell)
    /// clones finished rows instead of re-rendering every entry.
    pub history: Vec<RenderedRow>,
    /// Entries not yet drained by `take_new_entries`.
    pub new_entries: Vec<TranscriptEntry>,
}

/// Committed-transcript bound: both `history` and the `new_entries`
/// drain queue drop their oldest rows past this (the poll reads the
/// whole snapshot and nothing else drains the queue, so an uncapped
/// transcript would grow without bound on a long session).
const HISTORY_CAP: usize = 500;

/// Drop the oldest rows past [`HISTORY_CAP`] (FIFO; the display is the
/// most recent transcript either way). Returns how many were dropped.
fn cap_rows<T>(rows: &mut Vec<T>) -> u64 {
    let over = rows.len().saturating_sub(HISTORY_CAP);
    rows.drain(..over);
    over as u64
}

/// Render one committed row once: the typed entry plus its shared
/// strings ([`entry_lines`]).
fn rendered_row(entry: &TranscriptEntry) -> RenderedRow {
    RenderedRow {
        entry: entry.clone(),
        lines: entry_lines(entry),
    }
}

/// The events the tool detail panel shows (TUI `latest_tool_events`):
/// the live turn's tools when there are any, else the last committed group.
pub(crate) fn tool_detail_events(vm: &SessionViewModel) -> &[ToolEvent] {
    if vm.turn_tools.is_empty() {
        &vm.last_tool_turn
    } else {
        &vm.turn_tools
    }
}

impl SessionViewModel {
    /// The collapsed turn-tool line (`⏺ 21 tools · glob ×9 · read ×8 …`),
    /// straight from teumi-view.
    pub fn turn_summary_line(&self) -> Option<String> {
        (!self.turn_tools.is_empty()).then(|| teumi_view::tool_summary_line(&self.turn_tools))
    }

    /// Whether `last_error` is still the case, so that having read it is no
    /// reason for it to go: the connection is down, or it is what the last
    /// turn ended with and no other has started. The first-run notice about
    /// yolo mode sits in the same place and has a rule of its own.
    pub fn error_holds(&self) -> bool {
        let Some(error) = &self.last_error else {
            return false;
        };
        let of_turn = !self.running
            && self.turn_finished == Some(false)
            && self
                .turn_error
                .as_ref()
                .is_some_and(|(session, text)| *session == self.session_id && text == error);
        self.connection != ConnectionState::Connected
            || of_turn
            || error == teumi_view::YOLO_FIRST_RUN_NOTE
    }
}

/// Cheap clone of the view state plus every string a shell renders
/// verbatim (TSX displays `status_line`/`tool_lines`/rows as-is).
/// One sub-agent row as the screens need it (Packet C3f): the row's id
/// (what `steer_agent` / `kill_agent` name), its label, the shared summary
/// text (`SwarmRow::summary`), and its lifecycle state with the shared
/// state word. `running` is true while the agent can still take a steer or
/// a kill; a finished row (done, failed, killed) is final.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRowView {
    pub id: String,
    pub label: String,
    pub text: String,
    pub state: teumi_types::AgentState,
    pub state_word: String,
    pub running: bool,
    /// The sub-agent's own session id, once the core reports it (attach it
    /// to read the agent's full transcript). Absent on older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// What it has done and used so far, and the tool it is at.
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// What that tool acts on: the command, the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_title: Option<String>,
    /// The sub-agent that started it; none for one of the main run's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// When it started (epoch ms of this machine), and how long it ran once
    /// it is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
}

impl AgentRowView {
    /// What it does now, in words, or how it ended.
    pub fn doing(&self) -> String {
        let (tool, title) = (self.last_tool.as_deref(), self.last_title.as_deref());
        let doing = teumi_view::agents::agent_doing(self.state, tool, title);
        teumi_view::terminal_text(&doing).into_owned()
    }

    /// How long it has run at `now`, or ran: `41s`. Empty when nobody knows.
    pub fn time(&self, now: Option<u64>) -> String {
        let so_far = || Some(now?.saturating_sub(self.started_ms?));
        let ms = self.ms.or_else(|| self.running.then(so_far).flatten());
        ms.map(teumi_view::agents::agent_elapsed)
            .unwrap_or_default()
    }

    /// The view of one folded swarm row.
    pub fn from_row(row: &SwarmRow) -> Self {
        let state = row.effective_state();
        Self {
            id: row.id.clone(),
            label: row.label.clone(),
            text: row.summary(),
            state,
            state_word: teumi_view::agent_state_word(state).to_string(),
            running: matches!(
                state,
                teumi_types::AgentState::Running | teumi_types::AgentState::WaitingApproval
            ),
            session_id: row.session_id.clone(),
            turns: row.turns,
            tokens: row.tokens,
            last_tool: row.last_tool.clone(),
            last_title: row.last_title.clone(),
            parent_id: row.parent_id.clone(),
            started_ms: row.started_ms,
            ms: row.ms,
        }
    }
}

/// What a status part says, for its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusKind {
    /// The model doing the work.
    Model,
    /// Token and cache counts.
    Usage,
    /// Effort, approval mode, phase.
    Setting,
    /// The context meter below the warning mark.
    Context,
    /// The context meter at or past [`CONTEXT_WARNING_PCT`].
    ContextHigh,
    /// Something that needs attention (autocompaction off).
    Warning,
    /// The session's folder.
    Folder,
}

/// One part of the status line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusPart {
    pub kind: StatusKind,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ViewModelSnapshot {
    pub connection: ConnectionState,
    pub connection_label: String,
    pub session_id: Option<Uuid>,
    /// The folder the session works in, on the server's machine.
    #[serde(default)]
    pub folder: Option<String>,
    pub server_version: String,
    /// The project command names the server listed in its welcome. The
    /// slash popup lists them after the built-ins, and a `/name` line is
    /// sent only for a listed name (the app's slash module).
    #[serde(default)]
    pub project_commands: Vec<teumi_protocol::CommandWire>,
    pub running: bool,
    /// `running` or `idle`.
    pub running_label: String,
    /// `<model> · <tok> tok · cache <pct>% · <n> turns · <n> tools · <mode>` — the TUI status
    /// strip words (spinner and key hints are TUI presentation only).
    pub status_line: String,
    /// The same words as [`Self::status_line`], one part each with its
    /// kind, so a client can colour them as segments. `status_line` is these
    /// texts joined with ` · `.
    #[serde(default)]
    pub status_parts: Vec<StatusPart>,
    /// The provider of the model doing the work: the routed model's provider
    /// (from the catalog) when a turn picked another model, else the
    /// session's provider. Empty when the routed model is not in the catalog.
    #[serde(default)]
    pub shown_provider: String,
    /// The live todo list over the composer ([`todo_rows`]): a `Plan n/m`
    /// title, then the items. Empty when there is no open plan.
    #[serde(default)]
    pub todo_rows: Vec<String>,
    pub streaming_text: String,
    pub streaming_reasoning: String,
    /// Whether reasoning streaming is opted in (default off; mirrored
    /// from the view model so shells can render the toggle's state).
    pub show_reasoning: bool,
    /// Per-event rows (`✓ read — 2.1 KB` / `● bash …`).
    pub tool_lines: Vec<String>,
    /// The live turn's calls as they stand, titled and with what they
    /// changed (the terminal's steps). Out of the serialized snapshot: the
    /// rows above say the same to a shell that takes JSON.
    #[serde(skip)]
    pub live_tools: Vec<ToolEvent>,
    /// How the last turn ended: `Some(true)` finished, `Some(false)` failed
    /// or stopped, `None` while one runs or before the first.
    #[serde(default)]
    pub turn_finished: Option<bool>,
    /// The collapsed per-turn line (`⏺ 21 tools · glob ×9 …`), if any.
    pub turn_summary_line: Option<String>,
    /// The tool detail panel rows (ctrl+t in the TUI), in order: every
    /// event of the live turn, or of the last committed tool group when
    /// the live turn has none (TUI `latest_tool_events`). Formatted by
    /// `ToolEvent::summary`, the TUI panel's own formatter.
    #[serde(default)]
    pub tool_detail: Vec<String>,
    /// The title over `tool_detail`: `tool_summary_line` of the same
    /// events. Empty when there is no tool activity to show.
    #[serde(default)]
    pub tool_detail_title: String,
    /// Live swarm rows (`⏵ [label] done · 3 turns · …`).
    pub subagent_rows: Vec<String>,
    /// The same sub-agents as structured rows (Packet C3f): ids for steer
    /// and kill, and the final state once an agent ends.
    pub agents: Vec<AgentRowView>,
    pub pending_approval: Option<PendingApprovalView>,
    pub approval_mode: Option<ApprovalModeWire>,
    /// `ask` / `yolo` / `deny`.
    pub approval_mode_label: String,
    /// `off` / `seatbelt` / `bwrap` (the desktop's sandbox words).
    pub sandbox: String,
    /// The sandbox policy itself (the settings cycle sends the next one).
    pub sandbox_policy: teumi_types::SandboxPolicy,
    /// The run phase and the reasoning effort as values (the settings
    /// cycles start from them; the labels above are for display).
    pub phase: Phase,
    pub effort: Option<Effort>,
    /// One formatted row per `sessions` entry, in the same order
    /// ([`session_row`]). The sessions screen shows these verbatim.
    pub session_rows: Vec<String>,
    /// Tool allow/deny lists (editable in the settings views).
    pub allow_tools: Vec<String>,
    /// The commands that run without asking in this project.
    #[serde(default)]
    pub remembered: Vec<String>,
    /// The names of the session's secrets, never a value.
    #[serde(default)]
    pub secrets: Vec<String>,
    pub deny_tools: Vec<String>,
    /// Messages held for the next run, front first (the queue chips).
    pub queued: Vec<String>,
    /// Steers accepted but not yet echoed as persisted tasks (dim echoes).
    pub pending_steers: Vec<String>,
    /// The proposed plan awaiting a decision (the plan decision block).
    pub plan_pending: Option<PendingPlanView>,
    /// `plan` / `build`.
    pub phase_label: String,
    /// `high` etc., empty when the effort is unset (see `effort_label`).
    pub effort_label: String,
    /// `ctx 41% (74k/180k)`, empty when the context is unknown.
    pub context_label: String,
    /// The numbers behind it.
    #[serde(default)]
    pub context_gauge: Option<ContextGaugeWire>,
    /// The autocompaction line for `/context` ([`compaction_note`]): the
    /// limit, the trigger and the tokens left before it. Empty until the
    /// server reports its settings.
    #[serde(default)]
    pub compaction_note: String,
    /// Permission rules as `effect spec` lines (the settings view).
    pub rules: Vec<String>,
    /// The four model roles as (label, model id) pairs in protocol order
    /// ([`model_role_rows`]); an unset role's value is [`ROLE_UNSET_LABEL`].
    #[serde(default)]
    pub model_roles: Vec<(String, String)>,
    /// Transcript rows dropped from the front of `history` by its cap: row
    /// `i` of `history` is row `history_dropped + i` of the session. A view
    /// that remembers a place in the transcript (the `/clear` floor) keeps
    /// it as that session row, so it stays put when old rows are drained.
    #[serde(default)]
    pub history_dropped: u64,
    pub cumulative_usage: Usage,
    pub cumulative_tokens: u64,
    /// Session-cumulative cache hit rate, `None` before any tokens.
    pub session_cache_pct: Option<f64>,
    pub turns_completed: u32,
    pub tool_calls_total: u32,
    /// The model the next turn starts on and its provider. With the router
    /// picking for each turn, [`MODEL_AUTO_NAME`] and the default provider.
    pub model: String,
    pub provider: String,
    pub goal: String,
    pub sessions: Vec<SessionMetaWire>,
    /// Scheduled automations (settings views render these).
    pub automations: Vec<teumi_protocol::AutomationWire>,
    /// Provider auth rows (the settings providers card renders these).
    pub providers: Vec<teumi_protocol::AuthProviderWire>,
    /// The server has no usable provider: the pinned provider and the
    /// one-line reason (first-run setup).
    pub provider_setup: Option<teumi_protocol::ProviderSetupWire>,
    /// The router's default-model picture (the settings defaults card).
    pub router_defaults: Option<teumi_protocol::RouterDefaults>,
    /// The model picker rows, one per catalog entry, in the server's
    /// order ([`model_row`]). Unavailable rows are listed but not selectable.
    pub models: Vec<ModelRowView>,
    /// The persona picker rows, in server order; `current` marks the
    /// session's persona ([`persona_row`]). Empty when none are configured.
    #[serde(default)]
    pub personas: Vec<PersonaRowView>,
    /// The style picker rows, `default` first ([`style_rows`]).
    #[serde(default)]
    pub styles: Vec<PersonaRowView>,
    /// The `/skills` rows, and the line above them ([`skills_note`]).
    #[serde(default)]
    pub skills: Vec<SkillRowView>,
    #[serde(default)]
    pub skills_note: String,
    /// The `/sync` rows, and the line above them ([`sync_note`]).
    #[serde(default)]
    pub house_rules: Option<Vec<teumi_protocol::HouseRule>>,
    #[serde(default)]
    pub rule_draft: Option<teumi_protocol::HouseRule>,
    #[serde(default)]
    pub sync: Vec<SyncRowView>,
    #[serde(default)]
    pub sync_note: String,
    /// The diff last asked for (`/diff`), and a count that moves with each
    /// one: the rows stay out of the serialized snapshot.
    #[serde(skip)]
    pub diff: Option<std::sync::Arc<teumi_view::diff::DiffView>>,
    #[serde(default)]
    pub diff_seq: u64,
    /// The side conversation, while it is open.
    #[serde(default)]
    pub side: Option<SideView>,
    /// The work of the sub-agent that is being read.
    #[serde(default)]
    pub agent_log: Option<AgentLogView>,
    /// The turns as steps, for the panel.
    #[serde(skip)]
    pub work: WorkView,
    /// The sub-agents of turns that ended, oldest first.
    #[serde(default)]
    pub past_agents: Vec<AgentRowView>,
    /// The session is held (`/pause`); the running label says so too.
    #[serde(default)]
    pub paused: bool,
    /// The feedback that waits for the user's pick (`/feedback`).
    #[serde(default)]
    pub feedback: Option<FeedbackView>,
    /// The settings changed in this session, oldest first: a server keeps them
    /// in memory only, so `/restart` hands them to the next one.
    #[serde(default)]
    pub config_changes: Vec<ConfigPatch>,
    /// The `/rewind` rows, and the line above them ([`rewind_note`]).
    #[serde(default)]
    pub rewinds: Vec<RewindRowView>,
    #[serde(default)]
    pub rewind_note: String,
    /// The session's persona (`None` when none is set): the agent picker's
    /// clear row is marked current then ([`PERSONA_CLEAR_LABEL`]).
    #[serde(default)]
    pub persona: Option<String>,
    /// The tasks screen rows: every task session in list order, each with
    /// its summary ([`TaskRowView`]).
    #[serde(default)]
    pub task_rows: Vec<TaskRowView>,
    /// Background shell commands for the same screen, newest first, running
    /// ones before settled ones.
    pub job_rows: Vec<JobRowView>,
    /// This chat's `/loop` or `/schedule`, when one is set.
    pub wake: Option<teumi_protocol::WakeWire>,
    /// The output last asked for (`job_output`).
    pub job_output: Option<JobOutputView>,
    pub last_seq: u64,
    pub last_error: Option<String>,
    /// The same error in the provider's own words, for a client that explains
    /// it ([`teumi_view::errors::explain`]).
    #[serde(skip)]
    pub raw_error: Option<String>,
    /// Whether the error is still the case ([`SessionViewModel::error_holds`]).
    #[serde(skip)]
    pub error_holds: bool,
    pub last_note: Option<String>,
    /// See [`SessionViewModel::note_seq`].
    #[serde(default)]
    pub note_seq: u64,
    pub oauth: Option<OAuthProgressView>,
    /// Committed transcript, rendered (`RenderedRow.lines` is display-
    /// ready; `entry` is the typed row for rich shells).
    pub history: Vec<RenderedRow>,
}

/// Whether the conversation already has the live call `event` (its message
/// was committed while the turn goes on).
fn committed(history: &[RenderedRow], event: &ToolEvent) -> bool {
    event.call_id.is_some()
        && history.iter().rev().take(200).any(|row| match &row.entry {
            TranscriptEntry::ToolSummary { events, .. } => {
                events.iter().any(|done| done.call_id == event.call_id)
            }
            _ => false,
        })
}

impl ViewModelSnapshot {
    pub fn from_vm(vm: &SessionViewModel) -> Self {
        let detail = tool_detail_events(vm);
        // The shared cache-hit arithmetic (None before any tokens).
        let session_cache_pct = teumi_view::cache_hit_pct(&vm.cumulative_usage);
        let routed = vm.turn_model.as_ref().filter(|_| vm.running);
        let mut parts = Vec::new();
        let mut part = |kind, text: String| parts.push(StatusPart { kind, text });
        part(
            StatusKind::Model,
            match routed {
                Some(model) => model.clone(),
                // Nothing is signed in: no model can answer, so none is named.
                None if vm.provider_setup.is_some() || vm.model.is_empty() => "teumi".to_string(),
                None if vm.model_auto => MODEL_AUTO_LABEL.to_string(),
                None => vm.model.clone(),
            },
        );
        // The effort sits next to the model, and only when set (H7a).
        if let Some(effort) = vm.effort {
            part(StatusKind::Setting, format!("effort {}", effort.label()));
        }
        part(
            StatusKind::Usage,
            format!("{} tok", vm.cumulative_usage.total()),
        );
        if let Some(pct) = session_cache_pct {
            part(StatusKind::Usage, format!("cache {pct:.0}%"));
        }
        // What output trimming saved, once it has saved anything.
        if let Some(label) = teumi_view::trimmed_label(vm.trimmed_bytes) {
            part(StatusKind::Usage, label);
        }
        // Turn and tool counts are on the status surface at all times
        // (AGENTS.md shared invariant 4), zero included.
        part(
            StatusKind::Usage,
            teumi_view::turns_label(vm.turns_completed),
        );
        part(
            StatusKind::Usage,
            teumi_view::tools_label(vm.tool_calls_total),
        );
        part(
            StatusKind::Setting,
            approval_mode_label(vm.approval_mode).to_string(),
        );
        // Phase shows only in plan (build is the quiet default); the
        // context meter shows whenever the window is known.
        if vm.phase == Phase::Plan {
            part(StatusKind::Setting, phase_label(vm.phase).to_string());
        }
        let context = context_label(vm.context);
        if !context.is_empty() {
            let high = vm.context.is_some_and(|g| {
                g.window > 0
                    && g.used.saturating_mul(100).saturating_add(g.window / 2) / g.window
                        >= CONTEXT_WARNING_PCT
            });
            part(
                if high {
                    StatusKind::ContextHigh
                } else {
                    StatusKind::Context
                },
                context,
            );
        }
        // First among the warnings: the agent moves the user's own pointer.
        if vm.screen.is_some() {
            part(StatusKind::Warning, SCREEN_LABEL.to_string());
        }
        // With autocompaction off nothing rescues a full context, so the
        // status line says so (on is the quiet default).
        if vm.auto_compact == Some(false) {
            part(StatusKind::Warning, AUTO_COMPACT_OFF_LABEL.to_string());
        }
        // Trimming on is the quiet default; off costs tokens, so say it.
        if vm.trim_output == Some(false) {
            part(StatusKind::Warning, TRIM_OFF_LABEL.to_string());
        }
        if let Some(folder) = session_folder_name(vm) {
            part(StatusKind::Folder, format!("in {folder}"));
        }
        if vm.paused {
            part(StatusKind::Warning, PAUSED_LABEL.to_string());
        }
        // Commands still running in the background, hidden at zero.
        let running = vm.jobs.iter().filter(|j| job_runs(j)).count();
        if running > 0 {
            part(StatusKind::Setting, jobs_running_label(running));
        }
        if let Some(wake) = &vm.wake {
            part(StatusKind::Setting, wake_label(wake));
        }
        // How many files the run left changed (`*3`), hidden at zero.
        if let Some(dirty) = vm.workspace_dirty.filter(|n| *n > 0) {
            part(StatusKind::Folder, teumi_view::dirty_label(dirty));
        }
        let status_line = parts
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
        let shown_provider = match routed {
            Some(model) if *model != vm.model => vm
                .models
                .iter()
                .find(|m| m.id == *model)
                .map(|m| m.provider.clone())
                .unwrap_or_default(),
            None if vm.model_auto || vm.provider_setup.is_some() => String::new(),
            _ => vm.provider.clone(),
        };
        let (model, provider) = if vm.provider_setup.is_some() {
            (String::new(), vm.provider.clone())
        } else if vm.model_auto {
            (MODEL_AUTO_NAME.to_string(), vm.provider.clone())
        } else {
            (vm.model.clone(), vm.provider.clone())
        };
        Self {
            connection: vm.connection,
            connection_label: connection_label(&vm.connection).to_string(),
            session_id: vm.session_id,
            server_version: vm.server_version.clone(),
            running: vm.running,
            running_label: match (vm.running, &vm.retry) {
                _ if vm.paused => PAUSED_LABEL.to_string(),
                (true, Some(notice)) => retry_label(notice),
                (true, None) => "running".to_string(),
                (false, _) => "idle".to_string(),
            },
            status_line,
            status_parts: parts,
            shown_provider,
            todo_rows: todo_rows(&vm.history, vm.running),
            streaming_text: vm.streaming_text.clone(),
            streaming_reasoning: vm.streaming_reasoning.clone(),
            show_reasoning: vm.show_reasoning,
            tool_lines: vm
                .turn_tools
                .iter()
                .flat_map(|event| {
                    let title = teumi_view::tool_block_title(&titled(event, &vm.tool_calls));
                    let output = teumi_view::live_output(event, teumi_view::LIVE_OUTPUT_LINES);
                    let output = output.iter().map(|l| format!("{TOOL_PREVIEW_INDENT}{l}"));
                    std::iter::once(title).chain(output)
                })
                .collect(),
            live_tools: {
                let mut events: Vec<ToolEvent> = vm
                    .turn_tools
                    .iter()
                    .filter(|event| !committed(&vm.history, event))
                    .map(|event| titled(event, &vm.tool_calls))
                    .collect();
                fill_changes(&mut events, &vm.tool_calls);
                events
            },
            turn_finished: vm.turn_finished,
            turn_summary_line: vm.turn_summary_line(),
            // The raw provider error follows the tool rows, so the panel
            // keeps what the one-line error left out.
            tool_detail: {
                let mut rows = tool_detail_rows(detail, &vm.tool_calls);
                // The newest turn's model calls, one row each.
                if let Some(TranscriptEntry::Usage { calls, .. }) = vm
                    .history
                    .iter()
                    .rev()
                    .map(|row| &row.entry)
                    .find(|entry| matches!(entry, TranscriptEntry::Usage { .. }))
                {
                    rows.extend(teumi_view::turn_call_rows(calls));
                }
                if let Some(raw) = &vm.last_error {
                    rows.extend(teumi_view::error_detail_rows(raw, ERROR_DETAIL_WIDTH));
                }
                rows
            },
            tool_detail_title: if detail.is_empty() {
                String::new()
            } else {
                teumi_view::tool_summary_line(detail)
            },
            // The live tree; no clock, so a snapshot only changes when a
            // row does. The committed block carries elapsed times.
            subagent_rows: teumi_view::agents::agent_tree(&vm.subagents, None),
            // The same order as `subagent_rows`, so row i opens agent i.
            agents: teumi_view::agents::agent_tree_order(&vm.subagents)
                .into_iter()
                .map(|(index, _)| AgentRowView::from_row(&vm.subagents[index]))
                .collect(),
            pending_approval: vm.pending_approvals.front().cloned(),
            approval_mode: vm.approval_mode,
            approval_mode_label: approval_mode_label(vm.approval_mode).to_string(),
            sandbox: sandbox_label(vm.sandbox).to_string(),
            sandbox_policy: vm.sandbox,
            phase: vm.phase,
            effort: vm.effort,
            session_rows: vm
                .sessions
                .iter()
                .map(|meta| {
                    let running = meta.task_state.as_deref() == Some("running")
                        || (vm.running && vm.session_id == Some(meta.id));
                    session_row(meta, running)
                })
                .collect(),
            allow_tools: vm.allow_tools.clone(),
            remembered: vm.remembered.clone().unwrap_or_default(),
            secrets: vm.secrets.clone(),
            deny_tools: vm.deny_tools.clone(),
            queued: vm.queued.clone(),
            pending_steers: vm.pending_steers.clone(),
            plan_pending: vm.plan_pending.clone(),
            phase_label: phase_label(vm.phase).to_string(),
            effort_label: effort_label(vm.effort),
            context_label: context_label(vm.context),
            context_gauge: vm.context,
            compaction_note: with_trim_note(
                compaction_note(
                    vm.context,
                    vm.context_limit,
                    vm.auto_compact,
                    vm.compact_threshold,
                ),
                vm.trim_output,
            ),
            rules: vm
                .rules
                .iter()
                .map(|rule| format!("{} {}", rule.effect, rule.spec))
                .collect(),
            model_roles: model_role_rows(&vm.roles),
            history_dropped: vm.history_dropped,
            cumulative_usage: vm.cumulative_usage,
            cumulative_tokens: vm.cumulative_usage.total(),
            session_cache_pct,
            turns_completed: vm.turns_completed,
            tool_calls_total: vm.tool_calls_total,
            models: vm
                .models
                .iter()
                .map(|row| model_row(row, &model, &provider))
                .collect(),
            model,
            provider,
            goal: vm.goal.clone(),
            folder: vm.folder.clone(),
            sessions: vm.sessions.clone(),
            automations: vm.automations.clone(),
            providers: vm.providers.clone(),
            provider_setup: vm.provider_setup.clone(),
            router_defaults: vm.router_defaults.clone(),
            project_commands: vm.project_commands.clone(),
            personas: vm
                .personas
                .iter()
                .map(|persona| persona_row(persona, vm.persona.as_deref()))
                .collect(),
            persona: vm.persona.clone(),
            styles: style_rows(&vm.styles, vm.style.as_deref()),
            skills: vm.skills.iter().map(skill_row).collect(),
            skills_note: skills_note(&vm.skills),
            house_rules: vm.house_rules.clone(),
            rule_draft: vm.rule_draft.clone(),
            sync: sync_rows(vm.sync.as_deref().unwrap_or_default()),
            sync_note: sync_note(vm.sync.as_deref(), &vm.sync_said),
            diff: vm.diff.clone(),
            diff_seq: vm.diff_seq,
            side: vm.side.view(),
            agent_log: vm.agent_log.as_ref().map(|log| log.view.clone()),
            work: WorkView {
                turns: vm.turns.list.clone(),
                ..vm.work.clone()
            },
            past_agents: vm.past_agents.iter().map(AgentRowView::from_row).collect(),
            paused: vm.paused,
            feedback: vm.feedback.clone(),
            config_changes: vm.config_changes.of(vm.session_id),
            rewinds: vm.rewind_points.iter().flatten().map(rewind_row).collect(),
            rewind_note: rewind_note(vm.rewind_points.as_deref()),
            task_rows: vm
                .sessions
                .iter()
                .filter(|meta| meta.task_branch.as_deref().is_some_and(|b| !b.is_empty()))
                .map(|meta| {
                    let running = meta.task_state.as_deref() == Some("running")
                        || (vm.running && vm.session_id == Some(meta.id));
                    TaskRowView {
                        session_id: meta.id,
                        text: task_row(meta, running),
                        summary: vm
                            .task_statuses
                            .get(&meta.id)
                            .map(|status| task_status_summary(status.ahead, &status.files))
                            .unwrap_or_default(),
                    }
                })
                .collect(),
            job_rows: job_rows(&vm.jobs),
            wake: vm.wake.clone(),
            job_output: vm.job_output.clone(),
            last_seq: vm.last_seq,
            last_error: vm
                .last_error
                .as_deref()
                .map(teumi_view::provider_error_line),
            raw_error: vm.last_error.clone(),
            error_holds: vm.error_holds(),
            last_note: vm.last_note.clone(),
            note_seq: vm.note_seq,
            oauth: vm.oauth.clone(),
            // Rows are rendered at commit time (`commit`/`fold_snapshot`);
            // this is a plain clone per poll, never a re-render. (The one
            // commit outside the per-event flow is the held ToolSummary
            // tail at the turn boundary — `FoldState::flush_tools` — and
            // it renders exactly the same once.)
            history: vm.history.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Incremental folding state (Event frames through ReplayFolder)
// ---------------------------------------------------------------------------

/// Bookkeeping for folding live `Event` frames: a
/// [`teumi_view::ReplayFolder`] IS the replay algorithm, so `fold_event`
/// is a single `folder.push` (O(new rows), never a re-replay of the log)
/// and a live fold groups tools exactly like a whole-log `replay` by
/// construction. The mobile-only bits (streaming-buffer clears, usage
/// accumulation, the committed-tools guard) stay here, fed from the
/// entries each push returns.
///
/// The folder holds a trailing run of `ToolResult` events open (no
/// summary row yet) until the next boundary event — replay's own
/// end-of-log behavior. `flush_tools` mirrors that flush at the turn
/// boundary: the still-open group is re-folded through `replay` (the
/// naming prefix rides along so call ids recover their tool names), the
/// held summary commits like any other row, and the folder resets to the
/// prefix (the old `reset_to_prefix`) so the next turn starts clean.
#[derive(Default)]
pub(crate) struct FoldState {
    pub tracker: ActivityTracker,
    folder: ReplayFolder,
    /// The naming prefix: the most recent assistant `Message` (it carries
    /// `tool_calls`); replayed into a fresh folder after every reset.
    prefix: Vec<SessionEvent>,
    /// `ToolResult` events of the still-open tool group (the folder
    /// flushed it already once a boundary arrived). Empty at every
    /// boundary; the turn-end flush commits what it holds.
    open_group: Vec<SessionEvent>,
    /// Whether this turn already committed a tool summary (via the
    /// Event/ToolResult path); guards the live-strip commit at turn end
    /// against servers that send both.
    pub committed_tools: bool,
    /// What the agent said in this run, message by message, as it was
    /// committed through the Event path or a snapshot. At `TurnDone` it tells
    /// how much of the run's answer is already on screen: the reply to a
    /// closing check can be a part of it (`teumi_types::closing`).
    said: Vec<String>,
    /// When the current run's task landed (epoch ms), to time its footer.
    turn_started_ms: Option<u64>,
    /// The tool calls of the current and the closing run (name and
    /// arguments by call id): a run's tool group commits when the NEXT task
    /// lands, after the view's own map was cleared, and still needs them to
    /// name what each edit changed.
    calls: BTreeMap<String, ToolCall>,
}

impl FoldState {
    /// Commit what the folder still holds open (end of the current tool
    /// group), then reset it to the naming prefix.
    pub fn flush_tools(&mut self, vm: &mut SessionViewModel) {
        if !self.open_group.is_empty() {
            let mut log = Vec::with_capacity(self.prefix.len() + self.open_group.len());
            log.extend_from_slice(&self.prefix);
            log.extend_from_slice(&self.open_group);
            // The prefix's own rows committed when it was folded live;
            // only the group's held summary is new.
            let entries = replay(&log);
            let skip = replay(&self.prefix).len().min(entries.len());
            for entry in &entries[skip..] {
                if matches!(entry, TranscriptEntry::ToolSummary { .. }) {
                    self.committed_tools = true;
                }
                commit(vm, self.timed(entry.clone()));
            }
        }
        self.reset_to_prefix();
    }

    /// Lands the turn footer of a run that ended without a terminal trace
    /// (nothing when the trace already closed it).
    pub fn finish_turn_footer(&mut self, vm: &mut SessionViewModel) {
        let landed: Vec<TranscriptEntry> = self.folder.finish_turn().to_vec();
        for entry in landed {
            commit(vm, self.timed(entry));
        }
    }

    /// A committed tool summary with each call's live duration (the log
    /// carries no times; the live tracker measured them by call id).
    fn timed(&self, mut entry: TranscriptEntry) -> TranscriptEntry {
        // The turn footer's time: the run's wall clock when it was seen live
        // (a replay only knows the model time).
        if let (TranscriptEntry::Usage { elapsed_ms, .. }, Some(started)) =
            (&mut entry, self.turn_started_ms)
        {
            if let Some(now) = teumi_view::now_epoch_ms() {
                *elapsed_ms = Some(now.saturating_sub(started));
            }
        }
        if let TranscriptEntry::ToolSummary { events, .. } = &mut entry {
            fill_changes(events, &self.calls);
            for event in events.iter_mut().filter(|e| e.ms.is_none()) {
                event.ms = self
                    .tracker
                    .turn_tools
                    .iter()
                    .find(|live| live.call_id.is_some() && live.call_id == event.call_id)
                    .and_then(|live| live.ms);
            }
        }
        entry
    }

    /// Reset the folder to the naming prefix: the group's rows are all
    /// committed by now, so later events fold from the prefix forward
    /// (a fresh tool run, named by the prefix's `tool_calls`).
    fn reset_to_prefix(&mut self) {
        self.folder.reset_naming();
        for event in &self.prefix {
            // The prefix's own rows committed when it was folded live;
            // only the folder's naming state (call ids) matters here.
            let _ = self.folder.push(event);
        }
        self.open_group.clear();
    }

    /// Fold one live `SessionEvent` into committed rows.
    pub fn fold_event(&mut self, vm: &mut SessionViewModel, event: SessionEvent) {
        let mut new_run = false;
        // A persisted task echo settles its pending steer (the server
        // injects a steer as a `Task` event, same text): the pending echo
        // gives way to the committed row below, in transcript order.
        if let SessionEvent::Task { text, .. } = &event {
            let typed = teumi_types::typed_task(text);
            if let Some(index) = vm
                .pending_steers
                .iter()
                .position(|steer| steer == text || steer.trim() == typed)
            {
                vm.pending_steers.remove(index);
            } else {
                // A new run (not a steer into the live one): no turn has
                // picked a model or called a tool yet.
                vm.turn_model = None;
                vm.tool_calls.clear();
                vm.turn_finished = None;
                self.turn_started_ms = teumi_view::now_epoch_ms();
                new_run = true;
                self.said.clear();
            }
        }
        if let SessionEvent::ModelSelected { model, .. } = &event {
            vm.turn_model = Some(model.clone());
        }
        if let SessionEvent::Message { message, .. } = &event {
            for call in &message.tool_calls {
                vm.tool_calls.insert(call.id.clone(), call.clone());
                self.calls.insert(call.id.clone(), call.clone());
            }
        }
        // A persisted assistant message supersedes the streamed buffer
        // (the replayed row carries the authoritative text).
        if let SessionEvent::Message { message, .. } = &event {
            if message.role == Role::Assistant {
                vm.streaming_text.clear();
                vm.streaming_reasoning.clear();
                if !message.content.trim().is_empty() {
                    self.said.push(message.content.clone());
                }
            }
        }
        // The single incremental push: the folder returns exactly the
        // rows this event lands (a boundary event flushes the open tool
        // group first, a ToolResult joins it). A trailing ToolSummary
        // stays open inside the folder until the next boundary — the
        // old `held` bookkeeping, done by the shared fold.
        let landed: Vec<TranscriptEntry> = self.folder.push(&event).to_vec();
        for entry in landed {
            if matches!(entry, TranscriptEntry::ToolSummary { .. }) {
                self.committed_tools = true;
            }
            commit(vm, self.timed(entry));
        }
        if new_run {
            // The closing run's groups just committed with their changes.
            self.calls.clear();
        }
        if let SessionEvent::ToolResult { outcome, .. } = &event {
            vm.trimmed_bytes += teumi_view::trimmed_bytes(outcome);
        }
        // Usage accounting: persisted Usage events are ground truth.
        if let SessionEvent::Usage { usage, .. } = event {
            vm.cumulative_usage.input_tokens += usage.input_tokens;
            vm.cumulative_usage.output_tokens += usage.output_tokens;
            vm.cumulative_usage.cached_input_tokens += usage.cached_input_tokens;
        }
        // Track the open group for the turn-end flush (`flush_tools`):
        // the naming prefix rolls forward on every persisted assistant
        // message, and ToolResults accumulate until the next boundary
        // clears them.
        match &event {
            SessionEvent::ToolResult { .. } => self.open_group.push(event),
            SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
                self.prefix = vec![event];
                self.open_group.clear();
            }
            _ => self.open_group.clear(),
        }
    }

    /// Reset everything from a snapshot's live half.
    pub fn seed_from_live(&mut self, vm: &mut SessionViewModel, live: &LiveState) {
        self.tracker = ActivityTracker {
            turn_tools: live.turn_tools.clone(),
            subagents: live.subagents.iter().map(SwarmRow::from).collect(),
            past: match &live.past_subagents[..] {
                // An older server sends none: the ones seen so far stay.
                [] => {
                    let again = |id: &str| live.subagents.iter().any(|row| row.id == id);
                    let mut past = std::mem::take(&mut self.tracker.past);
                    past.retain(|row| !again(&row.id));
                    past
                }
                past => past.iter().map(SwarmRow::from).collect(),
            },
            screen: live.screen.clone(),
        };
        vm.screen = self.tracker.screen.clone();
        vm.turn_tools = self.tracker.turn_tools.clone();
        vm.subagents = self.tracker.subagents.clone();
        vm.past_agents = self.tracker.past.clone();
        self.folder.reset();
        self.prefix.clear();
        self.open_group.clear();
        // A mid-run snapshot has already committed the run's tool groups from
        // the log (replay flushes even the open one), and the live strip
        // seeded above lists the same calls. Without the mark the turn end
        // would commit the strip as a second summary row.
        self.committed_tools = live.running && run_tools_committed(&vm.history, &live.turn_tools);
        self.said.clear();
    }

    /// Fold one live `Tool` frame through the canonical tracker.
    pub fn fold_tool(&mut self, vm: &mut SessionViewModel, activity: &ToolActivity) {
        self.tracker.on_tool(activity);
        vm.turn_tools = self.tracker.turn_tools.clone();
        vm.subagents = self.tracker.subagents.clone();
        vm.past_agents = self.tracker.past.clone();
        vm.screen = self.tracker.screen.clone();
    }

    /// Fold what a running command printed last.
    pub fn fold_output(&mut self, vm: &mut SessionViewModel, call_id: &str, text: &str) {
        if self.tracker.on_output(call_id, text) {
            vm.turn_tools = self.tracker.turn_tools.clone();
        }
    }
}

/// Whether the committed rows already hold a tool summary of the run in
/// progress: one after the run's last task row, or one that names a call of
/// the live strip (a steer lands as a task row in the middle of a run).
fn run_tools_committed(history: &[RenderedRow], live: &[ToolEvent]) -> bool {
    let run_start = history
        .iter()
        .rposition(|row| matches!(row.entry, TranscriptEntry::Task { .. }))
        .map_or(0, |at| at + 1);
    history.iter().enumerate().any(|(at, row)| {
        let TranscriptEntry::ToolSummary { events, .. } = &row.entry else {
            return false;
        };
        at >= run_start
            || events.iter().any(|done| {
                done.call_id.is_some() && live.iter().any(|event| event.call_id == done.call_id)
            })
    })
}

/// Append a committed row to history and the drain queue, rendering the
/// shared strings ONCE here (a poll clones the finished rows; it never
/// re-runs `entry_lines`). Both stores drop their oldest rows past
/// [`HISTORY_CAP`].
pub(crate) fn commit(vm: &mut SessionViewModel, mut entry: TranscriptEntry) {
    if let TranscriptEntry::ToolSummary { events, .. } = &mut entry {
        fill_changes(events, &vm.tool_calls);
    }
    if let TranscriptEntry::ToolSummary { events, .. } = &entry {
        vm.last_tool_turn = events.clone();
    }
    vm.turns.add(&entry);
    if entry == TranscriptEntry::Steered {
        return;
    }
    vm.history.push(rendered_row(&entry));
    vm.history_dropped += cap_rows(&mut vm.history);
    vm.new_entries.push(entry);
    cap_rows(&mut vm.new_entries);
}

impl SessionViewModel {
    /// The commands and skills of the server's folder are `rows` now.
    pub(crate) fn set_server_commands(&mut self, rows: Vec<teumi_protocol::CommandWire>) {
        self.server_commands = rows;
        if !self.own_commands {
            self.project_commands = self.server_commands.clone();
        }
    }
}

/// Fold a snapshot: `replay(events)` replaces the committed history in
/// full, the live half seeds the in-flight view, and the naming prefix
/// rolls forward from the log. Usage resets to the snapshot's cumulative
/// value so a reconnect never double-counts.
pub(crate) fn fold_snapshot(
    vm: &mut SessionViewModel,
    fold: &mut FoldState,
    session_id: Uuid,
    last_seq: u64,
    events: &[SessionEvent],
    live: &LiveState,
) {
    if vm.session_id != Some(session_id) {
        fold.tracker.past.clear();
        vm.agent_log = None;
        vm.work.file = None;
    }
    // An answer that a lost link swallowed is asked for again.
    if let Some(log) = &mut vm.agent_log {
        log.waiting = false;
    }
    vm.session_id = Some(session_id);
    vm.side.about(session_id);
    vm.last_seq = vm.last_seq.max(last_seq);
    // Snapshot replay becomes the committed history: rendered once here,
    // never again per poll. (The `new_entries` batch carries the typed
    // entries for incremental shells.)
    let mut entries = if live.running {
        replay(events)
    } else {
        teumi_view::replay_idle(events)
    };
    // Every call in the log (not only the latest run's) names its change.
    let mut all_calls: BTreeMap<String, ToolCall> = BTreeMap::new();
    for event in events {
        if let SessionEvent::Message { message, .. } = event {
            for call in &message.tool_calls {
                all_calls.insert(call.id.clone(), call.clone());
            }
        }
    }
    for entry in &mut entries {
        if let TranscriptEntry::ToolSummary { events, .. } = entry {
            fill_changes(events, &all_calls);
        }
    }
    vm.turns = Turns::of(&entries);
    // The answers were about the log before. The page keeps its lines until
    // new ones are there.
    vm.work = WorkView {
        file: vm.work.file.take(),
        epoch: vm.work.epoch + 1,
        ..WorkView::default()
    };
    entries.retain(|entry| *entry != TranscriptEntry::Steered);
    let rows: Vec<RenderedRow> = entries.iter().map(rendered_row).collect();
    // Same rule as `commit`: the newest replayed tool group, or none.
    vm.last_tool_turn = entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            TranscriptEntry::ToolSummary { events, .. } => Some(events.clone()),
            _ => None,
        })
        .unwrap_or_default();
    // The latest run's routed model and tool calls (since its last task;
    // a snapshot cannot tell a steer from a new task, so a steer starts
    // over, which only drops older previews).
    vm.turn_model = None;
    vm.tool_calls.clear();
    for event in events {
        match event {
            SessionEvent::Task { .. } => {
                vm.turn_model = None;
                vm.tool_calls.clear();
            }
            SessionEvent::ModelSelected { model, .. } => vm.turn_model = Some(model.clone()),
            SessionEvent::Message { message, .. } => {
                for call in &message.tool_calls {
                    vm.tool_calls.insert(call.id.clone(), call.clone());
                }
            }
            _ => {}
        }
    }
    // A turn that ended leaves an answer with no tool calls as the last
    // message. A server that stopped mid-turn leaves something else.
    vm.turn_finished = events.iter().rev().find_map(|event| match event {
        SessionEvent::Task { .. } => Some(false),
        SessionEvent::Message { message, .. } => {
            Some(message.role == Role::Assistant && message.tool_calls.is_empty())
        }
        _ => None,
    });
    if live.running {
        vm.turn_finished = None;
    } else if vm.turn_finished == Some(false) {
        vm.turns.end(TurnEnd::Stopped);
    }
    vm.snapshots += 1;
    vm.went_on_enough = went_on_enough(events);
    vm.history = rows;
    vm.new_entries = entries;
    // The replay is the whole session: what the cap drops here is the count.
    vm.history_dropped = cap_rows(&mut vm.history);
    cap_rows(&mut vm.new_entries);
    vm.streaming_text = live.streaming_text.clone();
    // Reasoning is opt-in (invariant 5): a snapshot's live reasoning
    // buffer only seeds when the user asked for it, same as the fold's
    // delta gate. `streaming_text` always seeds — text streaming is on
    // by definition.
    vm.streaming_reasoning = if vm.show_reasoning {
        live.streaming_reasoning.clone()
    } else {
        String::new()
    };
    vm.running = live.running;
    vm.retry = None;
    vm.model = live.model.clone();
    vm.provider = live.provider.clone();
    vm.model_auto = live.model_auto;
    vm.own_commands = live.commands.is_some();
    vm.project_commands = match &live.commands {
        Some(own) => own.clone(),
        None => vm.server_commands.clone(),
    };
    vm.folder = live.folder.clone();
    let listed = vm.sessions.iter_mut().find(|row| row.id == session_id);
    if let (Some(row), Some(folder)) = (listed, &live.folder) {
        row.working_dir = Some(folder.clone());
    }
    vm.goal = live.goal.clone();
    vm.persona = live.persona.clone();
    vm.style = live.style.clone();
    // H1-H9b: queue, steer echoes, phase, plan, context and rules are the
    // snapshot's whole truth (a reattach never keeps stale values).
    vm.queued = live.queued.clone();
    vm.pending_steers.clear();
    vm.phase = live.phase.unwrap_or_default();
    vm.effort = live.effort;
    // The Snapshot carries only the pending flag: the plan is the newest of
    // the log.
    vm.plan_pending = live
        .plan_pending
        .then(|| PendingPlanView::new(teumi_types::newest_plan(events)));
    vm.context = live.context;
    vm.workspace_dirty = live.workspace_dirty;
    vm.jobs = live.jobs.clone();
    vm.wake = live.wake.clone();
    vm.job_output = None;
    vm.context_limit = live.max_input_tokens;
    vm.auto_compact = live.auto_compact;
    vm.compact_threshold = live.compact_threshold;
    vm.trim_output = live.trim_output;
    vm.rules = live.rules.clone();
    // The model roles are the snapshot's whole truth too (absent on the
    // wire means every role unset).
    vm.roles = live.roles.clone();
    // C5: the server's real approval mode and sandbox (an absent field
    // keeps the client's default), and the server's allow/deny lists, so
    // the tool editor starts from what the server holds.
    if let Some(mode) = live.approval_mode {
        vm.approval_mode = Some(mode);
    }
    if let Some(policy) = live.sandbox {
        vm.sandbox = policy;
    }
    vm.allow_tools = live.allow.clone();
    vm.remembered = live.remembered.clone();
    vm.secrets = live.secrets.clone();
    vm.paused = live.paused;
    vm.deny_tools = live.deny.clone();
    vm.cumulative_usage = live.cumulative_usage;
    // The snapshot is the whole truth for approvals: its pending requests
    // replace whatever was queued before the reattach. `pending_approvals`
    // lists every queued request when more than one is waiting; the single
    // field is the front one, and all an older server sends. Both are
    // queued (front first): a repeated id replaces its entry in place.
    vm.pending_approvals.clear();
    for PendingApproval {
        request_id,
        call,
        agent,
        deadline_ms,
    } in live
        .pending_approval
        .iter()
        .chain(live.pending_approvals.iter())
    {
        enqueue_approval(vm, request_id.clone(), call, agent.as_deref(), *deadline_ms);
    }
    // Counters are re-derived from the log, not accumulated onto the old
    // values (a reattach would otherwise double-count).
    let (turns, tool_calls) = count_log(events);
    vm.turns_completed = turns;
    vm.tool_calls_total = tool_calls;
    vm.trimmed_bytes = teumi_view::trimmed_totals(events).0;
    fold.seed_from_live(vm, live);
    // Last: a result that comes now is named by the answer that asked for it.
    fold.prefix = events
        .iter()
        .rev()
        .find(|event| {
            matches!(
                event,
                SessionEvent::Message {
                    message,
                    ..
                } if message.role == Role::Assistant
            )
        })
        .cloned()
        .into_iter()
        .collect();
    fold.reset_to_prefix();
    let run = events
        .iter()
        .rposition(|event| matches!(event, SessionEvent::Task { .. }))
        .unwrap_or(0);
    for event in &events[run..] {
        // What the reply to a closing check is depends on what came before.
        fold.folder.follow(event);
        if let SessionEvent::Message { message, .. } = event {
            if message.role == Role::Assistant && !message.content.trim().is_empty() {
                fold.said.push(message.content.clone());
            }
        }
    }
}

/// Session counters from a persisted log, the same units the live
/// `TurnDone` summary reports: one model turn per per-turn `TurnTrace`
/// record (verifier records and the terminal stop record are not turns),
/// and one tool call per `ToolResult` (the engine appends one per executed
/// call).
pub(crate) fn count_log(events: &[SessionEvent]) -> (u32, u32) {
    let mut turns = 0u32;
    let mut tool_calls = 0u32;
    for event in events {
        match event {
            SessionEvent::TurnTrace {
                verifier: None,
                failure_label: None,
                ..
            } => turns += 1,
            SessionEvent::ToolResult { .. } => tool_calls += 1,
            _ => {}
        }
    }
    (turns, tool_calls)
}

/// Queue an approval request. A repeat of an id already queued replaces
/// that entry in place (no double prompt for one request).
pub(crate) fn enqueue_approval(
    vm: &mut SessionViewModel,
    request_id: String,
    call: &ToolCall,
    agent: Option<&str>,
    deadline_ms: Option<u64>,
) {
    let mut view = PendingApprovalView::for_agent(request_id, call, agent);
    view.deadline_ms = deadline_ms;
    view.offer_command(vm.remembered.as_deref());
    match vm
        .pending_approvals
        .iter()
        .position(|p| p.request_id == view.request_id)
    {
        Some(index) => vm.pending_approvals[index] = view,
        None => vm.pending_approvals.push_back(view),
    }
}

/// Remove one request from the queue wherever it sits. Unknown ids are a
/// no-op (the server echo of an answer the client already removed).
pub(crate) fn resolve_approval(vm: &mut SessionViewModel, request_id: &str) {
    vm.pending_approvals.retain(|p| p.request_id != request_id);
}

/// What `answer` has beyond the messages that make it up, in their order;
/// `None` when it begins with none of them.
fn beyond<'a>(answer: &'a str, said: &[String]) -> Option<&'a str> {
    let after = |text: &'a str, message: &String| {
        let rest = text.strip_prefix(message.trim())?;
        (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
    };
    // An earlier message can happen to be the answer's first words: the
    // longest that fits is meant.
    let fits = |(_, message): &(usize, &String)| after(answer.trim(), message).is_some();
    let (first, message) = (said.iter().enumerate().filter(fits)).max_by_key(|(_, m)| m.len())?;
    let rest = after(answer.trim(), message)?;
    let more = said[first + 1..].iter();
    Some(more.fold(rest, |rest, message| after(rest, message).unwrap_or(rest)))
}

/// `TurnDone`: held tool rows commit, the streaming buffer commits as the
/// assistant turn (or the summary answer when the server never streamed),
/// the swarm block commits, and the live view goes idle.
pub(crate) fn fold_turn_done(
    vm: &mut SessionViewModel,
    fold: &mut FoldState,
    summary: &WireRunSummary,
) {
    fold.flush_tools(vm);
    // TUI parity: the turn's live tool strip lands as ONE grouped summary
    // line, committed before the answer — unless the Event path already
    // committed one.
    if !fold.committed_tools && !fold.tracker.turn_tools.is_empty() {
        commit(
            vm,
            TranscriptEntry::ToolSummary {
                line: teumi_view::tool_summary_line(&fold.tracker.turn_tools),
                events: fold.tracker.turn_tools.clone(),
            },
        );
    }
    fold.committed_tools = false;
    let mut text = std::mem::take(&mut vm.streaming_text);
    let said = std::mem::take(&mut fold.said);
    if text.is_empty() {
        text = summary.answer.clone();
    }
    // The answer usually reached the transcript already, as the persisted
    // assistant message. Its rows need not equal `summary.answer`: the
    // engine may append a note to the answer (verification skipped, spend
    // cap), and replay splits a `modron-ui` block into its own rows and
    // trims a leading newline. So the test is against the message's own
    // text, not against the last row; only what the engine added after
    // the message is new, and it lands as a note. An answer of two messages
    // (a summary, and what a closing check adds to it) is on screen as both.
    match beyond(&text, &said) {
        Some(rest) => {
            let rest = rest.trim();
            if !rest.is_empty() {
                commit(
                    vm,
                    TranscriptEntry::Note {
                        text: rest.to_string(),
                    },
                );
            }
        }
        None => {
            // Servers that persist the assistant message AND send TurnDone
            // would double-commit; the identical last assistant row
            // suppresses that (an attach between the two frames).
            let last_assistant = vm.history.iter().rev().find_map(|row| match &row.entry {
                TranscriptEntry::Assistant { text } => Some(text.as_str()),
                _ => None,
            });
            let already_committed = last_assistant == Some(text.as_str());
            if !text.is_empty() && !already_committed {
                commit(vm, TranscriptEntry::Assistant { text });
            }
        }
    }
    vm.streaming_reasoning.clear();
    let lines = fold.tracker.take_swarm_summary();
    if !lines.is_empty() {
        commit(vm, TranscriptEntry::Swarm { lines });
    }
    fold.finish_turn_footer(vm);
    // The tracker is the source `fold_tool` re-syncs from: clear it with
    // the view, or the next turn's first tool event re-adds this turn's rows.
    fold.tracker.clear_turn();
    vm.turn_tools.clear();
    vm.subagents.clear();
    vm.past_agents = fold.tracker.past.clone();
    vm.pending_steers.clear();
    vm.running = false;
    vm.retry = None;
    vm.pending_approvals.clear();
    vm.turn_finished = Some(true);
    vm.turns_completed += summary.turns;
    vm.tool_calls_total += summary.tool_calls;
}

/// `TurnFailed`/`TurnAborted`: persisted rows commit (they already
/// happened), streaming buffers clear uncommitted (TUI abort parity),
/// and the live view goes idle. `error` surfaces as `last_error`.
pub(crate) fn fold_turn_unfinished(
    vm: &mut SessionViewModel,
    fold: &mut FoldState,
    error: Option<String>,
) {
    let _ = fold.tracker.take_swarm_summary();
    fold.flush_tools(vm);
    // TUI interrupt parity: the partial strip commits as a summary line.
    if !fold.committed_tools && !fold.tracker.turn_tools.is_empty() {
        commit(
            vm,
            TranscriptEntry::ToolSummary {
                line: teumi_view::tool_summary_line(&fold.tracker.turn_tools),
                events: fold.tracker.turn_tools.clone(),
            },
        );
    }
    fold.committed_tools = false;
    fold.said.clear();
    fold.finish_turn_footer(vm);
    vm.streaming_text.clear();
    vm.streaming_reasoning.clear();
    // The tracker is the source `fold_tool` re-syncs from: clear it with
    // the view, or the next turn's first tool event re-adds this turn's rows.
    fold.tracker.clear_turn();
    vm.turn_tools.clear();
    vm.subagents.clear();
    vm.past_agents = fold.tracker.past.clone();
    vm.pending_steers.clear();
    vm.running = false;
    vm.retry = None;
    vm.pending_approvals.clear();
    vm.turn_finished = Some(false);
    vm.turns.end(match error {
        Some(_) => TurnEnd::Failed,
        None => TurnEnd::Stopped,
    });
    if let Some(error) = error {
        vm.turn_error = Some((vm.session_id, error.clone()));
        vm.last_error = Some(error);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_screen_is_asked_for_with_what_it_means_and_warned_of() {
        use super::*;
        let call = ToolCall {
            id: "c".into(),
            name: teumi_view::USE_SCREEN.into(),
            arguments: serde_json::json!({
                "with": "deskdive", "first": "mcp__deskdive__desktop_act",
                "arguments": {"click": "Send\u{202e}"},
            }),
        };
        let asked = PendingApprovalView::new("r".into(), &call);
        let options: Vec<_> = asked.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(options, ["allow for this run", "deny"]);
        assert_eq!(
            asked.args_summary,
            "through deskdive, first mcp__deskdive__desktop_act {\"click\":\"Send?\"}"
        );
        let rows = approval_preview(&call.name, &call.arguments, 6);
        assert!(
            rows[0].contains("can click and type there as you"),
            "{rows:?}"
        );
        assert!(rows[3].contains("Send?"), "{rows:?}");

        let mut vm = SessionViewModel::default();
        let warns = |vm: &SessionViewModel| {
            let state = ViewModelSnapshot::from_vm(vm);
            let label = |p: &StatusPart| p.kind == StatusKind::Warning && p.text == SCREEN_LABEL;
            state.status_parts.iter().any(label)
        };
        let mut fold = FoldState::default();
        let screen = |server: Option<&str>| ToolActivity::Screen {
            server: server.map(str::to_string),
        };
        fold.fold_tool(&mut vm, &screen(Some("deskdive")));
        assert!(warns(&vm));
        fold.fold_tool(&mut vm, &screen(None));
        assert!(!warns(&vm));
    }

    #[test]
    fn goal_label_hides_an_empty_goal_and_cuts_a_long_one() {
        use super::{goal_label, GOAL_MAX_CHARS};
        assert_eq!(goal_label(""), "");
        assert_eq!(goal_label("   "), "");
        assert_eq!(goal_label(" ship it "), "[goal: ship it]");
        let long = "x".repeat(GOAL_MAX_CHARS + 5);
        assert_eq!(
            goal_label(&long),
            format!("[goal: {}\u{2026}]", "x".repeat(GOAL_MAX_CHARS))
        );
    }

    #[test]
    fn context_note_words_the_gauge_tokens_and_cache() {
        use super::context_note;
        assert_eq!(
            context_note("ctx 41% (74k/180k)", 1234, Some(33.0), ""),
            "context: ctx 41% (74k/180k) \u{b7} 1234 tok \u{b7} cache 33%"
        );
        assert_eq!(
            context_note("", 0, None, ""),
            "context: ctx window unknown \u{b7} 0 tok"
        );
        assert_eq!(
            context_note(
                "ctx 1% (2k/180k)",
                9,
                None,
                "limit 180k \u{b7} auto-compact off"
            ),
            "context: ctx 1% (2k/180k) \u{b7} 9 tok \u{b7} limit 180k \u{b7} auto-compact off"
        );
    }

    use super::*;
    use teumi_types::{Message, ToolOutcome};

    fn assistant_with_calls(content: &str, call_id: &str) -> SessionEvent {
        let mut message = Message::assistant(content);
        message.tool_calls = vec![ToolCall {
            id: call_id.into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        }];
        SessionEvent::Message {
            parent_id: None,
            message,
        }
    }

    #[test]
    fn pending_approval_summary_is_the_shared_string() {
        let long = "p".repeat(200);
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": long.clone() }),
        };
        let view = PendingApprovalView::new("r".into(), &call);
        assert_eq!(
            view.args_summary,
            teumi_view::approval_summary("bash", &call.arguments, teumi_view::APPROVAL_SUMMARY_MAX)
        );
        assert!(
            view.args_summary.ends_with(" [+120 chars]"),
            "{}",
            view.args_summary
        );
        // The sheet's expandable block carries the whole call, untruncated.
        assert!(view.arguments_text.contains(&long));

        // Bidi overrides cannot reorder the full-call text either.
        let call = ToolCall {
            id: "c".into(),
            name: "write".into(),
            arguments: serde_json::json!({ "path": "a\u{202e}b" }),
        };
        let view = PendingApprovalView::new("r".into(), &call);
        assert_eq!(view.args_summary, r#"a?b"#);
        assert_eq!(view.arguments_text, r#"{"path":"a?b"}"#);
    }

    /// H3b: a child's ask reads `[agent] <summary>`; the run's own call
    /// keeps the shared summary unchanged.
    #[test]
    fn child_approval_summary_is_prefixed_with_its_agent() {
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls" }),
        };
        let own = PendingApprovalView::new("r".into(), &call);
        assert_eq!(
            own.args_summary,
            PendingApprovalView::for_agent("r".into(), &call, None).args_summary
        );
        let child = PendingApprovalView::for_agent("r".into(), &call, Some("delegate"));
        assert_eq!(
            child.args_summary,
            format!("[delegate] {}", own.args_summary)
        );
        assert_eq!(child.tool, "bash");
    }

    #[test]
    fn deadline_note_appears_only_in_the_last_minute() {
        assert_eq!(approval_deadline_note(None, 0), None);
        assert_eq!(approval_deadline_note(Some(600_000), 0), None);
        assert_eq!(
            approval_deadline_note(Some(60_000), 0).as_deref(),
            Some("auto-denies in 60s")
        );
        assert_eq!(
            approval_deadline_note(Some(10_001), 10_000).as_deref(),
            Some("auto-denies in 1s")
        );
        assert_eq!(
            approval_deadline_note(Some(5_000), 9_000).as_deref(),
            Some("auto-denies in 0s")
        );
    }

    #[test]
    fn the_session_allow_option_names_the_tool_and_deny_stays_last() {
        let call = ToolCall {
            id: "c1".into(),
            name: "edit".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        };
        let view = PendingApprovalView::new("r1".into(), &call);
        let labels: Vec<&str> = view.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            ["allow once", "allow all", "allow edit for session", "deny"]
        );
        assert_eq!(
            view.options.last().map(|o| o.decision),
            Some(Decision::Deny)
        );
    }

    #[test]
    fn decision_labels_match_the_shared_words() {
        assert_eq!(DECISION_LABELS[0], (Decision::AllowOnce, "allow once"));
        assert_eq!(DECISION_LABELS[1], (Decision::AllowAll, "allow all"));
        assert_eq!(
            DECISION_LABELS[2],
            (Decision::AllowTool, "allow tool for session")
        );
        assert_eq!(DECISION_LABELS[3], (Decision::Deny, "deny"));
        for (i, decision) in Decision::ALL.into_iter().enumerate() {
            assert_eq!(DECISION_LABELS[i].0, decision);
            assert_eq!(DECISION_LABELS[i].1, decision.label());
        }
        assert_eq!(approval_mode_label(None), "ask");
        assert_eq!(
            approval_mode_label(Some(ApprovalModeWire::ApproveAll)),
            "yolo"
        );
    }

    /// S6: a snapshot taken while two approvals are queued shows both, in
    /// order; resolving the first leaves the second. A snapshot from an
    /// older server (single field only) still queues its one request.
    #[test]
    fn snapshot_queues_every_pending_approval() {
        let ask = |id: &str| PendingApproval {
            request_id: id.into(),
            call: ToolCall {
                id: format!("call-{id}"),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "ls"}),
            },
            agent: None,
            deadline_ms: None,
        };
        let live = LiveState {
            pending_approval: Some(ask("a")),
            pending_approvals: vec![ask("a"), ask("b")],
            ..LiveState::default()
        };
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        fold_snapshot(&mut vm, &mut fold, Uuid::nil(), 1, &[], &live);
        let ids: Vec<&str> = vm
            .pending_approvals
            .iter()
            .map(|p| p.request_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"]);
        resolve_approval(&mut vm, "a");
        let front = ViewModelSnapshot::from_vm(&vm).pending_approval;
        assert_eq!(front.map(|p| p.request_id), Some("b".to_string()));

        let old = LiveState {
            pending_approval: Some(ask("only")),
            ..LiveState::default()
        };
        fold_snapshot(&mut vm, &mut fold, Uuid::nil(), 2, &[], &old);
        assert_eq!(vm.pending_approvals.len(), 1);
        assert_eq!(vm.pending_approvals[0].request_id, "only");
    }

    #[test]
    fn snapshot_carries_mode_sandbox_and_lists() {
        // C5: attach to a yolo session: the label is yolo, the sandbox and
        // the allow/deny copy come from the server.
        let live = LiveState {
            approval_mode: Some(ApprovalModeWire::ApproveAll),
            sandbox: Some(teumi_types::SandboxPolicy::Bubblewrap),
            allow: vec!["diagnostics".into()],
            deny: vec!["bash".into()],
            ..LiveState::default()
        };
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        fold_snapshot(&mut vm, &mut fold, Uuid::nil(), 1, &[], &live);
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(snap.approval_mode_label, "yolo");
        assert_eq!(snap.sandbox, "bwrap");
        assert_eq!(snap.allow_tools, vec!["diagnostics".to_string()]);
        assert_eq!(snap.deny_tools, vec!["bash".to_string()]);
        assert!(
            snap.status_line.ends_with(" · yolo"),
            "{}",
            snap.status_line
        );

        // An old snapshot without the fields: the label stays at its
        // default (ask) and the lists are empty.
        let mut fresh = SessionViewModel::default();
        fold_snapshot(
            &mut fresh,
            &mut fold,
            Uuid::nil(),
            1,
            &[],
            &LiveState::default(),
        );
        let snap = ViewModelSnapshot::from_vm(&fresh);
        assert_eq!(snap.approval_mode_label, "ask");
        assert!(snap.allow_tools.is_empty() && snap.deny_tools.is_empty());
    }

    /// The option to remember a command: there only where the server keeps
    /// commands and this one can be kept, named, before deny, and gone once
    /// the list covers it.
    #[test]
    fn an_approval_offers_to_remember_its_command() {
        let ask = |command: &str, remembered: Option<Vec<String>>| {
            let live = LiveState {
                remembered,
                pending_approval: Some(PendingApproval {
                    request_id: "r".into(),
                    call: ToolCall {
                        id: "c".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({ "command": command }),
                    },
                    agent: None,
                    deadline_ms: None,
                }),
                ..LiveState::default()
            };
            let mut vm = SessionViewModel::default();
            let mut fold = FoldState::default();
            fold_snapshot(&mut vm, &mut fold, Uuid::nil(), 1, &[], &live);
            vm
        };
        let offered = |vm: &SessionViewModel| {
            let options = &vm.pending_approvals[0].options;
            assert_eq!(options.last().unwrap().decision, Decision::Deny);
            (options.len() == 5).then(|| options[3].label.clone())
        };
        let mut vm = ask("cargo fmt && cargo test 2>&1 | tail -5", Some(vec![]));
        assert_eq!(
            offered(&vm).as_deref(),
            Some("always allow cargo fmt, cargo test in this project")
        );
        set_remembered(&mut vm, Some(vec!["cargo fmt".into()]));
        assert_eq!(
            offered(&vm).as_deref(),
            Some("always allow cargo test in this project")
        );
        set_remembered(&mut vm, Some(vec!["cargo fmt".into(), "cargo test".into()]));
        assert_eq!(offered(&vm), None);
        assert_eq!(
            ViewModelSnapshot::from_vm(&vm).remembered,
            ["cargo fmt", "cargo test"]
        );
        assert_eq!(
            offered(&ask("rm -rf dist", Some(vec![]))).as_deref(),
            Some("always allow this exact command in this project")
        );
        assert_eq!(offered(&ask("sudo make", Some(vec![]))), None);
        assert_eq!(offered(&ask("cargo test", None)), None, "an older server");
    }

    #[test]
    fn snapshot_seeds_reasoning_only_when_opted_in() {
        // Invariant 5: reasoning streams only when opted in — also at the
        // snapshot boundary (a reconnect must not surface a live
        // reasoning buffer the user never asked to see).
        let session = Uuid::nil();
        let live = LiveState {
            streaming_reasoning: "thinking".into(),
            ..LiveState::default()
        };
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        fold_snapshot(&mut vm, &mut fold, session, 1, &[], &live);
        assert!(!vm.show_reasoning, "show_reasoning defaults off");
        assert_eq!(vm.streaming_reasoning, "", "not seeded while off");
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert!(!snap.show_reasoning);
        assert_eq!(snap.streaming_reasoning, "");
        // Opted in: the snapshot's live buffer seeds (mid-run attach).
        vm.show_reasoning = true;
        fold_snapshot(&mut vm, &mut fold, session, 1, &[], &live);
        assert_eq!(vm.streaming_reasoning, "thinking");
        assert!(ViewModelSnapshot::from_vm(&vm).show_reasoning);
    }

    #[test]
    fn event_stream_groups_tools_like_a_whole_log_replay() {
        // Folding event-by-event must produce the same rows as replaying
        // the entire log at once (the parity contract).
        let events = vec![
            SessionEvent::Task {
                text: "read a.rs".into(),
                attachments: Vec::new(),
            },
            assistant_with_calls("looking at the file", "call-1"),
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome::ok("contents"),
            },
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome::err("nope"),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("done"),
            },
            SessionEvent::Usage {
                model: "m".into(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cached_input_tokens: 4,
                },
            },
        ];
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        for event in &events {
            fold.fold_event(&mut vm, event.clone());
        }
        fold.flush_tools(&mut vm);
        let incremental: Vec<TranscriptEntry> =
            vm.history.iter().map(|row| row.entry.clone()).collect();
        let whole = replay(&events);
        assert_eq!(incremental, whole, "incremental fold == one-shot replay");
    }

    #[test]
    fn turn_end_flush_commits_an_open_tool_group() {
        // A log ending in a run of ToolResults: replay commits the group
        // at end-of-log; the live fold holds it open inside the folder
        // and the turn boundary (`flush_tools`) commits the same row.
        let events = vec![
            SessionEvent::Task {
                text: "edit a.rs".into(),
                attachments: Vec::new(),
            },
            assistant_with_calls("making the change", "call-1"),
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome::ok("written"),
            },
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome::err("boom"),
            },
        ];
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        for event in &events {
            fold.fold_event(&mut vm, event.clone());
        }
        assert!(
            vm.history
                .iter()
                .all(|row| !matches!(row.entry, TranscriptEntry::ToolSummary { .. })),
            "the trailing group stays open before the flush"
        );
        fold.flush_tools(&mut vm);
        let incremental: Vec<TranscriptEntry> =
            vm.history.iter().map(|row| row.entry.clone()).collect();
        assert_eq!(incremental, replay(&events));
        assert!(fold.committed_tools, "the held summary marks the commit");
        // The next turn folds from the prefix forward: another result of
        // the same call lands in a FRESH group (one summary), and the
        // committed_tools guard resets with it.
        fold.committed_tools = false;
        fold.fold_event(
            &mut vm,
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome::ok("more"),
            },
        );
        fold.flush_tools(&mut vm);
        let summaries = vm
            .history
            .iter()
            .filter(|row| matches!(row.entry, TranscriptEntry::ToolSummary { .. }))
            .count();
        assert_eq!(summaries, 2, "each turn's group lands as one summary");
    }

    #[test]
    fn fold_event_accumulates_usage() {
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        fold.fold_event(
            &mut vm,
            SessionEvent::Usage {
                model: "m".into(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                    cached_input_tokens: 0,
                },
            },
        );
        fold.fold_event(
            &mut vm,
            SessionEvent::Usage {
                model: "m".into(),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_input_tokens: 3,
                },
            },
        );
        assert_eq!(vm.cumulative_usage.total(), 14);
    }

    #[test]
    fn snapshot_status_line_matches_tui_words() {
        let vm = SessionViewModel {
            model: "gpt-5.6-sol".into(),
            cumulative_usage: Usage {
                input_tokens: 300,
                output_tokens: 100,
                cached_input_tokens: 100,
            },
            approval_mode: Some(ApprovalModeWire::ApproveAll),
            ..SessionViewModel::default()
        };
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(
            snap.status_line,
            "gpt-5.6-sol · 400 tok · cache 33% · 0 turns · 0 tools · yolo"
        );
        assert_eq!(snap.running_label, "idle");
    }

    #[test]
    fn the_status_line_names_the_routed_model_while_a_run_is_live() {
        let mut vm = SessionViewModel {
            model: "configured".into(),
            running: true,
            ..SessionViewModel::default()
        };
        let mut fold = FoldState::default();
        let selected = |model: &str| SessionEvent::ModelSelected {
            model: model.into(),
            reason: "default".into(),
            action: None,
            context_tokens: None,
        };
        let model_of = |vm: &SessionViewModel| {
            let line = ViewModelSnapshot::from_vm(vm).status_line;
            line.split(" · ").next().unwrap_or_default().to_string()
        };
        fold.fold_event(
            &mut vm,
            SessionEvent::Task {
                text: "go".into(),
                attachments: Vec::new(),
            },
        );
        assert_eq!(model_of(&vm), "configured", "no turn has picked yet");
        fold.fold_event(&mut vm, selected("cheap-model"));
        assert_eq!(model_of(&vm), "cheap-model");
        fold.fold_event(&mut vm, selected("strong-model"));
        assert_eq!(model_of(&vm), "strong-model", "the latest turn wins");
        vm.running = false;
        assert_eq!(
            model_of(&vm),
            "configured",
            "idle shows the model the next turn starts from"
        );
        vm.model = "pinned-model".into();
        assert_eq!(
            model_of(&vm),
            "pinned-model",
            "a /model switch shows at once"
        );
        vm.model = "configured".into();
        vm.running = true;
        fold.fold_event(
            &mut vm,
            SessionEvent::Task {
                text: "next".into(),
                attachments: Vec::new(),
            },
        );
        assert_eq!(model_of(&vm), "configured", "a new run starts unpicked");
    }

    #[test]
    fn a_provider_error_shows_as_one_line_and_keeps_its_raw_text_in_the_detail() {
        let raw = "provider `anthropic` error: HTTP 429 Too Many Requests: \
{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Error\"},\"request_id\":\"req_011CAAAAAAAA\"}";
        let vm = SessionViewModel {
            last_error: Some(raw.into()),
            ..SessionViewModel::default()
        };
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(
            snap.last_error.as_deref(),
            Some("anthropic: rate limited (429) \u{b7} req_011CAAAA\u{2026}")
        );
        assert_eq!(snap.tool_detail[0], "error (full text)");
        let joined: String = snap.tool_detail[1..]
            .iter()
            .map(|r| r.trim_start())
            .collect();
        assert_eq!(joined, raw);
        let plain = SessionViewModel {
            last_error: Some("not sent: closed".into()),
            ..SessionViewModel::default()
        };
        let snap = ViewModelSnapshot::from_vm(&plain);
        assert_eq!(snap.last_error.as_deref(), Some("not sent: closed"));
        assert!(snap.tool_detail.is_empty());
    }

    #[test]
    fn the_detail_panel_lists_the_last_turns_model_calls() {
        let mut vm = SessionViewModel::default();
        let call = teumi_view::TurnCall {
            model: "m1".into(),
            usage: Usage {
                input_tokens: 100,
                output_tokens: 20,
                cached_input_tokens: 50,
            },
            latency_ms: Some(1500),
            cost_usd: None,
        };
        commit(
            &mut vm,
            TranscriptEntry::Usage {
                model: "m1".into(),
                usage: call.usage,
                elapsed_ms: None,
                cost_usd: None,
                calls: vec![call.clone(), call],
            },
        );
        let detail = ViewModelSnapshot::from_vm(&vm).tool_detail;
        assert_eq!(detail[0], "2 model calls this turn");
        assert_eq!(detail.len(), 3);
        assert!(detail[1].contains("m1 \u{b7} 120 tok"), "{detail:?}");
    }

    #[test]
    fn a_committed_edit_carries_its_change_rows_live_and_in_a_snapshot() {
        let edit_call = ToolCall {
            id: "e1".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "a.rs",
                "old_string": "let a = 1;",
                "new_string": "let a = 2;\nlet b = 3;"
            }),
        };
        let mut message = Message::assistant("editing");
        message.tool_calls = vec![edit_call];
        let events = vec![
            SessionEvent::Task {
                text: "go".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message,
            },
            SessionEvent::ToolResult {
                call_id: "e1".into(),
                outcome: ToolOutcome::ok("edited a.rs"),
            },
            SessionEvent::Task {
                text: "next".into(),
                attachments: Vec::new(),
            },
        ];
        let want: Vec<String> = ["- let a = 1;", "+ let a = 2;", "+ let b = 3;"]
            .map(String::from)
            .to_vec();
        // Live: each event folds in turn.
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        for event in events.clone() {
            fold.fold_event(&mut vm, event);
        }
        let live = vm.history.iter().find_map(|row| match &row.entry {
            TranscriptEntry::ToolSummary { events, .. } => Some(events[0].changes.clone()),
            _ => None,
        });
        assert_eq!(live, Some(want.clone()));
        // A failed edit shows no change.
        let mut failed = vec![events[0].clone(), events[1].clone()];
        failed.push(SessionEvent::ToolResult {
            call_id: "e1".into(),
            outcome: ToolOutcome::err("no match"),
        });
        failed.push(events[3].clone());
        let mut vm = SessionViewModel::default();
        let mut fold = FoldState::default();
        for event in failed {
            fold.fold_event(&mut vm, event);
        }
        assert!(vm.history.iter().all(|row| match &row.entry {
            TranscriptEntry::ToolSummary { events, .. } => events[0].changes.is_empty(),
            _ => true,
        }));
        // Long changes fold.
        let big = serde_json::json!({"path": "a.rs", "content": "1\n2\n3\n4\n5\n6\n7\n8\n9\n10"});
        let rows = tool_changes("write", &big);
        assert_eq!(rows.len(), TOOL_CHANGE_ROWS);
        assert_eq!(rows.last().unwrap(), "\u{2026} 3 more lines");
        assert!(tool_changes("bash", &serde_json::json!({"command": "ls"})).is_empty());
    }

    #[test]
    fn shell_entries_render_through_the_shared_rows() {
        let rows = entry_lines(&TranscriptEntry::Shell {
            command: "ls".into(),
            lines: vec!["a.rs".into()],
            is_error: false,
            private: false,
        });
        assert_eq!(rows, vec!["$ ls", "a.rs"]);
        let rows = entry_lines(&TranscriptEntry::Shell {
            command: "env".into(),
            lines: vec![],
            is_error: false,
            private: true,
        });
        assert_eq!(rows, vec!["$ env [private]"]);
    }

    #[test]
    fn entry_lines_render_shared_copy() {
        let rows = entry_lines(&TranscriptEntry::Task {
            text: "fix it".into(),
        });
        assert_eq!(rows, vec!["❯ fix it"]);
        let rows = entry_lines(&TranscriptEntry::ToolSummary {
            line: "⏺ 1 tool · read".into(),
            events: vec![],
        });
        assert_eq!(rows, vec!["⏺ 1 tool · read"]);
        let rows = entry_lines(&TranscriptEntry::Usage {
            model: "m".into(),
            usage: Usage {
                input_tokens: 75,
                output_tokens: 25,
                cached_input_tokens: 25,
            },
            elapsed_ms: Some(7300),
            cost_usd: Some(0.0812),
            calls: Vec::new(),
        });
        assert_eq!(rows, vec!["7.3s · 100 tok · cache 33% · $0.08 this turn"]);
    }

    #[test]
    fn approval_previews_show_removed_and_added_lines() {
        let edit = serde_json::json!({"path": "a.rs", "old_string": "let a = 1;", "new_string": "let a = 2;\nlet b = 3;"});
        assert_eq!(
            approval_preview("edit", &edit, 6),
            vec!["- let a = 1;", "+ let a = 2;", "+ let b = 3;"]
        );
        let lines =
            serde_json::json!({"path": "a.rs", "start_line": 3, "end_line": 4, "new_text": "x"});
        assert_eq!(
            approval_preview("edit_lines", &lines, 6),
            vec!["- lines 3-4", "+ x"]
        );
        let long = serde_json::json!({"path": "a.rs", "content": "1\n2\n3\n4\n5"});
        assert_eq!(
            approval_preview("write", &long, 3),
            vec!["+ 1", "+ 2", "\u{2026} 3 more lines"]
        );
        assert!(approval_preview("bash", &serde_json::json!({"command": "ls"}), 6).is_empty());
    }

    #[test]
    fn an_interview_ends_on_a_command_to_send() {
        let row = |entry| RenderedRow {
            entry,
            lines: Vec::new(),
        };
        let talk = |first: &str, answer: &str| {
            let task = |text: &str| row(TranscriptEntry::Task { text: text.into() });
            let text = answer.to_string();
            goal_command(&[
                task(first),
                task("yes"),
                row(TranscriptEntry::Assistant { text }),
            ])
        };
        let command = "/loop x5 all green, only src/ until `cargo test`";
        for answer in [
            format!("Done means green.\n\n{command}"),
            format!("Done.\n```\n{command}\n```\n"),
        ] {
            assert_eq!(
                talk("/guided-goal tests", &answer).as_deref(),
                Some(command)
            );
        }
        assert_eq!(
            talk("/guided-goal", "ok\n/goal ship it").as_deref(),
            Some("/goal ship it")
        );
        assert_eq!(talk("/guided-goal", "Which folder?"), None);
        assert_eq!(talk("fix it", command), None, "only after an interview");
    }

    #[test]
    fn the_todo_list_counts_done_items_and_folds_a_long_plan() {
        let item = |text: &str, status: &str| teumi_types::PlanItem {
            text: text.into(),
            done_criteria: "it works".into(),
            status: status.into(),
        };
        let row = |entry: TranscriptEntry| RenderedRow {
            lines: entry_lines(&entry),
            entry,
        };
        let task = row(TranscriptEntry::Task {
            text: "fix it".into(),
        });
        let plan = |items| row(TranscriptEntry::Plan { items });
        let history = vec![
            task.clone(),
            plan(vec![
                item("read", "done"),
                item("fix", "active"),
                item("test", "pending"),
            ]),
        ];
        assert_eq!(
            todo_rows(&history, true),
            vec![
                "Plan 1/3",
                "  \u{2713} read",
                "  \u{25b8} fix",
                "  \u{25cb} test"
            ]
        );
        // A finished plan leaves once the run ends; an older task's plan
        // does not follow a new task that is not running.
        let finished = vec![task.clone(), plan(vec![item("read", "done")])];
        assert!(todo_rows(&finished, false).is_empty());
        let mut older = history.clone();
        older.push(task.clone());
        assert!(todo_rows(&older, false).is_empty());
        // A long plan folds its finished items.
        let mut items: Vec<_> = (0..4).map(|i| item(&format!("d{i}"), "done")).collect();
        items.extend((0..7).map(|i| item(&format!("p{i}"), "pending")));
        let rows = todo_rows(&[task, plan(items)], true);
        assert_eq!(rows[0], "Plan 4/11");
        assert_eq!(rows[1], "  \u{2713} 4 done");
        assert_eq!(rows[2], "  \u{25cb} p0");
        assert_eq!(rows.last().map(String::as_str), Some("  \u{2026} 2 more"));
        assert_eq!(rows.len(), 2 + TODO_MAX_ITEMS - 1 + 1);
    }

    #[test]
    fn the_tool_panel_shows_what_each_call_changed() {
        let mut calls = BTreeMap::new();
        calls.insert(
            "c1".to_string(),
            ToolCall {
                id: "c1".into(),
                name: "edit".into(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "a\nb\nc",
                    "new_string": "x\ny\nz",
                }),
            },
        );
        let event = |name: &str, call: Option<&str>| ToolEvent {
            name: name.into(),
            bytes: Some(10),
            is_error: false,
            done: true,
            call_id: call.map(str::to_string),
            ..Default::default()
        };
        let rows = tool_detail_rows(
            &[
                event("edit", Some("c1")),
                event("read", Some("c2")),
                event("glob", None),
            ],
            &calls,
        );
        assert_eq!(rows[0], "\u{2713} edit  src/lib.rs");
        assert_eq!(rows[1], "    - a");
        assert_eq!(rows[4], "    \u{2026} 3 more lines", "capped at four rows");
        assert_eq!(
            rows[5],
            event("read", None).summary(),
            "no arguments, no preview"
        );
        assert_eq!(rows.len(), 7);
        calls.insert(
            "c3".to_string(),
            ToolCall {
                id: "c3".into(),
                name: "bash".into(),
                arguments: serde_json::json!({ "command": "ls" }),
            },
        );
        let rows = tool_detail_rows(&[event("bash", Some("c3"))], &calls);
        assert_eq!(
            rows,
            vec!["\u{2713} bash  ls"],
            "the title shows a short command"
        );
    }

    #[test]
    fn the_status_line_ends_with_the_session_folder() {
        let id = Uuid::new_v4();
        let mut vm = SessionViewModel {
            model: "m".into(),
            session_id: Some(id),
            ..SessionViewModel::default()
        };
        assert_eq!(
            ViewModelSnapshot::from_vm(&vm).status_line,
            "m · 0 tok · 0 turns · 0 tools · ask"
        );
        let row: SessionMetaWire = serde_json::from_value(serde_json::json!({
            "id": id,
            "title": "t",
            "created_at": "2026-12-15T00:00:00Z",
            "updated_at": "2026-12-15T00:00:00Z",
            "message_count": 1,
            "working_dir": "/home/me/src/teumi/",
        }))
        .unwrap();
        vm.sessions = vec![row];
        assert_eq!(
            ViewModelSnapshot::from_vm(&vm).status_line,
            "m · 0 tok · 0 turns · 0 tools · ask · in teumi"
        );
    }

    #[test]
    fn a_long_bash_approval_shows_the_whole_command() {
        let command = format!("cargo test --workspace -- {}\necho done", "x".repeat(90));
        let rows = approval_preview("bash", &serde_json::json!({ "command": command }), 6);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("$ cargo test") && rows[0].ends_with(&"x".repeat(90)));
        assert_eq!(rows[1], "$ echo done");
    }

    #[test]
    fn retry_waits_read_in_whole_seconds_then_minutes() {
        let label = |retry, wait_ms| {
            retry_label(&RetryNotice {
                retry,
                wait_ms,
                reason: String::new(),
            })
        };
        assert_eq!(label(1, 0), "retrying (1), waiting 1s");
        assert_eq!(label(1, 500), "retrying (1), waiting 1s");
        assert_eq!(label(3, 8_000), "retrying (3), waiting 8s");
        assert_eq!(label(4, 65_000), "retrying (4), waiting 1m 05s");
    }

    #[test]
    fn a_model_is_found_by_any_part_of_its_name() {
        let rows = [
            ("claude-opus-5-5", "anthropic", true),
            ("claude-opus-5-6", "anthropic", true),
            ("claude-opus-9", "anthropic", false),
            ("claude-haiku-5-5", "anthropic", true),
            ("gpt-5.6-sol", "openai", true),
            ("gpt-5.6-sol-mini", "openai", false),
        ];
        let find = |words: &str| find_model(rows.iter().copied(), words);
        let one = |id: &str| ModelMatch::One(id.into());
        assert_eq!(find("haiku"), one("claude-haiku-5-5"));
        assert_eq!(find("5-5 Opus"), one("claude-opus-5-5"));
        // A family's own word means its newest model that can run.
        assert_eq!(find("opus"), one("claude-opus-5-6"));
        // An exact name wins, also over its longer siblings and signed out.
        assert_eq!(find("GPT-5.6-sol"), one("gpt-5.6-sol"));
        assert_eq!(find("gpt-5.6-sol-mini"), one("gpt-5.6-sol-mini"));
        assert_eq!(find("openai"), one("gpt-5.6-sol"));
        assert_eq!(find("claude"), ModelMatch::Many);
        assert_eq!(find("qwen3:32b"), ModelMatch::Unknown);
    }

    #[test]
    fn model_rows_say_why_in_plain_words() {
        let line = |reason: &str| {
            entry_lines(&TranscriptEntry::Model {
                model: "m".into(),
                reason: reason.into(),
            })
            .remove(0)
        };
        let cases = [
            ("learned: cos(cheap)=0.329 cos(strong)=0.261 \u{2192} Cheap tier", "quick task"),
            ("learned: cos(cheap)=0.1 cos(strong)=0.4 \u{2192} Strong tier", "harder task"),
            (
                "learned: margin below 0.02 \u{2192} heuristic: action=Edit \u{2192} strong tier",
                "harder task",
            ),
            ("async-router: Simple \u{2192} heuristic: action=Search \u{2192} cheap tier", "quick task"),
            (
                "heuristic: context_tokens=9 overflows cheap model c window (8) \u{2192} stepped up to strong tier",
                "long context",
            ),
            ("config override: action=Plan \u{2192} m", "set in config"),
            ("budget pressure: $0.20 remaining of the cap \u{2192} cheap tier", "budget nearly spent"),
            (
                "pinned by --model: forced model m \u{2014} learned: cos(cheap)=0.3 cos(strong)=0.2 \u{2192} Cheap tier",
                "pinned by --model",
            ),
            ("set in config: forced model m \u{2014} heuristic: cheap tier", "set in config"),
            ("pinned by --provider: forced model m \u{2014} x \u{2192} Strong tier", "pinned by --provider"),
            ("pinned by /model", "pinned by /model"),
            ("pair lead: forced model m \u{2014} x \u{2192} Cheap tier", "pair lead"),
            ("persona: forced model m \u{2014} x \u{2192} Cheap tier", "set by the agent"),
            ("default", "default"),
            (
                "pin: forced model m \u{2014} heuristic: action=Chat, short task (12 chars) \u{2192} cheap tier",
                "pinned",
            ),
            (
                "persona: forced model m \u{2014} heuristic: action=Edit \u{2192} strong tier",
                "set by the agent",
            ),
        ];
        for (reason, plain) in cases {
            assert_eq!(line(reason), format!("model: m ({plain})"), "{reason}");
        }
    }

    #[test]
    fn a_sign_in_fallback_is_a_warning_naming_the_failure_and_the_fix() {
        let entry = TranscriptEntry::Model {
            model: "glm-5.4".into(),
            reason: "tier fallback (strong): claude-opus-5 failed auth on anthropic".into(),
        };
        assert_eq!(
            entry_lines(&entry),
            vec![format!(
                "{WARNING_MARK}claude-opus-5 could not sign in to anthropic, so this turn uses \
                 glm-5.4. Sign in to anthropic again in Settings > Providers."
            )]
        );
        assert_eq!(route_warning("m", "default"), None);
    }

    fn steer_vm(texts: &[&str]) -> SessionViewModel {
        SessionViewModel {
            running: true,
            pending_steers: texts.iter().map(|t| t.to_string()).collect(),
            ..SessionViewModel::default()
        }
    }

    #[test]
    fn steer_echo_is_removed_by_its_persisted_task_event() {
        let mut vm = steer_vm(&["also check B", "and C"]);
        let mut fold = FoldState::default();
        fold.fold_event(
            &mut vm,
            SessionEvent::Task {
                text: "also check B".into(),
                attachments: Vec::new(),
            },
        );
        assert_eq!(vm.pending_steers, vec!["and C".to_string()]);
        // The committed task row lands in history as usual.
        assert!(vm
            .history
            .iter()
            .any(|row| row.lines == vec!["❯ also check B".to_string()]));
        // An unrelated task leaves the pending echo alone.
        fold.fold_event(
            &mut vm,
            SessionEvent::Task {
                text: "something else".into(),
                attachments: Vec::new(),
            },
        );
        assert_eq!(vm.pending_steers, vec!["and C".to_string()]);
    }

    /// Esc ends the turn, and what its sub-agents did can still be read. A
    /// client that attaches later gets the same rows.
    #[test]
    fn the_subagents_of_a_stopped_turn_stay_at_hand() {
        let mut fold = FoldState::default();
        let mut vm = steer_vm(&[]);
        for (id, parent) in [("a1", None), ("a2", Some("a1"))] {
            let started = ToolActivity::SubagentStarted {
                id: id.into(),
                label: "explore".into(),
                agent: None,
                parent_id: parent.map(Into::into),
                task: None,
            };
            fold.fold_tool(&mut vm, &started);
        }
        let progress = ToolActivity::SubagentProgress {
            id: "a1".into(),
            label: "explore".into(),
            turns: 1,
            tokens: 900,
            last_tool: Some("read".into()),
            last_title: Some("src/a.rs".into()),
            session_id: None,
        };
        fold.fold_tool(&mut vm, &progress);
        let view = AgentRowView::from_row(&vm.subagents[0]);
        assert_eq!(view.doing(), "Reading src/a.rs");
        assert_eq!(view.time(view.started_ms.map(|at| at + 41_000)), "41s");
        fold_turn_unfinished(&mut vm, &mut fold, None);
        assert!(vm.subagents.is_empty());
        let ids = |vm: &SessionViewModel| -> Vec<String> {
            vm.past_agents.iter().map(|row| row.id.clone()).collect()
        };
        assert_eq!(ids(&vm), ["a1", "a2"]);

        // An older server sends none: attached again, the ones seen stay.
        let session = Uuid::nil();
        vm.session_id = Some(session);
        let old = LiveState::default();
        fold_snapshot(&mut vm, &mut fold, session, 1, &[], &old);
        assert_eq!(ids(&vm), ["a1", "a2"]);
        let row = |id: &str| {
            teumi_protocol::WireSwarmRow::from(&SwarmRow {
                id: id.into(),
                done: Some(true),
                ..SwarmRow::default()
            })
        };
        let live = LiveState {
            past_subagents: vec![row("b1"), row("b2")],
            ..LiveState::default()
        };
        fold_snapshot(&mut vm, &mut fold, session, 1, &[], &live);
        assert_eq!(ids(&vm), ["b1", "b2"], "a newer server knows them all");
        // Another chat has its own.
        fold_snapshot(&mut vm, &mut fold, Uuid::from_u128(9), 1, &[], &old);
        assert!(ids(&vm).is_empty());
    }

    #[test]
    fn steer_echoes_clear_on_abort_failure_and_turn_done() {
        let mut fold = FoldState::default();
        let mut vm = steer_vm(&["one"]);
        fold_turn_unfinished(&mut vm, &mut fold, None);
        assert!(vm.pending_steers.is_empty(), "abort clears steers");

        let mut vm = steer_vm(&["two"]);
        fold_turn_unfinished(&mut vm, &mut fold, Some("boom".into()));
        assert!(vm.pending_steers.is_empty(), "failure clears steers");

        let mut vm = steer_vm(&["three"]);
        let summary = WireRunSummary {
            session_id: Uuid::nil(),
            answer: String::new(),
            turns: 0,
            tool_calls: 0,
            usage: Usage::default(),
            models_used: Vec::new(),
        };
        fold_turn_done(&mut vm, &mut fold, &summary);
        assert!(vm.pending_steers.is_empty(), "turn done clears steers");
    }

    /// The answer is on screen once, whatever the engine appended to the
    /// summary and however replay split the message into rows.
    #[test]
    fn turn_done_never_repeats_an_answer_the_event_path_committed() {
        let summary = |answer: &str| WireRunSummary {
            session_id: Uuid::nil(),
            answer: answer.into(),
            turns: 1,
            tool_calls: 0,
            usage: Usage::default(),
            models_used: Vec::new(),
        };
        let assistant_rows = |vm: &SessionViewModel| {
            vm.history
                .iter()
                .filter(|row| matches!(row.entry, TranscriptEntry::Assistant { .. }))
                .count()
        };
        let message = |text: &str| SessionEvent::Message {
            parent_id: None,
            message: Message::assistant(text),
        };

        // The engine appended a note after the persisted message.
        let mut fold = FoldState::default();
        let mut vm = SessionViewModel::default();
        fold.fold_event(&mut vm, message("All done."));
        let rows = vm.history.len();
        fold_turn_done(
            &mut vm,
            &mut fold,
            &summary("All done.\n\n[verification skipped: no command configured]"),
        );
        assert_eq!(assistant_rows(&vm), 1, "the answer is not repeated");
        assert_eq!(vm.history.len(), rows + 1, "only the appended note is new");
        assert!(matches!(
            &vm.history.last().unwrap().entry,
            TranscriptEntry::Note { text } if text.starts_with("[verification skipped")
        ));

        // A leading newline (replay trims it from the row).
        let mut fold = FoldState::default();
        let mut vm = SessionViewModel::default();
        fold.fold_event(&mut vm, message("\nAll done."));
        let rows = vm.history.len();
        fold_turn_done(&mut vm, &mut fold, &summary("\nAll done."));
        assert_eq!(vm.history.len(), rows, "nothing new at turn end");

        // The look at the work adds a reason to the summary: both are there.
        let (whole, why) = (
            "Renamed it.\n\nThe old name works.",
            "One test stays skipped.",
        );
        let answer = format!("{whole}\n\n{why}");
        let mut fold = FoldState::default();
        let mut vm = SessionViewModel::default();
        for said in ["Renamed", whole, why] {
            fold.fold_event(&mut vm, message(said));
        }
        let rows = vm.history.len();
        fold_turn_done(&mut vm, &mut fold, &summary(&answer));
        assert_eq!(vm.history.len(), rows, "{:?}", vm.history);

        // Nor an answer whose first part the output limit cut off.
        let mut fold = FoldState::default();
        let mut vm = SessionViewModel::default();
        for said in ["Steps 1 to 5. ", " Step 6."] {
            fold.fold_event(&mut vm, message(said));
        }
        let rows = vm.history.len();
        fold_turn_done(&mut vm, &mut fold, &summary("Steps 1 to 5.\nStep 6."));
        assert_eq!(vm.history.len(), rows, "{:?}", vm.history);

        // Also when the link came back between the two.
        let live = LiveState {
            running: true,
            ..LiveState::default()
        };
        let task = SessionEvent::Task {
            text: "rename it".into(),
            attachments: Vec::new(),
        };
        let log = [task.clone(), message(whole)];
        fold_snapshot(&mut vm, &mut fold, Uuid::nil(), 2, &log, &live);
        fold.fold_event(&mut vm, message(why));
        let rows = vm.history.len();
        fold_turn_done(&mut vm, &mut fold, &summary(&answer));
        assert_eq!(vm.history.len(), rows, "{:?}", vm.history);

        // And a reply that only confirms is still no answer then.
        let check = SessionEvent::Message {
            parent_id: None,
            message: Message::user("Before finishing: look again."),
        };
        let log = [task, message(whole), check];
        fold_snapshot(&mut vm, &mut fold, Uuid::nil(), 3, &log, &live);
        fold.fold_event(&mut vm, message("Everything matches."));
        fold_turn_done(&mut vm, &mut fold, &summary(whole));
        assert_eq!(assistant_rows(&vm), 1, "{:?}", vm.history);

        // No persisted message this turn: the summary answer commits.
        let mut fold = FoldState::default();
        let mut vm = SessionViewModel::default();
        fold_turn_done(&mut vm, &mut fold, &summary("Only in the summary."));
        assert_eq!(assistant_rows(&vm), 1);
    }

    #[test]
    fn snapshot_resets_queue_steers_phase_context_and_rules() {
        let session = Uuid::new_v4();
        let mut vm = SessionViewModel {
            queued: vec!["stale".into()],
            pending_steers: vec!["stale steer".into()],
            plan_pending: Some(PendingPlanView::new(&[])),
            phase: Phase::Plan,
            context: Some(ContextGaugeWire { used: 1, window: 2 }),
            ..SessionViewModel::default()
        };
        let mut fold = FoldState::default();
        let live = LiveState {
            queued: vec!["next".into()],
            phase: Some(Phase::Build),
            context: Some(ContextGaugeWire {
                used: 74_000,
                window: 180_000,
            }),
            rules: vec![RuleWire {
                effect: "deny".into(),
                spec: "bash(rm -rf*)".into(),
            }],
            ..LiveState::default()
        };
        fold_snapshot(&mut vm, &mut fold, session, 3, &[], &live);
        assert_eq!(vm.queued, vec!["next".to_string()]);
        assert!(vm.pending_steers.is_empty());
        assert!(vm.plan_pending.is_none(), "snapshot says not pending");
        assert_eq!(vm.phase, Phase::Build);
        assert_eq!(
            vm.context,
            Some(ContextGaugeWire {
                used: 74_000,
                window: 180_000
            })
        );
        assert_eq!(vm.rules.len(), 1);

        // A snapshot that says a plan awaits shows the newest of the log.
        let live = LiveState {
            plan_pending: true,
            ..LiveState::default()
        };
        let step = |text: &str| SessionEvent::Plan {
            items: vec![PlanItem {
                text: text.into(),
                done_criteria: "tests pass".into(),
                status: "pending".into(),
            }],
        };
        let log = [step("The old way"), step("The new way")];
        fold_snapshot(&mut vm, &mut fold, session, 4, &log, &live);
        let plan = vm.plan_pending.clone().expect("pending plan on attach");
        let lines = format!("{:?}", plan.lines);
        assert!(lines.contains("The new way"), "{lines}");
        assert!(!lines.contains("The old way"), "{lines}");
        assert_eq!(plan.options[0].label, "approve");
        assert_eq!(plan.options[1].label, "revise");
        // Absent context and phase reset to the defaults.
        assert_eq!(vm.phase, Phase::Build);
        assert!(vm.context.is_none());
    }

    #[test]
    fn the_answers_to_a_plan_say_how_it_works_then() {
        use ApprovalModeWire::*;
        let approves = |mode| {
            let answers = plan_answers(mode);
            [answers[0], answers[1]].map(|(text, step)| (text.contains("without asking"), step))
        };
        let (alone, asks) = (true, false);
        assert_eq!(
            approves(Some(ApproveAll)),
            [
                (alone, PlanStep::Approve(None)),
                (asks, PlanStep::Approve(Some(Ask)))
            ]
        );
        assert_eq!(
            approves(Some(Ask)),
            [
                (asks, PlanStep::Approve(None)),
                (alone, PlanStep::Approve(Some(ApproveAll)))
            ]
        );
        // `deny` could carry nothing out.
        assert_eq!(
            approves(Some(Deny))[0],
            (asks, PlanStep::Approve(Some(Ask)))
        );
    }

    #[test]
    fn picking_a_mode_ends_planning_unless_a_plan_waits_for_an_answer() {
        use ApprovalModeWire::Ask;
        let phase = |phase, waits| mode_pick(Ask, phase, waits).phase;
        assert_eq!(phase(Phase::Plan, false), Some(Phase::Build));
        assert_eq!(
            phase(Phase::Plan, true),
            None,
            "the pick is for after the yes"
        );
        assert_eq!(phase(Phase::Build, false), None);
        assert_eq!(mode_pick(Ask, Phase::Plan, true).approval_mode, Some(Ask));
    }

    #[test]
    fn shift_tab_reaches_every_way_to_work() {
        use ApprovalModeWire::*;
        let step = |mode, phase, waits| {
            let patch = mode_step(Some(mode), phase, waits);
            (patch.approval_mode, patch.phase)
        };
        assert_eq!(step(ApproveAll, Phase::Build, false), (Some(Ask), None));
        assert_eq!(step(Ask, Phase::Build, false), (None, Some(Phase::Plan)));
        assert_eq!(
            step(Ask, Phase::Plan, false),
            (Some(Deny), Some(Phase::Build))
        );
        assert_eq!(step(Deny, Phase::Build, false), (Some(ApproveAll), None));
        // A plan that waits is not lost to it.
        assert_eq!(step(Ask, Phase::Plan, true), (Some(ApproveAll), None));
        assert_eq!(step(ApproveAll, Phase::Plan, true), (Some(Ask), None));
    }

    #[test]
    fn plan_block_renders_items_and_the_shared_option_labels() {
        let items = vec![PlanItem {
            text: "Edit the parser".into(),
            done_criteria: "parser tests pass".into(),
            status: "pending".into(),
        }];
        let plan = PendingPlanView::new(&items);
        assert_eq!(plan.lines, vec!["○ Edit the parser - parser tests pass"]);
        assert_eq!(plan.options[0].decision, PlanDecision::Approve);
        assert_eq!(plan.options[0].label, "approve");
        assert_eq!(plan.options[1].decision, PlanDecision::Revise);
        assert_eq!(plan.options[1].label, "revise");
        assert_eq!(
            PLAN_DECISION_LABELS.map(|(_, label)| label),
            ["approve", "revise"]
        );
    }

    #[test]
    fn effort_shows_next_to_the_model_only_when_set() {
        let mut vm = SessionViewModel {
            model: "m".into(),
            ..SessionViewModel::default()
        };
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(snap.status_line, "m · 0 tok · 0 turns · 0 tools · ask");
        assert_eq!(snap.effort_label, "");

        vm.effort = Some(Effort::Xhigh);
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(
            snap.status_line,
            "m · effort xhigh · 0 tok · 0 turns · 0 tools · ask"
        );
        assert_eq!(snap.effort_label, "xhigh");
        assert_eq!(effort_label(None), "");
    }

    #[test]
    fn the_welcome_banner_names_the_app_the_model_and_the_keys() {
        let lines = welcome_lines("claude-opus-5", "0.2.0");
        assert_eq!(lines[1], "\u{2726} teumi v0.2.0");
        assert_eq!(lines[2], "  a token-efficient Rust coding agent");
        assert!(
            lines[4].starts_with("  model claude-opus-5  "),
            "{}",
            lines[4]
        );
        assert!(lines[4].contains("enter send") && lines[4].contains("esc interrupt"));
    }

    #[test]
    fn the_welcome_leaves_out_an_unknown_model_and_names_the_folder() {
        let lines = welcome_lines_in("", "0.2.0", Some("~/code/teumi"));
        assert_eq!(lines[4], format!("  {WELCOME_KEYS}"));
        assert_eq!(lines[5], "  in ~/code/teumi");
        assert_eq!(welcome_lines_in("m", "0.2.0", None).len(), 6);
        assert_eq!(
            display_folder("/home/j/code/x", Some("/home/j")),
            "~/code/x"
        );
        assert_eq!(display_folder("/home/j", Some("/home/j")), "~");
        assert_eq!(display_folder("/home/jo/x", Some("/home/j")), "/home/jo/x");
        assert_eq!(display_folder("/srv/x", None), "/srv/x");
    }

    #[test]
    fn running_spinner_and_rotating_idle_hints_follow_the_clock_tick() {
        assert_eq!(RUNNING_HINT, "esc to interrupt");
        let frames: Vec<&str> = (0..5).map(spinner_frame).collect();
        assert_eq!(frames[0], SPINNER_FRAMES[0]);
        assert_eq!(frames[4], frames[0], "the spinner wraps after four frames");
        assert_ne!(frames[0], frames[1]);
        // Each hint holds for IDLE_HINT_TICKS ticks, then the next shows.
        assert_eq!(idle_hint(0), IDLE_HINTS[0]);
        assert_eq!(idle_hint(IDLE_HINT_TICKS - 1), IDLE_HINTS[0]);
        assert_eq!(idle_hint(IDLE_HINT_TICKS), IDLE_HINTS[1]);
        let wrap = IDLE_HINT_TICKS * IDLE_HINTS.len() as u64;
        assert_eq!(idle_hint(wrap), IDLE_HINTS[0]);
        assert!(IDLE_HINTS.iter().all(|h| !h.is_empty()));
    }

    #[test]
    fn context_label_warns_from_eighty_percent_with_the_old_marker() {
        let gauge = |used| Some(ContextGaugeWire { used, window: 180 });
        // 79.4% rounds to 79: no marker. 80% exactly: the marker follows it.
        assert_eq!(context_label(gauge(143)), "ctx 79% (143/180)");
        assert_eq!(context_label(gauge(144)), "ctx 80%! (144/180)");
        assert_eq!(context_label(gauge(180)), "ctx 100%! (180/180)");
        assert_eq!(CONTEXT_WARNING_PCT, 80);
        assert_eq!(CONTEXT_WARNING_MARK, "!");
    }

    #[test]
    fn context_label_formats_the_meter_and_hides_when_unknown() {
        assert_eq!(context_label(None), "");
        // A zero window has no percentage: the meter stays hidden.
        assert_eq!(
            context_label(Some(ContextGaugeWire { used: 5, window: 0 })),
            ""
        );
        assert_eq!(
            context_label(Some(ContextGaugeWire {
                used: 74_000,
                window: 180_000
            })),
            "ctx 41% (74k/180k)"
        );
        assert_eq!(
            context_label(Some(ContextGaugeWire {
                used: 0,
                window: 200
            })),
            "ctx 0% (0/200)"
        );
    }

    #[test]
    fn the_compaction_note_names_the_limit_the_trigger_and_what_is_left() {
        let gauge = |used, window| Some(ContextGaugeWire { used, window });
        assert_eq!(compaction_note(None, None, Some(true), Some(0.8)), "");
        assert_eq!(
            compaction_note(None, Some(180_000), Some(true), Some(0.8)),
            "limit 180k \u{b7} auto-compact at 80% (144k)"
        );
        assert_eq!(
            compaction_note(gauge(74_000, 180_000), Some(180_000), Some(true), Some(0.8)),
            "limit 180k \u{b7} auto-compact at 80% (144k), 70k to go"
        );
        // A smaller model window is the trigger's base, as in the engine.
        assert_eq!(
            compaction_note(gauge(10_000, 128_000), Some(500_000), Some(true), Some(0.5)),
            "limit 500k \u{b7} auto-compact at 50% (64k), 54k to go"
        );
        assert_eq!(
            compaction_note(
                gauge(150_000, 180_000),
                Some(180_000),
                Some(true),
                Some(0.8)
            ),
            "limit 180k \u{b7} auto-compact at 80% (144k), before the next turn"
        );
        assert_eq!(
            compaction_note(gauge(1, 180_000), Some(180_000), Some(false), Some(0.8)),
            "limit 180k \u{b7} auto-compact off"
        );
    }

    #[test]
    fn the_status_line_says_when_auto_compact_is_off() {
        let mut vm = SessionViewModel {
            auto_compact: Some(true),
            ..SessionViewModel::default()
        };
        let on = ViewModelSnapshot::from_vm(&vm).status_line;
        assert!(!on.contains("auto-compact"), "{on}");
        vm.auto_compact = Some(false);
        let off = ViewModelSnapshot::from_vm(&vm).status_line;
        assert!(off.contains(" \u{b7} auto-compact off"), "{off}");
    }

    #[test]
    fn trim_off_shows_on_the_status_line_and_both_states_in_context() {
        let mut vm = SessionViewModel {
            trim_output: Some(true),
            ..SessionViewModel::default()
        };
        let on = ViewModelSnapshot::from_vm(&vm);
        assert!(!on.status_line.contains("trim"), "{}", on.status_line);
        assert_eq!(on.compaction_note, "output trim on");
        vm.trim_output = Some(false);
        vm.context_limit = Some(180_000);
        let off = ViewModelSnapshot::from_vm(&vm);
        assert!(
            off.status_line.contains("output trim off"),
            "{}",
            off.status_line
        );
        assert!(
            off.compaction_note.ends_with(" \u{b7} output trim off"),
            "{}",
            off.compaction_note
        );
        assert_eq!(with_trim_note("x".into(), None), "x");
    }

    #[test]
    fn status_line_shows_trimming_savings_once_there_are_any() {
        let mut vm = SessionViewModel::default();
        let none = ViewModelSnapshot::from_vm(&vm).status_line;
        assert!(!none.contains("trimmed"), "{none}");
        let mut outcome = teumi_types::ToolOutcome::ok("short");
        outcome.meta = Some(serde_json::json!({
            "compression": {"filter": "cargo build", "raw_bytes": 42_000, "sent_bytes": 2_000}
        }));
        let mut fold = FoldState::default();
        fold.fold_event(
            &mut vm,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome,
            },
        );
        assert_eq!(vm.trimmed_bytes, 40_000);
        let line = ViewModelSnapshot::from_vm(&vm).status_line;
        assert!(line.contains("trimmed ~10k tok"), "{line}");
    }

    #[test]
    fn status_line_shows_plan_phase_and_context_only_when_relevant() {
        let mut vm = SessionViewModel {
            model: "m".into(),
            context: Some(ContextGaugeWire {
                used: 74_000,
                window: 180_000,
            }),
            ..SessionViewModel::default()
        };
        // Build: no phase word; the context meter still shows.
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(
            snap.status_line,
            "m · 0 tok · 0 turns · 0 tools · ask · ctx 41% (74k/180k)"
        );
        assert_eq!(snap.phase_label, "build");
        assert_eq!(snap.context_label, "ctx 41% (74k/180k)");

        vm.phase = Phase::Plan;
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(
            snap.status_line,
            "m · 0 tok · 0 turns · 0 tools · ask · plan · ctx 41% (74k/180k)"
        );
        assert_eq!(snap.phase_label, "plan");
    }

    #[test]
    fn rules_and_queue_project_into_the_snapshot() {
        let vm = SessionViewModel {
            queued: vec!["a".into(), "b".into()],
            rules: vec![RuleWire {
                effect: "allow".into(),
                spec: "read".into(),
            }],
            ..SessionViewModel::default()
        };
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(snap.queued, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(snap.rules, vec!["allow read".to_string()]);
        assert!(snap.context_label.is_empty());
        assert!(snap.plan_pending.is_none());
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use teumi_types::SandboxPolicy;

    fn meta(id: &str, title: &str, count: u32, state: Option<&str>) -> SessionMetaWire {
        SessionMetaWire {
            id: Uuid::parse_str(id).expect("uuid"),
            title: title.into(),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: count,
            task_branch: None,
            task_state: state.map(String::from),
            working_dir: None,
            forked_from: None,
            pinned: false,
            subagent: false,
        }
    }

    /// A chat that was moved has the commands and the folder it works in; the
    /// next chat on the screen has the server's.
    #[test]
    fn a_moved_session_has_its_folders_commands() {
        let row = |name: &str| teumi_protocol::CommandWire {
            name: name.into(),
            ..Default::default()
        };
        let id = Uuid::from_u128(7);
        let mut vm = SessionViewModel {
            sessions: vec![meta(&id.to_string(), "moved", 1, None)],
            ..SessionViewModel::default()
        };
        vm.set_server_commands(vec![row("home")]);
        let mut fold = FoldState::default();
        let live = LiveState {
            folder: Some("/else".into()),
            commands: Some(vec![row("there")]),
            ..LiveState::default()
        };
        fold_snapshot(&mut vm, &mut fold, id, 1, &[], &live);
        assert_eq!(vm.sessions[0].working_dir.as_deref(), Some("/else"));
        assert_eq!(vm.folder.as_deref(), Some("/else"));
        // The server's own list does not take its place.
        vm.set_server_commands(vec![row("newer")]);
        assert_eq!(vm.project_commands, [row("there")]);
        let next = Uuid::from_u128(8);
        fold_snapshot(&mut vm, &mut fold, next, 1, &[], &LiveState::default());
        assert_eq!(vm.project_commands, [row("newer")]);
    }

    const ID_A: &str = "abcdef01-2345-6789-abcd-ef0123456789";
    const ID_B: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn model_rows_format_and_mark_only_the_current_model() {
        let wire = |id: &str, provider: &str, window: Option<u64>| ModelWire {
            id: id.into(),
            provider: provider.into(),
            label: id.into(),
            context_window: window,
            available: true,
            tier: None,
        };
        assert_eq!(
            model_row_text(&wire("claude-opus-5-5", "anthropic", Some(1_000_000))),
            "claude-opus-5-5 - anthropic - 1000k ctx"
        );
        assert_eq!(
            model_row_text(&wire("mini", "ollama", None)),
            "mini - ollama"
        );
        // Same name under another provider is not the current model.
        let other = model_row(&wire("shared", "openrouter", None), "shared", "anthropic");
        assert!(!other.current);
        let same = model_row(&wire("shared", "anthropic", None), "shared", "anthropic");
        assert!(same.current);
        // An empty provider matches on the name alone.
        assert!(model_row(&wire("shared", "openrouter", None), "shared", "").current);
    }

    #[test]
    fn session_row_shows_title_state_and_count() {
        let m = meta(ID_A, "router fix", 3, None);
        assert_eq!(
            session_row(&m, false),
            "router fix \u{b7} idle \u{b7} 3 messages"
        );
        assert_eq!(
            session_row(&m, true),
            "router fix \u{b7} running \u{b7} 3 messages"
        );
    }

    #[test]
    fn a_forked_session_row_names_its_parent_and_turn() {
        let mut m = meta(ID_A, "retry", 4, None);
        m.forked_from = Some(teumi_protocol::ForkOriginWire {
            session_id: Uuid::parse_str(ID_B).expect("uuid"),
            turn: 2,
        });
        assert_eq!(
            session_row(&m, false),
            "retry \u{b7} idle \u{b7} 4 messages \u{b7} forked from 11111111 at turn 2"
        );
        // A session that was not forked keeps the plain row.
        m.forked_from = None;
        assert_eq!(
            session_row(&m, false),
            "retry \u{b7} idle \u{b7} 4 messages"
        );
    }

    #[test]
    fn an_untitled_session_shows_its_short_id() {
        let m = meta(ID_A, "  ", 0, None);
        assert_eq!(
            session_row(&m, false),
            "abcdef01 \u{b7} idle \u{b7} 0 messages"
        );
    }

    #[test]
    fn approval_cycle_is_yolo_ask_deny() {
        use ApprovalModeWire::{ApproveAll, Ask, Deny};
        for (from, to) in [(ApproveAll, Ask), (Ask, Deny), (Deny, ApproveAll)] {
            assert_eq!(approval_mode_next(Some(from)), to);
        }
        // An older server that reports no mode starts in ask.
        assert_eq!(approval_mode_next(None), Deny);
    }

    #[test]
    fn effort_cycle_runs_unset_through_max_and_back() {
        let mut effort = None;
        let mut seen = Vec::new();
        for _ in 0..7 {
            effort = effort_next(effort);
            seen.push(effort.map(|e| e.label()).unwrap_or(EFFORT_UNSET_LABEL));
        }
        assert_eq!(
            seen,
            ["low", "medium", "high", "xhigh", "max", "unset", "low"]
        );
    }

    #[test]
    fn phase_and_sandbox_cycles() {
        assert_eq!(phase_next(Phase::Build), Phase::Plan);
        assert_eq!(phase_next(Phase::Plan), Phase::Build);
        let s = SandboxPolicy::Off;
        assert_eq!(sandbox_next(s), SandboxPolicy::Seatbelt);
        assert_eq!(sandbox_next(sandbox_next(s)), SandboxPolicy::Bubblewrap);
        assert_eq!(
            sandbox_next(sandbox_next(sandbox_next(s))),
            SandboxPolicy::Off
        );
    }

    #[test]
    fn snapshot_rows_follow_the_session_list_and_running_state() {
        let a = Uuid::parse_str(ID_A).expect("uuid");
        let vm = SessionViewModel {
            session_id: Some(a),
            running: true,
            sessions: vec![
                meta(ID_A, "attached", 2, None),
                meta(ID_B, "other", 5, None),
            ],
            ..Default::default()
        };
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(snap.session_rows.len(), snap.sessions.len());
        assert_eq!(
            snap.session_rows[0],
            "attached \u{b7} running \u{b7} 2 messages"
        );
        assert_eq!(snap.session_rows[1], "other \u{b7} idle \u{b7} 5 messages");
    }

    #[test]
    fn a_task_marked_running_on_the_server_shows_running() {
        let vm = SessionViewModel {
            sessions: vec![meta(ID_B, "task", 1, Some("running"))],
            ..Default::default()
        };
        let snap = ViewModelSnapshot::from_vm(&vm);
        assert_eq!(
            snap.session_rows,
            vec!["task \u{b7} running \u{b7} 1 messages".to_string()]
        );
    }
}

#[cfg(test)]
mod c3f_tests {
    use super::*;
    use teumi_types::AgentState;

    fn row(state: AgentState, done: Option<bool>) -> SwarmRow {
        SwarmRow {
            id: "a1".into(),
            label: "reviewer".into(),
            turns: 3,
            tokens: 1200,
            last_tool: Some("read".into()),
            done,
            started_ms: None,
            state,
            ..SwarmRow::default()
        }
    }

    #[test]
    fn agent_rows_carry_id_text_and_state_word() {
        let view = AgentRowView::from_row(&row(AgentState::Running, None));
        assert_eq!(view.id, "a1");
        assert_eq!(view.text, row(AgentState::Running, None).summary());
        assert_eq!(view.state_word, "running");
        assert!(view.running);
    }

    #[test]
    fn finished_agents_are_not_running_and_keep_their_word() {
        let killed = AgentRowView::from_row(&row(AgentState::Killed, Some(false)));
        assert_eq!(killed.state_word, "killed");
        assert!(!killed.running);
        // An older peer's row (no state) reads done from its done flag.
        let old = AgentRowView::from_row(&row(AgentState::Running, Some(true)));
        assert_eq!(old.state_word, "done");
        assert!(!old.running);
    }

    #[test]
    fn confirmation_copy_is_the_shared_wording() {
        assert_eq!(
            delete_confirm_text("fix router"),
            "delete fix router? y / n"
        );
        assert_eq!(kill_confirm_text("reviewer"), "kill reviewer? y / n");
    }
}

#[cfg(test)]
mod portal_copy_tests {
    use super::*;

    #[test]
    fn connection_line_joins_state_address_and_note() {
        assert_eq!(
            connection_address_label("connected", "ws://h/ws", ""),
            "connected \u{b7} ws://h/ws"
        );
        assert_eq!(
            connection_address_label("connected", "ws://h/ws", OWN_SERVER_NOTE),
            "connected \u{b7} ws://h/ws \u{b7} started by teumi-app"
        );
    }

    #[test]
    fn no_session_message_names_the_address_and_the_fix() {
        assert_eq!(
            no_session_to_continue("ws://x"),
            "no session to continue on ws://x: start one with teumi-app-tui --new"
        );
    }

    #[test]
    fn iso_times_shorten_to_minutes_and_other_text_passes_through() {
        assert_eq!(short_time("2026-11-15T10:20:30Z"), "2026-11-15 10:20");
        assert_eq!(short_time("yesterday"), "yesterday");
        assert_eq!(short_time(""), "");
        assert_eq!(short_time("2026-11-15 10:20"), "2026-11-15 10:20");
    }

    #[test]
    fn sign_in_hint_names_the_bridge_token() {
        assert!(SIGN_IN_HINT.contains("OWNER_TOKEN"));
        assert!(SIGN_IN_HINT.is_ascii());
    }

    #[test]
    fn portal_parts_join_to_the_row_line() {
        let (title, subtitle) =
            portal_session_parts("fix router", "laptop", true, "2026-11-15T10:20:30Z");
        assert_eq!(title, "fix router");
        assert_eq!(
            format!("{title} \u{b7} {subtitle}"),
            portal_session_row("fix router", "laptop", true, "2026-11-15T10:20:30Z")
        );
        let (blank, _) = portal_session_parts("  ", "cloud", false, "");
        assert_eq!(blank, UNTITLED_LABEL);
    }

    #[test]
    fn portal_row_shows_title_host_state_and_time() {
        assert_eq!(
            portal_session_row("fix router", "laptop", true, "2026-11-15T10:20:30Z"),
            "fix router \u{b7} laptop \u{b7} online \u{b7} 2026-11-15 10:20"
        );
        assert_eq!(
            portal_session_row("  ", "cloud", false, ""),
            "untitled \u{b7} cloud \u{b7} offline"
        );
    }

    #[test]
    fn invite_row_names_role_and_expiry() {
        assert_eq!(
            invite_row("viewer", "2026-11-16T10:20:30Z"),
            "viewer \u{b7} expires 2026-11-16 10:20"
        );
    }

    #[test]
    fn push_line_is_the_label_and_the_value() {
        assert_eq!(push_line(PUSH_ON_LABEL), "notify this device: on");
        assert_eq!(
            push_line(PUSH_UNAVAILABLE_LABEL),
            "notify this device: unavailable"
        );
    }
}

#[cfg(test)]
mod task_copy_tests {
    use super::*;

    #[test]
    fn plan_wraps_the_task_with_the_old_tui_suffix() {
        assert_eq!(
            plan_task("add tests"),
            format!("add tests\n\n{PLAN_SUFFIX}")
        );
    }

    #[test]
    fn the_persona_picker_clears_with_the_shared_label() {
        assert_eq!(PERSONA_CLEAR_LABEL, "no persona");
        assert!(PERSONA_CLEAR_LABEL.is_ascii());
    }

    #[test]
    fn the_scrolled_up_hint_counts_the_lines_above_and_says_top_at_zero() {
        assert_eq!(
            scrolled_up_hint(0),
            "\u{2191} top of session \u{00b7} pgdn scroll \u{00b7} esc live"
        );
        assert_eq!(
            scrolled_up_hint(42),
            "\u{2191} 42 lines above \u{00b7} pgup/pgdn scroll \u{00b7} esc live"
        );
        assert!(!scrolled_up_hint(1).is_ascii());
    }

    #[test]
    fn the_app_copy_words_are_shared_constants() {
        assert_eq!(NO_TOOLS_NOTE, "no tool activity yet");
        assert!(NEW_OUTPUT_BELOW_LABEL.starts_with("new output below"));
        assert_eq!(CTRL_C_QUIT_HINT, "press ctrl+c again to quit");
    }

    #[test]
    fn the_review_task_is_the_old_tui_text() {}
}

#[cfg(test)]
mod auth_copy_tests {
    use super::*;

    #[test]
    fn the_welcome_title_and_model_line_are_the_banner_words() {
        let lines = welcome_lines("gpt", "1.2.3");
        assert_eq!(lines[1], welcome_title("1.2.3"));
        assert_eq!(
            lines[4],
            format!("  {}  \u{b7}  {WELCOME_KEYS}", welcome_model_line("gpt"))
        );
        assert_eq!(welcome_model_line("gpt"), "model gpt");
    }

    #[test]
    fn a_dropped_link_reads_as_reconnecting_only_while_the_driver_retries() {
        use ConnectionState::*;
        assert_eq!(retrying_label(&Disconnected, true), "reconnecting");
        assert_eq!(retrying_label(&Connecting, true), "reconnecting");
        assert_eq!(retrying_label(&Connected, true), "connected");
        assert_eq!(retrying_label(&Disconnected, false), "disconnected");
        assert_eq!(retrying_label(&Connecting, false), "connecting");
        assert_eq!(RETRY_NOW_LABEL, "retry now");
    }

    #[test]
    fn the_row_hint_names_what_each_key_does_on_that_row() {
        assert_eq!(
            auth_row_hint(true, AuthState::NotSetUp),
            "enter sign in with the browser \u{00b7} k use an API key instead"
        );
        assert_eq!(
            auth_row_hint(true, AuthState::Subscription),
            "enter sign in again \u{00b7} k use an API key instead \u{00b7} d sign out"
        );
        assert_eq!(
            auth_row_hint(false, AuthState::NotSetUp),
            "enter paste an API key"
        );
        assert_eq!(
            auth_row_hint(false, AuthState::ApiKey),
            "enter replace the API key \u{00b7} d sign out"
        );
        assert_eq!(AUTH_KEY_KEY, "k");
        let claude = teumi_protocol::ReusableSigninWire {
            provider: "anthropic".into(),
            source: "Claude Code".into(),
        };
        let codex = teumi_protocol::ReusableSigninWire {
            provider: "chatgpt".into(),
            source: "Codex CLI".into(),
        };
        assert_eq!(setup_reuse_line(&[]), None);
        assert_eq!(
            setup_reuse_line(std::slice::from_ref(&claude)).as_deref(),
            Some("found your Claude Code sign-in (anthropic) - u on its row reuses it")
        );
        assert_eq!(
            setup_reuse_line(&[claude, codex]).as_deref(),
            Some(
                "found your Claude Code sign-in (anthropic) and your Codex CLI sign-in (chatgpt) - u on a row reuses it"
            )
        );
        assert_eq!(
            auth_reuse_hint("Claude Code"),
            "u reuse the Claude Code sign-in"
        );
    }

    #[test]
    fn a_row_names_the_provider_and_a_plain_state() {
        let state = auth_state("anthropic", "subscription (oauth)", None);
        assert_eq!(state, AuthState::Subscription);
        assert_eq!(state.mark(), "\u{2713}");
        assert_eq!(
            auth_row_line("Anthropic (Claude)", state, "subscription (oauth)"),
            "Anthropic (Claude)  signed in with your subscription"
        );
        assert_eq!(
            auth_state_text(auth_state("groq", "not configured", None), ""),
            "not set up"
        );
        assert_eq!(
            auth_state_text(auth_state("zai", "api key", None), ""),
            "API key saved"
        );
        assert_eq!(auth_state_text(AuthState::Other, "keychain"), "keychain");
    }

    fn progress(stage: &str, message: &str) -> OAuthProgressView {
        OAuthProgressView {
            provider: "anthropic".into(),
            stage: stage.into(),
            message: message.into(),
            url: Some("https://claude.ai/oauth".into()),
            user_code: None,
        }
    }

    #[test]
    fn a_running_sign_in_sets_only_its_own_row_and_ends_on_one_outcome() {
        let waiting = progress("waiting", "approve in the browser window");
        assert_eq!(
            auth_state("anthropic", "not configured", Some(&waiting)),
            AuthState::SigningIn
        );
        assert_eq!(
            auth_state("groq", "not configured", Some(&waiting)),
            AuthState::NotSetUp
        );
        let done = progress("done", "claude signed in (sk-...AQAA)");
        assert_eq!(
            auth_state("anthropic", "not configured", Some(&done)),
            AuthState::Subscription
        );
        assert_eq!(
            auth_state("anthropic", "api key", Some(&done)),
            AuthState::ApiKey
        );
        let failed = progress("failed", "state mismatch");
        assert_eq!(
            auth_state("anthropic", "subscription (oauth)", Some(&failed)),
            AuthState::Failed
        );
    }

    #[test]
    fn the_sign_in_panel_says_what_to_do_then_ends_without_the_token() {
        let panel = auth_panel(
            &progress("waiting", "approve in the browser window"),
            "Anthropic (Claude)",
        );
        assert_eq!(panel.title, "Signing in to Anthropic (Claude)");
        assert_eq!(
            panel.status,
            "approve the sign-in in the browser window that opened"
        );
        assert_eq!(
            panel.url.as_deref(),
            Some("browser didn't open? visit https://claude.ai/oauth")
        );
        assert_eq!(panel.hint, AUTH_WAITING_LABEL);

        let done = auth_panel(
            &progress("done", "claude signed in (sk-...AQAA)"),
            "Anthropic (Claude)",
        );
        assert_eq!(done.title, "Signed in to Anthropic (Claude)");
        assert!(!done.status.contains("sk-"), "{}", done.status);
        assert!(done.url.is_none() && done.hint.is_empty());

        let failed = auth_panel(&progress("failed", "state mismatch"), "Anthropic (Claude)");
        assert_eq!(failed.title, "Sign-in to Anthropic (Claude) failed");
        assert_eq!(failed.status, "\u{2717} state mismatch");
        assert!(failed.hint.starts_with("enter try again"));

        let mut device = progress("waiting", "enter the code");
        device.user_code = Some("ABCD-1234".into());
        let panel = auth_panel(&device, "OpenAI / ChatGPT");
        assert_eq!(panel.code.as_deref(), Some("code: ABCD-1234"));
        assert!(panel.status.starts_with("enter the code below"));
    }

    #[test]
    fn only_the_not_configured_status_counts_as_unsigned() {
        assert!(!auth_is_signed_in(AUTH_NOT_CONFIGURED));
        assert!(auth_is_signed_in("api key"));
        assert!(auth_is_signed_in("subscription (oauth)"));
    }
}

#[cfg(test)]
mod app4_shared_copy_tests {
    use super::*;
    use teumi_protocol::AutomationWire;

    fn automation(last_run: Option<&str>) -> AutomationWire {
        AutomationWire {
            name: "nightly".into(),
            prompt: "check the build".into(),
            interval_minutes: 30,
            last_run: last_run.map(String::from),
        }
    }

    /// The task summary is `ahead N - F files (+added -deleted)`, with the
    /// singular form for one file and zeros when nothing changed.
    #[test]
    fn task_status_summary_formats_ahead_files_and_lines() {
        let file = |added, deleted| TaskFileStat {
            path: "p".into(),
            added,
            deleted,
        };
        assert_eq!(
            task_status_summary(3, &[file(100, 10), file(20, 4)]),
            "ahead 3 - 2 files (+120 -14)"
        );
        assert_eq!(
            task_status_summary(1, &[file(5, 0)]),
            "ahead 1 - 1 file (+5 -0)"
        );
        assert_eq!(task_status_summary(0, &[]), "ahead 0 - 0 files (+0 -0)");
    }

    #[test]
    fn rewind_rows_name_the_message_the_branch_and_the_files() {
        let point = |branch, files| teumi_protocol::RewindPointWire {
            at: 4,
            text: "fix it".into(),
            turn: 1,
            branch,
            files,
        };
        let text = |branch, files| rewind_row(&point(branch, files)).text;
        assert_eq!(text(None, 0), "fix it");
        assert_eq!(text(None, 1), "fix it - 1 file changed since");
        assert_eq!(
            text(Some(3), 2),
            "left: fix it (3 messages) - 2 files changed since"
        );
        assert_eq!(rewind_note(None), "");
        assert_eq!(rewind_note(Some(&[])), REWIND_EMPTY);
        assert_eq!(rewind_note(Some(&[point(None, 0)])), REWIND_HINT);
    }

    #[test]
    fn sync_rows_start_with_all_that_is_new() {
        use teumi_protocol::{SyncRow, SyncState};
        let row = |id: &str, text: &str, state, main| SyncRow {
            id: id.into(),
            from: "Codex".into(),
            text: text.into(),
            detail: "release".into(),
            state,
            main,
            sign_in: String::new(),
        };
        let rows = [
            row("a", "2 skills", SyncState::New, true),
            row("b", "1 command", SyncState::Partly, true),
            row("c", "MCP server x", SyncState::New, false),
            row("d", "1 agent", SyncState::On, true),
            row("e", "MCP server y", SyncState::No, true),
        ];
        let seen = sync_rows(&rows);
        assert_eq!(
            seen[0].text,
            "Bring in all that is new - 2 skills and 1 command"
        );
        assert_eq!(seen[0].id, "all");
        assert_eq!(seen[1].text, "Codex: 2 skills - release");
        assert!(seen[4].on && seen[4].can_toggle && !seen[5].can_toggle);
        // A server that waits for a sign-in has a row to start it.
        let mut waits = row(
            "mcp:sync:codex/jira",
            "MCP server jira",
            SyncState::On,
            true,
        );
        waits.sign_in = "jira".into();
        let mut other = waits.clone();
        other.sign_in = "wiki".into();
        let seen = sync_rows(&[waits.clone(), other]);
        assert_eq!(seen[0].id, "login:");
        assert_eq!(
            seen[0].text,
            "Sign in to all 2 servers - one after another in your browser"
        );
        assert_eq!((seen[1].id.as_str(), seen.len()), ("login:jira", 5));
        let seen = sync_rows(&[waits]);
        assert_eq!(seen[0].id, "login:jira");
        assert_eq!(seen[0].text, "Sign in to jira - opens your browser");
        assert!(seen[0].can_toggle && !seen[0].on && seen[1].on);
        // Nothing new, no such row.
        assert_eq!(sync_rows(&rows[2..])[0].id, "c");
        assert_eq!(sync_note(None, ""), SYNC_LOOKING);
        assert_eq!(sync_note(Some(&[]), ""), SYNC_NONE);
        assert_eq!(
            sync_note(Some(&rows), "brought in 2 skills"),
            "Brought in 2 skills"
        );
    }

    #[test]
    fn skill_rows_say_what_a_skill_costs_and_who_sees_it() {
        use teumi_protocol::SkillWire;
        let ship = SkillWire {
            name: "ship".into(),
            summary: "Ships it.".into(),
            source: ".claude/skills".into(),
            prompt_tokens: 25,
            body_tokens: 1_200,
            command: true,
            ..SkillWire::default()
        };
        assert_eq!(
            skill_row(&ship).text,
            "ship - 25 tok each request, 1k when used - Ships it. (.claude/skills)"
        );
        let hidden = SkillWire {
            hidden: true,
            prompt_tokens: 0,
            source: "built-in".into(),
            summary: String::new(),
            ..ship.clone()
        };
        let row = skill_row(&hidden);
        assert_eq!(row.text, "ship - hidden, 1k tok when used");
        assert!(!row.shown && row.can_toggle);
        let by_file = SkillWire {
            hidden_by_file: true,
            ..hidden.clone()
        };
        assert!(!skill_row(&by_file).can_toggle);
        let note = skills_note(&[ship, hidden]);
        assert!(
            note.starts_with("2 skills, the model sees 1: about 25 tokens in every request."),
            "{note}"
        );
        assert_eq!(skills_note(&[]), "");
    }

    /// A persona row shows `name - summary`, the name alone without a
    /// summary, and marks only the current persona.
    #[test]
    fn persona_rows_show_the_summary_and_mark_the_current_one() {
        let with = PersonaWire {
            name: "reviewer".into(),
            model: None,
            summary: "Review diffs.".into(),
            source: None,
        };
        let bare = PersonaWire {
            name: "writer".into(),
            model: None,
            summary: String::new(),
            source: None,
        };
        assert_eq!(persona_row_text(&with), "reviewer - Review diffs.");
        assert_eq!(persona_row_text(&bare), "writer");
        let filed = PersonaWire {
            source: Some(".claude/agents".into()),
            ..with.clone()
        };
        assert_eq!(
            persona_row_text(&filed),
            "reviewer - Review diffs. (.claude/agents)"
        );
        let builtin = PersonaWire {
            source: Some("built-in".into()),
            ..with.clone()
        };
        assert_eq!(persona_row_text(&builtin), "reviewer - Review diffs.");
        assert!(persona_row(&with, Some("reviewer")).current);
        assert!(!persona_row(&bare, Some("reviewer")).current);
        assert!(!persona_row(&with, None).current);
    }

    fn task_meta(title: &str, branch: Option<&str>) -> SessionMetaWire {
        SessionMetaWire {
            forked_from: None,
            id: Uuid::from_u128(7),
            title: title.into(),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: 0,
            task_branch: branch.map(String::from),
            task_state: None,
            working_dir: None,
            pinned: false,
            subagent: false,
        }
    }

    #[test]
    fn automation_row_shows_name_interval_and_last_run() {
        assert_eq!(
            automation_row(&automation(None)),
            "nightly \u{b7} every 30 min \u{b7} last run never"
        );
        assert_eq!(
            automation_row(&automation(Some("2026-11-14T09:30:00Z"))),
            "nightly \u{b7} every 30 min \u{b7} last run 2026-11-14 09:30"
        );
    }

    #[test]
    fn the_interval_floor_is_the_servers_five_minutes() {
        // Pinned to MIN_INTERVAL_MINUTES in crates/teumi-server/src/automations.rs.
        assert_eq!(AUTOMATION_MIN_INTERVAL_MINUTES, 5);
    }

    #[test]
    fn the_interval_check_refuses_text_and_values_below_the_floor() {
        assert_eq!(automation_interval_error(" 5 "), None);
        assert_eq!(automation_interval_error("60"), None);
        assert_eq!(
            automation_interval_error("4").as_deref(),
            Some("interval must be at least 5 minutes")
        );
        assert_eq!(
            automation_interval_error("0").as_deref(),
            Some("interval must be at least 5 minutes")
        );
        assert_eq!(
            automation_interval_error("soon").as_deref(),
            Some(AUTOMATION_INTERVAL_NOT_A_NUMBER)
        );
        assert_eq!(
            automation_interval_error("-5").as_deref(),
            Some(AUTOMATION_INTERVAL_NOT_A_NUMBER)
        );
        assert_eq!(
            automation_interval_error("").as_deref(),
            Some(AUTOMATION_INTERVAL_NOT_A_NUMBER)
        );
    }

    #[test]
    fn task_row_names_the_title_branch_and_state() {
        assert_eq!(
            task_row(&task_meta("fix parser", Some("task/fix-parser")), true),
            "fix parser \u{b7} task/fix-parser \u{b7} running"
        );
        assert_eq!(
            task_row(&task_meta("", None), false),
            format!("{UNTITLED_LABEL} \u{b7} {TASK_NO_BRANCH_LABEL} \u{b7} idle")
        );
    }

    #[test]
    fn merge_confirmation_names_the_branch_and_both_answers() {
        assert_eq!(
            merge_confirm_text("task/fix-parser"),
            "merge task/fix-parser into its base? y / n"
        );
    }

    #[test]
    fn queue_chip_and_steer_echo_keep_their_shapes() {
        assert_eq!(queue_chip(2, "next"), "[2] next");
        assert_eq!(steer_echo("also check tests"), "> also check tests");
    }

    #[test]
    fn save_default_copy_leads_with_its_key() {
        assert!(SAVE_DEFAULT_HINT.starts_with(SAVE_DEFAULT_KEY));
        assert_eq!(SAVE_DEFAULT_LABEL, "save as default");
    }
}

#[cfg(test)]
mod removal_tests {
    use super::*;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn removing_a_rule_sends_the_rest_as_wire_rules_in_order() {
        let rules = lines(&["allow read", "ask bash(git push*)", "deny bash(rm -rf *)"]);
        let kept = rules_without(&rules, 1).expect("row 1");
        assert_eq!(
            kept,
            vec![
                RuleWire {
                    effect: "allow".into(),
                    spec: "read".into()
                },
                RuleWire {
                    effect: "deny".into(),
                    spec: "bash(rm -rf *)".into()
                },
            ]
        );
    }

    #[test]
    fn removing_the_last_rule_sends_an_empty_set_and_a_bad_index_sends_nothing() {
        let rules = lines(&["allow read"]);
        assert_eq!(rules_without(&rules, 0), Some(Vec::new()));
        assert_eq!(rules_without(&rules, 1), None);
        assert_eq!(rules_without(&[], 0), None);
    }

    #[test]
    fn a_rule_line_without_a_spec_keeps_an_empty_spec() {
        let rules = lines(&["allow", "deny read"]);
        let kept = rules_without(&rules, 1).expect("row 1");
        assert_eq!(
            kept,
            vec![RuleWire {
                effect: "allow".into(),
                spec: String::new()
            }]
        );
    }

    #[test]
    fn tool_lists_drop_the_exact_entry_only() {
        let list = lines(&["bash", "bashful", "read"]);
        assert_eq!(tools_without(&list, "bash"), lines(&["bashful", "read"]));
        assert_eq!(tools_without(&list, "ba"), list);
        assert!(tools_without(&[], "bash").is_empty());
    }

    #[test]
    fn the_removal_confirmation_names_the_row_and_the_keys() {
        assert_eq!(
            remove_confirm_text("allow bash"),
            "remove allow bash? y / n"
        );
    }

    #[test]
    fn the_credential_removal_confirmation_names_the_provider_and_the_keys() {
        assert_eq!(
            credential_remove_confirm_text("Anthropic"),
            "remove Anthropic credentials? y / n"
        );
        assert!(auth_is_signed_in("configured"));
        assert!(!auth_is_signed_in(AUTH_NOT_CONFIGURED));
    }

    #[test]
    fn the_theme_names_and_picker_words_are_shared_strings() {
        assert_eq!(
            [THEME_DARK_NAME, THEME_LIGHT_NAME, THEME_SYSTEM_NAME],
            ["oculus dark", "oculus light", "system"]
        );
        assert_eq!(PICKER_NONE_LABEL, RULES_NONE_LABEL);
        assert_eq!(REMOVE_LABEL, "remove");
    }
}

#[cfg(test)]
mod cloud_view_tests {
    use super::*;

    #[test]
    fn run_states_map_to_the_shared_words_and_unknown_passes_through() {
        assert_eq!(run_state_label("starting"), "starting");
        assert_eq!(run_state_label("running"), "running");
        assert_eq!(run_state_label("sleeping"), "sleeping");
        assert_eq!(run_state_label("stopped"), "stopped");
        assert_eq!(run_state_label("failed"), "failed");
        assert_eq!(run_state_label("paused"), "paused");
    }

    #[test]
    fn run_rows_show_repo_branch_state_reason_and_time() {
        assert_eq!(
            run_line(
                "acme/app",
                "main",
                "failed",
                "out of memory",
                "2026-11-15T10:20:30Z"
            ),
            "acme/app \u{b7} main \u{b7} failed \u{b7} out of memory \u{b7} 2026-11-15 10:20"
        );
        assert_eq!(
            run_line("a/b", "dev", "running", "  ", ""),
            "a/b \u{b7} dev \u{b7} running"
        );
    }

    #[test]
    fn repo_and_account_rows_format_their_fields() {
        assert_eq!(
            repo_line("acme/app", true, "2026-11-14T08:00:00Z"),
            "acme/app \u{b7} private \u{b7} 2026-11-14 08:00"
        );
        assert_eq!(repo_line("acme/site", false, ""), "acme/site \u{b7} public");
        assert_eq!(account_line("octocat", "token"), "octocat \u{b7} token");
        assert_eq!(account_line("octocat", ""), "octocat");
    }

    #[test]
    fn a_refused_token_names_githubs_status_only() {
        assert_eq!(
            token_refused_line(Some(401)),
            "GitHub refused the token (status 401)"
        );
        assert_eq!(token_refused_line(None), "GitHub refused the token");
        assert!(!token_refused_line(Some(401)).contains("ghp_"));
    }

    #[test]
    fn the_account_removal_confirmation_uses_the_shared_yes_and_no() {
        assert_eq!(
            cloud_account_remove_text("octocat"),
            "remove octocat? y / n"
        );
    }
}

#[cfg(test)]
mod setup_copy_tests {
    use super::*;

    #[test]
    fn the_setup_step_lines_name_the_step_and_the_provider() {
        assert_eq!(
            setup_step_line(1, None),
            "set up teumi - step 1 of 2: choose a provider"
        );
        assert_eq!(
            setup_step_line(2, Some("groq")),
            "set up teumi - step 2 of 2: pick the default model for groq"
        );
        assert_eq!(
            setup_step_line(2, None),
            "set up teumi - step 2 of 2: pick the default model"
        );
    }
}

#[cfg(test)]
mod after_a_crash {
    use super::*;
    use teumi_types::{Message, ToolOutcome};

    fn task(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    fn asks() -> SessionEvent {
        let mut message = Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "make"}),
        }];
        SessionEvent::Message {
            parent_id: None,
            message,
        }
    }

    /// A turn goes on by itself twice without a finished step, or five times
    /// in all; a message of the user starts the count over.
    #[test]
    fn going_on_by_itself_has_an_end() {
        let again = || task("[retry] The last turn stopped.");
        let mut log = vec![task("build it"), asks(), again(), asks()];
        assert!(!went_on_enough(&log));
        log.push(again());
        assert!(went_on_enough(&log), "twice, and nothing was done");
        log.extend([asks(), asks()]);
        assert!(!went_on_enough(&log), "a step was finished");
        log.extend([again(), asks()]);
        assert!(!went_on_enough(&log));
        for _ in 0..2 {
            log.extend([asks(), again(), asks()]);
        }
        assert!(went_on_enough(&log), "five times in all");
        log.extend([task("something else"), asks()]);
        assert!(!went_on_enough(&log));
    }

    /// The result of a call that a crash cut off is written when the session
    /// goes on, after the snapshot that shows the call.
    #[test]
    fn a_result_after_a_snapshot_is_named_by_its_call() {
        let (mut vm, mut fold) = (SessionViewModel::default(), FoldState::default());
        let events = [task("build it"), asks()];
        fold_snapshot(
            &mut vm,
            &mut fold,
            Uuid::nil(),
            1,
            &events,
            &LiveState::default(),
        );
        let result = SessionEvent::ToolResult {
            call_id: "c1".into(),
            outcome: ToolOutcome::err("cut off"),
        };
        for event in [result, task("[retry] Go on.")] {
            fold.fold_event(&mut vm, event);
        }
        let named = vm.history.iter().any(|row| {
            matches!(&row.entry, TranscriptEntry::ToolSummary { events, .. }
                if events[0].name == "bash")
        });
        assert!(named, "{:?}", vm.history);
    }
}
