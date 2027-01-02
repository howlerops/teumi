//! The chat screen: a thin render model over `ViewModelSnapshot`.
//!
//! Every string shown comes from the client core (`teumi-mobile-core`),
//! already formatted: this module only chooses which field goes where and
//! splits multi-line transcript rows into one visual line each. Nothing is
//! re-formatted here (AGENTS.md shared invariants).
//!
//! Keys: both hosts route keys through [`Host::route`] (the terminal via
//! [`Host::filter`], the web via a document keydown listener) before the NSH
//! view sees them. The rule is one function, [`route_key`]: Esc interrupts;
//! y / a / n decide a pending approval; y / r decide a pending plan; Alt+Enter
//! queues; everything else reaches the composer. Enter sends (steers while a
//! run is active).
//!
//! Controls: the web host also shows tappable controls (Stop while running,
//! the approval and plan options, Queue beside the composer), because phones
//! have no Esc or Alt keys. The terminal shows the same options as text.
//!
//! Colour: every colour is a token of `theme/oculus.json` ([`token_ink`]).
//! The terminal maps those through NSH's own palette; the web draws them.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use nsh_core::element::{input, AdaptiveColor, AnyElement};
use nsh_core::prelude::*;
#[cfg(terminal)]
use nsh_platform_tui::{Input, Modifiers};
use teumi_mobile_core::view::{idle_hint, spinner_frame, MODEL_AUTO_NAME, RUNNING_HINT};
use teumi_mobile_core::view::{plan_answers, PlanStep};
use teumi_mobile_core::view::{scrolled_up_hint, NEW_OUTPUT_BELOW_LABEL, NO_TOOLS_NOTE};
use teumi_mobile_core::view::{SIDE_CLOSE_LABEL, SIDE_TITLE, SIDE_WAITING};
use teumi_mobile_core::Attachment;
use teumi_mobile_core::{
    parse_shell_input, ApprovalModeWire, Effort, Phase, RenderedRow, SandboxPolicy,
    ViewModelSnapshot,
};
use teumi_protocol::Decision;
use teumi_view::diff::DiffKind;
use teumi_view::questions::{Questions, Step};
use teumi_view::{GenUi, TranscriptEntry, COMPOSER_PLACEHOLDER, QUEUE_LABEL, STOP_LABEL};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use uuid::Uuid;

use crate::help::HELP_PAGE;
use crate::nav::{InviteLine, Nav, NavStep, NavView, Screen};
use crate::portal::PortalRow;
#[cfg(terminal)]
use crate::report;
use crate::slash;
use crate::suggest;
#[cfg(terminal)]
use crate::term::{
    dock::{self, Question},
    editor, Scene,
};
use crate::theme::Choice;
use crate::ui;
use crate::ui_chat;
use std::collections::{hash_map::DefaultHasher, VecDeque};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

/// What `/voice` and its keys ask for (terminal only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Voice {
    /// Start listening, or stop and write it down.
    Toggle,
    /// Stop listening and forget it.
    Drop,
    /// Fetch a speech model; empty picks one.
    Setup(String),
}

/// What the user asked the client to do. The host or the view sends these;
/// the session driver (`crate::session`) turns them into core calls.
/// What can be done to a picture or a paste that waits above the box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewStep {
    /// Large, or small again.
    Size,
    /// Take the picture at this place away.
    Drop(usize),
    /// Put the paste that this word stands for into the box.
    Unfold(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiAction {
    /// Composer submit: a submit when idle, a steer while a run is active
    /// (the core's `send_message`).
    Send(String),
    /// Alt+Enter (or the web Queue control): hold the message for the
    /// session's next run.
    Queue(String),
    /// Remove one queued message by position (0 = next to run). Backspace on
    /// an empty composer, or a tap on a web chip.
    Dequeue(usize),
    /// One decision on the approval the user saw, named by its request id:
    /// the driver drops it when that request is no longer the pending one,
    /// so a late key can never answer a different call.
    Decide {
        request_id: String,
        decision: Decision,
    },
    /// "Type to deny and steer": deny the approval the user saw (when it is
    /// still pending) and send the composer text to the model as a steer.
    DenySteer {
        request_id: String,
        text: String,
    },
    /// Answer the proposed plan; `note` is the revise text (None when empty).
    DecidePlan {
        approve: bool,
        note: Option<String>,
    },
    /// A step on the questions an answer asks with a form. The host takes it;
    /// what the driver gets is the message with the answers.
    Answers(Step),
    /// Yes to the plan, in this approval mode from then on.
    ApprovePlanIn(ApprovalModeWire),
    Interrupt,
    /// The phone was away (its app slept): a link that still looks up is likely
    /// dead, so it is made anew.
    Wake,
    /// The banner's `retry now` (web): try a dropped link again at once,
    /// instead of at the driver's next backoff step.
    RetryConnection,
    /// `/compact [focus]`: what the summary keeps in detail (empty: none).
    Compact(String),
    /// `/retry`: go on after a failed or interrupted turn.
    Retry,
    /// `/copy [code]`: the last answer, or its last code block.
    Copy {
        code: bool,
    },
    /// `/export [file]`: save the session as Markdown.
    Export(Option<String>),
    /// `/rename <title>`: the attached session.
    Rename(String),
    /// `/pin`: pin the attached session, or unpin it.
    TogglePin,
    /// The pin control or key on a sessions row.
    PinSession(Uuid, bool),
    /// `/alerts [on|off]` (terminal): None shows the setting.
    Alerts(Option<bool>),
    /// `/autoretry [on|off]` (terminal): None shows the setting.
    Autoretry(Option<bool>),
    /// `/statusline`: the user's status line command; empty asks for it,
    /// `off` removes it.
    Statusline(String),
    /// `/panel [on|off]` (terminal): the side panel; None turns it over.
    SidePanel(Option<bool>),
    /// Opens an address in the user's browser (terminal: a link that was
    /// clicked, a sign-in's page).
    Browse(String),
    /// `/voice` or F4: dictation.
    Voice(Voice),
    /// Sessions screen: refresh the list (the core's `list_sessions`).
    ListSessions,
    /// Attach to a session from its start (the core's `attach`).
    Attach(Uuid),
    /// Create a session (the core's `new_session`).
    NewSession,
    /// Settings: one config change, sent as a command. The screen shows it
    /// when the server's ConfigChanged comes back in the snapshot.
    SetApprovalMode(ApprovalModeWire),
    SetPhase(Phase),
    SetEffort(Option<Effort>),
    /// `/max-tokens <tokens>`: the context limit for future turns.
    SetContextLimit(u64),
    /// `/autocompact on|off|<percent>`: autocompaction on or off and/or its
    /// trigger as a percent of the context window (1..=99).
    SetAutoCompact {
        on: Option<bool>,
        percent: Option<u8>,
    },
    SetSandbox(SandboxPolicy),
    /// `/trim on|off`: trimming of noisy command output before the model
    /// reads it (process-wide on the server).
    SetTrimOutput(bool),
    /// A screen-navigation step: from a key (through `Host::route`) or a tap
    /// (the web header). The host applies it; it never reaches the driver.
    Nav(NavStep),
    /// `/model <name>`: switch the model (the core's `select_model`).
    SelectModel(String),
    /// Shift+S or the web save control: write the model and provider as the
    /// server's default for future sessions (the core's
    /// `persist_default_model`). The current session keeps its model. The
    /// refusal, if any, shows through the last error.
    SaveDefaultModel {
        model: String,
        provider: String,
    },
    /// The model picker opened: ask the server for the router defaults.
    ListModels,
    /// `/mode` with no argument: the next approval mode.
    CycleMode,
    /// `/reasoning`: show or hide streamed reasoning (the core's
    /// `set_show_reasoning`, toggled from the snapshot's flag).
    ToggleReasoning,
    /// `/sandbox` with no argument: the next sandbox policy.
    CycleSandbox,
    /// `/allow <tool>` and `/deny <tool>`: add the tool to the allow or deny
    /// list for future runs (the core's `set_tool_lists`, the list kept).
    AddToolRule {
        allow: bool,
        tool: String,
    },
    /// `/allow` or `/deny` with no tool: show the current lists.
    ShowToolLists,
    /// `/worktree <title>`: a task session in its own worktree (the core's
    /// `create_task`, off the default base).
    CreateTask(String),
    /// `/fork [turn]` (None = the tip), `/tasks`, `/share`, `/remote-control <url>`.
    Fork(Option<u32>),
    TaskStatus,
    Share,
    RemoteControl(String),
    /// The sessions confirmation said yes.
    DeleteSession(Uuid),
    /// The agent screen's steer (Enter) and the confirmed kill.
    SteerAgent {
        agent: String,
        text: String,
    },
    KillAgent(String),
    /// A local message (unknown command, a usage line), shown as the
    /// snapshot's last error, as a refused call is.
    Notice(String),
    /// What the host has to say, which is no error.
    Told(String),
    /// The user has read this error (in the server's words) and gone on.
    DismissError(String),
    /// Owner portal (web). The token is sent once and never stored; the
    /// view clears its input on submit.
    SignIn(String),
    /// The same on the phone, which is no page of the portal: where it is
    /// (`provider`), and the token (`key`).
    SignInAt(SecretKey),
    SignOut,
    /// Back to the portal's list (the phone, whose session came from it).
    Home,
    /// The portal list: refresh now (also every 15 s while it shows).
    RefreshPortal,
    /// Open a same-origin URL (a portal row: the owner's `open_url`).
    OpenUrl(String),
    /// Settings share (owner, connected session): list the invites, create
    /// one with a role (`viewer` or `approver`), revoke one by id, copy a URL.
    ListInvites,
    CreateInvite(String),
    RevokeInvite(String),
    CopyInvite(String),
    /// Settings web push (web): subscribe this device when it is off, or
    /// unsubscribe it when it is on. The page decides which from its state.
    TogglePush,
    /// Cloud (web, owner; PLAN 10.10). The account and run calls go over
    /// HTTPS to the bridge; the page's timers and replies live in `web.rs`.
    /// `CloudRefresh` lists the accounts and the runs (the screen's timer
    /// refreshes the runs only, from `web.rs`).
    CloudRefresh,
    /// Link a GitHub account by its access token (the bridge checks it).
    AddAccount(SecretKey),
    RemoveAccount(String),
    /// Start a run for an account, a repo and a branch.
    StartRun {
        account: String,
        repo: String,
        branch: String,
    },
    StopRun(String),
    WakeRun(String),
    /// `!command` (shared: the output may reach the model) and `!!command`
    /// (private: shown, never sent to the model). The core's `shell` and
    /// `shell_private`; a bare `!` gives the core's usage refusal.
    Shell {
        command: String,
        private: bool,
    },
    /// Something about what waits above the box (Ctrl+P, or a click).
    Preview(PreviewStep),
    /// Ctrl+V: read an image (or the text) from the clipboard. An image is
    /// staged as a chip for the next submit (see [`stage`]).
    Paste,
    /// Backspace on an empty composer with chips staged: drop the last chip.
    Detach,
    /// The tool detail panel: Ctrl+T, or a tap on the turn summary (web).
    Tools(ToolsStep),
    /// Credentials: the core's `auth_providers` (the rows arrive in the
    /// snapshot).
    ListAuth,
    /// Credentials: start the server-side browser sign-in for a provider.
    AuthStart(String),
    /// Credentials: save a pasted API key. The key never appears in logs:
    /// [`SecretKey`] prints redacted.
    SetKey(SecretKey),
    /// `/plan <task>`: switch to the plan phase, then submit the task.
    Plan(String),
    /// The goal the session works toward (`--goal`); empty takes it off
    /// (`/goal off`). `/goal <text>` is sent as a message, which starts it.
    SetGoal(String),
    /// `/goal`: say which goal is set.
    ShowGoal,
    /// `/agent <name>`: switch persona for future turns.
    SetPersona(String),
    /// Switch the output style; `default` clears it.
    SetStyle(String),
    /// Ask for the `/skills` rows.
    ListSkills,
    /// Hide a skill from the model, or show it again.
    SetSkillHidden {
        name: String,
        hidden: bool,
    },
    /// Ask for the `/rules` rows.
    ListRules,
    /// Have a rule made out of these words; nothing is saved.
    DraftRule(String),
    /// Save the rule that was made, for this project or for all.
    SaveRule {
        personal: bool,
    },
    /// Delete a rule's file.
    DropHouseRule(String),
    /// Put text into the message box, for the user to go on with.
    OfferText(String),
    /// Ask for the `/sync` rows.
    ListSync,
    /// Bring in what a `/sync` row stands for, or take it out again.
    SyncSet {
        id: String,
        on: bool,
    },
    /// Ask for the `/rewind` rows.
    ListRewinds,
    /// Go back to before the log event `at`.
    Rewind {
        at: u64,
        conversation: bool,
        files: bool,
    },
    /// `/reload`: config, agents and MCP servers, without a restart.
    Reload,
    /// `/btw <question>`: ask on the side (see `RemoteClient::ask_side`).
    AskSide(String),
    /// Bare `/btw`, and Esc in it: the side conversation, or the transcript.
    ShowSide(bool),
    /// `/recap`, `/handoff [focus]`, `/subtask <task>`; `/pause` holds the
    /// session, or lets it go on.
    Recap,
    Handoff(Option<String>),
    /// `/move [folder]`: the chat goes on there; empty asks where it is.
    Move(String),
    Subtask(String),
    /// Publish a file of the project as a page.
    ShareFile(String),
    /// Work in the owner's cloud: what was typed after `/cloud`.
    Cloud(String),
    /// Run a workflow: its name and arguments.
    Workflow(String),
    /// `/mcp login`, `logout`, `reconnect` and `/browser`.
    Mcp(teumi_protocol::McpAction, String),
    /// `/loop` (true) or `/schedule`, with what follows it.
    Timer(bool, String),
    /// `/review [security] [target] [note]`, as typed after the command.
    Review(String),
    /// `/diff`: read a change for the diff screen (`NavStep::OpenDiff` asks).
    Diff(String),
    /// Read a page for the reader screen (`NavStep::OpenPage` asks).
    Page(teumi_protocol::PageKind),
    /// `/context drop`: take old tool output out of the context.
    DropOutput,
    /// `/memory forget <title>`.
    ForgetFact(String),
    /// `/feedback`: prepare it and look for issues like it. Posts nothing.
    Feedback(String),
    /// Post the prepared feedback: a new issue, or a comment on this one.
    SendFeedback(Option<u32>),
    Pause,
    /// `/exit`, `/quit`, `/q`: leave the app. The host sets the quit flag
    /// ([`quit_requested`]) and the terminal loop exits; never sent on.
    Exit,
    /// `/restart`: leave the app and start it again in the same session. The
    /// host checks what that would stop; `now` skips the check for background
    /// commands. Never sent on.
    Restart {
        now: bool,
    },
    /// The attach control (web): a picked image file, read by the page. The
    /// driver stages it as a chip, like Ctrl+V does on the terminal.
    AttachFile {
        name: String,
        mime: String,
        bytes: Vec<u8>,
    },
    /// `/clear`: hides the transcript rows that are on screen now, in this
    /// view only (nothing is sent). A reconnect or a session change shows
    /// them again. Handled by the host, never sent on.
    Clear,
    /// `/context`: a local note from the snapshot's context and token numbers.
    Context,
    /// Automations (on `/tasks`): the core's `list_automations`, then
    /// `add_automation` (a prompt on an interval) and `remove_automation`.
    ListAutomations,
    AddAutomation {
        name: String,
        prompt: String,
        interval_minutes: u32,
    },
    RemoveAutomation(String),
    /// Tasks (`/tasks`): one task's status (the core answers with a note) and
    /// the merge of its branch into the base (the core's `merge_task`).
    TaskStatusOf(Uuid),
    MergeTask(Uuid),
    /// Tasks screen: ask for a background command's output, or stop it.
    JobOutput(String),
    /// The sub-agent's page: read what the agent of this session did.
    ReadHelper(Uuid),
    /// The panel: what the steps of a turn changed, by the turn's first call.
    /// `stamp` changes with what the turn did.
    ReadWork {
        turn: String,
        stamp: u64,
    },
    /// The panel: the changed lines of one file.
    ReadWorkFile(String),
    /// A step on the panel of the terminal, or on the page behind Ctrl+T.
    #[cfg(terminal)]
    Work(crate::term::work::WorkStep),
    StopJob(String),
    /// Settings: remove a permission rule by its row index (after y); the
    /// remaining rules are sent as the whole set.
    RemoveRule(usize),
    /// Tasks: refresh the statuses of the task sessions (one core batch).
    RefreshTaskStatuses,
    /// The agent picker opened: ask for the server's personas (`personas_req`).
    ListPersonas,
    /// Credentials: remove a signed-in provider's saved credentials (`auth_remove`).
    AuthRemove(String),
    /// Credentials: reuse a sign-in another tool on the server's machine
    /// holds for this provider (`auth_reuse`).
    AuthReuse(String),
    /// Settings: remove an allow (`allow`) or deny entry by its tool name.
    RemoveToolRule {
        allow: bool,
        tool: String,
    },
    /// The value for the session's secret `provider` (`set_secret`).
    SetSecret(SecretKey),
    /// Take the session's secret of this name away.
    ForgetSecret(String),
    /// Settings: a remembered command asks again (its entry, as listed).
    ForgetCommand(String),
}

/// Set by `/exit` (see [`UiAction::Exit`]); the terminal loop checks it.
static QUIT: AtomicBool = AtomicBool::new(false);

/// Whether `/exit` was run. Only the terminal host reads it.
pub fn quit_requested() -> bool {
    QUIT.load(Ordering::SeqCst)
}

/// Set by `/restart`: quit, then start again.
static RESTART: AtomicBool = AtomicBool::new(false);
/// Whether the server stops with this window.
static OWNS_SERVER: AtomicBool = AtomicBool::new(false);
/// A line the empty composer shows in place of the idle hints: an update that
/// waits, or the one this start installed.
static NOTICE: Mutex<Option<String>> = Mutex::new(None);
/// Something outside the session changed, until the host has drawn it.
static REDRAW: AtomicBool = AtomicBool::new(false);

/// Whether the app left to start again (`/restart`).
pub fn restart_requested() -> bool {
    RESTART.load(Ordering::SeqCst)
}

/// The terminal host started a server that stops with it.
pub fn set_owns_server(owns: bool) {
    OWNS_SERVER.store(owns, Ordering::SeqCst);
}

/// Shows `text` in the empty composer instead of the idle hints.
pub fn set_notice(text: Option<String>) {
    *NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = text;
    redraw();
}

/// Has the host draw again what is not in a snapshot (a notice, the user's
/// status line).
pub fn redraw() {
    REDRAW.store(true, Ordering::SeqCst);
}

fn notice() -> Option<String> {
    NOTICE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Why `/restart` waits, when it does. It only matters to a server that stops
/// with this window; any other goes on without it.
fn restart_blocked(owns_server: bool, running: bool, jobs: usize, now: bool) -> Option<String> {
    if !owns_server {
        return None;
    }
    if running {
        return Some("a task is running: let it finish or press esc, then /restart".into());
    }
    match jobs {
        0 => None,
        _ if now => None,
        1 => Some("a background command would stop: /restart now to go ahead".into()),
        n => Some(format!("{n} background commands would stop: /restart now to go ahead")),
    }
}

/// A pasted API key and its provider, for `auth_set_key`, or a session
/// secret and its name, for `set_secret`. Its `Debug` is
/// redacted, so a logged action never shows the key.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey {
    pub provider: String,
    pub key: String,
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretKey")
            .field("provider", &self.provider)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// One step of the tool detail panel. The panel owns the keyboard while it
/// is open (as the old TUI's ctrl+t panel does).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolsStep {
    /// Ctrl+T: open at the newest row, or close. Opening with no tool
    /// activity leaves the panel closed and sends a note instead.
    Toggle,
    /// Esc.
    Close,
    /// Up and Down move one row; PageUp and PageDown move a page.
    Move(isize),
    /// Home and End.
    Top,
    Bottom,
}

impl UiAction {
    /// The actions the web host performs itself (the owner portal's calls).
    /// They never reach the session driver.
    pub fn is_portal(&self) -> bool {
        matches!(
            self,
            UiAction::SignIn(_)
                | UiAction::SignInAt(_)
                | UiAction::SignOut
                | UiAction::Home
                | UiAction::RefreshPortal
                | UiAction::OpenUrl(_)
                | UiAction::ListInvites
                | UiAction::CreateInvite(_)
                | UiAction::RevokeInvite(_)
                | UiAction::CopyInvite(_)
                | UiAction::TogglePush
                | UiAction::CloudRefresh
                | UiAction::AddAccount(_)
                | UiAction::RemoveAccount(_)
                | UiAction::StartRun { .. }
                | UiAction::StopRun(_)
                | UiAction::WakeRun(_)
        )
    }

    /// The actions the web host sends to the owner's vault instead of the
    /// session socket, while the vault is here (PLAN 10.9 item 3): a key
    /// entry and a key removal. The terminal never sets the vault, so these
    /// keep their session route there.
    pub fn is_vault(&self) -> bool {
        matches!(self, UiAction::SetKey(_) | UiAction::AuthRemove(_))
    }
}

/// Key hints for the approval options, in protocol order. Keys are TUI
/// presentation (AGENTS.md divergence table); the labels are the core's.
/// `c` (always allow the command) is there only when the call offers it.
fn decision_keys(options: usize) -> &'static [&'static str] {
    if options > 4 {
        &["y", "a", "s", "c", "n"]
    } else if options == 2 {
        &["y", "n"]
    } else {
        &["y", "a", "s", "n"]
    }
}

/// The one key that answers a plan: the first yes. The other answers are
/// chosen with Up, Down and Enter: a change to a plan is typed, and may begin
/// with any letter.
pub(crate) const PLAN_KEY: &str = "y";

/// True on the web and the phone host: tappable controls are drawn there only.
/// The terminal keeps its key hints as text (AGENTS.md divergence table).
pub(crate) const WEB_CONTROLS: bool = cfg!(not(terminal));

/// True on the phone: no keys reach the app but those typed into a field, and
/// lists scroll by themselves.
pub(crate) const PHONE: bool = cfg!(phone);

/// The transcript's height limits in logical pixels: it never shrinks below
/// the minimum, and on a window taller than the maximum plus the chrome it
/// stays at the maximum.
const TRANSCRIPT_MAX_H: f32 = 600.0;
const TRANSCRIPT_MIN_H: f32 = 240.0;
/// The rows below the transcript (status strips, approval, queue, composer,
/// controls) plus the header, at their usual size.
const CHROME_RESERVE_H: f32 = 330.0;

thread_local! {
    /// The sender for the page's inner height; `App` binds it and drains
    /// the receiver on the engine thread (a signal may not be set from the
    /// page's timer, which runs outside the reactive runtime).
    static WINDOW_TX: std::cell::RefCell<Option<UnboundedSender<f32>>> = const { std::cell::RefCell::new(None) };
    /// The last height sent, so the feed carries changes only.
    static WINDOW_LAST: std::cell::Cell<f32> = const { std::cell::Cell::new(f32::NAN) };
}

/// The initial window height (the terminal's default: the maximum
/// transcript plus the chrome).
#[cfg(not(terminal))]
pub(crate) fn window_height_default() -> f32 {
    TRANSCRIPT_MAX_H + CHROME_RESERVE_H
}

/// Opens the window height feed: returns its receiver, which `App` drains
/// into the signal the transcript height reads.
#[cfg(not(terminal))]
pub(crate) fn window_height_feed() -> UnboundedReceiver<f32> {
    let (tx, rx) = unbounded_channel();
    WINDOW_TX.with(|c| *c.borrow_mut() = Some(tx));
    WINDOW_LAST.with(|c| c.set(f32::NAN));
    rx
}

/// Records the page's inner height (the web host's timer calls this). Only
/// a change is sent; the engine applies it to the layout.
#[cfg(not(terminal))]
pub(crate) fn set_window_height(h: f32) {
    if !h.is_finite() || h <= 0.0 || WINDOW_LAST.with(|c| c.get()) == h {
        return;
    }
    WINDOW_LAST.with(|c| c.set(h));
    if let Some(tx) = WINDOW_TX.with(|c| c.borrow().clone()) {
        let _ = tx.send(h);
    }
}

/// The transcript's height for the window: the window's height less the
/// chrome, clamped to the limits. Reads the bound signal, so a view that
/// calls it re-lays out when the window changes.
pub(crate) fn transcript_px(window: f32, panel_open: bool, composer_lines: usize) -> f32 {
    let panel = if panel_open { TOOL_PANEL_H } else { 0.0 };
    let growth = (composer_lines.clamp(1, COMPOSER_MAX_LINES) - 1) as f32 * COMPOSER_LINE_H;
    fit_transcript_height(window - panel - growth)
}

/// The transcript height for a window of `window` logical pixels.
pub(crate) fn fit_transcript_height(window: f32) -> f32 {
    (window - CHROME_RESERVE_H).clamp(TRANSCRIPT_MIN_H, TRANSCRIPT_MAX_H)
}

/// Visible slots for queue chips, steer echoes, plan lines and the live
/// activity rows. Fixed slot counts keep NSH's cell layout static (see the
/// transcript note below).
const QUEUE_SLOTS: usize = 4;
/// Visible image chips above the composer.
const ATTACH_SLOTS: usize = 4;
const STEER_SLOTS: usize = 3;
const PLAN_LINE_SLOTS: usize = 12;
pub(crate) const TOOL_SLOTS: usize = 6;
const SWARM_SLOTS: usize = 4;
/// Visible slots for the command suggestions (table rows, then local rows).
const SLASH_SLOTS: usize = 8;
/// The widest command column the terminal list pads to; longer usages
/// push their description along rather than widening every row.
const SLASH_USAGE_W: usize = 24;
const NOTE_SLOTS: usize = 2;
/// Diff rows an approval prompt shows (the last says how many more).
const PREVIEW_SLOTS: usize = 6;
/// Rows of the tool detail panel shown at once (its title is one more row).
const TOOL_PANEL_SLOTS: usize = 12;
/// The panel's height in logical pixels: its title and rows, at the row size.
const TOOL_PANEL_H: f32 = (TOOL_PANEL_SLOTS + 1) as f32 * COMPOSER_LINE_H;
/// The composer grows one row per line up to this many lines, then scrolls
/// inside itself (NSH `max_h`, the same as the transcript's clamp).
pub const COMPOSER_MAX_LINES: usize = 6;
/// One composer line in logical pixels.
const COMPOSER_LINE_H: f32 = 18.0;
/// One terminal row in logical pixels (NSH's default cell height).
const CELL_H: f32 = 16.0;

/// The composer text, mirrored from the view so the host can read it for a
/// revise note (the host filters keys before the composer sees them).
#[cfg(not(terminal))]
static DRAFT: Mutex<String> = Mutex::new(String::new());
/// Sent inputs, oldest first (this app session, the last [`HISTORY_MAX`]).
/// The view appends on submit; the host recalls with Up / Down.
static HISTORY: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The recalled entry's index, or None while the draft is live.
static HISTORY_POS: Mutex<Option<usize>> = Mutex::new(None);
/// The draft kept while an entry is recalled, restored by Down past newest.
static HISTORY_DRAFT: Mutex<String> = Mutex::new(String::new());
/// Lines the transcript is scrolled up from the newest row (0 = at the
/// bottom, following). Set by the host's PageUp / PageDown / Home / End.
static SCROLL_OFFSET: Mutex<usize> = Mutex::new(0);
/// Bumped on every scroll step, so the view scrolls once per step.
static SCROLL_SEQ: AtomicU64 = AtomicU64::new(0);
/// True when rows arrived while the view was scrolled up.
static NEW_BELOW: AtomicBool = AtomicBool::new(false);
/// The transcript's line count, as the view last laid it out (the host
/// needs it to place the top of the transcript).
static LINE_TOTAL: AtomicUsize = AtomicUsize::new(0);
/// The terminal width those lines were wrapped for.
static LINE_COLS: AtomicUsize = AtomicUsize::new(0);

/// Sent inputs kept for recall.
use crate::clock::Instant;

pub const HISTORY_MAX: usize = 200;
/// The side panel's line in `app.toml`.
#[cfg(terminal)]
pub const PANEL_KEY: &str = "side_panel";
/// Transcript lines a PageUp or PageDown moves.
pub const SCROLL_PAGE: usize = 10;
/// Set when a revise note was sent: the composer clears once the plan has
/// been resolved (see [`after_snapshot`]), so a refused revise keeps its note.
static CLEAR_DRAFT: AtomicBool = AtomicBool::new(false);

#[cfg(not(terminal))]
pub(crate) fn set_draft(text: &str) {
    if let Ok(mut draft) = DRAFT.lock() {
        draft.clear();
        draft.push_str(text);
    }
}

#[cfg(not(terminal))]
fn draft_text() -> String {
    DRAFT.lock().map(|d| d.clone()).unwrap_or_default()
}

/// The terminal's message box is its own editor.
#[cfg(terminal)]
pub(crate) fn set_draft(text: &str) {
    editor::with(|e| if text.is_empty() { e.clear() } else { e.set(text) });
}

#[cfg(terminal)]
fn draft_text() -> String {
    editor::with(|e| e.text().to_string())
}

/// The composer text the engine has applied. The host reads it to route
/// Enter and Esc, and it moves on the engine thread, so a harness that types
/// waits on it (the same text the view shows once the engine commits).
pub fn composer_text() -> String {
    draft_text()
}

/// A key the host routes, named without any target's key type. The
/// terminal maps its key names with [`key_of`]; the web maps DOM keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Escape,
    Backspace,
    /// One printable character, as the key produced it.
    Char(char),
    /// Up and Down arrows (the sessions and settings lists).
    Up,
    Down,
    /// F2: opens Settings from any screen.
    F2,
    /// F1: help from any screen.
    F1,
    /// F3: the model picker (Alt+P, for a terminal whose Alt types letters).
    F3,
    F4,
    /// Tab: completes the selected command suggestion.
    Tab,
    /// Shift+Tab: flips the approval mode.
    BackTab,
    /// Left and Right arrows: the composer's caret.
    Left,
    Right,
    /// Home and End: the transcript's top and bottom when the composer is
    /// empty, the caret's line start and end otherwise.
    Home,
    End,
    /// Delete: always the composer's.
    Delete,
    /// PageUp and PageDown: page the transcript.
    PageUp,
    PageDown,
    /// Any other key (dead keys, F-keys other than F1 to F4): always the
    /// composer's.
    Other,
}

/// Maps a key name (the terminal's and the DOM's `KeyboardEvent.key`) to a
/// [`Key`]. A single character is [`Key::Char`]; every other name that is
/// not one of the three special keys is [`Key::Other`].
pub fn key_of(name: &str) -> Key {
    match name {
        "Enter" => Key::Enter,
        "Escape" => Key::Escape,
        "Backspace" => Key::Backspace,
        _ => {
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Key::Char(c),
                _ => Key::Other,
            }
        }
    }
}

/// Maps a key name as a host reports it, including the names only the
/// screens use (`ArrowUp`, `ArrowDown`, `F2`); everything else is
/// [`key_of`]'s. Both hosts call this.
pub fn host_key(name: &str) -> Key {
    match name {
        "ArrowUp" => Key::Up,
        "ArrowDown" => Key::Down,
        "F2" => Key::F2,
        "F1" => Key::F1,
        "F3" => Key::F3,
        "F4" => Key::F4,
        "Tab" => Key::Tab,
        "BackTab" => Key::BackTab,
        "ArrowLeft" => Key::Left,
        "ArrowRight" => Key::Right,
        "Home" => Key::Home,
        "End" => Key::End,
        "Delete" => Key::Delete,
        "PageUp" => Key::PageUp,
        "PageDown" => Key::PageDown,
        _ => key_of(name),
    }
}

/// The snapshot facts key routing needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyFacts {
    /// The Settings row under the cursor can be removed (`d` asks first).
    pub removable: bool,
    /// Option count of the pending approval, when one is pending.
    pub approval_options: Option<usize>,
    /// Whether a proposed plan waits for a decision.
    pub plan_pending: bool,
    /// The last answer asks something with a form: true while its questions
    /// are up, false once the user has put them away.
    pub asks: Option<bool>,
    /// The web target: the tool detail panel does not take the keyboard.
    pub web: bool,
    /// Messages held for the next run (the queue chips).
    pub queued: usize,
    /// The screen on top of the stack (Chat unless another is open).
    pub screen: Screen,
    /// Whether the sessions filter has text.
    pub filter_active: bool,
    /// The session Enter would attach (Sessions only).
    pub selected_session: Option<Uuid>,
    /// The action Enter would send for the selected settings row.
    pub enter_setting: Option<UiAction>,
    /// The save-as-default action for the highlighted model (Models only).
    pub save_default: Option<UiAction>,
    /// Packet C3f: the number of command suggestions shown (0 when none).
    pub slash_len: usize,
    /// The composer text is exactly a command word.
    pub slash_exact: bool,
    /// The selected row index of the open list (Sessions, Models, Settings).
    pub selected_index: usize,
    /// The model Enter would switch to (Models only).
    pub selected_model: Option<String>,
    /// The sub-agent Ctrl+A opens: the first one from Chat, the one after
    /// the open agent from the agent screen.
    pub first_agent: Option<String>,
    /// Whether the open agent still takes a steer or a kill (Agent only).
    pub agent_live: bool,
    /// The ended agent's own session `o` opens (Agent only).
    pub agent_transcript: Option<Uuid>,
    /// Whether a confirmation waits for y or n.
    pub confirming: bool,
    /// Whether a turn is running (Esc interrupts it).
    pub running: bool,
    /// The side conversation (`/btw`) is in place of the transcript.
    pub side: bool,
    /// The microphone is open (`/voice`).
    pub listening: bool,
    /// Whether a sent input is recalled into the composer.
    pub recalling: bool,
    /// How many sent inputs can be recalled.
    pub history_len: usize,
    /// The tool detail panel is open (it owns the keyboard).
    pub tool_panel: bool,
    /// The suggestions are `@file` completions.
    pub file_mode: bool,
    /// The credentials screen has a key entry open, or the settings screen
    /// the one for a secret (Esc closes it first).
    pub auth_keying: bool,
    /// Image chips staged for the next submit (Backspace removes one first).
    pub attachments: usize,
    /// An inline form is open on the automations or tasks screen.
    pub form_open: bool,
    /// The task Enter would attach (Tasks only).
    pub selected_task: Option<Uuid>,
    /// The approval type-ahead guard is open: a decision key that arrives
    /// now is ignored (see [`APPROVAL_KEY_GUARD`]).
    pub guarded: bool,
    /// The transcript is scrolled up (Esc on an idle composer returns it to
    /// the live tail).
    pub scrolled_up: bool,
    /// How many answers the question on screen lists (terminal; 0 when none
    /// is there). On an empty composer Up, Down and Enter are its keys.
    pub choices: usize,
    /// The terminal's message box: whether Up and Down leave it for the sent
    /// messages from where the caret is. None: the rule for one line.
    pub leaves: Option<(bool, bool)>,
    /// The provider Enter signs in to first (Models, terminal).
    pub sign_in: Option<String>,
    /// A browser sign-in has the screen (terminal).
    pub auth_waiting: bool,
}

/// One transcript scroll step (the keys PageUp, PageDown, Home, End).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollStep {
    Up,
    Down,
    Top,
    Bottom,
    /// A wheel or touch drag: rows toward the older end (positive) or the
    /// newer end (negative).
    Lines(isize),
}

/// Pixels per transcript row for wheel and touch scrolling (one row is
/// about one text line on the web host).
pub const WHEEL_PX_PER_ROW: f64 = 24.0;

/// The rows a wheel or touch movement of `delta_y` pixels scrolls. Scrolling
/// up (negative `delta_y`, the wheel convention) moves toward older rows, so
/// the result is positive; a movement below one row still moves one row.
pub fn rows_for_pixels(delta_y: f64) -> isize {
    if delta_y == 0.0 || !delta_y.is_finite() {
        return 0;
    }
    let rows = (delta_y.abs() / WHEEL_PX_PER_ROW).ceil().max(1.0) as isize;
    if delta_y < 0.0 {
        rows
    } else {
        -rows
    }
}

/// The approval type-ahead window: a decision key within this long of a
/// prompt first showing is ignored. The old terminal's value
/// (crates/modron-tui/src/lib.rs:538, APPROVAL_KEY_GUARD).
pub const APPROVAL_KEY_GUARD: std::time::Duration = std::time::Duration::from_millis(300);

/// The prompt on screen and when it first showed. A new request id (or a
/// plan appearing) restarts the window; the slot is cleared when no prompt
/// waits. Global because the web's tap handlers run outside the host.
static PROMPT_SHOWN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// The identity of the prompt a snapshot shows: the front approval's request
/// id, else the plan (a plan has no id of its own).
pub fn prompt_key(snapshot: &ViewModelSnapshot) -> Option<String> {
    if let Some(p) = &snapshot.pending_approval {
        Some(format!("approval:{}", p.request_id))
    } else if snapshot.plan_pending.is_some() {
        Some("plan".to_string())
    } else {
        None
    }
}

/// Records the prompt a snapshot shows at `now`: a new key starts its window.
fn track_prompt(key: Option<String>, now: Instant) {
    let mut slot = PROMPT_SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    match key {
        None => *slot = None,
        Some(key) => {
            if slot.as_ref().map(|(shown, _)| shown != &key).unwrap_or(true) {
                *slot = Some((key, now));
            }
        }
    }
}

/// Whether the type-ahead window is open at `now` (a prompt is on screen and
/// first showed less than [`APPROVAL_KEY_GUARD`] ago). The web's approval and
/// plan controls check it too.
pub fn prompt_guard_open(now: Instant) -> bool {
    PROMPT_SHOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|(_, shown)| now < *shown + APPROVAL_KEY_GUARD)
}

/// Where a key goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Routed {
    /// The composer gets the key.
    Composer,
    /// Up or Down recalls a sent input (the host keeps the history).
    Recall { up: bool },
    /// PageUp, PageDown, Home or End moves the transcript.
    Scroll(ScrollStep),
    /// The key became an action.
    Action(UiAction),
    /// The key decides the shown approval: an index into its options
    /// (protocol order). The host names the request ([`UiAction::Decide`]).
    Decide(usize),
    /// Esc on an idle composer with text: the text goes (chips stay).
    ClearDraft,
    /// The key is a screen step (Sessions, Settings, and the Ctrl+O / F2
    /// openers).
    Nav(NavStep),
    /// Ctrl+T, and the panel's keys (see [`ToolsStep`]).
    Tools(ToolsStep),
    /// Tab on an `@file` suggestion: the selected path replaces the token.
    CompleteFile,
    /// Up or Down on the answers of the question on screen.
    Choose(isize),
    /// Enter on the chosen answer.
    Pick,
    /// A key the open screen has no use for: consumed, nothing happens.
    Ignored,
}

/// The one key-to-action rule, shared by every host.
///
/// Order: a pending confirmation takes y / n (other keys are consumed). F2
/// opens Settings, F1 opens Help, Ctrl+O opens Sessions and Ctrl+A opens the
/// first sub-agent, from any screen. On the other screens every key is the
/// screen's ([`route_screen_key`]). On Chat, while the command suggestions
/// show, Up / Down / Tab / Esc / Enter drive them. `?` on an empty composer
/// opens Help. Enter otherwise reaches the composer (Alt marks a queue);
/// Backspace on an empty composer with messages queued removes the last one;
/// a chord passes; Esc interrupts; with an approval pending, y / a / n decide
/// its options and every other key is the composer's; with a plan pending and
/// an empty composer, y approves and r revises; with a note typed, Enter
/// revises with the trimmed composer text as the note (a leading space
/// starts a note that begins with y or r).
///
/// Esc precedence: on Sessions and Models, Esc clears a non-empty filter
/// first and closes the screen second; on Settings, Help and Agent it closes
/// the screen; on Chat it hides the suggestions if they show, and otherwise
/// interrupts. The composer's text is passed in, so the rule is testable
/// without a view.
pub fn route_key(key: Key, alt: bool, chord: bool, facts: KeyFacts, draft: &str) -> Routed {
    let composer = Routed::Composer;
    if matches!(facts.screen, Screen::SignIn | Screen::Portal) {
        return route_portal_key(key, chord, &facts);
    }
    if facts.tool_panel && facts.screen == Screen::Chat {
        match route_tool_panel_key(key, chord) {
            // The web panel sits beside a composer that keeps its focus:
            // a key the panel has no use for is routed as if it were shut
            // (typing reaches the composer), and the keys that move the
            // panel are its own only while the composer is empty.
            Routed::Ignored if facts.web => {}
            Routed::Tools(ToolsStep::Move(_) | ToolsStep::Top | ToolsStep::Bottom)
                if facts.web && !draft.is_empty() => {}
            routed => return routed,
        }
    }
    if facts.confirming && !chord {
        return match key {
            Key::Char('y') => Routed::Nav(NavStep::Confirm),
            Key::Char('n') | Key::Escape => Routed::Nav(NavStep::Cancel),
            _ => Routed::Ignored,
        };
    }
    // Type-ahead guard (old TUI lib.rs:962-973): a decision key that arrives
    // while the prompt is fresh was typed before it was read. It is consumed,
    // not passed to the composer, and the prompt stays.
    if facts.guarded
        && facts.screen == Screen::Chat
        && !chord
        && is_decision_key(key, &facts, draft)
    {
        return Routed::Ignored;
    }
    if facts.screen == Screen::Chat && !chord && !alt && !facts.listening {
        if let Some(step) = facts.asks.and_then(|open| form_step(open, key, draft)) {
            return Routed::Action(UiAction::Answers(step));
        }
    }
    // The answers on screen take Up, Down and Enter while nothing is typed.
    if facts.choices > 0
        && draft.is_empty()
        && !chord
        && !alt
        && matches!(facts.screen, Screen::Chat | Screen::Auth)
        && !facts.auth_keying
    {
        match key {
            Key::Up => return Routed::Choose(-1),
            Key::Down | Key::Tab => return Routed::Choose(1),
            Key::Enter => return Routed::Pick,
            _ => {}
        }
    }
    // The quick model switch: Alt+P or F3 opens the picker from the chat and
    // closes it again. A Mac's Option+P arrives as the letter it types.
    let switch = key == Key::F3 || (alt && matches!(key, Key::Char('p' | '\u{3c0}')));
    if switch && matches!(facts.screen, Screen::Chat | Screen::Models) {
        return Routed::Nav(match facts.screen {
            Screen::Models => NavStep::Back,
            _ => NavStep::Open(Screen::Models),
        });
    }
    if key == Key::F4 && !facts.web && facts.screen == Screen::Chat {
        return Routed::Action(UiAction::Voice(Voice::Toggle));
    }
    match key {
        Key::F2 => return Routed::Nav(NavStep::Open(Screen::Settings)),
        Key::F1 => return Routed::Nav(NavStep::Open(Screen::Help)),
        Key::Char('t') if chord && facts.screen == Screen::Chat => {
            return Routed::Tools(ToolsStep::Toggle)
        }
        Key::Char('v') if chord && facts.screen == Screen::Chat => {
            return Routed::Action(UiAction::Paste)
        }
        Key::Char('p') if chord && facts.screen == Screen::Chat && !facts.web => {
            return Routed::Action(UiAction::Preview(PreviewStep::Size))
        }
        Key::Char('o') if chord => return Routed::Nav(NavStep::Open(Screen::Sessions)),
        // In a message being typed Ctrl+A is the start of the line.
        Key::Char('a')
            if chord
                && matches!(facts.screen, Screen::Chat | Screen::Agent | Screen::Helpers)
                && (facts.web || draft.is_empty()) =>
        {
            return match (facts.screen, facts.first_agent.clone()) {
                (Screen::Helpers, _) => Routed::Nav(NavStep::OpenHelper),
                (Screen::Agent, Some(id)) => Routed::Nav(NavStep::OpenAgent(id)),
                // Nothing to see: a browser selects the text.
                (_, None) => composer,
                _ => Routed::Nav(NavStep::OpenHelpers),
            };
        }
        _ => {}
    }
    if facts.screen != Screen::Chat {
        return route_screen_key(key, chord, &facts, draft);
    }
    let suggesting = facts.slash_len > 0;
    let single_line = !draft.contains('\n');
    let recall = !suggesting && single_line && (draft.is_empty() || facts.recalling);
    let (recall_up, recall_down) = facts
        .leaves
        .map_or((recall, recall), |(up, down)| (!suggesting && up, !suggesting && down));
    match key {
        Key::Escape if chord => return composer,
        Key::Escape => return escape_route(&facts, draft),
        Key::Enter if suggesting && !facts.slash_exact && !facts.file_mode => {
            return Routed::Nav(NavStep::RunSelected)
        }
        Key::Enter if alt => return queue_route(draft),
        // With a plan pending, Enter on a typed note revises the plan with
        // it (the plan keys only act on an empty composer, see below).
        Key::Enter
            if facts.plan_pending
                && facts.approval_options.is_none()
                && !draft.trim().is_empty()
                // Commands and shell lines keep their own meaning.
                && !draft.starts_with('/')
                && parse_shell_input(draft).is_none() =>
        {
            return Routed::Action(plan_answer_for(false, draft))
        }
        Key::Enter => return composer,
        Key::Tab if suggesting && facts.file_mode => return Routed::CompleteFile,
        Key::Tab if suggesting => return Routed::Nav(NavStep::CompleteSelected),
        Key::Up if suggesting => return Routed::Nav(NavStep::SlashMove(-1)),
        Key::Down if suggesting => return Routed::Nav(NavStep::SlashMove(1)),
        Key::Up if recall_up => {
            return if facts.history_len == 0 && !facts.recalling {
                Routed::Ignored
            } else {
                Routed::Recall { up: true }
            }
        }
        Key::Down if recall_down => return Routed::Recall { up: false },
        Key::Char('?') if !chord && draft.is_empty() => {
            return Routed::Nav(NavStep::Open(Screen::Help))
        }
        Key::Backspace if !chord && draft.is_empty() && facts.attachments > 0 => {
            return Routed::Action(UiAction::Detach);
        }
        Key::Backspace if !chord && draft.is_empty() && facts.queued > 0 => {
            return Routed::Action(UiAction::Dequeue(facts.queued - 1));
        }
        Key::PageUp if !chord => return Routed::Scroll(ScrollStep::Up),
        Key::PageDown if !chord => return Routed::Scroll(ScrollStep::Down),
        Key::Home if !chord && draft.is_empty() => return Routed::Scroll(ScrollStep::Top),
        Key::End if !chord && draft.is_empty() => return Routed::Scroll(ScrollStep::Bottom),
        Key::BackTab if !chord => return Routed::Action(UiAction::CycleMode),
        Key::Other
        | Key::Backspace
        | Key::Up
        | Key::Down
        | Key::Tab
        | Key::F1
        | Key::F2
        | Key::F3
        | Key::F4
        | Key::Left
        | Key::Right
        | Key::Delete
        | Key::Home
        | Key::End
        | Key::PageUp
        | Key::PageDown
        | Key::BackTab => return composer,
        _ if chord => return composer,
        Key::Char(_) => {}
    }
    let Key::Char(c) = key else { return composer };
    let name = c.to_string();
    if let Some(count) = facts.approval_options {
        // Text already in the composer is a steer being typed: its letters
        // are the composer's, not decisions (Enter then denies and steers).
        if !draft.is_empty() {
            return composer;
        }
        return match decision_keys(count).iter().position(|k| *k == name) {
            Some(index) if index < count => Routed::Decide(index),
            _ => composer,
        };
    }
    // The plan key decides only on an empty composer. Once a note is being
    // typed it is an ordinary letter ("try" holds a y), and Enter sends the
    // note as a revision.
    // "Empty" is exact: a leading space already starts a note, which is how
    // a note that begins with y is typed (the note is sent trimmed).
    if facts.plan_pending && draft.is_empty() && name == PLAN_KEY {
        return Routed::Action(UiAction::DecidePlan { approve: true, note: None });
    }
    composer
}

/// The keys of a form that an answer asks with (terminal): Tab and Shift+Tab
/// go between its tabs (its fields, when it has no tabs), Up and Down out of
/// a typed field to the next; Esc puts it away, and Tab brings it back.
fn form_step(open: bool, key: Key, draft: &str) -> Option<Step> {
    let typed = !draft.is_empty() && !draft.contains('\n');
    match key {
        Key::Tab if !open => draft.is_empty().then_some(Step::Fold(false)),
        _ if !open => None,
        Key::Tab => Some(Step::Set(1)),
        Key::BackTab => Some(Step::Set(-1)),
        Key::Right if draft.is_empty() => Some(Step::Set(1)),
        Key::Left if draft.is_empty() => Some(Step::Set(-1)),
        Key::Up if typed => Some(Step::Move(-1)),
        Key::Down if typed => Some(Step::Move(1)),
        Key::Escape if draft.is_empty() => Some(Step::Fold(true)),
        _ => None,
    }
}

/// Whether a key decides the pending approval (y, a, n, Esc = deny) or the
/// pending plan (y). Only the keys the router would act on.
fn is_decision_key(key: Key, facts: &KeyFacts, draft: &str) -> bool {
    match key {
        Key::Escape => facts.approval_options.is_some(),
        Key::Char(c) => {
            let name = c.to_string();
            (facts
                .approval_options
                .is_some_and(|count| decision_keys(count).contains(&name.as_str()))
                && draft.is_empty())
                || (facts.plan_pending && draft.is_empty() && name == PLAN_KEY)
        }
        _ => false,
    }
}

/// The keys while the tool detail panel is open: Ctrl+T and Esc close it,
/// Up and Down move a row, PageUp and PageDown a page, Home and End jump.
/// Any other key is consumed.
fn route_tool_panel_key(key: Key, chord: bool) -> Routed {
    if chord {
        return match key {
            Key::Char('t') => Routed::Tools(ToolsStep::Toggle),
            _ => Routed::Ignored,
        };
    }
    match key {
        Key::Escape => Routed::Tools(ToolsStep::Close),
        Key::Up => Routed::Tools(ToolsStep::Move(-1)),
        Key::Down => Routed::Tools(ToolsStep::Move(1)),
        Key::PageUp => Routed::Tools(ToolsStep::Move(-(SCROLL_PAGE as isize))),
        Key::PageDown => Routed::Tools(ToolsStep::Move(SCROLL_PAGE as isize)),
        Key::Home => Routed::Tools(ToolsStep::Top),
        Key::End => Routed::Tools(ToolsStep::Bottom),
        _ => Routed::Ignored,
    }
}

/// The action a submitted composer line means. A slash command runs its
/// command; `!command` is a shell command (see [`shell_command`]); anything
/// else is a task.
pub fn submit_action(task: &str) -> UiAction {
    if task.starts_with('/') {
        return slash::run(task);
    }
    match parse_shell_input(task) {
        Some(input) => UiAction::Shell { command: input.command, private: input.private },
        None => UiAction::Send(task.to_string()),
    }
}

/// Esc, in precedence order: a pending approval is denied (its last option); a pending plan stays pending; open command suggestions
/// close; an open side conversation closes; a running turn is interrupted; an idle composer with text is
/// cleared; a scrolled-up transcript returns to the live tail; otherwise
/// nothing happens (staged image chips are never cleared by Esc).
fn escape_route(facts: &KeyFacts, draft: &str) -> Routed {
    if facts.listening {
        return Routed::Action(UiAction::Voice(Voice::Drop));
    }
    if let Some(count) = facts.approval_options {
        return match count {
            0 => Routed::Ignored,
            n => Routed::Decide(n - 1),
        };
    }
    if facts.plan_pending {
        return Routed::Ignored;
    }
    if facts.slash_len > 0 {
        return Routed::Nav(NavStep::SlashHide);
    }
    // Esc leaves the side conversation; the run beside it goes on.
    if facts.side && draft.is_empty() {
        return Routed::Action(UiAction::ShowSide(false));
    }
    if facts.running && !facts.side {
        return Routed::Action(UiAction::Interrupt);
    }
    if !draft.is_empty() {
        return Routed::ClearDraft;
    }
    // An idle, empty composer with the transcript scrolled up: back to the
    // live tail (old TUI: "esc live", lib.rs:3327-3329).
    if facts.scrolled_up {
        return Routed::Scroll(ScrollStep::Bottom);
    }
    Routed::Ignored
}

/// Alt+Enter: queue the composer text for the next run. An empty draft, or a
/// command (commands never queue), is consumed without effect.
fn queue_route(draft: &str) -> Routed {
    let text = draft.trim();
    if text.is_empty() || text.starts_with('/') {
        return Routed::Ignored;
    }
    Routed::Action(UiAction::Queue(text.to_string()))
}

/// Keys on the portal screens. The sign-in input is the page's own input, so
/// its keys (the token, Enter, paste) go to the composer; Esc backs out of
/// nothing there. The list types a filter, arrows move, Enter opens the
/// selected row and Esc clears the filter. Chords always reach the page.
fn route_portal_key(key: Key, chord: bool, facts: &KeyFacts) -> Routed {
    let composer = Routed::Composer;
    if chord {
        return composer;
    }
    if facts.screen == Screen::SignIn {
        return match key {
            Key::Escape => Routed::Ignored,
            _ => composer,
        };
    }
    match key {
        Key::Escape if facts.filter_active => Routed::Nav(NavStep::ClearFilter),
        Key::Escape => Routed::Ignored,
        Key::Enter => Routed::Nav(NavStep::OpenPortal(facts.selected_index)),
        Key::Up => Routed::Nav(NavStep::Move(-1)),
        Key::Down => Routed::Nav(NavStep::Move(1)),
        Key::Backspace => Routed::Nav(NavStep::FilterBack),
        Key::Char(c) => Routed::Nav(NavStep::Filter(c)),
        _ => Routed::Ignored,
    }
}

/// Keys on the screens above Chat. Help closes on Esc. Models filters by
/// typing and picks on Enter. Agent takes the steer text (the composer), and
/// `k` on an empty draft asks to kill a live agent. Sessions and Settings
/// have no composer: arrows move, Enter activates, Esc backs out, and on
/// Sessions the printable keys type the filter (`n`, `j`, `k` and `d` act
/// only while the filter is empty). A chord still passes.
fn route_screen_key(key: Key, chord: bool, facts: &KeyFacts, draft: &str) -> Routed {
    let composer = Routed::Composer;
    if chord {
        return composer;
    }
    match facts.screen {
        Screen::Help => {
            return match key {
                Key::Escape => Routed::Nav(NavStep::Back),
                Key::Tab | Key::Right => Routed::Nav(NavStep::HelpCycle(1)),
                Key::BackTab | Key::Left => Routed::Nav(NavStep::HelpCycle(-1)),
                Key::Up => Routed::Nav(NavStep::HelpScroll(-1)),
                Key::Down => Routed::Nav(NavStep::HelpScroll(1)),
                Key::PageUp => Routed::Nav(NavStep::HelpScroll(-(HELP_PAGE as isize))),
                Key::PageDown => Routed::Nav(NavStep::HelpScroll(HELP_PAGE as isize)),
                Key::Home => Routed::Nav(NavStep::HelpEdge(true)),
                Key::End => Routed::Nav(NavStep::HelpEdge(false)),
                _ => Routed::Ignored,
            };
        }
        Screen::Picker => {
            return match key {
                Key::Escape if facts.filter_active => Routed::Nav(NavStep::ClearFilter),
                Key::Escape => Routed::Nav(NavStep::Back),
                Key::Enter => Routed::Nav(NavStep::PickRow(facts.selected_index)),
                Key::Up => Routed::Nav(NavStep::Move(-1)),
                Key::Down => Routed::Nav(NavStep::Move(1)),
                Key::Backspace => Routed::Nav(NavStep::FilterBack),
                Key::Char(c) => Routed::Nav(NavStep::Filter(c)),
                _ => Routed::Ignored,
            };
        }
        // `d` removes the selected rule, allow or deny entry (after y).
        Screen::Settings if matches!(key, Key::Char('d')) && facts.removable => {
            return Routed::Nav(NavStep::AskSettingRemove(facts.selected_index));
        }
        Screen::Helpers => {
            return match key {
                Key::Escape => Routed::Nav(NavStep::Back),
                Key::Up => Routed::Nav(NavStep::Move(-1)),
                Key::Down => Routed::Nav(NavStep::Move(1)),
                Key::Enter => Routed::Nav(NavStep::OpenHelper),
                Key::Char('k') => Routed::Nav(NavStep::AskKill),
                _ => Routed::Ignored,
            };
        }
        Screen::Agent => {
            return match key {
                Key::Escape => Routed::Nav(NavStep::Back),
                // `o` on an ended agent opens its own session (its transcript).
                Key::Char('o') if !facts.agent_live => match facts.agent_transcript {
                    Some(id) => Routed::Nav(NavStep::Attach(id)),
                    None => Routed::Ignored,
                },
                Key::Left | Key::Right if draft.is_empty() => {
                    Routed::Nav(NavStep::HelperStep(if key == Key::Left { -1 } else { 1 }))
                }
                // An ended agent takes no steer and no kill: its keys are consumed.
                _ if !facts.agent_live => Routed::Ignored,
                Key::Char('k') if draft.is_empty() => Routed::Nav(NavStep::AskKill),
                Key::Enter | Key::Char(_) | Key::Backspace | Key::Other => composer,
                _ => Routed::Ignored,
            };
        }
        Screen::Models => {
            return match key {
                Key::Escape if facts.filter_active => Routed::Nav(NavStep::ClearFilter),
                Key::Escape => Routed::Nav(NavStep::Back),
                Key::Enter => match (&facts.selected_model, &facts.sign_in) {
                    (Some(model), _) => Routed::Nav(NavStep::PickModel(model.clone())),
                    (None, Some(provider)) => Routed::Nav(NavStep::AuthFor(provider.clone())),
                    (None, None) => Routed::Ignored,
                },
                Key::Up => Routed::Nav(NavStep::Move(-1)),
                Key::Down => Routed::Nav(NavStep::Move(1)),
                Key::Backspace => Routed::Nav(NavStep::FilterBack),
                // Shift+S saves the highlighted model as the default (the old
                // terminal's key). It does not type into the filter.
                Key::Char('S') => match &facts.save_default {
                    Some(action) => Routed::Action(action.clone()),
                    None => Routed::Ignored,
                },
                Key::Char(c) => Routed::Nav(NavStep::Filter(c)),
                _ => Routed::Ignored,
            };
        }
        Screen::Tasks => return route_tasks_key(key, facts),
        Screen::Diff => return route_diff_key(key, facts),
        Screen::Cloud => {
            // The masked token entry and the branch field have the DOM focus
            // and take their own keys (the composer passes them through).
            return match key {
                Key::Escape => Routed::Nav(NavStep::CloudEsc),
                _ => composer,
            };
        }
        Screen::CloudRepos => {
            return match key {
                Key::Escape if facts.filter_active => Routed::Nav(NavStep::ClearFilter),
                Key::Escape => Routed::Nav(NavStep::Back),
                Key::Enter => Routed::Nav(NavStep::PickRepo(facts.selected_index)),
                Key::Up => Routed::Nav(NavStep::Move(-1)),
                Key::Down => Routed::Nav(NavStep::Move(1)),
                Key::Backspace => Routed::Nav(NavStep::FilterBack),
                Key::Char(c) => Routed::Nav(NavStep::Filter(c)),
                _ => Routed::Ignored,
            };
        }
        Screen::Auth => {
            return match key {
                Key::Escape if facts.auth_keying => Routed::Nav(NavStep::AuthCancelKey),
                Key::Escape if facts.auth_waiting || facts.choices > 0 => {
                    Routed::Nav(NavStep::AuthHide)
                }
                Key::Escape => Routed::Nav(NavStep::Back),
                // The masked key input has the focus: its keys are its own.
                _ if facts.auth_keying => composer,
                // The host knows the code and the address (`Host::sign_in_key`).
                _ if facts.auth_waiting => Routed::Ignored,
                Key::Enter => Routed::Nav(NavStep::Activate),
                Key::Up => Routed::Nav(NavStep::Move(-1)),
                Key::Down => Routed::Nav(NavStep::Move(1)),
                Key::Char('d') => Routed::Nav(NavStep::AskAuthRemove(facts.selected_index)),
                Key::Char('k') => Routed::Nav(NavStep::KeyRow(facts.selected_index)),
                Key::Char('u') => Routed::Nav(NavStep::ReuseRow(facts.selected_index)),
                _ => Routed::Ignored,
            };
        }
        Screen::Chat | Screen::Sessions | Screen::Settings | Screen::SignIn | Screen::Portal => {}
    }
    let sessions = facts.screen == Screen::Sessions;
    // The masked value of a secret, on the settings screen, has the focus.
    if facts.auth_keying {
        return match key {
            Key::Escape => Routed::Nav(NavStep::AuthCancelKey),
            _ => composer,
        };
    }
    match key {
        Key::Escape if facts.filter_active => Routed::Nav(NavStep::ClearFilter),
        Key::Escape => Routed::Nav(NavStep::Back),
        Key::Enter if sessions => match facts.selected_session {
            Some(id) => Routed::Nav(NavStep::Attach(id)),
            None => Routed::Ignored,
        },
        Key::Enter => match &facts.enter_setting {
            // Navigation steps (a picker, Auth, Models) are applied by the host.
            Some(UiAction::Nav(step)) => Routed::Nav(step.clone()),
            Some(action) => Routed::Action(action.clone()),
            None => Routed::Ignored,
        },
        Key::Up => Routed::Nav(NavStep::Move(-1)),
        Key::Down => Routed::Nav(NavStep::Move(1)),
        Key::Backspace => Routed::Nav(NavStep::FilterBack),
        Key::Char('n') if sessions && !facts.filter_active => Routed::Nav(NavStep::NewSession),
        Key::Char('d') if sessions && !facts.filter_active => {
            Routed::Nav(NavStep::AskDelete(facts.selected_index))
        }
        Key::Char('p') if sessions && !facts.filter_active => {
            Routed::Nav(NavStep::TogglePin(facts.selected_index))
        }
        Key::Char('j') if sessions && !facts.filter_active => Routed::Nav(NavStep::Move(1)),
        Key::Char('k') if sessions && !facts.filter_active => Routed::Nav(NavStep::Move(-1)),
        Key::Char(c) if sessions => Routed::Nav(NavStep::Filter(c)),
        _ => Routed::Ignored,
    }
}

/// Keys on the tasks screen. An open form takes its own keys: Enter moves to
/// the next field (and submits on the last), Tab moves on, Backspace edits,
/// Esc closes it. Otherwise the list types a filter (Esc clears it first),
/// arrows move, and the letters act only while the filter is empty: `n` starts
/// a task, `a` an automation, `x` (or `d`) stops or removes the row, `m`
/// merges a task, and Enter attaches it.
fn route_tasks_key(key: Key, facts: &KeyFacts) -> Routed {
    use crate::nav::FormKind;
    if facts.form_open {
        return route_form_key(key);
    }
    let row = facts.selected_index;
    Routed::Nav(match key {
        Key::Escape if facts.filter_active => NavStep::ClearFilter,
        Key::Escape => NavStep::Back,
        Key::Up => NavStep::Move(-1),
        Key::Down => NavStep::Move(1),
        Key::Backspace => NavStep::FilterBack,
        Key::Enter => match facts.selected_task {
            Some(id) => NavStep::Attach(id),
            None => return Routed::Ignored,
        },
        Key::Char('n') if !facts.filter_active => NavStep::OpenForm(FormKind::Task),
        Key::Char('a') if !facts.filter_active => NavStep::OpenForm(FormKind::Automation),
        Key::Char('m') if !facts.filter_active => NavStep::AskMerge(row),
        Key::Char('x' | 'd') if !facts.filter_active => NavStep::AskStop(row),
        Key::Char(c) => NavStep::Filter(c),
        _ => return Routed::Ignored,
    })
}

/// The keys while an inline form is open.
fn route_form_key(key: Key) -> Routed {
    match key {
        Key::Escape => Routed::Nav(NavStep::FormCancel),
        Key::Enter => Routed::Nav(NavStep::FormEnter),
        Key::Tab => Routed::Nav(NavStep::FormNext),
        Key::Backspace => Routed::Nav(NavStep::FormBack),
        Key::Char(c) => Routed::Nav(NavStep::FormChar(c)),
        _ => Routed::Ignored,
    }
}

/// The diff screen: move by line, page or file, and keep notes.
fn route_diff_key(key: Key, facts: &KeyFacts) -> Routed {
    const PAGE: isize = SCROLL_PAGE as isize;
    /// More rows than a diff has.
    const EDGE: isize = 1 << 30;
    if facts.form_open {
        return route_form_key(key);
    }
    Routed::Nav(match key {
        Key::Escape | Key::Char('q') => NavStep::Back,
        Key::Up | Key::Char('k') => NavStep::Move(-1),
        Key::Down | Key::Char('j') => NavStep::Move(1),
        Key::PageUp => NavStep::Move(-PAGE),
        Key::PageDown | Key::Char(' ') => NavStep::Move(PAGE),
        Key::Home => NavStep::Move(-EDGE),
        Key::End => NavStep::Move(EDGE),
        Key::Char(']') | Key::Tab => NavStep::DiffFile(1),
        Key::Char('[') | Key::BackTab => NavStep::DiffFile(-1),
        Key::Enter | Key::Char('n') => NavStep::OpenForm(crate::nav::FormKind::DiffNote),
        Key::Char('d') => NavStep::DiffDelete,
        Key::Char('s') => NavStep::DiffSend,
        _ => return Routed::Ignored,
    })
}

/// The plan answer for `approve`. A revise carries the trimmed draft as its
/// note (None when empty).
fn plan_answer_for(approve: bool, draft: &str) -> UiAction {
    let note = draft.trim();
    let note = (!approve && !note.is_empty()).then(|| note.to_string());
    UiAction::DecidePlan { approve, note }
}

/// The action of a plan's answer; a revision still waits for its words.
pub(crate) fn plan_action(step: PlanStep) -> UiAction {
    match step {
        PlanStep::Approve(None) => UiAction::DecidePlan { approve: true, note: None },
        PlanStep::Approve(Some(mode)) => UiAction::ApprovePlanIn(mode),
        PlanStep::Revise => UiAction::DecidePlan { approve: false, note: None },
        PlanStep::Stop => UiAction::SetPhase(Phase::Build),
    }
}

/// The plan answer the user gave now (key or tap). A revise with a note
/// arms the composer clear for the next snapshot where the plan is resolved.
pub fn plan_answer(approve: bool) -> UiAction {
    let action = plan_answer_for(approve, &draft_text());
    arm_plan_clear(&action);
    action
}

pub(crate) fn arm_plan_clear(action: &UiAction) {
    if let UiAction::DecidePlan { note: Some(_), .. } = action {
        CLEAR_DRAFT.store(true, Ordering::SeqCst);
    }
}

/// The visual style of a transcript row kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Meta,
    /// Tool activity and sub-agent rows.
    Tool,
    /// Shell output lines (dim; the command header is `Bold`).
    Dim,
    /// A line of a fenced code block in assistant text (terminal).
    Code,
    /// A route warning (the shared `route_warning`): a model fell back
    /// after a sign-in failure.
    Warning,
    /// The user's prompt in the terminal: bold on a shaded band, so each
    /// turn starts at a line the eye can find.
    Prompt,
    /// Assistant text that came before tool calls in the same turn (the
    /// model narrating its work): dim and italic, so the final answer
    /// stands out.
    Narration,
    /// A removed line of a committed file change (terminal tool block).
    Removed,
    /// An added line of a committed file change (terminal tool block).
    Added,
    /// The web's welcome for a blank session: one row (the model's name),
    /// drawn as the empty state. The terminal keeps its banner lines.
    Welcome,
    /// A chart, a table or a form of an answer (web): the row's text is the
    /// widget itself, as JSON, which `ui_draw` draws. The terminal draws its
    /// own (`term::chart`).
    Drawn,
    /// A terminal welcome row with the mascot ([`crate::mascot`]) to its
    /// left: row `i` of the transcript draws icon row `i`, then its text.
    Mascot,
}

/// One visual line of the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub style: Style,
    pub text: String,
    /// Inline markdown runs (bold, italic, code) of a terminal assistant
    /// line; `text` is then their plain text. Empty: the line is drawn as
    /// `text` in its style.
    pub spans: Vec<crate::md::Span>,
}

impl Line {
    pub fn new(style: Style, text: impl Into<String>) -> Self {
        Self { style, text: text.into(), spans: Vec::new() }
    }
}

/// The most inline runs a terminal line draws as runs; the rest of the line
/// is one plain run in the last slot.
pub const MAX_SPANS: usize = 16;

/// The pending approval as the screen shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
    /// The request this prompt is for; every answer carries it.
    pub request_id: String,
    /// The decision of each option, in `labels` order.
    pub decisions: Vec<Decision>,
    pub tool: String,
    pub args_summary: String,
    pub labels: Vec<String>,
    /// The change itself as diff rows (`- ` / `+ `), for file-changing
    /// tools; empty otherwise. The terminal shows up to [`PREVIEW_SLOTS`].
    pub preview: Vec<String>,
    /// The line under the options: `type to deny and steer`, then
    /// `auto-denies in 42s` in the last minute before the server's approval
    /// deadline (`teumi_mobile_core::view::approval_deadline_note`).
    pub hint: String,
}

impl Approval {
    /// The action for option `index` of this prompt.
    pub fn decide(&self, index: usize) -> Option<UiAction> {
        let decision = *self.decisions.get(index)?;
        Some(UiAction::Decide { request_id: self.request_id.clone(), decision })
    }
}

/// The proposed plan as the screen shows it: its checkbox lines and the
/// labels of its answers ([`plan_answers`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanBlock {
    pub lines: Vec<String>,
    pub labels: Vec<String>,
    /// How it works now, which the answers go by.
    pub mode: Option<ApprovalModeWire>,
    /// The line under the options: how to revise with a note (the shared
    /// `teumi_mobile_core::view::PLAN_NOTE_HINT`).
    pub hint: String,
}

impl PlanBlock {
    /// What a tap on answer `i` does, the text in the message box included.
    pub(crate) fn picked(&self, i: usize) -> Option<UiAction> {
        Some(match plan_answers(self.mode).get(i)?.1 {
            PlanStep::Revise => plan_answer_for(false, &draft_text()),
            step => plan_action(step),
        })
    }
}

/// Everything the screen renders, derived 1:1 from one snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Model {
    pub connection: String,
    pub provider: String,
    pub running: String,
    /// Whether a turn is running (the Stop control shows then).
    pub is_running: bool,
    /// The core's full status line (model, tokens, cache, mode, phase, context).
    pub status_line: String,
    /// The status line's parts with their kinds (the terminal's segmented
    /// bar colours them). Empty: the bar shows `status_line` as one part.
    pub status_parts: Vec<teumi_mobile_core::view::StatusPart>,
    /// The line of the user's own command (`statusline` in `app.toml`).
    pub custom_status: String,
    pub lines: Vec<Line>,
    /// `lines` are the side conversation's (`/btw`), not the transcript.
    pub side: bool,
    pub streaming: String,
    pub approval: Option<Approval>,
    /// Messages held for the next run, front first (the queue chips).
    pub queued: Vec<String>,
    /// Steers accepted but not yet persisted as tasks (dim echoes).
    pub pending_steers: Vec<String>,
    /// The live todo list over the composer (the shared `todo_rows`).
    pub todo: Vec<String>,
    pub plan: Option<PlanBlock>,
    /// The index in `lines` of the newest committed tool summary (web): the
    /// row that toggles the tool detail panel once its turn has ended.
    pub summary_line: Option<usize>,
    /// The live turn summary (`⏺ 21 tools · glob ×9 …`), when tools ran.
    pub turn_summary: Option<String>,
    /// The live turn's tool rows, one per event, oldest first.
    pub tool_rows: Vec<String>,
    /// The live sub-agent rows (`⏵ [label] running · …`).
    pub swarm_rows: Vec<String>,
    /// The core's last note and last error, in that order.
    pub notes: Vec<String>,
    /// The core's last error, alone (web: an alert; `notes` holds it too).
    pub error: Option<String>,
    /// The live reasoning tail (the last two lines), when reasoning display
    /// is on; empty otherwise.
    pub reasoning: String,
    /// The short session id (the first eight characters), or empty.
    pub session: String,
    /// The tool detail rows (the live turn's, else the last group's) and
    /// their title, verbatim from the snapshot.
    pub tool_detail: Vec<String>,
    pub tool_title: String,
    /// The staged image chips (`[img name · size]`), above the composer.
    pub attachments: Vec<String>,
    /// The standing goal (`[goal: ...]`), empty when none is set.
    pub goal: String,
    /// The running spinner frame (empty when idle, so it stops).
    pub spinner: String,
    /// How long the current turn has run ("12s", "1m 05s"); empty when idle.
    pub elapsed: String,
    /// The header hint: the interrupt hint while running, else the rotating
    /// idle hint while the composer is empty (empty otherwise).
    pub hint: String,
}

impl Model {
    pub fn from_snapshot(s: &ViewModelSnapshot) -> Self {
        let model = Self::of_transcript(s);
        match (&s.agent_log, &s.side) {
            (Some(log), _) => model.with_helper(log),
            (None, Some(side)) => model.with_side(side),
            (None, None) => model,
        }
    }

    /// What the open sub-agent did, in place of the transcript.
    fn with_helper(self, log: &teumi_mobile_core::view::AgentLogView) -> Self {
        let mut lines = transcript_lines(&log.rows);
        let now = log.now.iter().map(teumi_view::tool_block_title);
        lines.extend(now.map(|row| Line::new(Style::Tool, row)));
        Self {
            lines,
            streaming: String::new(),
            reasoning: String::new(),
            todo: Vec::new(),
            turn_summary: None,
            pending_steers: Vec::new(),
            hint: String::new(),
            ..self
        }
    }

    /// The side conversation (`/btw`) in place of the transcript and of what
    /// the run beside it streams. What waits for an answer stays.
    fn with_side(self, side: &teumi_mobile_core::view::SideView) -> Self {
        let mut lines = transcript_lines(&side.rows);
        if !WEB_CONTROLS {
            lines = terminal_turns(lines, &side.rows);
        }
        if side.waiting {
            lines.push(Line::new(Style::Dim, SIDE_WAITING));
        }
        Self {
            lines,
            side: true,
            streaming: String::new(),
            reasoning: String::new(),
            todo: Vec::new(),
            turn_summary: None,
            swarm_rows: Vec::new(),
            pending_steers: Vec::new(),
            hint: String::new(),
            ..self
        }
    }

    fn of_transcript(s: &ViewModelSnapshot) -> Self {
        Self {
            side: false,
            attachments: staged_labels(),
            goal: teumi_mobile_core::view::goal_label(&s.goal),
            spinner: spinner_text(s.running, ANIM_TICK.load(Ordering::SeqCst)),
            elapsed: run_elapsed(s.running, Instant::now()),
            hint: hint_text(
                s.running,
                composer_text().is_empty(),
                ANIM_TICK.load(Ordering::SeqCst),
            ),
            connection: s.connection_label.clone(),
            // An empty one says that it is not known: the turn's model is not
            // in the catalog, or the router has yet to pick one.
            provider: if s.shown_provider.is_empty()
                && (s.running || s.model == MODEL_AUTO_NAME || s.provider_setup.is_some())
            {
                String::new()
            } else if s.shown_provider.is_empty() {
                s.provider.clone()
            } else {
                s.shown_provider.clone()
            },
            running: s.running_label.clone(),
            is_running: s.running,
            status_line: s.status_line.clone(),
            status_parts: s.status_parts.clone(),
            #[cfg(terminal)]
            custom_status: Some(crate::voice::line())
                .filter(|line| !line.is_empty())
                .unwrap_or_else(crate::statusline::line),
            #[cfg(not(terminal))]
            custom_status: String::new(),
            error: s.last_error.clone(),
            lines: if s.history.is_empty() && !s.running {
                // A blank idle session shows the welcome banner; the first
                // row (the task echo, a note) replaces it.
                let welcome = vec![RenderedRow {
                    lines: welcome_banner(s, crate::theme::first_run()),
                    entry: TranscriptEntry::Model {
                        model: s.model.clone(),
                        reason: "welcome".into(),
                    },
                }];
                if WEB_CONTROLS {
                    // The web draws the welcome as one empty state (its model
                    // name is the row's text); the terminal's banner lines stay.
                    vec![Line::new(Style::Welcome, s.model.clone())]
                } else if mascot_fits(&welcome[0].lines, term_cols()) {
                    crate::mascot::welcome_rows(&welcome[0].lines)
                        .into_iter()
                        .map(|text| Line::new(Style::Mascot, text))
                        .collect()
                } else {
                    transcript_lines(&welcome)
                }
            } else if WEB_CONTROLS {
                transcript_lines(&s.history)
            } else {
                terminal_turns(transcript_lines(&s.history), &s.history)
            },
            streaming: shown(&s.streaming_text),
            approval: s.pending_approval.as_ref().map(|p| {
                let preview =
                    teumi_mobile_core::view::approval_preview(&p.tool, &p.arguments, PREVIEW_SLOTS);
                // What a yes to the screen means takes the place of the
                // call, which has no name a person knows.
                let screen = p.tool == teumi_view::USE_SCREEN;
                Approval {
                    request_id: p.request_id.clone(),
                    decisions: p.options.iter().map(|o| o.decision).collect(),
                    tool: match screen {
                        true => teumi_mobile_core::ask::ask_title(&p.tool, &p.arguments),
                        false => p.tool.clone(),
                    },
                    args_summary: match screen {
                        true => preview.join(" "),
                        false => p.args_summary.clone(),
                    },
                    labels: p.options.iter().map(|o| o.label.clone()).collect(),
                    preview: if screen { Vec::new() } else { preview },
                    hint: approval_hint(p.deadline_ms, unix_ms_now()),
                }
            }),
            queued: s.queued.clone(),
            pending_steers: s.pending_steers.clone(),
            todo: s.todo_rows.clone(),
            plan: s.plan_pending.as_ref().map(|p| PlanBlock {
                lines: p.lines.clone(),
                labels: plan_answers(s.approval_mode).map(|(label, _)| label.into()).into(),
                mode: s.approval_mode,
                hint: teumi_mobile_core::view::PLAN_NOTE_HINT.to_string(),
            }),
            summary_line: if WEB_CONTROLS { last_summary_line(&s.history) } else { None },
            turn_summary: s.turn_summary_line.clone(),
            tool_rows: aged_rows(&TOOL_ROWS_SEEN, &s.tool_lines, s.running, Instant::now()),
            swarm_rows: aged_rows(&SWARM_ROWS_SEEN, &s.subagent_rows, s.running, Instant::now()),
            notes: s.last_note.iter().chain(s.last_error.iter()).cloned().collect(),
            reasoning: if s.show_reasoning {
                reasoning_tail(&shown(&s.streaming_reasoning), 2)
            } else {
                String::new()
            },
            tool_detail: s.tool_detail.iter().map(|row| shown(row)).collect(),
            tool_title: s.tool_detail_title.clone(),
            session: s
                .session_id
                .map(|id| id.to_string().chars().take(8).collect())
                .unwrap_or_default(),
        }
    }
}

/// The terminal's welcome rows: the shared banner, plus the first-run row
/// (where to set the look and find the keys) above its closing blank line
/// until a theme is saved.
fn welcome_banner(s: &ViewModelSnapshot, first_run: bool) -> Vec<String> {
    let folder = session_folder(s).map(|folder| {
        let dir = s.session_id.and_then(|id| s.sessions.iter().find(|m| m.id == id));
        match dir.and_then(|m| m.working_dir.as_deref()).and_then(git_branch) {
            Some(branch) => format!("{folder} on {branch}"),
            None => folder,
        }
    });
    let mut lines = teumi_mobile_core::view::welcome_lines_in(
        &s.model,
        env!("CARGO_PKG_VERSION"),
        folder.as_deref(),
    );
    if first_run {
        let at = lines.len().saturating_sub(1);
        lines.insert(at, format!("  {}", teumi_mobile_core::view::WELCOME_FIRST_RUN));
    }
    lines
}

/// Whether the terminal welcome draws the mascot: the terminal takes its
/// colors (no `NO_COLOR`) and is wide enough for the icon beside the
/// banner's widest row (an unknown width, 0, is too narrow).
fn mascot_fits(banner: &[String], cols: usize) -> bool {
    let widest = banner.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    crate::mascot::enabled() && cols >= crate::mascot::ICON_LEAD + widest
}

/// The git branch checked out in `dir` (or the nearest folder above it with
/// a `.git`), read from `.git/HEAD`; a worktree's `.git` file points at its
/// own HEAD. `None` outside a repository, on a detached HEAD, or for a folder
/// this machine cannot see (a remote session's path).
#[cfg(terminal)]
fn git_branch(dir: &str) -> Option<String> {
    let mut at = Some(std::path::Path::new(dir));
    while let Some(folder) = at {
        let dot_git = folder.join(".git");
        let head = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
            Some(folder.join(gitdir).join("HEAD"))
        } else {
            None
        };
        if let Some(head) = head {
            let text = std::fs::read_to_string(head).ok()?;
            let name = text.trim().strip_prefix("ref: refs/heads/")?;
            return (!name.is_empty()).then(|| name.to_string());
        }
        at = folder.parent();
    }
    None
}

#[cfg(not(terminal))]
fn git_branch(_dir: &str) -> Option<String> {
    None
}

/// The folder the current session runs in. An older server says it only in the
/// session list.
fn session_dir(s: &ViewModelSnapshot) -> Option<&str> {
    let id = s.session_id?;
    if s.folder.is_some() {
        return s.folder.as_deref();
    }
    s.sessions.iter().find(|m| m.id == id)?.working_dir.as_deref()
}

/// [`session_dir`] with the home directory as `~`.
fn session_folder(s: &ViewModelSnapshot) -> Option<String> {
    let dir = session_dir(s)?;
    let home = std::env::var("HOME").ok();
    Some(teumi_mobile_core::view::display_folder(dir, home.as_deref()))
}

/// The last `count` lines of `text` (the live reasoning tail).
fn reasoning_tail(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// The visual style of a transcript row kind.
pub fn style_of(entry: &TranscriptEntry) -> Style {
    match entry {
        TranscriptEntry::Task { .. } => Style::Bold,
        TranscriptEntry::ToolSummary { .. } | TranscriptEntry::Swarm { .. } => Style::Tool,
        // A shell row: the `$ command` line is prominent (see transcript_lines),
        // its output dim.
        TranscriptEntry::Shell { .. } => Style::Tool,
        TranscriptEntry::Model { model, reason }
            if teumi_mobile_core::view::route_warning(model, reason).is_some() =>
        {
            Style::Warning
        }
        TranscriptEntry::Model { .. }
        | TranscriptEntry::Note { .. }
        | TranscriptEntry::Steered
        | TranscriptEntry::Changes { .. }
        | TranscriptEntry::Usage { .. }
        | TranscriptEntry::Compaction { .. } => Style::Meta,
        // The harness talking to the model (self-check, verification
        // feedback): a dim note, never read as the assistant's text.
        TranscriptEntry::User { .. } => Style::Dim,
        TranscriptEntry::Assistant { .. }
        | TranscriptEntry::Plan { .. }
        | TranscriptEntry::GenerativeUi { .. }
        | TranscriptEntry::Review { .. } => Style::Plain,
    }
}

/// `text` as this target can draw it: the terminal takes it without tabs
/// and control characters ([`teumi_view::terminal_text`]), before it is
/// wrapped; the browser takes it as it is.
pub(crate) fn shown(text: &str) -> String {
    if WEB_CONTROLS {
        text.to_string()
    } else {
        teumi_view::terminal_text(text).into_owned()
    }
}

/// Splits each rendered row into its visual lines, keeping row order.
pub fn transcript_lines(history: &[RenderedRow]) -> Vec<Line> {
    history
        .iter()
        .flat_map(|row| {
            if let TranscriptEntry::GenerativeUi { ui } = &row.entry {
                if let Some(data) = serde_json::to_string(ui).ok().filter(|_| WEB_CONTROLS) {
                    return vec![Line::new(Style::Drawn, data)];
                }
            }
            let style = style_of(&row.entry);
            let shell = matches!(row.entry, TranscriptEntry::Shell { .. });
            let changes = match &row.entry {
                TranscriptEntry::Changes { files } => teumi_view::steps::closing_lines(files),
                _ => Vec::new(),
            };
            let line = |(index, text): (usize, &String)| {
                // Shell rows: the header line (`$ command`, with the shared
                // private mark) is bold, the output lines are dim.
                if let Some((kind, _)) = changes.get(index) {
                    let style = match kind {
                        DiffKind::Added => Style::Added,
                        DiffKind::Removed => Style::Removed,
                        DiffKind::File => Style::Plain,
                        _ => Style::Dim,
                    };
                    return Line::new(style, shown(text));
                }
                let style = match (shell, index) {
                    (true, 0) => Style::Bold,
                    (true, _) => Style::Dim,
                    _ => style,
                };
                Line::new(style, shown(text))
            };
            row.lines.iter().enumerate().map(line).collect()
        })
        .collect()
}

/// The terminal's mark before assistant text (Claude Code's `●`).
pub const ASSISTANT_MARK: &str = "\u{25cf} ";

/// Terminal presentation of turns: assistant text opens with
/// [`ASSISTANT_MARK`] (its later lines indented to match), and a blank line
/// comes before every task row after the first, so each exchange stands
/// apart. `lines` is `transcript_lines(history)`; the web draws its own
/// cards and prose instead.
pub fn terminal_turns(lines: Vec<Line>, history: &[RenderedRow]) -> Vec<Line> {
    terminal_turns_at(lines, history, term_cols())
}

/// The terminal's width in columns, as the host last reported it (0 until it
/// has): assistant text wraps to it, hanging under its mark.
static TERM_COLS: AtomicUsize = AtomicUsize::new(0);

/// Records the terminal width; true when it changed (the host then
/// republishes so the transcript wraps again).
pub fn set_term_cols(cols: usize) -> bool {
    TERM_COLS.swap(cols, Ordering::SeqCst) != cols
}

pub(crate) fn term_cols() -> usize {
    TERM_COLS.load(Ordering::SeqCst)
}

/// Columns the transcript leaves to the text after the two-column lead
/// (the `●` mark or its indent) and a one-column margin; `usize::MAX`
/// while the width is unknown.
fn text_width(cols: usize) -> usize {
    if cols == 0 {
        usize::MAX
    } else {
        cols.saturating_sub(ASSISTANT_MARK.chars().count() + 1).max(8)
    }
}

/// [`terminal_turns`] for a terminal `cols` wide (0: unknown, no wrapping).
pub fn terminal_turns_at(lines: Vec<Line>, history: &[RenderedRow], cols: usize) -> Vec<Line> {
    let width = text_width(cols);
    let mut out = Vec::with_capacity(lines.len() + history.len());
    let mut source = lines.into_iter();
    let newest_tools =
        history.iter().rposition(|row| matches!(row.entry, TranscriptEntry::ToolSummary { .. }));
    for (at, row) in history.iter().enumerate() {
        if let TranscriptEntry::ToolSummary { events, .. } = &row.entry {
            let summary: Vec<Line> = source.by_ref().take(row.lines.len()).collect();
            if events.is_empty() {
                out.extend(summary);
            } else {
                out.extend(tool_blocks(&summary, events, newest_tools == Some(at)));
            }
            continue;
        }
        let task = matches!(row.entry, TranscriptEntry::Task { .. });
        let assistant = matches!(row.entry, TranscriptEntry::Assistant { .. });
        if task && !out.is_empty() {
            out.push(Line::new(Style::Plain, " "));
        }
        let narration = assistant && tools_follow(&history[at + 1..]);
        for (index, line) in source.by_ref().take(row.lines.len()).enumerate() {
            if narration {
                let plain = [crate::md::Span::new(crate::md::SpanKind::Plain, line.text.as_str())];
                for (n, part) in crate::md::wrap_spans(&plain, width).into_iter().enumerate() {
                    let lead = if index == 0 && n == 0 { ASSISTANT_MARK } else { "  " };
                    let text: String = part.iter().map(|s| s.text.as_str()).collect();
                    out.push(Line::new(Style::Narration, format!("{lead}{text}")));
                }
            } else if assistant {
                out.extend(markdown_lines_width(&line.text, index == 0, width));
            } else if task {
                out.push(Line::new(Style::Prompt, line.text));
            } else {
                out.push(line);
            }
        }
    }
    out
}

/// Groups with more calls than this show their summary line, then blocks
/// for the failed calls and the last [`TOOL_BLOCKS_TAIL`] only.
pub const TOOL_BLOCKS_MAX: usize = 8;

/// How many of a large group's last calls get a block.
pub const TOOL_BLOCKS_TAIL: usize = 3;

/// How many output lines a block shows folded.
pub const TOOL_PREVIEW_LINES: usize = 3;

/// A committed tool group as titled blocks (terminal): each call's title
/// row ([`teumi_view::tool_block_title`]: mark, tool, what it acted on,
/// a nonzero exit code, the time), then its folded output in dim lines.
/// A bash call or a failed one previews its first lines; any other call
/// shows its one line of result or how many lines it returned. A large
/// group keeps its summary line and shows blocks for the failures and the
/// last few calls. `newest` adds the key that opens the full output.
pub fn tool_blocks(summary: &[Line], events: &[teumi_view::ToolEvent], newest: bool) -> Vec<Line> {
    let failed = |e: &teumi_view::ToolEvent| e.is_error || e.exit.is_some_and(|code| code != 0);
    let mut out = Vec::new();
    let shown: Vec<usize> = if events.len() > TOOL_BLOCKS_MAX {
        out.extend(summary.iter().cloned());
        let tail = events.len() - TOOL_BLOCKS_TAIL;
        (0..events.len()).filter(|&i| i >= tail || failed(&events[i])).collect()
    } else {
        (0..events.len()).collect()
    };
    let last = events.len() - 1;
    for index in shown {
        let event = &events[index];
        out.push(Line::new(Style::Tool, teumi_view::tool_block_title(event)));
        // What an edit or write changed: a folded diff under its title.
        for row in &event.changes {
            let style = match row.get(..2) {
                Some("- ") => Style::Removed,
                Some("+ ") => Style::Added,
                _ => Style::Dim,
            };
            out.push(Line::new(style, format!("    {row}")));
        }
        let preview = (event.name == "bash" || failed(event))
            && (events.len() <= TOOL_BLOCKS_MAX || failed(event) || index == last);
        let total = event.output_lines as usize;
        if preview && !event.output.is_empty() {
            let shown_lines = event.output.len().min(TOOL_PREVIEW_LINES);
            for (n, text) in event.output.iter().take(shown_lines).enumerate() {
                let lead = if n == 0 { "  \u{23bf} " } else { "    " };
                out.push(Line::new(Style::Dim, format!("{lead}{text}")));
            }
            let hidden = total.saturating_sub(shown_lines);
            if hidden > 0 {
                let key = if newest { " \u{b7} ctrl+t to open" } else { "" };
                out.push(Line::new(Style::Dim, format!("    \u{2026} {hidden} more lines{key}")));
            }
        } else if !preview && total == 1 && event.changes.is_empty() {
            let only = event.output.first().map(String::as_str).unwrap_or_default();
            out.push(Line::new(Style::Dim, format!("  \u{23bf} {only}")));
        } else if !preview && total > 1 && event.changes.is_empty() {
            out.push(Line::new(Style::Dim, format!("  \u{23bf} {total} lines")));
        }
    }
    out
}

/// Whether tool activity follows in the same turn (before the next task):
/// the assistant text before it is narration, not the turn's answer.
fn tools_follow(rest: &[RenderedRow]) -> bool {
    rest.iter().take_while(|row| !matches!(row.entry, TranscriptEntry::Task { .. })).any(|row| {
        matches!(
            row.entry,
            TranscriptEntry::ToolSummary { .. }
                | TranscriptEntry::Shell { .. }
                | TranscriptEntry::Swarm { .. }
        )
    })
}

/// Committed assistant text as terminal lines, its markdown rendered
/// ([`crate::md`]): headings bold in the primary colour, code lines in the
/// info colour, rules dim, and body lines as inline runs. The first line
/// opens with [`ASSISTANT_MARK`] when `marked`; every other line is indented
/// under it.
pub fn markdown_lines(text: &str, marked: bool) -> Vec<Line> {
    markdown_lines_width(text, marked, usize::MAX)
}

/// [`markdown_lines`] with the text wrapped to `width` columns after the
/// two-column lead (list items and quotes hang under their text).
pub fn markdown_lines_width(text: &str, marked: bool, width: usize) -> Vec<Line> {
    use crate::md::{LineKind, Span, SpanKind};
    let rendered = crate::md::render_width(text, width);
    let rendered = if rendered.is_empty() {
        vec![crate::md::MdLine::new(LineKind::Body, Vec::new())]
    } else {
        rendered
    };
    rendered
        .into_iter()
        .enumerate()
        .map(|(index, md)| {
            let lead = if index == 0 && marked { ASSISTANT_MARK } else { "  " };
            let plain = md.text();
            match md.kind {
                LineKind::Heading => Line::new(Style::Bold, format!("{lead}{plain}")),
                LineKind::Rule => Line::new(Style::Dim, format!("{lead}{plain}")),
                LineKind::Code => Line::new(Style::Code, format!("{lead}{plain}")),
                LineKind::Body => {
                    let mut spans = vec![Span::new(SpanKind::Plain, lead)];
                    spans.extend(md.spans);
                    if spans.len() > MAX_SPANS {
                        let rest: String =
                            spans[MAX_SPANS - 1..].iter().map(|s| s.text.as_str()).collect();
                        spans.truncate(MAX_SPANS - 1);
                        spans.push(Span::new(SpanKind::Plain, rest));
                    }
                    let text = spans.iter().map(|s| s.text.as_str()).collect();
                    if spans.iter().all(|s| s.kind == SpanKind::Plain) {
                        Line::new(Style::Plain, text)
                    } else {
                        Line { style: Style::Plain, text, spans }
                    }
                }
            }
        })
        .collect()
}

/// Assistant text as the terminal shows it: [`ASSISTANT_MARK`] first, later
/// lines indented under the text (the live stream uses it too, so the text
/// does not shift when the turn commits).
pub fn assistant_marked(text: &str) -> String {
    format!("{ASSISTANT_MARK}{}", text.replace('\n', "\n  "))
}

/// How long a note stays in the status area: the old terminal's toast
/// (`TOAST_TICKS` = 40 ticks at its 50 ms poll, crates/modron-tui/src/lib.rs).
/// An error is not a note: see [`error_expired`].
pub const NOTE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long one with a link stays, or with a sign-in to start: long enough to
/// open, copy or type it.
pub const LINK_NOTE_TTL: std::time::Duration = std::time::Duration::from_secs(20);

/// Whether a note that appeared at `since` has expired by `now`.
pub fn note_expired(text: &str, since: Instant, now: Instant) -> bool {
    // How a loop ended is for someone who was away.
    if text.starts_with(teumi_view::LOOP_DONE) || text.starts_with(teumi_view::LOOP_ENDED) {
        return false;
    }
    let ttl = if text.contains("https://") || text.contains("/mcp login") {
        LINK_NOTE_TTL
    } else {
        // A long note takes longer to read.
        NOTE_TTL + std::time::Duration::from_millis(50) * text.len().saturating_sub(40) as u32
    };
    now >= since + ttl
}

/// How much longer than a note an error stays, at the least.
pub const ERROR_EXTRA: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether an error that appeared at `since` may go by `now`, once the user
/// has gone on (typed, clicked or sent something). It never goes before that:
/// they may have been away.
pub fn error_expired(text: &str, since: Instant, now: Instant) -> bool {
    note_expired(text, since + ERROR_EXTRA, now)
}

/// The snapshot the view shows: the session's first `cleared` transcript
/// rows are dropped (`/clear`), and an expired note is removed. Errors are never
/// touched.
pub fn shown_copy(raw: &ViewModelSnapshot, cleared: u64, note_gone: bool) -> ViewModelSnapshot {
    let mut shown = raw.clone();
    // `cleared` counts session rows; the core has already dropped the first
    // `history_dropped` of them from the front of `history` (its cap).
    let hidden = cleared.saturating_sub(raw.history_dropped);
    let floor = usize::try_from(hidden).unwrap_or(usize::MAX).min(shown.history.len());
    shown.history.drain(..floor);
    if note_gone {
        shown.last_note = None;
    }
    shown
}

/// Clipboard text for the composer (Ctrl+V with no image): the driver reads
/// the clipboard and offers the text here; the host appends it on its next
/// pass (see `Host::try_action`). A rewind offers the message it went back
/// before the same way.
static OFFERED_TEXT: Mutex<Option<String>> = Mutex::new(None);

pub fn offer_text(text: String) {
    if let Ok(mut slot) = OFFERED_TEXT.lock() {
        *slot = Some(text);
    }
}

/// Dictated words for the composer, apart from what stands there.
pub fn offer_words(words: &str) {
    let apart = draft_text().ends_with(|c: char| !c.is_whitespace());
    offer_text(format!("{}{words}", if apart { " " } else { "" }));
}

fn take_offered_text() -> Option<String> {
    OFFERED_TEXT.lock().ok().and_then(|mut slot| slot.take())
}

/// The view's end of the link, handed to `App` through `CLIENT`.
pub struct Client {
    pub snapshots: UnboundedReceiver<ViewModelSnapshot>,
    pub actions: UnboundedSender<UiAction>,
    /// The navigation state the view renders; sent whenever it changes.
    pub nav: UnboundedReceiver<NavView>,
}

/// The host's end of the link: pushes snapshots, takes actions, and routes
/// the keys that the view must not see. It owns the screen stack and the
/// sessions and settings state, because the keys that drive them are routed
/// here.
pub struct Host {
    snapshots: UnboundedSender<ViewModelSnapshot>,
    actions: UnboundedReceiver<UiAction>,
    loopback: UnboundedSender<UiAction>,
    navs: UnboundedSender<NavView>,
    /// Option count of the pending approval, when one is pending.
    pending: Option<usize>,
    /// The approval the user just answered: its request id and the snapshot's
    /// `last_error` at that moment. The strip stays hidden (and its keys
    /// dead) until the core drops the request, a different request shows, or
    /// a new error arrives (the server refused the answer and the core put
    /// the request back).
    answered: Option<(String, Option<String>)>,
    /// Whether a proposed plan waits for a decision.
    /// The forms read last (their hash) and what the user said to them.
    asked: Option<(u64, Option<Questions>)>,
    plan_pending: bool,
    /// Messages held for the next run (the queue chips).
    queued: usize,
    /// Whether a turn is running (Esc interrupts it).
    running: bool,
    /// Whether the side conversation is open (Esc closes it).
    side: bool,
    /// Rows the snapshot held at the last push (new output while scrolled).
    seen_rows: usize,
    nav: Nav,
    /// The owner portal's actions, taken by the web host (`take_portal`).
    portal: VecDeque<UiAction>,
    /// "sessions" leads back to the portal's list (see [`UiAction::Home`]).
    home: bool,
    /// The owner's vault answered here (web): key entry and removal go to it.
    vault_on: bool,
    /// Rows of the tool detail the snapshot held at the last push.
    tool_len: usize,
    /// The latest snapshot as the driver sent it; the shown copy is derived
    /// from it (see [`shown_copy`]).
    raw: Option<ViewModelSnapshot>,
    /// Transcript rows `/clear` hid: a count from the start of the session
    /// (`history_dropped` plus the rows held then), so it keeps its place
    /// when the core's history cap drains old rows.
    clear_floor: u64,
    /// The session the floor belongs to (a change resets it).
    view_session: Option<Uuid>,
    /// The last note's text, when it appeared, and whether it has expired.
    note_text: Option<String>,
    note_seq: u64,
    note_since: Instant,
    note_gone: bool,
    /// The error on screen in the server's words, when it appeared, and
    /// whether the user has gone on since.
    error_text: Option<String>,
    error_since: Instant,
    error_read: bool,
    /// A local note (`/context`) and when it was shown; it wins the note slot
    /// for [`NOTE_TTL`] and then expires like the core's notes.
    local_note: Option<(String, Instant)>,
    /// The tool detail panel's first visible row, while it is open (web).
    tool_panel: Option<usize>,
    #[cfg(terminal)]
    term: Terminal,
}

/// What only the terminal's screen needs of the host.
#[cfg(terminal)]
#[derive(Default)]
struct Terminal {
    /// The snapshot as shown (see [`Host::presented`]).
    shown: Arc<ViewModelSnapshot>,
    /// Changes when the committed conversation does.
    rev: u64,
    /// The composer text of the navigation that was applied last.
    applied: u64,
    /// The question on screen, since when, and the chosen answer.
    question: Option<(String, Question)>,
    asked: Option<Instant>,
    choice: usize,
    /// The error the last turn ended with.
    failed: Option<String>,
    /// The turn the user stopped, by the messages before its end, and how
    /// long it ran.
    stopped: Option<(usize, String)>,
    /// The same for the last turn that ended by itself, when it took a while.
    took: Option<(usize, String)>,
    /// The folder of the session, as text and as a path.
    place: (Option<String>, String),
    /// The folder the app was started for.
    home: Option<String>,
    placed: Option<Instant>,
    /// What the terminal is told about the work.
    watch: report::Watch,
    /// The work as steps, and what of it is open.
    desk: crate::term::work::Desk,
}

/// Creates the two ends of the link. Also resets the composer mirror, so a
/// new view starts from an empty draft.
pub fn link() -> (Host, Client) {
    set_draft("");
    #[cfg(terminal)]
    {
        editor::drop_secret();
        crate::term::reset();
    }
    CLEAR_DRAFT.store(false, Ordering::SeqCst);
    if let Ok(mut history) = HISTORY.lock() {
        history.clear();
    }
    set_history_pos(None);
    set_scroll_offset(0);
    track_prompt(None, Instant::now());
    QUIT.store(false, Ordering::SeqCst);
    RESTART.store(false, Ordering::SeqCst);
    NEW_BELOW.store(false, Ordering::SeqCst);
    LINE_TOTAL.store(0, Ordering::SeqCst);
    let (snap_tx, snap_rx) = unbounded_channel();
    let (act_tx, act_rx) = unbounded_channel();
    let (nav_tx, nav_rx) = unbounded_channel();
    (
        Host {
            snapshots: snap_tx,
            actions: act_rx,
            loopback: act_tx.clone(),
            navs: nav_tx,
            pending: None,
            plan_pending: false,
            asked: None,
            queued: 0,
            running: false,
            side: false,
            seen_rows: 0,
            nav: if WEB_CONTROLS { Nav::default() } else { Nav::for_terminal() },
            portal: VecDeque::new(),
            home: false,
            vault_on: false,
            tool_len: 0,
            tool_panel: None,
            raw: None,
            clear_floor: 0,
            view_session: None,
            note_text: None,
            note_seq: 0,
            note_since: Instant::now(),
            note_gone: false,
            error_text: None,
            error_since: Instant::now(),
            error_read: false,
            answered: None,
            local_note: None,
            #[cfg(terminal)]
            term: Terminal::default(),
        },
        Client { snapshots: snap_rx, actions: act_tx, nav: nav_rx },
    )
}

impl Host {
    /// Sends a snapshot to the view and records what the key routing needs:
    /// whether an approval or a plan waits, and the sessions and settings.
    pub fn push(&mut self, snapshot: &ViewModelSnapshot) {
        self.push_at(snapshot, Instant::now());
    }

    /// [`Host::push`] at the injected time `now` (starts the prompt's
    /// type-ahead window when the prompt is new).
    pub fn push_at(&mut self, snapshot: &ViewModelSnapshot, now: Instant) {
        track_prompt(prompt_key(snapshot), now);
        self.settle_answered(snapshot);
        self.pending = self.shown_approval(snapshot).map(|p| p.options.len());
        self.plan_pending = snapshot.plan_pending.is_some();
        self.queued = snapshot.queued.len();
        self.running = snapshot.running;
        if self.side != snapshot.side.is_some() {
            self.side = !self.side;
            // The other text opens at its newest row.
            self.scroll(ScrollStep::Bottom);
        }
        self.tool_len = snapshot.tool_detail.len();
        if self.tool_len == 0 {
            self.tool_panel = None;
        }
        // A shorter list (the next turn's first tools replace the last
        // group) must not leave the panel's top row past its end.
        let last = self.tool_len.saturating_sub(TOOL_PANEL_SLOTS);
        self.tool_panel = self.tool_panel.map(|top| top.min(last));
        let rows = snapshot.history.len();
        if rows > self.seen_rows && scroll_offset() > 0 {
            NEW_BELOW.store(true, Ordering::SeqCst);
        }
        self.seen_rows = rows;
        self.bookkeeping(snapshot);
        #[cfg(terminal)]
        {
            self.turn_news(snapshot);
            self.watch_turn(snapshot, now);
        }
        self.raw = Some(snapshot.clone());
        #[cfg(terminal)]
        crate::files::set_root(session_dir(snapshot));
        slash::set_project_commands(&snapshot.project_commands);
        let shown = self.presented(snapshot);
        self.nav.observe(&shown);
        let waiting = self.nav.switch_when_listed();
        for action in self.nav.first_run(&shown).into_iter().chain(waiting) {
            self.act(action);
        }
        self.present(shown);
        self.notify();
    }

    /// Resets the `/clear` floor when the session changes or the connection
    /// is not up (a reconnect shows the rows again), and restarts the note's
    /// clock when its text changes.
    fn bookkeeping(&mut self, raw: &ViewModelSnapshot) {
        if raw.session_id != self.view_session
            || !matches!(raw.connection, teumi_mobile_core::ConnectionState::Connected)
        {
            self.clear_floor = 0;
        }
        if raw.session_id != self.view_session && scroll_offset() > 0 {
            // Another session's transcript opens at its newest row.
            self.scroll(ScrollStep::Bottom);
        }
        self.view_session = raw.session_id;
        if raw.last_note != self.note_text || raw.note_seq != self.note_seq {
            self.note_text = raw.last_note.clone();
            self.note_seq = raw.note_seq;
            self.note_since = Instant::now();
            self.note_gone = false;
        }
        let error = raw.raw_error.as_ref().or(raw.last_error.as_ref());
        if error != self.error_text.as_ref() {
            self.error_text = error.cloned();
            self.error_since = Instant::now();
            self.error_read = false;
        }
    }

    fn presented(&self, raw: &ViewModelSnapshot) -> ViewModelSnapshot {
        let mut shown = shown_copy(raw, self.clear_floor, self.note_gone);
        if self.shown_approval(raw).is_none() {
            shown.pending_approval = None;
        }
        if let Some((text, _)) = &self.local_note {
            shown.last_note = Some(text.clone());
        }
        if self.nav.open_helper().is_none() {
            shown.agent_log = None;
        }
        shown
    }

    /// The approval the strip shows for `raw`: the front one, unless the user
    /// already answered that very request.
    fn shown_approval<'a>(
        &self,
        raw: &'a ViewModelSnapshot,
    ) -> Option<&'a teumi_mobile_core::PendingApprovalView> {
        let pending = raw.pending_approval.as_ref()?;
        match &self.answered {
            Some((id, _)) if *id == pending.request_id => None,
            _ => Some(pending),
        }
    }

    /// Forgets the answered request once the core has moved on (it is gone
    /// from the snapshot) or the server refused the answer (a new error).
    fn settle_answered(&mut self, raw: &ViewModelSnapshot) {
        let Some((id, error)) = &self.answered else {
            return;
        };
        let still_there = raw.pending_approval.as_ref().is_some_and(|p| p.request_id == *id);
        if !still_there || raw.last_error != *error {
            self.answered = None;
        }
    }

    /// Hides the front approval the moment its answer is sent: the strip
    /// must not linger (nor take a second key) while the server catches up.
    fn answer_approval(&mut self, request_id: &str) {
        let Some(raw) = self.raw.as_ref() else {
            return;
        };
        let Some(front) = raw.pending_approval.as_ref().filter(|p| p.request_id == request_id)
        else {
            return;
        };
        self.answered = Some((front.request_id.clone(), raw.last_error.clone()));
        self.pending = None;
        #[cfg(terminal)]
        self.term.watch.answered();
        self.republish();
    }

    /// Sends the latest snapshot again (the note expired, or `/clear` ran).
    /// One animation step at the injected time `now`. A step is due every
    /// [`ANIM_PERIOD`]. It advances the spinner while a turn runs and the
    /// idle hint while the composer is empty, and republishes only when the
    /// header changes (including the hint clearing once the user types).
    /// Returns whether it republished.
    pub fn tick(&mut self, now: Instant) -> bool {
        // The Tasks screen re-asks for its statuses every few seconds (the
        // request goes to the driver through the host's own loopback).
        if self.nav.task_refresh_due(now) {
            let _ = self.loopback.send(UiAction::RefreshTaskStatuses);
            if let Some(job) = self.nav.selected_job() {
                let _ = self.loopback.send(UiAction::JobOutput(job));
            }
        }
        if let Some(agent) = self.nav.helper_due(now) {
            let _ = self.loopback.send(UiAction::ReadHelper(agent));
        }
        {
            let mut next = ANIM_NEXT.lock().unwrap_or_else(|e| e.into_inner());
            match *next {
                None => {
                    *next = Some(now + ANIM_PERIOD);
                    return false;
                }
                Some(due) if now < due => return false,
                Some(_) => *next = Some(now + ANIM_PERIOD),
            }
        }
        let typing = !composer_text().is_empty();
        let animating = self.running || self.nav.helpers_at_work() || !typing;
        if !animating && !HINT_SHOWN.load(Ordering::SeqCst) {
            return false;
        }
        if animating {
            ANIM_TICK.fetch_add(1, Ordering::SeqCst);
        }
        HINT_SHOWN.store(!self.running && !typing, Ordering::SeqCst);
        if WEB_CONTROLS {
            self.republish();
        } else {
            self.notify();
        }
        true
    }

    /// [`Host::tick`] on the app clock (the terminal loop and the web frame).
    pub fn tick_now(&mut self) -> bool {
        if REDRAW.swap(false, Ordering::SeqCst) {
            self.republish();
            return true;
        }
        self.tick(Instant::now())
    }

    /// The terminal is `cols` wide: the transcript wraps to it. Republishes
    /// when the width changed; true when it did.
    pub fn resized(&mut self, cols: usize) -> bool {
        let changed = set_term_cols(cols);
        if changed {
            self.republish();
        }
        changed
    }

    fn republish(&mut self) {
        let Some(raw) = self.raw.clone() else {
            return;
        };
        slash::set_project_commands(&raw.project_commands);
        let shown = self.presented(&raw);
        self.nav.observe(&shown);
        self.present(shown);
        self.notify();
    }

    /// Gives the snapshot to the view.
    /// What the last answer asks with a form, when the user can answer now:
    /// open, or put away.
    fn questions(&self) -> Option<&Questions> {
        let free = !self.running && !self.side && self.pending.is_none() && self.queued == 0;
        self.asked.as_ref().and_then(|(_, questions)| questions.as_ref()).filter(|_| free)
    }

    /// Whether a form is up and waits to be filled in.
    fn asking(&self) -> bool {
        self.questions().is_some_and(|questions| !questions.folded)
    }

    /// Reads the questions of the last answer in `shown`, once per answer:
    /// what the user already said stays while snapshots come.
    fn see_questions(&mut self, shown: &ViewModelSnapshot) {
        if shown.running {
            return;
        }
        // The forms of the last answer: what came before a step or a message
        // of the user is settled.
        let mut turns = 0;
        let mut forms = Vec::new();
        for row in &shown.history {
            match &row.entry {
                TranscriptEntry::Task { .. } | TranscriptEntry::User { .. } => {
                    turns += 1;
                    forms.clear();
                }
                TranscriptEntry::ToolSummary { .. } => forms.clear(),
                TranscriptEntry::GenerativeUi { ui: ui @ GenUi::Form { .. } } => forms.push(ui),
                _ => {}
            }
        }
        // An answer that broke off may lack the rest of them.
        if forms.is_empty() || shown.turn_finished == Some(false) {
            self.asked = None;
            return;
        }
        let mut hasher = DefaultHasher::new();
        (shown.session_id, turns, format!("{forms:?}")).hash(&mut hasher);
        let key = hasher.finish();
        if self.asked.as_ref().is_some_and(|(seen, _)| *seen == key) {
            return;
        }
        let mut questions = Questions::of(forms);
        // Something is being typed already: it is not meant as an answer.
        if let Some(questions) = questions.as_mut().filter(|_| !draft_text().trim().is_empty()) {
            questions.folded = true;
        }
        self.asked = Some((key, questions));
    }

    /// A step on the form; the last one sends the answers as a message.
    fn answer_step(&mut self, step: Step) {
        let Some((_, slot)) = self.asked.as_mut() else { return };
        let Some(questions) = slot else { return };
        #[cfg(terminal)]
        let before = questions.at();
        // The words in the open field are its answer when the user leaves it.
        #[cfg(terminal)]
        if matches!(step, Step::Move(_) | Step::Set(_) | Step::At(_) | Step::Send) {
            let typed = editor::with(|e| e.full());
            if !typed.trim().is_empty() && questions.current().is_some() {
                questions.step(Step::Put(before, typed));
                if questions.is_wrong() {
                    self.notify();
                    return;
                }
            }
        }
        let folds = matches!(step, Step::Fold(_));
        let message = questions.step(step);
        #[cfg(terminal)]
        if !questions.is_wrong() && (!folds || !questions.folded) {
            // The field shows what was typed in it before.
            let at = questions.at();
            let own = questions.said(at).filter(|_| questions.options(at).is_empty());
            set_draft(own.unwrap_or_default());
        }
        #[cfg(not(terminal))]
        let _ = folds;
        let Some(message) = message else {
            self.notify();
            return;
        };
        *slot = None;
        #[cfg(terminal)]
        set_draft("");
        // Up brings them back, should the message not arrive.
        record_sent(&message);
        self.scroll(ScrollStep::Bottom);
        self.act(match self.plan_pending {
            // The plan was made without them: they change it.
            true => plan_answer_for(false, &message),
            false => UiAction::Send(message),
        });
        self.notify();
    }

    fn present(&mut self, shown: ViewModelSnapshot) {
        self.see_questions(&shown);
        #[cfg(terminal)]
        {
            // The terminal draws from the scene (`Host::notify`); its view
            // has let go of this end.
            if self.snapshots.is_closed() {
                self.term.show(shown);
                return;
            }
            self.term.show(shown.clone());
        }
        let _ = self.snapshots.send(shown);
    }

    /// The user did something: an error on screen by now has been seen.
    fn went_on(&mut self) {
        self.error_read = self.error_text.is_some();
    }

    /// An error leaves once the user has gone on and has had the time to read
    /// it, unless it is still the case. The core forgets it, so the same one
    /// shows again when it happens again.
    fn expire_error(&mut self, now: Instant) {
        let holds = self.raw.as_ref().is_some_and(|raw| raw.error_holds);
        if !self.error_read || holds {
            return;
        }
        if let Some(text) =
            self.error_text.as_ref().filter(|text| error_expired(text, self.error_since, now))
        {
            let _ = self.loopback.send(UiAction::DismissError(text.clone()));
            self.error_read = false;
        }
    }

    /// Expires the last note after [`NOTE_TTL`].
    fn expire_note(&mut self) {
        let gone = |text: &str, since| note_expired(text, since, Instant::now());
        if self.local_note.as_ref().is_some_and(|(text, since)| gone(text, *since)) {
            self.local_note = None;
            self.republish();
        }
        if self.note_gone
            || !self.note_text.as_ref().is_some_and(|text| gone(text, self.note_since))
        {
            return;
        }
        self.note_gone = true;
        self.republish();
    }

    /// Esc on an idle composer: the text goes and history browsing resets.
    /// The composer empties the way a queued message's does (`nav.set_text`).
    fn clear_draft(&mut self) {
        set_draft("");
        set_history_pos(None);
        self.nav.set_text("");
        self.notify();
    }

    /// `/context`: the gauge and token numbers from the last snapshot, shown
    /// as a local note for [`NOTE_TTL`].
    fn context_note(&mut self) {
        let text = match self.raw.as_ref() {
            Some(raw) => teumi_mobile_core::view::context_note(
                &raw.context_label,
                raw.cumulative_tokens,
                raw.session_cache_pct,
                &raw.compaction_note,
            ),
            None => teumi_mobile_core::view::context_note("", 0, None, ""),
        };
        self.local_note = Some((text, Instant::now()));
        self.republish();
    }

    /// `/restart`: quits with the restart flag set, or says what it would stop.
    fn restart(&mut self, now: bool) {
        let jobs = self
            .raw
            .as_ref()
            .map_or(0, |raw| raw.job_rows.iter().filter(|job| job.running).count());
        match restart_blocked(OWNS_SERVER.load(Ordering::SeqCst), self.running, jobs, now) {
            Some(why) => self.note(&why),
            None => {
                RESTART.store(true, Ordering::SeqCst);
                QUIT.store(true, Ordering::SeqCst);
            }
        }
    }

    /// The session as it stands, for what is not the screen.
    pub fn snapshot(&self) -> Option<&ViewModelSnapshot> {
        self.raw.as_ref()
    }

    /// The settings changed in this session (see `ViewModelSnapshot`).
    pub fn config_changes(&self) -> Vec<teumi_protocol::ConfigPatch> {
        self.raw.as_ref().map(|raw| raw.config_changes.clone()).unwrap_or_default()
    }

    /// `/clear`: hides the rows on screen now.
    fn clear_view(&mut self) {
        self.clear_floor =
            self.raw.as_ref().map_or(0, |raw| raw.history_dropped + raw.history.len() as u64);
        self.republish();
    }

    /// The next action for the driver, if any. Navigation steps (from taps)
    /// are applied here and never returned.
    pub fn try_action(&mut self) -> Option<UiAction> {
        // Ctrl+V with clipboard text: the text joins the composer.
        if let Some(text) = take_offered_text() {
            #[cfg(terminal)]
            editor::with(|e| e.paste(&text));
            #[cfg(not(terminal))]
            self.nav.set_text(&format!("{}{text}", draft_text()));
            self.notify();
        }
        self.expire_note();
        self.expire_error(Instant::now());
        loop {
            let action = self.actions.try_recv().ok()?;
            // A tap or a click sends without a key.
            if matches!(
                action,
                UiAction::Nav(_)
                    | UiAction::Send(_)
                    | UiAction::Queue(_)
                    | UiAction::Shell { .. }
                    | UiAction::DenySteer { .. }
            ) {
                self.went_on();
            }
            match action {
                UiAction::Nav(step) => self.nav_step(step),
                UiAction::Tools(step) => self.tools_step(step),
                UiAction::Answers(step) => self.answer_step(step),
                UiAction::Clear => self.clear_view(),
                UiAction::Context => self.context_note(),
                UiAction::Exit => QUIT.store(true, Ordering::SeqCst),
                UiAction::Restart { now } => self.restart(now),
                #[cfg(terminal)]
                UiAction::SidePanel(on) => self.side_panel(on),
                #[cfg(terminal)]
                UiAction::Work(step) => self.work_step(step),
                action if action.is_portal() || (self.vault_on && action.is_vault()) => {
                    self.portal.push_back(action)
                }
                action => {
                    if let UiAction::Decide { request_id, .. }
                    | UiAction::DenySteer { request_id, .. } = &action
                    {
                        self.answer_approval(request_id);
                    }
                    return Some(action);
                }
            }
        }
    }

    /// The next owner-portal action (web host), if any. Call after
    /// [`Host::try_action`], which moves them here.
    pub fn take_portal(&mut self) -> Option<UiAction> {
        self.portal.pop_front()
    }

    /// The screen on top (for the portal's timers and the web host).
    pub fn screen(&self) -> Screen {
        self.nav.top()
    }

    /// The session the page is attached to.
    pub fn session(&self) -> Option<Uuid> {
        self.nav.session()
    }

    /// Makes the portal's sign-in or list the app's screen (or Chat).
    pub fn set_root(&mut self, screen: Screen) {
        self.nav.set_root(screen);
        self.notify();
    }

    /// Whether "sessions" leads back to the portal's list.
    pub fn set_home(&mut self, home: bool) {
        self.home = home;
    }

    /// Where the phone's sign-in starts.
    pub fn set_signin_address(&mut self, address: String) {
        self.nav.set_signin_address(address);
        self.notify();
    }

    /// Another chat opens: what was typed or attached for the last one is not
    /// for it.
    pub fn clear_box(&mut self) {
        clear_staged();
        self.clear_draft();
    }

    /// Why the portal's list is not fresh (it could not be reached).
    pub fn set_portal_note(&mut self, note: Option<String>) {
        if self.nav.set_portal_note(note) {
            self.notify();
        }
    }

    pub fn set_portal(&mut self, rows: &[PortalRow]) {
        self.nav.set_portal(rows);
        self.notify();
    }

    pub fn set_signin_error(&mut self, error: Option<String>) {
        self.nav.set_signin_error(error);
        self.notify();
    }

    pub fn set_share_enabled(&mut self, enabled: bool) {
        self.nav.set_share_enabled(enabled);
        self.notify();
    }

    pub fn set_invites(&mut self, invites: Vec<InviteLine>) {
        self.nav.set_invites(invites);
        self.notify();
    }

    pub fn set_created(&mut self, url: Option<String>) {
        self.nav.set_created(url);
        self.notify();
    }

    pub fn set_share_note(&mut self, note: Option<String>) {
        self.nav.set_share_note(note);
        self.notify();
    }

    /// The Cloud screen's state (web, owner): the accounts route answered 200
    /// (`false` hides the Cloud entry and closes its screens).
    pub fn set_cloud_available(&mut self, available: bool) {
        self.nav.set_cloud_available(available);
        self.notify();
    }

    pub fn set_cloud_accounts(&mut self, rows: Vec<crate::cloud::AccountRow>) {
        self.nav.set_cloud_accounts(rows);
        self.notify();
    }

    pub fn set_cloud_runs(&mut self, rows: Vec<crate::cloud::RunRow>) {
        self.nav.set_cloud_runs(rows);
        self.notify();
    }

    pub fn set_cloud_note(&mut self, note: Option<String>) {
        self.nav.set_cloud_note(note);
        self.notify();
    }

    pub fn set_cloud_repos(
        &mut self,
        rows: Vec<crate::cloud::RepoRow>,
        next_page: Option<u32>,
        append: bool,
    ) {
        self.nav.set_cloud_repos(rows, next_page, append);
        self.notify();
    }

    /// The owner's vault (web): its key list, or `None` when there is none.
    /// While it is set, key entry and removal go to the bridge.
    pub fn set_vault(&mut self, rows: Option<Vec<(String, bool)>>) {
        self.vault_on = rows.is_some();
        self.nav.set_vault(rows);
        self.notify();
    }

    pub fn set_vault_note(&mut self, note: Option<String>) {
        self.nav.set_vault_note(note);
        self.notify();
    }

    /// The repo picker's query while it is on top (the server's `q`).
    pub fn cloud_query(&self) -> Option<String> {
        self.nav.cloud_query()
    }

    /// The account the repo picker lists.
    pub fn cloud_account_id(&self) -> Option<String> {
        self.nav.cloud_account_id()
    }

    /// The repo page the picker needs next, when its end is in view.
    pub fn cloud_next_page_due(&self) -> Option<u32> {
        self.nav.cloud_next_page_due()
    }

    /// The Settings web push row (web host): `None` hides it.
    pub fn set_push(&mut self, row: Option<crate::push::PushView>) {
        self.nav.set_push(row);
        self.notify();
    }

    /// Routes one terminal key. Returns `Some(input)` for the view to handle,
    /// or `None` when the key became an action or a screen step here.
    #[cfg(terminal)]
    pub fn filter(&mut self, input: Input) -> Option<Input> {
        self.filter_at(input, Instant::now())
    }

    /// [`Host::filter`] at the injected time `now` (the type-ahead guard).
    /// What the message box takes is done here; the input is given back all
    /// the same, for the caller to know that no rule of the app's took it.
    #[cfg(terminal)]
    pub fn filter_at(&mut self, input: Input, now: Instant) -> Option<Input> {
        if matches!(
            input,
            Input::Key { release: false, .. } | Input::KeyRepeat { .. } | Input::Paste(_)
        ) {
            self.went_on();
        }
        let (key, m) = match &input {
            Input::Paste(text) => {
                self.paste(text);
                return Some(input);
            }
            Input::Key { key, modifiers, release: false } => (key.clone(), *modifiers),
            _ => return Some(input),
        };
        let chord = has_chord(&m);
        let writing = self.writes();
        if writing && editor::with(|e| e.search.is_some()) {
            let history = sent();
            if editor::with(|e| e.search_key(&key, chord, &history)) {
                self.notify();
                return None;
            }
        }
        if writing && chord && key == "r" && self.nav.top() == Screen::Chat {
            let history = sent();
            editor::with(|e| e.search_step(&history));
            self.notify();
            return None;
        }
        if self.sign_in_key(&key, chord) || self.work_key(&key, m.alt, chord) {
            return None;
        }
        // Shift+Enter is a new line whatever else Enter would do.
        let breaks = writing && key == "Enter" && m.shift;
        if !breaks && self.route_at(host_key(&key), m.alt, chord, now) {
            return None;
        }
        if self.nav.auth_keying() {
            self.secret_key(&key, m.ctrl || m.cmd, m.alt);
        } else if writing {
            if key == "Enter" && !m.shift && !m.alt {
                if self.offers_retry() && draft_text().trim().is_empty() && staged().is_empty() {
                    self.act(UiAction::Retry);
                } else {
                    self.submit();
                }
            } else {
                editor::with(|e| e.key(&key, m.ctrl || m.cmd, m.alt, m.shift));
            }
        }
        self.notify();
        Some(input)
    }

    /// Routes a key by name: [`Host::route`] with [`host_key`].
    pub fn take_key(&mut self, key: &str, alt: bool, chord: bool) -> bool {
        self.route(host_key(key), alt, chord)
    }

    /// Whether the terminal loop keeps waking without an event: a turn or a
    /// helper works, or the Tasks screen has its refresh timer.
    pub fn moving(&self) -> bool {
        self.running || self.nav.on_tasks() || self.nav.helpers_at_work()
    }

    /// Whether a turn is running (the host's interrupt goes out only then).
    pub fn running(&self) -> bool {
        self.running
    }

    /// Aborts the running turn (the terminal's first Ctrl+C).
    pub fn interrupt(&mut self) {
        self.act(UiAction::Interrupt);
    }

    /// Routes one key, the same on every host. Returns true when the host
    /// consumes the key (an action, a screen step, or an ignored key); false
    /// when the composer gets it.
    pub fn route(&mut self, key: Key, alt: bool, chord: bool) -> bool {
        self.route_at(key, alt, chord, Instant::now())
    }

    /// [`Host::route`] at the injected time `now`.
    pub fn route_at(&mut self, key: Key, alt: bool, chord: bool, now: Instant) -> bool {
        self.went_on();
        let draft = draft_text();
        let mut items = suggest::for_draft(&draft);
        if !WEB_CONTROLS && self.asking() {
            // A field of a form takes any words, also `/etc/hosts`.
            items = suggest::Items::default();
        }
        self.nav.set_slash(items.names.clone());
        let facts = KeyFacts {
            approval_options: self.pending,
            // The questions come first: the answers are what changes the plan.
            plan_pending: self.plan_pending && !self.asking(),
            // The web's fields have the focus and take their own keys.
            asks: self.questions().filter(|_| !WEB_CONTROLS).map(|asked| !asked.folded),
            web: WEB_CONTROLS,
            queued: self.queued,
            screen: self.nav.top(),
            filter_active: !self.nav.filter().is_empty(),
            selected_session: self.nav.selected_session(),
            form_open: self.nav.form_open(),
            selected_task: self.nav.selected_task(),
            enter_setting: self.nav.enter_setting(),
            removable: self.nav.settings_removable(),
            save_default: self.nav.save_default_action(),
            slash_len: if self.nav.suggestions_shown() { items.names.len() } else { 0 },
            file_mode: items.file,
            tool_panel: self.tool_panel.is_some(),
            slash_exact: slash::is_exact(&draft),
            selected_index: self.nav.selected(),
            selected_model: self.nav.selected_model(),
            first_agent: self.nav.next_agent(),
            agent_live: self.nav.agent_live(),
            agent_transcript: self.nav.agent_transcript(),
            confirming: self.nav.confirming(),
            running: self.running,
            side: self.side,
            #[cfg(terminal)]
            listening: crate::voice::listening(),
            #[cfg(not(terminal))]
            listening: false,
            recalling: history_pos().is_some(),
            history_len: HISTORY.lock().map(|h| h.len()).unwrap_or(0),
            auth_keying: self.nav.auth_keying(),
            attachments: staged_count(),
            guarded: prompt_guard_open(now),
            scrolled_up: scroll_offset() > 0,
            #[cfg(terminal)]
            choices: self.answers().len(),
            #[cfg(terminal)]
            leaves: Some(leaves()),
            #[cfg(not(terminal))]
            choices: 0,
            #[cfg(not(terminal))]
            leaves: None,
            sign_in: self.nav.selected_sign_in(),
            auth_waiting: self.nav.auth_waiting(),
        };
        let routed = route_key(key, alt, chord, facts, &draft);
        // Typing or deleting changes the text: the suggestions show again.
        if matches!(routed, Routed::Composer)
            && matches!(key, Key::Char(_) | Key::Backspace)
            && self.nav.reopen()
        {
            self.notify();
        }
        match routed {
            Routed::Composer => false,
            Routed::Recall { up } => {
                self.recall(up);
                true
            }
            Routed::Scroll(step) => {
                self.scroll(step);
                true
            }
            #[cfg(terminal)]
            Routed::Action(UiAction::Preview(step)) => {
                self.preview_step(step);
                true
            }
            // Sent like any message: the box empties, and Up brings it back.
            #[cfg(terminal)]
            Routed::Action(action @ UiAction::DecidePlan { note: Some(_), .. }) => {
                record_sent(composer_text().trim());
                set_draft("");
                self.nav.set_text("");
                self.scroll(ScrollStep::Bottom);
                self.act(action);
                self.notify();
                true
            }
            Routed::Action(UiAction::Answers(step)) => {
                self.answer_step(step);
                true
            }
            Routed::Action(action) => {
                arm_plan_clear(&action);
                if matches!(action, UiAction::Queue(_)) {
                    // The text moved to the queue: the composer empties.
                    self.nav.set_text("");
                    self.notify();
                }
                self.act(action);
                true
            }
            Routed::Decide(index) => {
                // The request is the one on screen now; an approval already
                // answered is not shown, and its keys do nothing.
                let action =
                    self.raw.as_ref().and_then(|raw| self.shown_approval(raw)).and_then(|p| {
                        let decision = p.options.get(index)?.decision;
                        Some(UiAction::Decide { request_id: p.request_id.clone(), decision })
                    });
                if let Some(action) = action {
                    self.act(action);
                }
                true
            }
            Routed::ClearDraft => {
                self.clear_draft();
                true
            }
            Routed::Nav(step) => {
                self.nav_step(step);
                true
            }
            Routed::Tools(step) => {
                self.tools_step(step);
                true
            }
            Routed::CompleteFile => {
                let selected = self.nav.view().slash_selected;
                if let Some(text) =
                    items.names.get(selected).and_then(|path| suggest::splice_file(&draft, path))
                {
                    self.nav.set_text(&text);
                    self.notify();
                }
                true
            }
            #[cfg(terminal)]
            Routed::Choose(by) => {
                let count = self.answers().len().max(1) as isize;
                let to = self.term.choice as isize + by;
                if self.asking() && !(0..count).contains(&to) {
                    // Past the choices of a question is the next question.
                    self.answer_step(Step::Move(by.signum()));
                    return true;
                }
                self.term.choice = (self.term.choice as isize + by).rem_euclid(count) as usize;
                self.notify();
                true
            }
            #[cfg(terminal)]
            Routed::Pick => {
                self.pick(now);
                true
            }
            #[cfg(not(terminal))]
            Routed::Choose(_) | Routed::Pick => true,
            Routed::Ignored => true,
        }
    }

    /// Up / Down through the sent inputs. The live draft is kept while an
    /// entry is recalled and restored by Down past the newest entry.
    fn recall(&mut self, up: bool) {
        let history = HISTORY.lock().map(|h| h.clone()).unwrap_or_default();
        let next = match (history_pos(), up) {
            (None, true) if !history.is_empty() => {
                if let Ok(mut saved) = HISTORY_DRAFT.lock() {
                    *saved = draft_text();
                }
                history.len() - 1
            }
            (Some(at), true) => at.saturating_sub(1),
            (Some(at), false) if at + 1 < history.len() => at + 1,
            (Some(_), false) => {
                set_history_pos(None);
                let live = HISTORY_DRAFT.lock().map(|d| d.clone()).unwrap_or_default();
                self.nav.set_text(&live);
                self.notify();
                return;
            }
            _ => return,
        };
        set_history_pos(Some(next));
        self.nav.set_text(&history[next]);
        self.notify();
    }

    /// A wheel or touch movement over the transcript (web host). Returns the
    /// same offset change a PageUp or PageDown key makes, by rows.
    pub fn wheel(&mut self, delta_y: f64) {
        let rows = rows_for_pixels(delta_y);
        if rows == 0 {
            return;
        }
        // The wheel moves the help rows on the help screen (up is toward the
        // top) and the transcript on the two screens that show one. On any
        // other screen it must not scroll the chat hidden underneath.
        match self.nav.top() {
            Screen::Help => self.nav_step(NavStep::HelpScroll(-rows)),
            Screen::Chat | Screen::Agent => self.scroll(ScrollStep::Lines(rows)),
            _ => {}
        }
    }

    /// The terminal's wheel: `steps` wheel events (positive toward the older
    /// end), each worth `lines` rows of text. It scrolls what is on screen
    /// and never reaches the composer, so a recalled or typed message stays
    /// as it is: the transcript on Chat and Agent, the open tool panel, the
    /// help rows; on a list it moves the selection one row a step, as the
    /// list has no scroll position of its own. A question, a form or a key
    /// entry on a list holds the selection still.
    pub fn wheel_steps(&mut self, steps: isize, lines: usize) {
        self.wheel_at(steps, lines, None);
    }

    /// [`Host::wheel_steps`] with the pointer on a cell: over the side panel
    /// it scrolls the panel, and over a file the file.
    pub fn wheel_at(&mut self, steps: isize, lines: usize, at: Option<(u16, u16)>) {
        if steps == 0 {
            return;
        }
        let rows = steps.saturating_mul(lines.max(1) as isize);
        #[cfg(terminal)]
        if self.nav.top() == Screen::Chat && self.wheel_work(-rows, at) {
            return;
        }
        #[cfg(not(terminal))]
        let _ = at;
        match self.nav.top() {
            Screen::Chat | Screen::Agent => self.scroll(ScrollStep::Lines(rows)),
            Screen::Help => self.nav_step(NavStep::HelpScroll(-rows)),
            Screen::Diff if !self.nav.confirming() && !self.nav.form_open() => {
                self.nav_step(NavStep::Move(-rows))
            }
            Screen::Sessions
            | Screen::Settings
            | Screen::Models
            | Screen::Picker
            | Screen::Auth
            | Screen::Tasks
            | Screen::Helpers
                if !self.nav.confirming() && !self.nav.form_open() && !self.nav.auth_keying() =>
            {
                self.nav_step(NavStep::Move(-steps));
            }
            _ => {}
        }
    }

    /// A short note in the status rows, gone by itself after a while.
    pub fn note(&mut self, text: &str) {
        self.local_note = Some((text.to_string(), Instant::now()));
        self.republish();
    }

    /// Shows the theme in use at startup (the saved choice, not saved again).
    pub fn restore_theme(&mut self, choice: Choice) {
        self.nav.restore_theme(choice);
        self.notify();
    }

    /// PageUp, PageDown, Home and End: moves the transcript's offset from
    /// the newest row. The view scrolls to it once per step (SCROLL_SEQ).
    fn scroll(&mut self, step: ScrollStep) {
        let total = LINE_TOTAL.load(Ordering::SeqCst);
        let top = top_offset(total, VISIBLE_ROWS.load(Ordering::SeqCst), WEB_CONTROLS);
        // One lock for the read and the write: the view moves the offset too,
        // when rows arrive ([`set_line_total`]).
        let next = {
            let mut offset = SCROLL_OFFSET.lock().unwrap_or_else(|e| e.into_inner());
            let next = match step {
                ScrollStep::Up => offset.saturating_add(SCROLL_PAGE).min(top),
                ScrollStep::Down => offset.saturating_sub(SCROLL_PAGE),
                ScrollStep::Top => top,
                ScrollStep::Bottom => 0,
                ScrollStep::Lines(rows) => {
                    (*offset as isize).saturating_add(rows).clamp(0, top as isize) as usize
                }
            };
            // The wheel turned on at the newest row: nothing to draw.
            if matches!(step, ScrollStep::Lines(_)) && next == 0 && *offset == 0 {
                return;
            }
            *offset = next;
            SCROLL_SEQ.fetch_add(1, Ordering::SeqCst);
            next
        };
        if next == 0 {
            NEW_BELOW.store(false, Ordering::SeqCst);
        }
        self.notify();
    }

    /// Applies a screen step now (so the next key sees its result), sends
    /// the core calls it implies, and tells the view.
    fn nav_step(&mut self, step: NavStep) {
        // The session came from the portal's list, which is where others are:
        // its own server lists none over a tunnel.
        if self.home && step == NavStep::Open(Screen::Sessions) {
            self.portal.push_back(UiAction::Home);
            return;
        }
        let open = self.nav.open_helper();
        for action in self.nav.apply(step) {
            self.act(action);
        }
        if self.nav.open_helper() != open {
            // Another text is on screen: it opens at its newest row.
            self.scroll(ScrollStep::Bottom);
            self.republish();
        }
        self.notify();
    }

    /// Ctrl+T: on the terminal the page of the steps, on the web the panel.
    fn tools_step(&mut self, step: ToolsStep) {
        #[cfg(terminal)]
        if step == ToolsStep::Toggle {
            self.work_step(crate::term::work::WorkStep::Page);
        }
        #[cfg(not(terminal))]
        self.detail_step(step);
    }

    /// The tool detail panel: Toggle opens it at the newest row (or sends the
    /// no-activity note), Close and a second Toggle close it, and the moves
    /// stay within the rows the snapshot holds.
    #[cfg(any(not(terminal), test))]
    fn detail_step(&mut self, step: ToolsStep) {
        let last = self.tool_len.saturating_sub(TOOL_PANEL_SLOTS);
        self.tool_panel = match (step, self.tool_panel) {
            (ToolsStep::Toggle, Some(_)) | (ToolsStep::Close, _) => None,
            (ToolsStep::Toggle, None) if self.tool_len == 0 => {
                self.note(NO_TOOLS_NOTE);
                None
            }
            (ToolsStep::Toggle, None) => Some(last),
            (_, None) => None,
            (ToolsStep::Move(delta), Some(top)) => {
                Some((top.min(last) as isize + delta).clamp(0, last as isize) as usize)
            }
            (ToolsStep::Top, Some(_)) => Some(0),
            (ToolsStep::Bottom, Some(_)) => Some(last),
        };
        self.notify();
    }

    fn notify(&mut self) {
        let mut view = self.nav.view();
        view.tool_panel = self.tool_panel;
        view.questions = self.questions().cloned().map(Arc::new);
        view.scroll_seq = SCROLL_SEQ.load(Ordering::SeqCst);
        view.scroll_offset = scroll_offset();
        view.new_below = NEW_BELOW.load(Ordering::SeqCst);
        #[cfg(terminal)]
        self.draw(&view);
        let _ = self.navs.send(view);
    }

    fn act(&mut self, action: UiAction) {
        #[cfg(terminal)]
        if action == UiAction::Interrupt && self.running {
            let asked = self.raw.as_ref().map_or(0, asked_count);
            self.term.stopped = Some((asked, run_elapsed(true, Instant::now())));
        }
        let _ = self.loopback.send(action);
    }
}

/// The sent messages, oldest first.
#[cfg(terminal)]
fn sent() -> Vec<String> {
    HISTORY.lock().map(|h| h.clone()).unwrap_or_default()
}

/// The messages sent before, for Up and Ctrl+R (the terminal, at start).
#[cfg(terminal)]
pub fn load_history(mut messages: Vec<String>) {
    let excess = messages.len().saturating_sub(HISTORY_MAX);
    messages.drain(..excess);
    if let Ok(mut history) = HISTORY.lock() {
        *history = messages;
    }
}

/// Whether Up and Down leave the message box for the sent messages: from an
/// empty one, from one just recalled, and from the very start of a text
/// (the caret goes there first, so a slip of the key costs nothing).
#[cfg(terminal)]
fn leaves() -> (bool, bool) {
    let recalled = history_pos().and_then(|at| sent().get(at).cloned());
    editor::with(|e| {
        let same = recalled.as_deref() == Some(e.text());
        let up = e.is_empty() || (e.at_edge(true) && (same || e.caret() == 0));
        let down =
            history_pos().is_some() && e.at_edge(false) && (same || e.caret() == e.text().len());
        (up, down)
    })
}

/// The messages of the user in the conversation.
#[cfg(terminal)]
fn asked_count(s: &ViewModelSnapshot) -> usize {
    s.history.iter().filter(|row| matches!(row.entry, TranscriptEntry::Task { .. })).count()
}

/// Terminal frames of the turning mark.
#[cfg(terminal)]
const TURN: [&str; 4] = ["\u{25d0}", "\u{25d3}", "\u{25d1}", "\u{25d2}"];

#[cfg(terminal)]
impl Terminal {
    fn show(&mut self, shown: ViewModelSnapshot) {
        let same = self.shown.session_id == shown.session_id
            && self.shown.history_dropped == shown.history_dropped
            && self.shown.history == shown.history;
        if !same {
            self.rev += 1;
        }
        self.shown = Arc::new(shown);
    }

    /// `orders-api on main`, read again now and then: a branch changes.
    fn place(&mut self) -> String {
        let shown = &self.shown;
        let listed =
            shown.session_id.and_then(|id| shown.sessions.iter().find(|meta| meta.id == id));
        // A new session is not in the list yet: it works where the app does.
        let dir = match listed {
            _ if shown.folder.is_some() => shown.folder.clone(),
            Some(meta) => meta.working_dir.clone(),
            None => self.home.clone(),
        };
        let old =
            self.placed.is_none_or(|at| Instant::now() > at + std::time::Duration::from_secs(3));
        if dir != self.place.0 || old {
            let name = dir.as_deref().map(|dir| {
                let name = std::path::Path::new(dir).file_name();
                name.map_or_else(|| dir.to_string(), |name| name.to_string_lossy().into_owned())
            });
            let branch = dir.as_deref().and_then(git_branch);
            let text = match (name, branch) {
                (Some(name), Some(branch)) => format!("{name} on {branch}"),
                (Some(name), None) => name,
                _ => String::new(),
            };
            self.place = (dir, text);
            self.placed = Some(Instant::now());
        }
        self.place.1.clone()
    }
}

/// The terminal's own part of the host: the message box, the question on
/// screen, and the scene the frame is drawn from.
#[cfg(terminal)]
impl Host {
    /// Whether the keys no rule takes go to the message box.
    pub fn writes(&self) -> bool {
        match self.nav.top() {
            Screen::Chat => self.shape() != crate::term::work::Shape::Page,
            Screen::Agent => self.nav.agent_live(),
            _ => false,
        }
    }

    /// Tells the error a turn ended with from the others by when it came.
    fn turn_news(&mut self, next: &ViewModelSnapshot) {
        let ended = !next.running && next.turn_finished == Some(false);
        let news = self.raw.as_ref().is_none_or(|raw| {
            raw.turn_finished != Some(false)
                || raw.session_id != next.session_id
                || raw.history.len() != next.history.len()
        });
        if !ended || next.last_error.is_none() {
            self.term.failed = None;
        } else if news && self.stopped(next).is_none() {
            self.term.failed = next.last_error.clone();
        }
    }

    /// Tells [`report::Watch`] what `next` says about the work.
    fn watch_turn(&mut self, next: &ViewModelSnapshot, now: Instant) {
        // The error of a turn that ended since the last snapshot.
        let failed = self.term.failed.is_some()
            && self.raw.as_ref().is_none_or(|raw| {
                raw.turn_finished != Some(false)
                    || raw.session_id != next.session_id
                    || asked_count(raw) != asked_count(next)
            });
        // The helpers of a run end with it; only the user's own go on.
        let mut helpers = next.agents.iter().chain(&next.past_agents);
        let facts = report::Facts {
            session: next.session_id,
            connected: next.connection == teumi_mobile_core::ConnectionState::Connected,
            running: next.running,
            paused: next.paused,
            beside: helpers.any(|a| a.running && teumi_types::is_beside_run(&a.label)),
            finished: next.turn_finished == Some(true),
            failed,
            approval: self.pending.is_some(),
            plan: self.plan_pending || self.asking(),
        };
        self.term.watch.observe(facts, now);
    }

    /// What to tell the terminal about the work.
    pub fn report(&self) -> report::Report {
        self.report_at(Instant::now())
    }

    /// [`Host::report`] at the injected time `now`.
    pub fn report_at(&self, now: Instant) -> report::Report {
        self.term.watch.report(now)
    }

    /// The user pressed a key, clicked or pasted: they saw how the last turn
    /// ended.
    pub fn seen(&mut self) {
        self.term.watch.seen();
    }

    /// Whether Enter alone goes on with the last turn: it did not finish, and
    /// not because the user stopped it here.
    fn offers_retry(&self) -> bool {
        let shown = &self.term.shown;
        self.nav.top() == Screen::Chat
            && !shown.running
            && shown.turn_finished == Some(false)
            && !shown.history.is_empty()
            && self.stopped(shown).is_none()
    }

    /// How long the last turn ran, when the user stopped it.
    fn stopped(&self, s: &ViewModelSnapshot) -> Option<String> {
        let (asked, after) = self.term.stopped.as_ref()?;
        (*asked == asked_count(s)).then(|| after.clone())
    }

    /// How long the last turn ran, when it took a while and is over.
    fn took(&self, s: &ViewModelSnapshot) -> Option<String> {
        let (asked, after) = self.term.took.as_ref()?;
        (!s.running && *asked == asked_count(s)).then(|| after.clone())
    }

    fn draw(&mut self, view: &NavView) {
        let (seq, text) = &view.completion;
        if *seq != self.term.applied {
            self.term.applied = *seq;
            set_draft(text);
        }
        let shown = Arc::clone(&self.term.shown);
        let next = dock::question(&shown, view, self.term.failed.as_deref());
        let key = |q: &Option<(String, Question)>| q.as_ref().map(|(key, _)| key.clone());
        if key(&next) != key(&self.term.question) {
            let form = |q: &Option<(String, Question)>| matches!(q, Some((_, Question::Form(_))));
            // The next question of a form comes from the user's own key.
            if !(form(&next) && form(&self.term.question)) {
                self.term.asked = Some(Instant::now());
            }
            let given = view.questions.as_ref().filter(|_| form(&next));
            let given = given.and_then(|q| q.choices().iter().position(|choice| choice.given));
            self.term.choice = given.unwrap_or(0);
        }
        self.term.question = next;
        let items = suggest::for_draft(&draft_text());
        let tick = ANIM_TICK.load(Ordering::SeqCst) as usize;
        let place = self.term.place();
        let now = Instant::now();
        if let Some(after) = run_took(now).filter(|_| !shown.running) {
            self.term.took = Some((asked_count(&shown), after));
        }
        // The conversation shows a helper's log only on the helper's page: the
        // panel reads it as it came.
        let chat = self.nav.top() == Screen::Chat;
        let asks = self.raw.as_ref().map(|raw| self.term.desk.see(raw, chat, now));
        for action in asks.unwrap_or_default() {
            self.act(action);
        }
        crate::term::show(Scene {
            work: Arc::clone(&self.term.desk.model),
            desk: self.term.desk.state.clone(),
            rev: self.term.rev,
            question: self.term.question.clone(),
            choice: self.term.choice,
            failed: self.term.failed.clone(),
            stopped: self.stopped(&shown),
            took: self.took(&shown),
            spinner: TURN[tick % TURN.len()],
            elapsed: run_elapsed(shown.running, now),
            staged: staged(),
            notice: notice(),
            menu: view.screen == Screen::Chat && !view.slash_hidden && !items.names.is_empty(),
            custom: crate::statusline::line(),
            folder: self.term.place.0.clone().map(Into::into),
            place,
            nav: view.clone(),
            snap: shown,
        });
    }

    /// Who has the window: the page of the steps, a file, or the talk.
    fn shape(&self) -> crate::term::work::Shape {
        self.term.desk.state.shape(crate::term::frame().panel)
    }

    /// Whether neither the page of the steps nor a file is on top.
    pub fn at_talk(&self) -> bool {
        self.shape() == crate::term::work::Shape::Talk
    }

    /// A step on the panel or on the page behind Ctrl+T.
    fn work_step(&mut self, step: crate::term::work::WorkStep) {
        use crate::term::work::{Shape, WorkStep};
        let frame = crate::term::frame();
        let none = self.term.desk.model.turns.is_empty();
        if none && step == WorkStep::Page && self.shape() != Shape::Page {
            self.note(NO_TOOLS_NOTE);
            return;
        }
        for action in self.term.desk.step(step, &frame.work, frame.panel) {
            self.perform(action);
        }
        self.notify();
    }

    /// The keys of the page of the steps, and the few that a file beside the
    /// panel has: the message box keeps the rest.
    fn work_key(&mut self, key: &str, alt: bool, chord: bool) -> bool {
        use crate::term::work::{Shape, WorkStep};
        if self.nav.top() != Screen::Chat {
            return false;
        }
        let key = host_key(key);
        let places = crate::term::frame().work;
        let file = self.term.desk.state.file.is_some();
        let place = places.iter().find(|place| place.file == file);
        let room = place.map_or(1, |place| usize::from(place.area.height));
        let step = match self.shape() {
            Shape::Talk => return false,
            Shape::Page if alt => None,
            Shape::Page => self.term.desk.key(key, chord, room),
            Shape::Beside => {
                let page = isize::try_from(room.saturating_sub(1)).unwrap_or(1).max(1);
                let step = match key {
                    // What stands over the box closes first.
                    Key::Escape if self.menu_open() || crate::voice::listening() => None,
                    Key::Escape => Some(WorkStep::Back),
                    Key::PageUp => Some(WorkStep::Scroll(-page)),
                    Key::PageDown => Some(WorkStep::Scroll(page)),
                    _ => None,
                };
                if chord || alt || step.is_none() {
                    return false;
                }
                step
            }
        };
        if let Some(step) = step {
            self.work_step(step);
        }
        true
    }

    /// The commands or files that fit what is typed are listed.
    fn menu_open(&self) -> bool {
        let shown = self.nav.suggestions_shown();
        shown && !suggest::for_draft(&draft_text()).names.is_empty()
    }

    /// The wheel over the page, the panel or a file; `rows` down is positive.
    /// False when it is the conversation's.
    fn wheel_work(&mut self, rows: isize, at: Option<(u16, u16)>) -> bool {
        use crate::term::work::Shape;
        let places = crate::term::frame().work;
        let under = at.and_then(|(x, y)| {
            let at = ratatui::layout::Position::new(x, y);
            // The rows around a list are its own too.
            let wide = |area: ratatui::layout::Rect| ratatui::layout::Rect {
                y: 0,
                height: u16::MAX,
                x: area.x.saturating_sub(2),
                width: area.width + 4,
            };
            places.iter().find(|place| wide(place.area).contains(at))
        });
        let file = match (under, self.shape()) {
            (Some(place), _) => place.file,
            (None, Shape::Talk) => return false,
            (None, _) => self.term.desk.state.file.is_some(),
        };
        self.term.desk.wheel(file, rows, &places);
        self.notify();
        true
    }

    /// The answers of the question on screen.
    fn answers(&self) -> Vec<dock::Answer> {
        match &self.term.question {
            Some((_, question)) => dock::answers(&self.term.shown, question),
            None => Vec::new(),
        }
    }

    /// Enter on the chosen answer. One that came up under a flying hand is
    /// not answered by it.
    fn pick(&mut self, now: Instant) {
        if self.term.asked.is_some_and(|at| now < at + APPROVAL_KEY_GUARD) {
            return;
        }
        if let Some(answer) = self.answers().into_iter().nth(self.term.choice) {
            self.perform(answer.action);
        }
    }

    /// An action from the screen: steps are taken now, so the next key sees
    /// them; the rest goes to the driver.
    fn perform(&mut self, action: UiAction) {
        match action {
            UiAction::Nav(step) => self.nav_step(step),
            UiAction::Tools(step) => self.tools_step(step),
            UiAction::Answers(step) => self.answer_step(step),
            UiAction::Work(step) => self.work_step(step),
            #[cfg(terminal)]
            UiAction::Preview(step) => self.preview_step(step),
            action => {
                arm_plan_clear(&action);
                self.act(action);
            }
        }
    }

    #[cfg(terminal)]
    fn preview_step(&mut self, step: PreviewStep) {
        match step {
            PreviewStep::Size => crate::picture::set_large(!crate::picture::large()),
            PreviewStep::Drop(at) => {
                unstage(at);
            }
            PreviewStep::Unfold(word) => editor::with(|e| e.unfold(&word)),
        }
        self.notify();
    }

    /// A paste that is no text for the box: with nothing in it, the terminal
    /// was given a picture that it cannot pass on, so the clipboard is asked;
    /// files dropped on the window that are images are attached.
    #[cfg(terminal)]
    fn paste_pictures(&mut self, text: &str) -> bool {
        if text.is_empty() {
            self.act(UiAction::Paste);
            return true;
        }
        let mut any = false;
        for path in crate::picture::dropped(text) {
            let Ok(bytes) = std::fs::read(&path) else { continue };
            let Some(mime) = crate::clipboard::sniff(&bytes) else { continue };
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            self.act(UiAction::AttachFile { name, mime: mime.to_string(), bytes });
            any = true;
        }
        any
    }

    fn paste(&mut self, text: &str) {
        #[cfg(terminal)]
        if !self.nav.auth_keying() && self.writes() && self.paste_pictures(text) {
            return;
        }
        if self.nav.auth_keying() {
            editor::with_secret(|e| e.insert(text.trim()));
        } else if self.writes() {
            editor::with(|e| e.paste(text));
            self.nav.reopen();
        } else {
            return;
        }
        self.notify();
    }

    /// The keys of the page that waits for a browser sign-in.
    fn sign_in_key(&mut self, key: &str, chord: bool) -> bool {
        let Some(waits) = self.nav.auth_waits().cloned().filter(|_| !chord) else {
            return false;
        };
        match key {
            "c" => {
                let (what, text) = match (&waits.user_code, &waits.url) {
                    (Some(code), _) => ("code", code.clone()),
                    (None, Some(url)) => ("address", url.clone()),
                    _ => return true,
                };
                let note = match crate::outbox::copy(&text) {
                    Ok(()) => format!("copied the {what}"),
                    Err(why) => why,
                };
                self.note(&note);
            }
            "o" => {
                if let Some(url) = waits.url {
                    self.act(UiAction::Browse(url));
                }
            }
            "k" => self.nav_step(NavStep::AuthByKey(waits.provider)),
            _ => return false,
        }
        true
    }

    /// The masked entry: Enter saves it, and nothing of it stays.
    fn secret_key(&mut self, key: &str, ctrl: bool, alt: bool) {
        if key != "Enter" {
            editor::with_secret(|e| e.key(key, ctrl, alt, false));
            return;
        }
        let value = editor::with_secret(|e| e.text().trim().to_string());
        if value.is_empty() {
            return;
        }
        let view = self.nav.view();
        let action = match (view.secret_key, view.auth_key) {
            (Some(name), _) => UiAction::SetSecret(SecretKey { provider: name, key: value }),
            (None, Some(provider)) => UiAction::SetKey(SecretKey { provider, key: value }),
            (None, None) => return,
        };
        editor::drop_secret();
        self.act(action);
        self.nav_step(NavStep::AuthKeyDone);
    }

    /// Enter on the message box.
    fn submit(&mut self) {
        let (text, caret_last) = editor::with(|e| (e.full(), e.caret() == e.text().len()));
        // The old terminal's line continuation: a line that ends in a
        // backslash goes on in the next one.
        if caret_last && text.ends_with('\\') {
            editor::with(|e| {
                e.key("Backspace", false, false, false);
                e.key("Enter", false, false, true);
            });
            return;
        }
        let task = text.trim().to_string();
        if self.nav.top() == Screen::Chat && self.asking() && !dock::form_command(&task) {
            // A field of the form, whatever it starts with.
            self.answer_step(Step::Say(task));
            return;
        }
        set_draft("");
        if self.nav.top() == Screen::Agent {
            let agent = self.nav.view().agent.filter(|agent| agent.running);
            if let (Some(agent), false) = (agent, task.is_empty()) {
                self.act(UiAction::SteerAgent { agent: agent.id, text: task });
            }
            return;
        }
        if task.is_empty() {
            return;
        }
        let plain = !task.starts_with('/') && parse_shell_input(&task).is_none();
        record_sent(&task);
        // What you send is at the end: go there.
        self.scroll(ScrollStep::Bottom);
        // With the side conversation open, words are its next question.
        if self.side && !task.starts_with('/') {
            self.act(UiAction::AskSide(task));
            return;
        }
        let approval = self
            .raw
            .as_ref()
            .and_then(|raw| self.shown_approval(raw))
            .map(|approval| approval.request_id.clone());
        let action = match approval {
            // Words instead of an answer: no to the call, and do this.
            Some(request_id) if plain => UiAction::DenySteer { request_id, text: task },
            None if plain && self.plan_pending => plan_answer_for(false, &task),
            _ => submit_action(&task),
        };
        if !action_is_empty(&action) {
            self.act(action);
        }
    }

    /// `/panel`: turns the side panel on or off, and keeps the choice.
    fn side_panel(&mut self, on: Option<bool>) {
        let on = on.unwrap_or(!self.nav.panel());
        self.nav.set_panel(on);
        if let Some(path) = crate::theme::FileStore::default_path() {
            let _ = crate::prefs::set(&path, PANEL_KEY, if on { "on" } else { "off" });
        }
        let wide = term_cols() >= crate::term::side::FROM;
        self.note(match (on, wide) {
            (true, true) => "the side panel is on",
            (true, false) => "the side panel is on: it shows when the window is wide enough",
            (false, _) => "the side panel is off",
        });
    }

    /// The folder this window works in, until the session list says.
    pub fn set_folder(&mut self, dir: &str) {
        self.term.home = (!dir.is_empty()).then(|| dir.to_string());
        self.notify();
    }

    /// The saved choice, at start.
    pub fn restore_panel(&mut self, on: bool) {
        self.nav.set_panel(on);
        self.notify();
    }

    /// A click on a cell: an address opens, a row does what it says, and in
    /// the message box the caret goes there. True when it did something.
    pub fn click(&mut self, x: u16, y: u16) -> bool {
        self.went_on();
        let at = ratatui::layout::Position::new(x, y);
        let frame = crate::term::frame();
        let link = frame.marks.links.iter().find(|l| l.y == y && (l.from..l.to).contains(&x));
        if let Some(link) = link {
            // Files are the terminal's to open (its own click with the
            // modifier); an address goes to the browser.
            if link.url.starts_with("https://") || link.url.starts_with("http://") {
                self.act(UiAction::Browse(link.url.to_string()));
                return true;
            }
        }
        if let Some((area, typing)) = frame.typing.filter(|(area, _)| area.contains(at)) {
            let line = usize::from(y - area.y) + typing.first;
            let col = usize::from(x - area.x);
            if self.writes() {
                editor::with(|e| e.click(line, col));
                self.notify();
                return true;
            }
        }
        let hit = frame.marks.hits.iter().rev().find(|(area, _)| area.contains(at));
        match hit {
            Some((_, action)) => {
                self.perform(action.clone());
                true
            }
            None => false,
        }
    }
}

fn history_pos() -> Option<usize> {
    HISTORY_POS.lock().map(|p| *p).unwrap_or(None)
}

fn set_history_pos(pos: Option<usize>) {
    if let Ok(mut p) = HISTORY_POS.lock() {
        *p = pos;
    }
}

fn scroll_offset() -> usize {
    SCROLL_OFFSET.lock().map(|o| *o).unwrap_or(0)
}

fn set_scroll_offset(offset: usize) {
    if let Ok(mut o) = SCROLL_OFFSET.lock() {
        *o = offset;
    }
}

/// Records a sent input for Up / Down recall (the view calls this on submit)
/// and leaves recall, so the next Up starts from the newest entry.
pub(crate) fn record_sent(text: &str) {
    #[cfg(terminal)]
    editor::keep(text);
    if let Ok(mut history) = HISTORY.lock() {
        history.push(text.to_string());
        let excess = history.len().saturating_sub(HISTORY_MAX);
        history.drain(..excess);
    }
    set_history_pos(None);
}

/// The offset that shows the first row: the terminal's rows are one line
/// each, so it is the rows that do not fit. The web's rows differ in height,
/// so there it is the last row at the bottom edge.
fn top_offset(total: usize, visible: usize, web: bool) -> usize {
    total.saturating_sub(if web { 1 } else { visible.max(1) })
}

/// Where a view scrolled up by `offset` rows is once the transcript went from
/// `old` to `new` lines. The view itself stays put, so the rows between it
/// and the newest one change with the total; counting from the new end
/// without this made the next scroll step jump down by all that had arrived.
/// A new width wraps every row again: the offset keeps its share.
/// `top` is the most the new transcript can scroll ([`top_offset`]).
fn rebased_offset(offset: usize, old: usize, new: usize, same_width: bool, top: usize) -> usize {
    if offset == 0 || old == 0 || new == old {
        return offset;
    }
    if top == 0 {
        // Everything fits (after /clear): nothing to scroll back to.
        return 0;
    }
    let moved = if !same_width {
        offset.saturating_mul(new) / old
    } else if new > old {
        offset + (new - old)
    } else {
        offset.saturating_sub(old - new)
    };
    // Still scrolled up: only the user goes back to following.
    moved.clamp(1, top)
}

/// The terminal's list reports where it is: `visible` rows, the first of them
/// `first` rows down a content of `total`. The offset is counted from there,
/// because a strip that opens under the list takes a row from it without a
/// scroll step. A step the view has not drawn yet (`applied` is behind) is
/// newer than this report and stays. Returns the offset now.
fn sync_view(first: usize, visible: usize, total: usize, applied: u64) -> usize {
    VISIBLE_ROWS.store(visible, Ordering::SeqCst);
    let mut offset = SCROLL_OFFSET.lock().unwrap_or_else(|e| e.into_inner());
    if *offset > 0
        && applied == SCROLL_SEQ.load(Ordering::SeqCst)
        && total == LINE_TOTAL.load(Ordering::SeqCst)
    {
        // At least one: only the user goes back to following.
        *offset = total.saturating_sub(first + visible).max(1);
    }
    *offset
}

/// The view reports how many lines the transcript holds now. Returns the
/// scroll offset that goes with them.
pub(crate) fn set_line_total(lines: usize) -> usize {
    let cols = term_cols();
    let same_width = LINE_COLS.swap(cols, Ordering::SeqCst) == cols;
    let mut offset = SCROLL_OFFSET.lock().unwrap_or_else(|e| e.into_inner());
    let old = LINE_TOTAL.swap(lines, Ordering::SeqCst);
    let top = top_offset(lines, VISIBLE_ROWS.load(Ordering::SeqCst), WEB_CONTROLS);
    *offset = rebased_offset(*offset, old, lines, same_width, top);
    *offset
}

/// Rows the transcript shows at its current height (the view reports it).
static VISIBLE_ROWS: AtomicUsize = AtomicUsize::new(0);

/// The terminal laid the talk out: `total` rows, `visible` of them on screen.
/// Returns how far it is scrolled up from the newest.
#[cfg(terminal)]
pub(crate) fn laid_out(total: usize, visible: usize) -> usize {
    VISIBLE_ROWS.store(visible, Ordering::SeqCst);
    let old = LINE_TOTAL.load(Ordering::SeqCst);
    let same_width = LINE_COLS.load(Ordering::SeqCst) == term_cols();
    let offset = set_line_total(total);
    if offset > 0 && same_width && total > old {
        NEW_BELOW.store(true, Ordering::SeqCst);
    }
    offset
}

/// Whether rows came in under a view that is scrolled up.
#[cfg(terminal)]
pub(crate) fn new_below() -> bool {
    NEW_BELOW.load(Ordering::SeqCst)
}

/// The lines above the view when it shows `visible` rows of `total`, ending
/// `offset` rows above the newest. The terminal's "N lines above" count.
pub fn lines_above(total: usize, offset: usize, visible: usize) -> usize {
    total.saturating_sub(offset + visible)
}

/// Clears the composer after a revise note went out, once the plan is no
/// longer pending. The view calls this for every snapshot it receives.
/// The animation step period, on the app clock. The old TUI polled every
/// 50 ms (crates/modron-tui/src/lib.rs:2446); the spinner and hints step at
/// this rate, and the hint holds for `IDLE_HINT_TICKS` steps.
pub const ANIM_PERIOD: std::time::Duration = std::time::Duration::from_millis(120);

/// Animation steps taken so far; the spinner frame and idle hint read it.
static ANIM_TICK: AtomicU64 = AtomicU64::new(0);
/// When the next animation step is due on the app clock.
static ANIM_NEXT: Mutex<Option<Instant>> = Mutex::new(None);
/// Whether the header shows an idle hint (so clearing it republishes once).
static HINT_SHOWN: AtomicBool = AtomicBool::new(false);

/// The header hint for a state: the interrupt hint while a turn runs, the
/// rotating idle hint while the composer is empty, nothing once the user has
/// typed.
/// How soon the terminal loop must wake without an event: the animation
/// period while a turn runs (the spinner advances on each wake), and no
/// deadline when idle, so an idle app sleeps until input.
pub fn tick_deadline(running: bool) -> Option<std::time::Duration> {
    running.then_some(ANIM_PERIOD)
}

pub fn hint_text(running: bool, composer_empty: bool, tick: u64) -> String {
    if running {
        RUNNING_HINT.to_string()
    } else if composer_empty {
        notice().unwrap_or_else(|| idle_hint(tick).to_string())
    } else {
        String::new()
    }
}

/// When the running turn started on the app clock (None while idle).
static RUN_STARTED: Mutex<Option<Instant>> = Mutex::new(None);

/// How long the current turn has run, as [`elapsed_label`] words. The first
/// running snapshot starts the clock and an idle one stops it.
fn run_elapsed(running: bool, now: Instant) -> String {
    let mut started = RUN_STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if !running {
        *started = None;
        return String::new();
    }
    elapsed_label(now.since(*started.get_or_insert(now)))
}

/// How long the turn ran that has just ended, before [`run_elapsed`] stops
/// its clock. Nothing for a short one: who waited for it knows.
#[cfg(terminal)]
fn run_took(now: Instant) -> Option<String> {
    let started = (*RUN_STARTED.lock().unwrap_or_else(|e| e.into_inner()))?;
    let took = now.since(started);
    (took >= std::time::Duration::from_secs(10)).then(|| elapsed_label(took))
}

/// The live rows on screen (position and text) and when each was first drawn.
type RowsSeen = Mutex<Vec<(usize, String, Instant)>>;
static TOOL_ROWS_SEEN: RowsSeen = Mutex::new(Vec::new());
static SWARM_ROWS_SEEN: RowsSeen = Mutex::new(Vec::new());

/// `rows` with the time added to each live one that has not changed for a
/// while (`teumi_view::agents::long_step_note`), so that a step that is stuck
/// does not look like one that works. A row's clock starts when its text
/// changes.
fn aged_rows(seen: &RowsSeen, rows: &[String], running: bool, now: Instant) -> Vec<String> {
    use teumi_view::agents::{live_row_tool, long_step_note};
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    if !running {
        seen.clear();
        return rows.to_vec();
    }
    let mut next = Vec::new();
    let out = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let Some(tool) = live_row_tool(row) else {
                return row.clone();
            };
            let since = seen
                .iter()
                .find(|(at, text, _)| *at == i && text == row)
                .map_or(now, |(_, _, since)| *since);
            next.push((i, row.clone(), since));
            let ms = u64::try_from(now.since(since).as_millis()).unwrap_or(u64::MAX);
            match long_step_note(tool, ms) {
                Some(note) => format!("{row} · {note}"),
                None => row.clone(),
            }
        })
        .collect();
    *seen = next;
    out
}

/// A turn's running time in short words: "8s", then "1m 05s".
pub fn elapsed_label(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

/// The spinner glyph: the frame while a turn runs, nothing when idle.
pub fn spinner_text(running: bool, tick: u64) -> String {
    if running {
        spinner_frame(tick).to_string()
    } else {
        String::new()
    }
}

pub fn after_snapshot(snapshot: &ViewModelSnapshot, draft: Signal<String>) {
    if snapshot.plan_pending.is_none() && CLEAR_DRAFT.swap(false, Ordering::SeqCst) {
        set_draft("");
        draft.set(String::new());
    }
}

#[cfg(terminal)]
fn has_chord(m: &Modifiers) -> bool {
    m.ctrl || m.alt || m.cmd
}

/// A theme colour by its `theme/oculus.json` token name. Read reactively,
/// so a new theme reaches the text that reads it.
pub(crate) fn token_ink(name: &str) -> AdaptiveColor {
    tokens().color(name).unwrap_or_else(|| AdaptiveColor::from(nsh_core::color::black()))
}

/// The theme token each row style is drawn with.
pub(crate) fn style_token(style: Style) -> &'static str {
    match style {
        Style::Bold => "primary",
        Style::Plain => "foreground",
        Style::Meta => "muted-foreground",
        Style::Tool => "tool",
        Style::Dim => "dim",
        Style::Code => "info",
        Style::Warning => "warning",
        Style::Welcome | Style::Drawn => "muted-foreground",
        Style::Mascot => "muted-foreground",
        Style::Prompt => "primary",
        Style::Narration => "dim",
        Style::Removed => "destructive",
        Style::Added => "success",
    }
}

/// The colour token of a tool row, by its shared status mark: `✓` success,
/// `✗` destructive, anything else (`● name …`) the tool colour.
pub(crate) fn tool_row_token(line: &str) -> &'static str {
    // A change row under a tool (the shared preview, indented).
    if let Some(change) = line.strip_prefix(teumi_mobile_core::view::TOOL_PREVIEW_INDENT) {
        return preview_token(change);
    }
    if line.starts_with('\u{2713}') {
        "success"
    } else if line.starts_with('\u{2717}') {
        "destructive"
    } else {
        "tool"
    }
}

fn is_style(model: Signal<Model>, at: Position, want: Style) -> bool {
    model.with(|m| m.lines.get(at.index()).is_some_and(|l| l.style == want))
}

fn line_text(model: Signal<Model>, at: Position) -> String {
    model.with(|m| m.lines.get(at.index()).map(|l| l.text.clone()).unwrap_or_default())
}

/// One transcript line in its row style.
fn styled_line(model: Signal<Model>, at: Position, style: Style) -> impl IntoElement {
    let line = text(move || line_text(model, at)).text_color(move || token_ink(style_token(style)));
    match style {
        Style::Bold => line.font_weight(FontWeight::BOLD),
        Style::Meta => line.italic(),
        Style::Warning => line.font_weight(FontWeight::BOLD),
        Style::Narration => line.italic(),
        Style::Prompt => line.font_weight(FontWeight::BOLD),
        Style::Plain
        | Style::Tool
        | Style::Dim
        | Style::Code
        | Style::Welcome
        | Style::Drawn
        | Style::Mascot
        | Style::Removed
        | Style::Added => line,
    }
}

/// The user's prompt line: bold on the theme's `secondary` band across the
/// whole row.
fn prompt_line(model: Signal<Model>, at: Position) -> impl IntoElement {
    view().bg(ui::tok("secondary")).child(styled_line(model, at, Style::Prompt))
}

/// The inline run in `slot` of the line at `at` (see [`MAX_SPANS`]).
fn span_at(model: Signal<Model>, at: Position, slot: usize) -> Option<crate::md::Span> {
    model.with(|m| m.lines.get(at.index()).and_then(|l| l.spans.get(slot).cloned()))
}

fn has_spans(model: Signal<Model>, at: Position) -> bool {
    model.with(|m| m.lines.get(at.index()).is_some_and(|l| !l.spans.is_empty()))
}

/// The colour token of an inline run.
fn span_token(kind: crate::md::SpanKind) -> &'static str {
    use crate::md::SpanKind;
    match kind {
        SpanKind::Plain | SpanKind::Bold => "foreground",
        SpanKind::Italic | SpanKind::Strike => "muted-foreground",
        SpanKind::Code => "info",
    }
}

/// A body line drawn as its inline runs: one paragraph whose children are
/// the runs, two per slot (normal weight and bold; only one has text), so a
/// recycled cell keeps its shape while the runs change.
fn span_line(model: Signal<Model>, at: Position) -> impl IntoElement {
    use crate::md::SpanKind;
    let mut line = text("");
    for slot in 0..MAX_SPANS {
        let normal = text(move || {
            span_at(model, at, slot)
                .filter(|s| s.kind != SpanKind::Bold)
                .map(|s| s.text)
                .unwrap_or_default()
        })
        .text_color(move || {
            token_ink(span_at(model, at, slot).map_or("foreground", |s| span_token(s.kind)))
        });
        let bold = text(move || {
            span_at(model, at, slot)
                .filter(|s| s.kind == SpanKind::Bold)
                .map(|s| s.text)
                .unwrap_or_default()
        })
        .font_weight(FontWeight::BOLD)
        .text_color(move || token_ink("foreground"));
        line = line.child(normal).child(bold);
    }
    line
}

/// A welcome row with its mascot row on the left ([`Style::Mascot`]): the
/// native sprite view, one Cell of gap, then the banner text. Welcome rows
/// are the whole transcript, so the row's position is its sprite row.
fn mascot_line(model: Signal<Model>, at: Position) -> impl IntoElement {
    let sprite = crate::mascot::Sprite::Icon;
    view()
        .flex_row()
        .child(
            native(crate::mascot::COMPONENT)
                .prop("sprite", nsh_core::JsonValue::from("icon"))
                .prop("row", move || nsh_core::JsonValue::from(at.index()))
                .w(px(sprite.cols() as f32 * MASCOT_CELL_W))
                .h(px(MASCOT_CELL_H))
                .flex_shrink_0(),
        )
        .child(text(" "))
        .child(styled_line(model, at, Style::Mascot))
}

/// One terminal Cell's size in points (NSH's default grid).
pub(crate) const MASCOT_CELL_W: f32 = 8.0;
pub(crate) const MASCOT_CELL_H: f32 = 16.0;

/// Teumi's badge at the start of the openers row under the status bar,
/// one row tall, with a Cell of gap after it; nothing under `NO_COLOR`.
pub(crate) fn mascot_badge() -> impl IntoElement {
    let sprite = crate::mascot::Sprite::Badge;
    when(crate::mascot::enabled, move || {
        view()
            .flex_row()
            .flex_shrink_0()
            .child(
                native(crate::mascot::COMPONENT)
                    .prop("sprite", nsh_core::JsonValue::from("badge"))
                    .prop("row", nsh_core::JsonValue::from(0))
                    .w(px(sprite.cols() as f32 * MASCOT_CELL_W))
                    .h(px(MASCOT_CELL_H))
                    .flex_shrink_0(),
            )
            .child(text(" "))
    })
}

/// One transcript cell. Cells are recycled, so each region reads the row
/// position reactively and shows only while its style matches.
fn transcript_row(model: Signal<Model>, at: Position) -> impl IntoElement {
    view()
        .child(when(
            move || is_style(model, at, Style::Bold),
            move || styled_line(model, at, Style::Bold),
        ))
        .child(when(
            move || is_style(model, at, Style::Meta),
            move || styled_line(model, at, Style::Meta),
        ))
        .child(when(
            move || is_style(model, at, Style::Plain) && !has_spans(model, at),
            move || styled_line(model, at, Style::Plain),
        ))
        .child(when(
            move || is_style(model, at, Style::Plain) && has_spans(model, at),
            move || span_line(model, at),
        ))
        .child(when(
            move || is_style(model, at, Style::Code),
            move || styled_line(model, at, Style::Code),
        ))
        .child(when(
            move || is_style(model, at, Style::Warning),
            move || styled_line(model, at, Style::Warning),
        ))
        .child(when(
            move || is_style(model, at, Style::Tool),
            move || styled_line(model, at, Style::Tool),
        ))
        .child(when(
            move || is_style(model, at, Style::Dim),
            move || styled_line(model, at, Style::Dim),
        ))
        .child(when(move || is_style(model, at, Style::Prompt), move || prompt_line(model, at)))
        .child(when(
            move || is_style(model, at, Style::Narration),
            move || styled_line(model, at, Style::Narration),
        ))
        .child(when(
            move || is_style(model, at, Style::Removed),
            move || styled_line(model, at, Style::Removed),
        ))
        .child(when(
            move || is_style(model, at, Style::Added),
            move || styled_line(model, at, Style::Added),
        ))
        .child(when(move || is_style(model, at, Style::Mascot), move || mascot_line(model, at)))
}

/// The separator between the parts of one status bar group.
pub const HEADER_SEPARATOR: &str = " \u{b7} ";

/// One coloured run of the terminal's status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarSegment {
    /// The theme token it is drawn in.
    pub token: &'static str,
    pub bold: bool,
    pub text: String,
}

/// The most runs the status bar draws; the rest join the last one.
pub const BAR_SLOTS: usize = 40;

/// The separator between the status bar's groups.
pub const BAR_SEPARATOR: &str = " \u{2502} ";

/// The terminal's status bar as coloured runs, in groups split by
/// [`BAR_SEPARATOR`]: the live run (spinner, running word, elapsed), the
/// status parts (model bold, context coloured by how full it is, the
/// folder), then the provider, the connection word (no address), the goal,
/// and the key hint last. Empty groups are left out.
pub fn status_bar(m: &Model) -> Vec<BarSegment> {
    status_bar_on(m, false)
}

/// [`status_bar`], without the model and the provider while the open screen
/// is about choosing them ([`NavView::chooses_model`]).
pub fn status_bar_on(m: &Model, chooses_model: bool) -> Vec<BarSegment> {
    use teumi_mobile_core::view::StatusKind;
    let seg = |token: &'static str, bold: bool, text: &str| BarSegment {
        token,
        bold,
        text: text.to_string(),
    };
    let mut groups: Vec<Vec<BarSegment>> = Vec::new();
    let live = [m.spinner.as_str(), m.running.as_str(), m.elapsed.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if m.is_running && !live.is_empty() {
        groups.push(vec![seg("warning", true, &live)]);
    }
    let parts: Vec<BarSegment> = if m.status_parts.is_empty() {
        (!m.status_line.is_empty())
            .then(|| seg("foreground", false, &m.status_line))
            .into_iter()
            .collect()
    } else {
        m.status_parts
            .iter()
            .filter(|p| !chooses_model || p.kind != StatusKind::Model)
            .map(|p| match p.kind {
                StatusKind::Model => seg("primary", true, &p.text),
                StatusKind::Usage => seg("foreground", false, &p.text),
                StatusKind::Setting => seg("muted-foreground", false, &p.text),
                StatusKind::Context => seg("success", false, &p.text),
                StatusKind::ContextHigh => seg("destructive", true, &p.text),
                StatusKind::Warning => seg("warning", false, &p.text),
                StatusKind::Folder => seg("info", false, &p.text),
            })
            .collect()
    };
    groups.push(parts);
    let connection = m.connection.split(HEADER_SEPARATOR).next().unwrap_or("");
    let mut about = Vec::new();
    if !m.provider.is_empty() && !chooses_model {
        about.push(seg("muted-foreground", false, &m.provider));
    }
    if !connection.is_empty() {
        let token = if connection == "connected" { "muted-foreground" } else { "warning" };
        about.push(seg(token, false, connection));
    }
    if !m.goal.is_empty() {
        about.push(seg("info", false, &m.goal));
    }
    groups.push(about);
    if !m.is_running && !live.is_empty() {
        groups.push(vec![seg("muted-foreground", false, &live)]);
    }
    if !m.hint.is_empty() {
        groups.push(vec![seg("dim", false, &m.hint)]);
    }
    let mut out = Vec::new();
    for group in groups.into_iter().filter(|g| !g.is_empty()) {
        if !out.is_empty() {
            out.push(seg("dim", false, BAR_SEPARATOR));
        }
        for (index, part) in group.into_iter().enumerate() {
            if index > 0 {
                out.push(seg("dim", false, HEADER_SEPARATOR));
            }
            out.push(part);
        }
    }
    if out.len() > BAR_SLOTS {
        let rest: String = out[BAR_SLOTS - 1..].iter().map(|s| s.text.as_str()).collect();
        out.truncate(BAR_SLOTS - 1);
        out.push(seg("muted-foreground", false, &rest));
    }
    out
}

/// The status line's facts as one text, without the model while the open
/// screen is about choosing one.
pub fn status_facts(m: &Model, chooses_model: bool) -> String {
    use teumi_mobile_core::view::StatusKind;
    if !chooses_model || m.status_parts.is_empty() {
        return m.status_line.clone();
    }
    let facts = m.status_parts.iter().filter(|p| p.kind != StatusKind::Model);
    facts.map(|p| p.text.as_str()).collect::<Vec<_>>().join(HEADER_SEPARATOR)
}

fn bar_at(model: Signal<Model>, nav: Signal<NavView>, slot: usize) -> Option<BarSegment> {
    let chooses_model = nav.with(NavView::chooses_model);
    model.with(|m| status_bar_on(m, chooses_model).into_iter().nth(slot))
}

/// The terminal's one-line status bar ([`status_bar`]): one paragraph of
/// fixed run slots, two per slot (normal and bold; only one has text).
pub(crate) fn status_bar_line(model: Signal<Model>, nav: Signal<NavView>) -> impl IntoElement {
    let mut line = text("");
    for slot in 0..BAR_SLOTS {
        let normal = text(move || {
            bar_at(model, nav, slot).filter(|s| !s.bold).map(|s| s.text).unwrap_or_default()
        })
        .text_color(move || token_ink(bar_at(model, nav, slot).map_or("foreground", |s| s.token)));
        let bold = text(move || {
            bar_at(model, nav, slot).filter(|s| s.bold).map(|s| s.text).unwrap_or_default()
        })
        .font_weight(FontWeight::BOLD)
        .text_color(move || token_ink(bar_at(model, nav, slot).map_or("foreground", |s| s.token)));
        line = line.child(normal).child(bold);
    }
    line
}

/// Up to `max` rows of `rows(model)`, one text element per slot. A slot
/// shows only while its row exists, so the layout stays fixed. `token` picks
/// each row's colour token from its text.
fn row_slots(
    model: Signal<Model>,
    max: usize,
    rows: fn(&Model) -> Vec<String>,
    token: fn(&str) -> &'static str,
    italic: bool,
) -> impl IntoElement {
    let mut column = view().flex_col();
    for i in 0..max {
        column = column.child(when(
            move || model.with(|m| rows(m).len() > i),
            move || {
                let line =
                    text(move || model.with(|m| rows(m).get(i).cloned().unwrap_or_default()))
                        .text_color(move || {
                            token_ink(token(
                                &model.with(|m| rows(m).get(i).cloned().unwrap_or_default()),
                            ))
                        });
                if italic {
                    line.italic()
                } else {
                    line
                }
            },
        ));
    }
    column
}

fn plain_token(_: &str) -> &'static str {
    style_token(Style::Plain)
}

fn dim_token(_: &str) -> &'static str {
    style_token(Style::Meta)
}

fn tool_token(_: &str) -> &'static str {
    style_token(Style::Tool)
}

fn attachment_rows(m: &Model) -> Vec<String> {
    m.attachments.clone()
}

fn queue_rows(m: &Model) -> Vec<String> {
    m.queued
        .iter()
        .enumerate()
        .map(|(i, q)| teumi_mobile_core::view::queue_chip(i + 1, q))
        .collect()
}

/// The queue chips above the composer. On the web each chip is a button
/// that removes its message (`Dequeue` at its position); the terminal shows
/// the chips as text and removes the last with Backspace.
fn queue_chips(model: Signal<Model>, actions: UnboundedSender<UiAction>) -> impl IntoElement {
    let mut column = view().flex_col();
    for i in 0..QUEUE_SLOTS {
        let actions = actions.clone();
        column = column.child(when(
            move || model.with(|m| m.queued.len() > i),
            move || {
                let label =
                    move || model.with(|m| queue_rows(m).get(i).cloned().unwrap_or_default());
                let chip = view()
                    .child(text(label).text_color(move || token_ink(style_token(Style::Plain))));
                if WEB_CONTROLS {
                    let actions = actions.clone();
                    chip.role(AccessibilityRole::Button).on_press(move || {
                        let _ = actions.send(UiAction::Dequeue(i));
                    })
                } else {
                    chip
                }
            },
        ));
    }
    column
}

/// The live todo list's rows: the title and up to
/// `teumi_mobile_core::view::TODO_MAX_ITEMS` items plus their fold rows.
const TODO_SLOTS: usize = teumi_mobile_core::view::TODO_MAX_ITEMS + 2;

fn todo_rows(m: &Model) -> Vec<String> {
    m.todo.clone()
}

/// A todo row's colour by its mark: the title in the primary colour, the
/// item in progress in the warning colour, finished items green, blocked
/// ones red and waiting ones muted.
fn todo_token(line: &str) -> &'static str {
    match line.trim_start().chars().next() {
        Some('\u{2713}') => "success",
        Some('\u{25b8}') => "warning",
        Some('\u{2717}') => "destructive",
        Some('\u{25cb}') | Some('\u{2026}') => "muted-foreground",
        _ => "primary",
    }
}

fn steer_rows(m: &Model) -> Vec<String> {
    m.pending_steers.iter().map(|s| teumi_mobile_core::view::steer_echo(s)).collect()
}

fn plan_line_rows(m: &Model) -> Vec<String> {
    plan_rows(m.plan.as_ref().map(|p| p.lines.as_slice()).unwrap_or_default(), PLAN_LINE_SLOTS)
}

/// The plan lines the terminal block shows: all of them when they fit in
/// `slots` rows, else the first `slots - 1` and the shared `N more` row, so
/// a long plan is never cut without saying so.
pub(crate) fn plan_rows(lines: &[String], slots: usize) -> Vec<String> {
    if lines.len() <= slots {
        return lines.to_vec();
    }
    let kept = slots.saturating_sub(1);
    let mut rows = lines[..kept].to_vec();
    rows.push(teumi_mobile_core::view::more_row(lines.len() - kept));
    rows
}

/// The line index of the newest committed tool summary row, in the web's
/// one-line-per-row-line transcript ([`transcript_lines`]).
pub(crate) fn last_summary_line(history: &[RenderedRow]) -> Option<usize> {
    let at =
        history.iter().rposition(|row| matches!(row.entry, TranscriptEntry::ToolSummary { .. }))?;
    Some(history[..at].iter().map(|row| row.lines.len()).sum())
}

/// The last `TOOL_SLOTS` tool rows: the live strip shows the latest activity.
fn tool_rows(m: &Model) -> Vec<String> {
    let start = m.tool_rows.len().saturating_sub(TOOL_SLOTS);
    m.tool_rows[start..].to_vec()
}

/// The mark that opens the terminal's error row, as on a failed tool row.
pub const ERROR_MARK: &str = "\u{2717} ";

/// The note rows: the core's last note, then its last error. The error row
/// carries [`ERROR_MARK`] so it reads as an error, not as one more note.
fn note_rows(m: &Model) -> Vec<String> {
    m.notes
        .iter()
        .map(|n| {
            // The yolo notice sits in the error slot so that it does not
            // expire after two seconds; it is no error.
            if m.error.as_deref() == Some(n.as_str()) && n != teumi_view::YOLO_FIRST_RUN_NOTE {
                format!("{ERROR_MARK}{n}")
            } else {
                n.clone()
            }
        })
        .collect()
}

/// A note row's colour: an error row is destructive, other notes are dim.
fn note_token(line: &str) -> &'static str {
    if line.starts_with(ERROR_MARK) {
        "destructive"
    } else {
        style_token(Style::Meta)
    }
}

/// The live tool strip: the turn summary line, then the latest tool rows.
/// Shown while the turn has tool activity; the committed `ToolSummary` row
/// takes over in the transcript once the turn ends. On the web the summary
/// line is a button that opens the tool detail panel, and while the panel is
/// open the strip keeps the summary only: the panel shows the same rows.
fn tool_strip(
    model: Signal<Model>,
    nav: Signal<NavView>,
    actions: UnboundedSender<UiAction>,
) -> impl IntoElement {
    let line = text(move || model.with(|m| m.turn_summary.clone().unwrap_or_default()))
        .text_color(move || token_ink(tool_token("")));
    let head = if WEB_CONTROLS {
        ui_chat::summary_row(
            move || model.with(|m| m.turn_summary.clone().unwrap_or_default()),
            move || {
                let _ = actions.send(UiAction::Tools(ToolsStep::Toggle));
            },
        )
    } else {
        view().child(line)
    };
    let strip = view().flex_col().child(head);
    if WEB_CONTROLS {
        strip.child(when(
            move || nav.with(|n| n.tool_panel.is_none()),
            move || row_slots(model, TOOL_SLOTS, tool_rows, tool_row_token, false),
        ))
    } else {
        strip.child(row_slots(model, TOOL_SLOTS, tool_rows, tool_row_token, false))
    }
}

/// The tool detail panel (Ctrl+T): the title, then up to TOOL_PANEL_SLOTS
/// rows of the snapshot's `tool_detail` from the panel's top row, verbatim.
/// A live region of the web chat (the tool strip, the panel, the reasoning
/// and streaming text): the page gutter and the list width, as the rows of
/// the transcript have. The terminal's region is the child, unchanged.
fn live_column(child: impl IntoElement) -> AnyElement {
    if WEB_CONTROLS {
        ui::gutter(view().flex_col().w_full().max_w(px(ui::LIST_WIDTH)).self_center())
            .child(child)
            .into_element()
    } else {
        child.into_element()
    }
}

/// The tool detail panel. On the web it is a card: the title in caption type,
/// the detail rows in mono and indented (DESIGN.md). The terminal's rows are
/// unchanged.
/// The line above the side conversation (`/btw`): what it is, and the way
/// back to the transcript.
fn side_title(actions: UnboundedSender<UiAction>) -> AnyElement {
    let close = move || {
        let _ = actions.send(UiAction::ShowSide(false));
    };
    if WEB_CONTROLS {
        let back = ui::button(SIDE_CLOSE_LABEL, ui::Variant::Outline, ui::Size::Sm, close);
        return ui::gutter(view().flex_row().items_center().gap(px(8.0)).h(px(SIDE_TITLE_H)))
            .child(ui::caption(SIDE_TITLE).flex_1())
            .child(back)
            .into_element();
    }
    view()
        .on_press(close)
        .child(
            text(format!("{SIDE_TITLE} \u{b7} esc goes back"))
                .text_color(move || token_ink("warning")),
        )
        .into_element()
}

/// The web height of [`side_title`].
pub(crate) const SIDE_TITLE_H: f32 = 40.0;

fn tool_panel(
    model: Signal<Model>,
    nav: Signal<NavView>,
    actions: UnboundedSender<UiAction>,
) -> AnyElement {
    let top = move || nav.with(|n| n.tool_panel.unwrap_or(0));
    if WEB_CONTROLS {
        let mut rows = view().flex_col().gap(px(2.0));
        for i in 0..TOOL_PANEL_SLOTS {
            rows = rows.child(when(
                move || model.with(|m| m.tool_detail.len() > top() + i),
                move || {
                    let row = move || {
                        model.with(|m| m.tool_detail.get(top() + i).cloned().unwrap_or_default())
                    };
                    text(row)
                        .font_family(crate::screens::MONO_STACK)
                        .text_size(px(13.0))
                        .line_height(px(18.2))
                        .text_color(move || token_ink(tool_row_token(&row())))
                        .pl(px(16.0))
                },
            ));
        }
        // The title is the panel's own toggle: a touch closes the panel
        // without needing the live strip (gone once the turn has ended).
        let title = ui_chat::summary_row(
            move || model.with(|m| m.tool_title.clone()),
            move || {
                let _ = actions.send(UiAction::Tools(ToolsStep::Toggle));
            },
        );
        return ui::card_list(view().flex_col().gap(px(4.0)).p(px(12.0)).child(title).child(rows))
            .into_element();
    }
    let mut column = view().flex_col().child(
        text(move || model.with(|m| m.tool_title.clone()))
            .text_color(move || token_ink(tool_token(""))),
    );
    for i in 0..TOOL_PANEL_SLOTS {
        column = column.child(when(
            move || model.with(|m| m.tool_detail.len() > top() + i),
            move || {
                let row = move || {
                    model.with(|m| m.tool_detail.get(top() + i).cloned().unwrap_or_default())
                };
                text(row).text_color(move || token_ink(tool_row_token(&row())))
            },
        ));
    }
    column.into_element()
}

/// The answers to a plan in one line, the key before the first.
fn plan_option_row(labels: &[String]) -> String {
    format!("{PLAN_KEY} {}", labels.join("   "))
}

/// One option of a decision: a text line on the terminal (key hint and the
/// core's label), a tappable button on the web (the core's label only).
fn option_cell(
    label: impl Fn() -> String + 'static,
    token: &'static str,
    actions: UnboundedSender<UiAction>,
    action: impl Fn() -> Option<UiAction> + 'static,
) -> impl IntoElement {
    let cell = view().child(text(label).text_color(move || token_ink(token)));
    if WEB_CONTROLS {
        cell.role(AccessibilityRole::Button).px(px(8.0)).on_press(move || {
            // The same type-ahead window as the keys: a tap on a fresh
            // prompt (a double tap on send, say) decides nothing.
            if prompt_guard_open(Instant::now()) {
                return;
            }
            let Some(action) = action() else { return };
            arm_plan_clear(&action);
            let _ = actions.send(action);
        })
    } else {
        cell
    }
}

fn plan_block(model: Signal<Model>, actions: UnboundedSender<UiAction>) -> impl IntoElement {
    let option = move |i: usize| {
        let label = move || {
            model.with(|m| {
                let label =
                    m.plan.as_ref().and_then(|p| p.labels.get(i).cloned()).unwrap_or_default();
                if WEB_CONTROLS {
                    label
                } else {
                    plan_option_row(&[label])
                }
            })
        };
        let token = if i == 0 { style_token(Style::Bold) } else { style_token(Style::Plain) };
        let actions = actions.clone();
        option_cell(label, token, actions, move || model.with(|m| m.plan.as_ref()?.picked(i)))
    };
    let lines = view().flex_col().child(row_slots(
        model,
        PLAN_LINE_SLOTS,
        plan_line_rows,
        plain_token,
        false,
    ));
    let row = if WEB_CONTROLS {
        view().flex_col().child(option(0)).child(option(1)).child(option(2)).child(option(3))
    } else {
        view().child(text(move || {
            model.with(|m| m.plan.as_ref().map(|p| plan_option_row(&p.labels)).unwrap_or_default())
        }))
    };
    lines.child(row).child(
        text(move || model.with(|m| m.plan.as_ref().map(|p| p.hint.clone()).unwrap_or_default()))
            .text_color(move || token_ink("muted-foreground")),
    )
}

fn approval_strip(model: Signal<Model>, actions: UnboundedSender<UiAction>) -> impl IntoElement {
    let option = move |slot: ApprovalSlot| {
        let at = move || model.with(|m| m.approval.as_ref().and_then(|a| slot.index(&a.labels)));
        let label = move || {
            model.with(|m| {
                m.approval
                    .as_ref()
                    .and_then(|a| {
                        let i = slot.index(&a.labels)?;
                        let label = a.labels.get(i)?;
                        Some(if WEB_CONTROLS {
                            label.clone()
                        } else {
                            format!("{} {label}", decision_keys(a.labels.len()).get(i)?)
                        })
                    })
                    .unwrap_or_default()
            })
        };
        let token = match slot {
            ApprovalSlot::Once => style_token(Style::Bold),
            ApprovalSlot::Deny => "destructive",
            _ => style_token(Style::Plain),
        };
        let actions = actions.clone();
        // A slot with no option is not on screen, so it cannot be pressed.
        option_cell(label, token, actions, move || {
            at().and_then(|i| model.with(|m| m.approval.as_ref().and_then(|a| a.decide(i))))
        })
    };
    let command = option.clone();
    view()
        .flex_col()
        .child(text(move || {
            model.with(|m| m.approval.as_ref().map(|a| a.tool.clone()).unwrap_or_default())
        }))
        .child(text(move || {
            model.with(|m| m.approval.as_ref().map(|a| a.args_summary.clone()).unwrap_or_default())
        }))
        .child(preview_rows(model))
        .child(
            text(move || {
                model.with(|m| m.approval.as_ref().map(|a| a.hint.clone()).unwrap_or_default())
            })
            .text_color(move || token_ink(style_token(Style::Meta))),
        )
        .child(if WEB_CONTROLS {
            view()
                .flex_row()
                .child(option(ApprovalSlot::Once))
                .child(option(ApprovalSlot::All))
                .child(option(ApprovalSlot::Tool))
                .child(option(ApprovalSlot::Deny))
        } else {
            // The terminal has no gap between flex children: a spacer keeps
            // `y allow once`, `a allow all`, `s allow <tool> for session`
            // and `n deny` apart.
            view()
                .flex_row()
                .child(option(ApprovalSlot::Once))
                .child(text(APPROVAL_OPTION_GAP))
                .child(option(ApprovalSlot::All))
                .child(text(APPROVAL_OPTION_GAP))
                .child(option(ApprovalSlot::Tool))
                .child(text(APPROVAL_OPTION_GAP))
                .child(option(ApprovalSlot::Deny))
        })
        // On its own row: it names the command, and would push deny off a
        // narrow terminal.
        .child(when(move || offers_command(model), move || command(ApprovalSlot::Command)))
}

/// One place on the approval prompt. The options come in protocol order and
/// a call may offer five instead of four, or two, so each place finds its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalSlot {
    Once,
    All,
    Tool,
    /// Always allow this command: the fourth of five.
    Command,
    /// Always the last.
    Deny,
}

impl ApprovalSlot {
    pub(crate) fn index(self, labels: &[String]) -> Option<usize> {
        match self {
            ApprovalSlot::Once => Some(0),
            ApprovalSlot::All => (labels.len() > 2).then_some(1),
            ApprovalSlot::Tool => (labels.len() > 3).then_some(2),
            ApprovalSlot::Command => (labels.len() > 4).then_some(3),
            ApprovalSlot::Deny => labels.len().checked_sub(1),
        }
    }
}

/// Whether the pending approval offers to remember its command.
pub(crate) fn offers_command(model: Signal<Model>) -> bool {
    offers(model, ApprovalSlot::Command)
}

/// Whether the pending approval has an option at this place.
pub(crate) fn offers(model: Signal<Model>, slot: ApprovalSlot) -> bool {
    model.with(|m| m.approval.as_ref().is_some_and(|a| slot.index(&a.labels).is_some()))
}

/// The hint row of an approval: the steer hint, then the time left when the
/// deadline is near.
fn approval_hint(deadline_ms: Option<u64>, now_ms: u64) -> String {
    match teumi_mobile_core::view::approval_deadline_note(deadline_ms, now_ms) {
        Some(note) => format!("{} \u{b7} {note}", teumi_mobile_core::view::APPROVAL_STEER_HINT),
        None => teumi_mobile_core::view::APPROVAL_STEER_HINT.to_string(),
    }
}

/// Unix milliseconds now (the approval deadline's clock).
/// Goes through `teumi_view::now_epoch_ms`, because `SystemTime::now`
/// panics on wasm32-unknown-unknown (the web viewer).
fn unix_ms_now() -> u64 {
    teumi_view::now_epoch_ms().unwrap_or(0)
}

/// The approval's diff rows, one line each (clipped, never wrapped, so the
/// strip keeps its height): removed text destructive, added text success,
/// the "more lines" row dim.
fn preview_rows(model: Signal<Model>) -> impl IntoElement {
    let row = |m: &Model, i: usize| {
        m.approval.as_ref().and_then(|a| a.preview.get(i).cloned()).unwrap_or_default()
    };
    let mut column = view().flex_col();
    for i in 0..PREVIEW_SLOTS {
        column = column.child(when(
            move || model.with(|m| m.approval.as_ref().is_some_and(|a| a.preview.len() > i)),
            move || {
                text(move || model.with(|m| row(m, i)))
                    .number_of_lines(1u32)
                    .text_overflow(nsh_core::EllipsizeMode::Clip)
                    .text_color(move || token_ink(preview_token(&model.with(|m| row(m, i)))))
            },
        ));
    }
    column
}

/// A diff row's colour token, by its mark.
fn preview_token(line: &str) -> &'static str {
    if line.starts_with("- ") {
        "destructive"
    } else if line.starts_with("+ ") {
        "success"
    } else {
        style_token(Style::Meta)
    }
}

/// The space between the terminal approval strip's options.
const APPROVAL_OPTION_GAP: &str = "   ";

/// The web-only composer controls: Queue beside the composer (queues the
/// composer text, as Alt+Enter does), and Stop while a turn runs.
/// The attach control's label (web): the shared word.
pub(crate) use teumi_view::ATTACH_LABEL;

/// Opens the browser's file chooser (web). The terminal has no chooser: its
/// image path is Ctrl+V.
#[cfg(not(terminal))]
pub(crate) fn open_file_picker(actions: UnboundedSender<UiAction>) {
    crate::device::open_file_picker(actions);
}

#[cfg(terminal)]
pub(crate) fn open_file_picker(_actions: UnboundedSender<UiAction>) {}

fn composer_controls(
    model: Signal<Model>,
    draft: Signal<String>,
    actions: UnboundedSender<UiAction>,
) -> impl IntoElement {
    let queue_actions = actions.clone();
    let queue = move || {
        let queue_actions = queue_actions.clone();
        view()
            .role(AccessibilityRole::Button)
            .px(px(8.0))
            .on_press(move || {
                let task = draft_text().trim().to_string();
                if task.is_empty() {
                    return;
                }
                set_draft("");
                draft.set(String::new());
                let _ = queue_actions.send(UiAction::Queue(task));
            })
            .child(text(QUEUE_LABEL).text_color(move || token_ink(style_token(Style::Plain))))
    };
    let attach_actions = actions.clone();
    let attach = move || {
        let attach_actions = attach_actions.clone();
        view()
            .role(AccessibilityRole::Button)
            .px(px(8.0))
            .on_press(move || open_file_picker(attach_actions.clone()))
            .child(text(ATTACH_LABEL).text_color(move || token_ink(style_token(Style::Plain))))
    };
    let stop = move || {
        let stop_actions = actions.clone();
        view()
            .role(AccessibilityRole::Button)
            .px(px(8.0))
            .on_press(move || {
                let _ = stop_actions.send(UiAction::Interrupt);
            })
            .child(text(STOP_LABEL).text_color(move || token_ink("warning")))
    };
    view()
        .flex_row()
        .child(when(move || WEB_CONTROLS, queue))
        .child(when(move || WEB_CONTROLS, attach))
        .child(when(move || WEB_CONTROLS && model.with(|m| m.is_running), stop))
}

/// The transcript's height: on the web the chrome of the chat (the bar, the
/// dock and its popovers), on the terminal the fixed reserve.
fn transcript_height(
    window: f32,
    model: Signal<Model>,
    nav: Signal<NavView>,
    draft: Signal<String>,
    details: bool,
) -> f32 {
    if WEB_CONTROLS {
        crate::ui_chat::transcript_px(window, model, nav, draft, details)
    } else {
        transcript_px(
            window,
            nav.with(|n| n.tool_panel.is_some()),
            draft.with(|d| d.matches('\n').count() + 1),
        )
    }
}

/// The chat body: the transcript, the live strips and the decision blocks and
/// the composer. The status surface and navigation are drawn around it by
/// `screens::frame`. `actions` receives the composer's own actions (Send,
/// Queue, Compact) and the web controls' actions; decisions, interrupts and
/// plan answers from the keys come from the host's key routing. On the web
/// the transcript, the dock and its popovers are `ui_chat`'s; the terminal
/// keeps its own rows.
pub fn screen(
    model: Signal<Model>,
    draft: Signal<String>,
    nav: Signal<NavView>,
    window_h: Signal<f32>,
    details: Signal<bool>,
    actions: UnboundedSender<UiAction>,
) -> AnyElement {
    let submit_actions = actions.clone();
    let list_ref = element_ref();
    // The last scroll step the view applied (SCROLL_SEQ).
    let applied_scroll = Rc::new(std::cell::Cell::new(0u64));
    let height = move || transcript_height(window_h.get(), model, nav, draft, details.get());
    let visible_rows = signal(VISIBLE_ROWS.load(Ordering::SeqCst));
    // The rows between the view and the newest one now (the nav view holds
    // the count of the last scroll step; rows may have arrived since).
    let offset_now = signal(0usize);
    if WEB_CONTROLS {
        effect(move || {
            let rows = (height() / COMPOSER_LINE_H).max(1.0) as usize;
            VISIBLE_ROWS.store(rows, Ordering::SeqCst);
            visible_rows.set(rows);
        });
    } else {
        // The terminal gives the list the rows the chrome leaves, so where it
        // is comes from the layout. Its rows are one cell high each.
        let applied = applied_scroll.clone();
        watch_scroll(
            move || list_ref.node(),
            move |at| {
                let rows = |points: Points| (points.0 / CELL_H).round().max(0.0) as usize;
                let visible = rows(at.size.height).max(1);
                let (first, total) = (rows(at.offset.y), rows(at.content_size.height));
                let offset = sync_view(first, visible, total, applied.get());
                if visible_rows.get_untracked() != visible {
                    visible_rows.set(visible);
                }
                if offset_now.get_untracked() != offset {
                    offset_now.set(offset);
                }
            },
        );
    }
    effect(move || {
        let lines = model.with(|m| m.lines.len());
        let seq = nav.with(|n| n.scroll_seq);
        let offset = set_line_total(lines);
        if offset_now.get_untracked() != offset {
            offset_now.set(offset);
        }
        if seq == applied_scroll.get() {
            return;
        }
        applied_scroll.set(seq);
        if offset == 0 {
            list_ref.scroll_to_end(false);
        } else if !WEB_CONTROLS && offset + visible_rows.get_untracked() >= lines {
            // The hint row appears with the first step up and takes a row
            // from the list: at the top, the first row leads.
            list_ref.scroll_to_index(0, Percentage(0.0), Points(0.0), false);
        } else {
            // The row `offset` lines above the newest sits at the bottom edge.
            let index = (lines.saturating_sub(1)).saturating_sub(offset);
            list_ref.scroll_to_index(index as u32, Percentage(1.0), Points(0.0), false);
        }
    });
    // Enter sends (the same path as the send control, below); the composer
    // keeps focus, so the next line can be typed at once.
    let submit: Rc<dyn Fn(&str)> = {
        let actions = submit_actions.clone();
        Rc::new(move |s: &str| {
            // The old TUI's line continuation: a line ending in a backslash
            // turns the backslash into a line break and does not submit.
            if let Some(head) = s.strip_suffix('\\') {
                let next = format!("{head}\n");
                set_draft(&next);
                draft.set(next);
                return;
            }
            let task = s.trim().to_string();
            set_draft("");
            draft.set(String::new());
            if nav.with(|n| n.screen == Screen::Agent) {
                // The agent screen's composer steers the open agent (while it runs).
                let agent =
                    nav.with(|n| n.agent.as_ref().filter(|a| a.running).map(|a| a.id.clone()));
                if let (Some(agent), false) = (agent, task.is_empty()) {
                    let _ = actions.send(UiAction::SteerAgent { agent, text: task });
                }
                return;
            }
            if !task.is_empty() {
                record_sent(&task);
            }
            // With the side conversation open, words are its next question.
            if model.with(|m| m.side) && !task.starts_with('/') {
                if !task.is_empty() {
                    let _ = actions.send(UiAction::AskSide(task));
                }
                return;
            }
            // A pending approval and plain text: deny the call and steer.
            // Slash commands and `!` shell lines keep their own meaning.
            let plain =
                !task.is_empty() && !task.starts_with('/') && parse_shell_input(&task).is_none();
            let approval = model.with(|m| m.approval.as_ref().map(|a| a.request_id.clone()));
            let action = match approval {
                Some(request_id) if plain => UiAction::DenySteer { request_id, text: task.clone() },
                // A typed note sent while a plan waits revises the plan with
                // it, from the send control as from Enter ([`route_key`]).
                None if plain && model.with(|m| m.plan.is_some()) => plan_answer_for(false, &task),
                _ => submit_action(&task),
            };
            if !action_is_empty(&action) {
                let _ = actions.send(action);
            }
        })
    };
    let queue: Rc<dyn Fn()> = {
        let actions = submit_actions.clone();
        Rc::new(move || {
            let task = draft_text().trim().to_string();
            if task.is_empty() {
                return;
            }
            set_draft("");
            draft.set(String::new());
            let _ = actions.send(UiAction::Queue(task));
        })
    };
    let on_submit = submit.clone();
    let composer = input()
        // A phone's keyboard comes when the box is tapped, and its return key
        // makes a line: the send control sends.
        .auto_focus(!PHONE)
        // Shift+Enter and Ctrl+J add a line (NSH's multiline input), and a
        // pasted block lands whole in the composer.
        .multiline(true)
        .max_h(px(COMPOSER_MAX_LINES as f32 * if WEB_CONTROLS { 24.0 } else { COMPOSER_LINE_H }))
        .submit_behavior(if PHONE { SubmitBehavior::Newline } else { SubmitBehavior::Submit })
        .placeholder(COMPOSER_PLACEHOLDER)
        .value(move || draft.get())
        .on_change(move |s: &str| {
            set_draft(s);
            draft.set(s.to_string());
        })
        .on_submit(move |s: &str| on_submit(s));
    let cell_actions = actions.clone();
    let list = list(
        move || model.with(|m| m.lines.len()),
        move |at: Position| -> AnyElement {
            if WEB_CONTROLS {
                crate::ui_chat::cell(model, at, cell_actions.clone()).into_element()
            } else {
                transcript_row(model, at).into_element()
            }
        },
    )
    .element_ref(&list_ref)
    // Opens at the newest row and stays there while it is at the end;
    // scrolled up, what is visible stays put as rows arrive.
    .initial_scroll_at_end()
    // The web's rows differ in height (cards, code blocks) and the dock
    // grows by more than a line at once (the approval sheet), so it follows
    // from further away than the terminal's one-line rows need.
    // Less than a row there: one row up is scrolled up, and stays.
    .follow_end(px(if WEB_CONTROLS { 320.0 } else { CELL_H / 2.0 }))
    // The terminal's rows are a line each, so its estimate is the size: the
    // list can say where it is (`sync_view`) before it has drawn every row.
    .estimated_item_size(px(if WEB_CONTROLS { 50.0 } else { CELL_H }));
    // A phone scrolls the list itself, and it takes what the dock leaves.
    // Elsewhere it has an explicit height: a flex-grown virtual list gets zero
    // rows in NSH 0.5.1 (spikes/nsh-tui/RESULTS.md, section 4). On the web it
    // follows the window less the chrome, so the composer stays on screen (the
    // page itself does not scroll).
    let list = match PHONE {
        true => {
            list.flex_1().min_h(px(0.0)).keyboard_dismiss_mode(KeyboardDismissMode::Interactive)
        }
        false => list.h(move || px(height())),
    };
    let scroll_hint = when(
        move || offset_now.get() > 0,
        move || {
            text(move || {
                let offset = offset_now.get();
                let total = model.with(|m| m.lines.len());
                let visible = visible_rows.get();
                scrolled_up_hint(lines_above(total, offset, visible))
            })
            .text_color(move || token_ink("muted-foreground"))
        },
    );
    let new_below = when(
        move || nav.with(|n| n.new_below) && offset_now.get() > 0,
        move || text(NEW_OUTPUT_BELOW_LABEL).text_color(move || token_ink("warning")),
    );
    let side_panel = when(move || model.with(|m| m.side), {
        let actions = actions.clone();
        move || side_title(actions.clone())
    });
    let agent_panel = when(move || nav.with(|n| n.screen == Screen::Agent), {
        let actions = actions.clone();
        move || crate::screens::agent_panel(nav, actions.clone())
    });
    if WEB_CONTROLS {
        return view()
            .flex_col()
            .when(PHONE, |v| v.flex_1().min_h(px(0.0)).w_full())
            .when(!PHONE, |v| v.size_full())
            .child(agent_panel)
            .child(side_panel)
            .child(list)
            .child(scroll_hint)
            .child(new_below)
            .child(live_column(when(move || nav.with(|n| n.tool_panel.is_some()), {
                let actions = actions.clone();
                move || tool_panel(model, nav, actions.clone())
            })))
            .child(live_column(when(move || model.with(|m| m.turn_summary.is_some()), {
                let actions = actions.clone();
                move || tool_strip(model, nav, actions.clone())
            })))
            .child(live_column(swarm_slots(model, nav, actions.clone())))
            .child(live_column(row_slots(model, STEER_SLOTS, steer_rows, dim_token, true)))
            .child(live_column(when(
                move || model.with(|m| !m.reasoning.is_empty()),
                move || crate::ui_chat::live_text(model, true),
            )))
            .child(live_column(when(
                move || model.with(|m| !m.streaming.is_empty()),
                move || crate::ui_chat::live_text(model, false),
            )))
            .child(crate::ui_chat::dock(
                model,
                draft,
                nav,
                actions.clone(),
                composer,
                crate::ui_chat::Hooks { submit, queue },
            ))
            .into_element();
    }
    view()
        .flex_col()
        .size_full()
        .child(agent_panel)
        .child(side_panel)
        .child(list)
        .child(scroll_hint)
        .child(new_below)
        .child(when(move || nav.with(|n| n.tool_panel.is_some()), {
            let actions = actions.clone();
            move || tool_panel(model, nav, actions.clone())
        }))
        .child(when(move || model.with(|m| m.turn_summary.is_some()), {
            let actions = actions.clone();
            move || tool_strip(model, nav, actions.clone())
        }))
        .child(swarm_slots(model, nav, actions.clone()))
        .child(row_slots(model, ATTACH_SLOTS, attachment_rows, dim_token, true))
        .child(row_slots(model, NOTE_SLOTS, note_rows, note_token, true))
        .child(row_slots(model, STEER_SLOTS, steer_rows, dim_token, true))
        .child(when(
            move || model.with(|m| !m.reasoning.is_empty()),
            move || {
                text(move || model.with(|m| m.reasoning.clone()))
                    .text_color(move || token_ink("muted-foreground"))
            },
        ))
        .child(when(
            move || model.with(|m| !m.streaming.is_empty()),
            move || {
                text(move || model.with(|m| assistant_marked(&m.streaming)))
                    .text_color(move || token_ink("foreground"))
            },
        ))
        .child(row_slots(model, TODO_SLOTS, todo_rows, todo_token, false))
        .child(when(move || model.with(|m| m.approval.is_some()), {
            let actions = actions.clone();
            move || approval_strip(model, actions.clone())
        }))
        .child(when(move || model.with(|m| m.plan.is_some()), {
            let actions = actions.clone();
            move || plan_block(model, actions.clone())
        }))
        .child(slash_list(draft, nav, actions.clone()))
        .child(queue_chips(model, actions.clone()))
        .child(composer_box(composer))
        .child(composer_controls(model, draft, actions))
        .into_element()
}

/// The terminal composer's prompt mark, before the first line.
pub const PROMPT_GLYPH: &str = "\u{276f} ";

/// The terminal composer: a rule above and below, the prompt mark, then the
/// input. The status surface sits under it (`screens::chat_frame`), so what
/// you type and what the session is doing are read in one place.
fn composer_box(composer: impl IntoElement) -> impl IntoElement {
    view()
        .flex_col()
        .w_full()
        .child(rule())
        .child(
            view()
                .flex_row()
                .w_full()
                .child(text(PROMPT_GLYPH).text_color(move || token_ink(style_token(Style::Bold))))
                .child(view().flex_1().child(composer)),
        )
        .child(rule())
}

/// A horizontal rule across the terminal: one line of box drawing, clipped
/// to the width (NSH's terminal draws no border on a small box).
fn rule() -> impl IntoElement {
    text(RULE_LINE.as_str())
        .number_of_lines(1u32)
        .text_overflow(nsh_core::EllipsizeMode::Clip)
        .text_color(move || token_ink("muted-foreground"))
}

/// Wider than any terminal; `rule` clips it.
static RULE_LINE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| "\u{2500}".repeat(512));

/// The live sub-agent rows. On the web each row is a button that opens its
/// agent screen; Ctrl+A opens the first agent and, pressed again on the
/// agent screen, the next one (any agent is reachable from the keys).
fn swarm_slots(
    model: Signal<Model>,
    nav: Signal<NavView>,
    actions: UnboundedSender<UiAction>,
) -> impl IntoElement {
    let mut column = view().flex_col();
    for i in 0..SWARM_SLOTS {
        let actions = actions.clone();
        column = column.child(when(
            move || model.with(|m| m.swarm_rows.len() > i),
            move || {
                let press = actions.clone();
                let line =
                    text(move || model.with(|m| m.swarm_rows.get(i).cloned().unwrap_or_default()))
                        .text_color(move || token_ink(tool_token("")));
                let row = view().child(line);
                if WEB_CONTROLS {
                    row.role(AccessibilityRole::Button).on_press(move || {
                        if let Some(id) = nav.with(|n| n.agents.get(i).map(|a| a.id.clone())) {
                            let _ = press.send(UiAction::Nav(NavStep::OpenAgent(id)));
                        }
                    })
                } else {
                    row
                }
            },
        ));
    }
    column
}

/// The first row of the suggestions window: `slots` rows around `selected`.
pub(crate) fn slash_start(len: usize, selected: usize, slots: usize) -> usize {
    if len <= slots {
        0
    } else {
        selected.saturating_sub(slots - 1).min(len - slots)
    }
}

/// A suggestion's text: the selected one carries `> `.
pub(crate) fn slash_row_label(row: &str, selected: bool) -> String {
    format!("{}{row}", if selected { "> " } else { "  " })
}

/// The terminal's command rows: the usage padded to one column (the widest
/// usage, at most [`SLASH_USAGE_W`]), two spaces, then the description.
/// `@file` rows are shown as they are.
pub fn slash_display_rows(items: &suggest::Items) -> Vec<String> {
    if items.columns.is_empty() {
        return items.rows.clone();
    }
    let width = items
        .columns
        .iter()
        .map(|(usage, _)| usage.chars().count())
        .max()
        .unwrap_or(0)
        .min(SLASH_USAGE_W);
    items.columns.iter().map(|(usage, about)| format!("{usage:<width$}  {about}")).collect()
}

/// The footer under a list window: how many rows sit above and below it.
pub fn slash_more_label(len: usize, start: usize, slots: usize) -> String {
    let above = start;
    let below = len.saturating_sub(start + slots);
    match (above, below) {
        (0, 0) => String::new(),
        (0, b) => format!("\u{2193} {b} more"),
        (a, 0) => format!("\u{2191} {a} more"),
        (a, b) => format!("\u{2191} {a} \u{b7} \u{2193} {b} more"),
    }
}

/// The suggestions above the composer: command suggestions (`usage - about`)
/// or `@file` paths, the selected one marked with `> `, a window of
/// SLASH_SLOTS rows around the selection. Esc hides them. On the web a tap
/// completes a command. The terminal aligns the command column, keeps each
/// row to one line, colours the selection and counts the rows out of view.
fn slash_list(
    draft: Signal<String>,
    nav: Signal<NavView>,
    actions: UnboundedSender<UiAction>,
) -> impl IntoElement {
    let items = move || suggest::for_draft(&draft.get());
    let start =
        move || slash_start(items().names.len(), nav.with(|n| n.slash_selected), SLASH_SLOTS);
    let mut column = view().flex_col();
    for i in 0..SLASH_SLOTS {
        let actions = actions.clone();
        column = column.child(when(
            move || !nav.with(|n| n.slash_hidden) && items().names.len().min(SLASH_SLOTS) > i,
            move || {
                let press = actions.clone();
                let label = move || {
                    let at = start() + i;
                    let selected = nav.with(|n| n.slash_selected) == at;
                    items().rows.get(at).map(|r| slash_row_label(r, selected)).unwrap_or_default()
                };
                if !WEB_CONTROLS {
                    let shown = move || {
                        let at = start() + i;
                        let selected = nav.with(|n| n.slash_selected) == at;
                        slash_display_rows(&items())
                            .get(at)
                            .map(|r| {
                                if selected {
                                    format!("{PROMPT_GLYPH}{r}")
                                } else {
                                    format!("  {r}")
                                }
                            })
                            .unwrap_or_default()
                    };
                    let token = move || {
                        if nav.with(|n| n.slash_selected) == start() + i {
                            style_token(Style::Bold)
                        } else {
                            style_token(Style::Plain)
                        }
                    };
                    return view().child(
                        text(shown)
                            .number_of_lines(1u32)
                            .text_overflow(nsh_core::EllipsizeMode::Clip)
                            .text_color(move || token_ink(token())),
                    );
                }
                let row = view()
                    .child(text(label).text_color(move || token_ink(style_token(Style::Plain))));
                if WEB_CONTROLS {
                    row.role(AccessibilityRole::Button).on_press(move || {
                        if let Some(name) = items().names.get(start() + i).cloned() {
                            let _ = press.send(UiAction::Nav(NavStep::Complete(name)));
                        }
                    })
                } else {
                    row
                }
            },
        ));
    }
    column.child(when(
        move || !WEB_CONTROLS && !nav.with(|n| n.slash_hidden) && items().names.len() > SLASH_SLOTS,
        move || {
            text(move || slash_more_label(items().names.len(), start(), SLASH_SLOTS))
                .text_color(move || token_ink(style_token(Style::Meta)))
        },
    ))
}

/// An empty send is dropped; every other action goes to the driver.
fn action_is_empty(action: &UiAction) -> bool {
    matches!(action, UiAction::Send(t) | UiAction::Queue(t) if t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::Screen;

    #[test]
    fn a_committed_edit_shows_its_diff_under_the_title() {
        let event = teumi_view::ToolEvent {
            name: "edit".into(),
            title: Some("src/cart.js".into()),
            done: true,
            output: vec!["edited".into()],
            output_lines: 1,
            changes: vec![
                "- return a;".into(),
                "+ return b;".into(),
                "\u{2026} 5 more lines".into(),
            ],
            ..teumi_view::ToolEvent::default()
        };
        let lines = tool_blocks(&[], &[event], true);
        let shown: Vec<(Style, &str)> = lines.iter().map(|l| (l.style, l.text.as_str())).collect();
        assert_eq!(shown[1], (Style::Removed, "    - return a;"));
        assert_eq!(shown[2], (Style::Added, "    + return b;"));
        assert_eq!(shown[3], (Style::Dim, "    \u{2026} 5 more lines"));
        assert_eq!(shown.len(), 4, "the one-line result gives way to the diff: {shown:?}");
    }

    #[test]
    fn a_bash_call_that_changed_files_shows_a_diff_per_file_under_the_title() {
        let event = teumi_view::ToolEvent {
            name: "bash".into(),
            title: Some("sed -i s/a/c/ a.js".into()),
            done: true,
            exit: Some(0),
            output: vec!["done".into()],
            output_lines: 1,
            changes: vec!["a.js".into(), "- let a;".into(), "+ let c;".into()],
            ..teumi_view::ToolEvent::default()
        };
        let lines = tool_blocks(&[], &[event], true);
        let shown: Vec<(Style, &str)> = lines.iter().map(|l| (l.style, l.text.as_str())).collect();
        assert_eq!(shown[1], (Style::Dim, "    a.js"));
        assert_eq!(shown[2], (Style::Removed, "    - let a;"));
        assert_eq!(shown[3], (Style::Added, "    + let c;"));
        assert!(shown[4].1.contains("done"), "the output preview follows: {shown:?}");
    }

    fn assistant_rows(text: &str) -> Vec<RenderedRow> {
        vec![RenderedRow {
            entry: TranscriptEntry::Assistant { text: text.into() },
            lines: vec![text.into()],
        }]
    }

    #[test]
    fn assistant_text_wraps_to_the_terminal_and_hangs_under_the_mark() {
        let text = "A paragraph that is long enough to wrap around the edge.\n\n\
                    - a bullet that is long enough to wrap around the edge too\n\
                    | A | B |\n|---|---|\n| one fairly long cell of text | another long cell of text |";
        let history = assistant_rows(text);
        for cols in [40usize, 70, 120] {
            let lines = terminal_turns_at(transcript_lines(&history), &history, cols);
            for line in &lines {
                assert!(line.text.chars().count() < cols, "{cols}: {:?}", line.text);
            }
        }
        let lines = terminal_turns_at(transcript_lines(&history), &history, 30);
        assert!(lines[0].text.starts_with(ASSISTANT_MARK));
        assert!(lines[1].text.starts_with("  ") && !lines[1].text.starts_with(ASSISTANT_MARK));
        let bullet = lines.iter().position(|l| l.text.contains('\u{2022}')).expect("bullet");
        assert!(lines[bullet + 1].text.starts_with("    "), "{:?}", lines[bullet + 1].text);
    }

    #[test]
    fn a_large_tool_group_keeps_its_summary_and_shows_failures_and_the_tail() {
        use teumi_view::ToolEvent;
        let mut events: Vec<ToolEvent> = (0..12)
            .map(|i| ToolEvent {
                name: "glob".into(),
                done: true,
                title: Some(format!("p{i}")),
                ..ToolEvent::default()
            })
            .collect();
        events[2].is_error = true;
        events[2].output = vec!["no such directory".into()];
        events[2].output_lines = 1;
        let summary = vec![Line::new(Style::Tool, "\u{23fa} 12 tools \u{b7} glob \u{d7}12")];
        let lines = tool_blocks(&summary, &events, false);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "\u{23fa} 12 tools \u{b7} glob \u{d7}12",
                "\u{2717} glob  p2",
                "  \u{23bf} no such directory",
                "\u{2713} glob  p9",
                "\u{2713} glob  p10",
                "\u{2713} glob  p11",
            ]
        );
    }

    fn bar_text(m: &Model) -> String {
        status_bar(m).into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn the_status_bar_colours_each_part_and_keeps_the_address_out() {
        use teumi_mobile_core::view::{StatusKind, StatusPart};
        let m = Model {
            is_running: true,
            running: "running".into(),
            elapsed: "4s".into(),
            provider: "zai".into(),
            connection: "connected \u{b7} ws://127.0.0.1:7699 \u{b7} started by teumi-app".into(),
            hint: "esc to interrupt".into(),
            status_parts: vec![
                StatusPart { kind: StatusKind::Model, text: "glm-5.4".into() },
                StatusPart { kind: StatusKind::Usage, text: "2k tok".into() },
                StatusPart { kind: StatusKind::ContextHigh, text: "ctx 92%!".into() },
            ],
            ..Default::default()
        };
        assert_eq!(
            bar_text(&m),
            "running 4s \u{2502} glm-5.4 \u{b7} 2k tok \u{b7} ctx 92%! \u{2502} zai \u{b7} connected \u{2502} esc to interrupt"
        );
        let bar = status_bar(&m);
        let find = |t: &str| bar.iter().find(|s| s.text == t).cloned().expect(t);
        assert_eq!((find("glm-5.4").token, find("glm-5.4").bold), ("primary", true));
        assert_eq!((find("ctx 92%!").token, find("ctx 92%!").bold), ("destructive", true));
        assert_eq!(find("running 4s").token, "warning");
        assert_eq!(find("connected").token, "muted-foreground");
    }

    #[test]
    fn a_lost_connection_is_a_warning_and_idle_time_moves_to_the_end() {
        let m = Model {
            running: "idle".into(),
            connection: "reconnecting".into(),
            status_line: "claude-opus-5".into(),
            ..Default::default()
        };
        assert_eq!(bar_text(&m), "claude-opus-5 \u{2502} reconnecting \u{2502} idle");
        let bar = status_bar(&m);
        assert_eq!(bar.iter().find(|s| s.text == "reconnecting").unwrap().token, "warning");
    }

    #[test]
    fn the_facts_beside_a_model_choice_name_no_model() {
        use teumi_mobile_core::view::{StatusKind, StatusPart};
        let m = Model {
            provider: "zai".into(),
            status_line: "glm-5.4 \u{b7} 7 tok \u{b7} ask".into(),
            status_parts: vec![
                StatusPart { kind: StatusKind::Model, text: "glm-5.4".into() },
                StatusPart { kind: StatusKind::Usage, text: "7 tok".into() },
                StatusPart { kind: StatusKind::Setting, text: "ask".into() },
            ],
            ..Default::default()
        };
        assert_eq!(status_facts(&m, false), m.status_line);
        assert_eq!(status_facts(&m, true), "7 tok \u{b7} ask");
        let text = |chooses| -> String {
            status_bar_on(&m, chooses).into_iter().map(|s| s.text).collect()
        };
        assert!(text(false).contains("glm-5.4") && text(false).contains("zai"));
        assert!(!text(true).contains("glm-5.4") && !text(true).contains("zai"));
    }

    #[test]
    fn the_status_bar_never_drops_text_past_its_slots() {
        use teumi_mobile_core::view::{StatusKind, StatusPart};
        let parts: Vec<StatusPart> = (0..60)
            .map(|i| StatusPart { kind: StatusKind::Usage, text: format!("p{i}") })
            .collect();
        let m = Model { status_parts: parts, ..Default::default() };
        let bar = status_bar(&m);
        assert_eq!(bar.len(), BAR_SLOTS);
        assert!(bar_text(&m).ends_with("p59"));
    }

    /// Serializes the tests that touch this module's process-global state (the
    /// chat statics, the prompt guard, the clipboard offer, `link()`). Each such
    /// test holds it for its whole body. Poison is recovered: a panicking test
    /// must not fail the rest.
    pub(crate) static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const NONE: KeyFacts = KeyFacts {
        removable: false,
        approval_options: None,
        asks: None,
        plan_pending: false,
        web: false,
        queued: 0,
        screen: Screen::Chat,
        filter_active: false,
        selected_session: None,
        enter_setting: None,
        save_default: None,
        attachments: 0,
        slash_len: 0,
        slash_exact: false,
        selected_index: 0,
        selected_model: None,
        first_agent: None,
        agent_live: false,
        agent_transcript: None,
        confirming: false,
        running: false,
        side: false,
        listening: false,
        recalling: false,
        history_len: 0,
        tool_panel: false,
        file_mode: false,
        auth_keying: false,
        form_open: false,
        selected_task: None,
        guarded: false,
        scrolled_up: false,
        choices: 0,
        leaves: None,
        sign_in: None,
        auth_waiting: false,
    };

    fn approval(options: usize) -> KeyFacts {
        KeyFacts { approval_options: Some(options), ..NONE }
    }

    fn plan() -> KeyFacts {
        KeyFacts { plan_pending: true, ..NONE }
    }

    fn queued(count: usize) -> KeyFacts {
        KeyFacts { queued: count, ..NONE }
    }

    fn composer() -> Routed {
        Routed::Composer
    }

    #[test]
    fn key_names_map_to_keys() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(key_of("Enter"), Key::Enter);
        assert_eq!(key_of("Escape"), Key::Escape);
        assert_eq!(key_of("y"), Key::Char('y'));
        assert_eq!(key_of(" "), Key::Char(' '));
        assert_eq!(key_of("Backspace"), Key::Backspace);
        assert_eq!(key_of("ArrowUp"), Key::Other);
        assert_eq!(key_of("ArrowLeft"), Key::Other);
        assert_eq!(key_of(""), Key::Other);
    }

    #[test]
    fn esc_returns_a_scrolled_transcript_to_the_tail_after_everything_else() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let scrolled = KeyFacts { scrolled_up: true, ..NONE };
        assert_eq!(
            route_key(Key::Escape, false, false, scrolled.clone(), ""),
            Routed::Scroll(ScrollStep::Bottom)
        );
        // Precedence: a non-empty draft clears first, then the tail.
        assert_eq!(
            route_key(Key::Escape, false, false, scrolled.clone(), "typed"),
            Routed::ClearDraft
        );
        // A running turn is interrupted before the tail is reached.
        let running_scrolled = KeyFacts { running: true, ..scrolled.clone() };
        assert_eq!(
            route_key(Key::Escape, false, false, running_scrolled, ""),
            Routed::Action(UiAction::Interrupt)
        );
        // A pending approval is denied first.
        let pending = KeyFacts { approval_options: Some(4), ..scrolled.clone() };
        assert_eq!(route_key(Key::Escape, false, false, pending, ""), Routed::Decide(3));
        // Open suggestions close first.
        let suggesting = KeyFacts { slash_len: 4, ..scrolled };
        assert_eq!(
            route_key(Key::Escape, false, false, suggesting, "/"),
            Routed::Nav(NavStep::SlashHide)
        );
        // Idle, live, empty: nothing.
        assert_eq!(route_key(Key::Escape, false, false, NONE, ""), Routed::Ignored);
    }

    #[test]
    fn lines_above_is_what_the_view_does_not_show() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // 100 rows, 20 visible, at the tail: none above.
        assert_eq!(lines_above(100, 0, 20), 80);
        // Scrolled 30 rows up: 50 rows sit above the 20 shown.
        assert_eq!(lines_above(100, 30, 20), 50);
        assert_eq!(lines_above(10, 0, 20), 0);
    }

    fn guarded(facts: KeyFacts) -> KeyFacts {
        KeyFacts { guarded: true, ..facts }
    }

    #[test]
    fn a_fresh_prompt_ignores_its_decision_keys_and_passes_them_nowhere() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Inside the window, y / a / n and Esc (deny) are consumed: Ignored,
        // never Composer and never an action.
        for c in ['y', 'a', 's', 'n'] {
            assert_eq!(
                route_key(Key::Char(c), false, false, guarded(approval(4)), ""),
                Routed::Ignored,
                "{c}"
            );
        }
        assert_eq!(route_key(Key::Escape, false, false, guarded(approval(4)), ""), Routed::Ignored);
        assert_eq!(route_key(Key::Char('y'), false, false, guarded(plan()), ""), Routed::Ignored);
        // Keys that are not decisions still reach the composer or their own use.
        assert_eq!(route_key(Key::Char('x'), false, false, guarded(approval(4)), ""), composer());
        assert_eq!(route_key(Key::Enter, false, false, guarded(approval(4)), "x"), composer());
        assert_eq!(route_key(Key::Char('r'), false, false, guarded(approval(4)), ""), composer());
        assert_eq!(route_key(Key::Char('n'), false, false, guarded(plan()), ""), composer());
        // A chord is not a decision.
        assert_eq!(route_key(Key::Char('a'), false, true, guarded(approval(4)), ""), composer());
    }

    #[test]
    fn once_the_window_is_closed_the_same_keys_decide() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('y'), false, false, approval(4), ""), Routed::Decide(0));
        assert_eq!(route_key(Key::Escape, false, false, approval(4), ""), Routed::Decide(3));
        assert_eq!(
            route_key(Key::Char('y'), false, false, plan(), ""),
            Routed::Action(UiAction::DecidePlan { approve: true, note: None })
        );
    }

    #[test]
    fn the_guard_is_about_prompts_not_about_the_screen() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Off the chat screen the guard does not apply (no approval there).
        let settings = KeyFacts { screen: Screen::Settings, ..NONE };
        for key in [Key::Char('y'), Key::Escape] {
            assert_eq!(
                route_key(key, false, false, guarded(settings.clone()), ""),
                route_key(key, false, false, settings.clone(), ""),
                "{key:?}"
            );
        }
    }

    #[test]
    fn letters_reach_the_composer_when_nothing_is_pending() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for c in ['y', 'a', 'n', 'r', 'x', ' '] {
            assert_eq!(route_key(Key::Char(c), false, false, NONE, ""), composer(), "{c}");
        }
        assert_eq!(route_key(Key::Other, false, false, plan(), ""), composer());
    }

    #[test]
    fn transcript_leaves_the_controls_on_a_short_window() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // At 720 px the transcript is 390 px, so the composer and the
        // approval and Stop rows fit below it (e2e S4 and S7d).
        assert_eq!(fit_transcript_height(720.0), 390.0);
        assert!(fit_transcript_height(720.0) + CHROME_RESERVE_H <= 720.0);
        assert_eq!(fit_transcript_height(1200.0), TRANSCRIPT_MAX_H);
        // The open tool panel and a growing composer (up to its cap) give the
        // transcript less room; the composer's cap holds the growth.
        assert_eq!(transcript_px(930.0, false, 1), fit_transcript_height(930.0));
        assert_eq!(transcript_px(930.0, true, 1), fit_transcript_height(930.0 - TOOL_PANEL_H));
        assert_eq!(
            transcript_px(930.0, false, 40),
            transcript_px(930.0, false, COMPOSER_MAX_LINES),
            "the composer stops growing at its cap"
        );
        assert_eq!(fit_transcript_height(100.0), TRANSCRIPT_MIN_H);
    }

    fn running() -> KeyFacts {
        KeyFacts { running: true, ..NONE }
    }

    #[test]
    fn escape_with_an_approval_denies_it_before_anything_else() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Deny is the fourth decision ("n"), the last option in protocol order.
        let deny = Routed::Decide(3);
        assert_eq!(route_key(Key::Escape, false, false, approval(4), ""), deny);
        assert_eq!(
            route_key(Key::Escape, false, false, KeyFacts { running: true, ..approval(4) }, ""),
            deny
        );
        let two = route_key(Key::Escape, false, false, approval(2), "");
        assert_eq!(two, Routed::Decide(1));
        let no_options = route_key(Key::Escape, false, false, approval(0), "");
        assert_eq!(no_options, Routed::Ignored);
    }

    #[test]
    fn escape_with_a_plan_pending_does_nothing_destructive() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Escape, false, false, plan(), ""), Routed::Ignored);
        let both = KeyFacts { running: true, slash_len: 2, ..plan() };
        assert_eq!(route_key(Key::Escape, false, false, both, "/"), Routed::Ignored);
    }

    #[test]
    fn escape_closes_open_suggestions_before_it_interrupts() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let open = KeyFacts { slash_len: 2, ..running() };
        assert_eq!(
            route_key(Key::Escape, false, false, open, "/"),
            Routed::Nav(NavStep::SlashHide)
        );
    }

    #[test]
    fn escape_interrupts_a_running_turn_and_does_nothing_idle() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Escape, false, false, running(), ""),
            Routed::Action(UiAction::Interrupt)
        );
        assert_eq!(route_key(Key::Escape, false, false, NONE, ""), Routed::Ignored);
    }

    #[test]
    fn alt_enter_queues_the_draft_and_empty_or_command_drafts_do_not() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Enter, true, true, NONE, "  next task  "),
            Routed::Action(UiAction::Queue("next task".into()))
        );
        assert_eq!(route_key(Key::Enter, true, true, NONE, "   "), Routed::Ignored);
        assert_eq!(route_key(Key::Enter, true, true, NONE, "/help"), Routed::Ignored);
    }

    #[test]
    fn enter_reaches_the_composer_so_shift_enter_can_add_a_line() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Enter, false, false, approval(4), "x"), Routed::Composer);
        assert_eq!(route_key(Key::Enter, false, false, NONE, "a\nb"), Routed::Composer);
    }

    #[test]
    fn up_and_down_recall_only_on_an_empty_or_recalled_single_line() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let saved = KeyFacts { history_len: 2, ..NONE };
        assert_eq!(
            route_key(Key::Up, false, false, saved.clone(), ""),
            Routed::Recall { up: true }
        );
        // Empty history: nothing to recall.
        assert_eq!(route_key(Key::Up, false, false, NONE, ""), Routed::Ignored);
        // A typed draft is not replaced.
        assert_eq!(route_key(Key::Up, false, false, saved.clone(), "typing"), composer());
        // A recalled entry keeps the arrows, and Down returns to the draft.
        let recalled = KeyFacts { recalling: true, history_len: 2, ..NONE };
        assert_eq!(
            route_key(Key::Up, false, false, recalled.clone(), "old"),
            Routed::Recall { up: true }
        );
        assert_eq!(
            route_key(Key::Down, false, false, recalled.clone(), "edited"),
            Routed::Recall { up: false }
        );
        // Multi-line input moves between its lines.
        assert_eq!(route_key(Key::Up, false, false, saved.clone(), "a\nb"), composer());
        assert_eq!(route_key(Key::Down, false, false, recalled, "a\nb"), composer());
        // Suggestions keep the arrows while they show.
        let suggest = KeyFacts { slash_len: 2, ..saved };
        assert_eq!(
            route_key(Key::Up, false, false, suggest, "/"),
            Routed::Nav(NavStep::SlashMove(-1))
        );
    }

    #[test]
    fn page_keys_scroll_and_home_end_scroll_only_on_an_empty_composer() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::PageUp, false, false, NONE, "x"), Routed::Scroll(ScrollStep::Up));
        assert_eq!(
            route_key(Key::PageDown, false, false, NONE, ""),
            Routed::Scroll(ScrollStep::Down)
        );
        assert_eq!(route_key(Key::Home, false, false, NONE, ""), Routed::Scroll(ScrollStep::Top));
        assert_eq!(route_key(Key::End, false, false, NONE, ""), Routed::Scroll(ScrollStep::Bottom));
        // With text, Home and End move the caret.
        assert_eq!(route_key(Key::Home, false, false, NONE, "x"), composer());
        assert_eq!(route_key(Key::End, false, false, NONE, "x"), composer());
        // A chord passes to the composer.
        assert_eq!(route_key(Key::PageUp, false, true, NONE, ""), composer());
    }

    #[test]
    fn shift_tab_flips_the_approval_mode_and_caret_keys_stay_in_the_composer() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::BackTab, false, false, NONE, ""),
            Routed::Action(UiAction::CycleMode)
        );
        for key in [Key::Left, Key::Right, Key::Delete] {
            assert_eq!(route_key(key, false, false, NONE, "x"), composer());
        }
    }

    #[test]
    fn chords_pass_to_the_composer() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('a'), false, true, approval(4), ""), composer());
        assert_eq!(route_key(Key::Escape, false, true, NONE, ""), composer());
    }

    #[test]
    fn the_approval_hint_says_how_to_steer_and_when_time_runs_out() {
        assert_eq!(approval_hint(None, 0), "type to deny and steer");
        assert_eq!(approval_hint(Some(600_000), 0), "type to deny and steer");
        assert_eq!(
            approval_hint(Some(20_000), 0),
            "type to deny and steer \u{b7} auto-denies in 20s"
        );
    }

    #[test]
    fn approval_keys_decide_their_options_in_order() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('y'), false, false, approval(4), ""), Routed::Decide(0));
        assert_eq!(route_key(Key::Char('a'), false, false, approval(4), ""), Routed::Decide(1));
        assert_eq!(route_key(Key::Char('s'), false, false, approval(4), ""), Routed::Decide(2));
        assert_eq!(route_key(Key::Char('n'), false, false, approval(4), ""), Routed::Decide(3));
    }

    #[test]
    fn typing_during_an_approval_is_a_steer_not_a_decision() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Once the composer holds text, y / a / s / n are letters.
        for c in ['y', 'a', 's', 'n'] {
            assert_eq!(
                route_key(Key::Char(c), false, false, approval(4), "use"),
                composer(),
                "{c}"
            );
        }
        // Even inside the type-ahead window a letter of a typed steer is the
        // composer's, never swallowed.
        assert_eq!(
            route_key(Key::Char('a'), false, false, guarded(approval(4)), "use"),
            composer()
        );
        // Enter reaches the composer, whose submit denies and steers.
        assert_eq!(route_key(Key::Enter, false, false, approval(4), "use staging"), composer());
        // Esc still denies, text or not.
        assert_eq!(
            route_key(Key::Escape, false, false, approval(4), "use staging"),
            Routed::Decide(3)
        );
    }

    #[test]
    fn an_approval_key_beyond_the_option_count_is_the_composers() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('s'), false, false, approval(2), ""), composer());
        // The question for the screen has a yes and a no.
        assert_eq!(route_key(Key::Char('a'), false, false, approval(2), ""), composer());
        assert_eq!(route_key(Key::Char('n'), false, false, approval(2), ""), Routed::Decide(1));
        let labels = ["yes", "no"].map(String::from);
        let places = [ApprovalSlot::Once, ApprovalSlot::All, ApprovalSlot::Tool];
        assert_eq!(places.map(|p| p.index(&labels)), [Some(0), None, None]);
        assert_eq!(ApprovalSlot::Deny.index(&labels), Some(1));
    }

    #[test]
    fn an_approval_takes_precedence_over_a_plan() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let both = KeyFacts { approval_options: Some(4), plan_pending: true, ..NONE };
        assert_eq!(route_key(Key::Char('y'), false, false, both.clone(), ""), Routed::Decide(0));
        assert_eq!(route_key(Key::Char('r'), false, false, both.clone(), "note"), composer());
    }

    #[test]
    fn plan_keys_approve_and_revise_with_the_draft_as_note() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Char('y'), false, false, plan(), ""),
            Routed::Action(UiAction::DecidePlan { approve: true, note: None })
        );
        assert_eq!(
            route_key(Key::Enter, false, false, plan(), "  split the crate  "),
            Routed::Action(UiAction::DecidePlan {
                approve: false,
                note: Some("split the crate".into())
            })
        );
    }

    /// A note can hold the plan keys' letters: with text in the composer
    /// `y` and `r` are typed, not decisions.
    #[test]
    fn plan_keys_are_letters_while_a_note_is_typed() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('r'), false, false, plan(), "use postg"), composer());
        assert_eq!(route_key(Key::Char('y'), false, false, plan(), "tr"), composer());
        // Without a plan, Enter still goes to the composer.
        assert_eq!(route_key(Key::Enter, false, false, NONE, "use postgres"), composer());
    }

    #[test]
    fn a_note_to_a_plan_may_begin_with_any_letter() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // "remove step 2" lost its first letter.
        for c in ['r', 'a', 's', 'n'] {
            assert_eq!(route_key(Key::Char(c), false, false, plan(), ""), composer(), "{c}");
        }
        // Spaces are a note being started, the way to one that begins with y.
        assert_eq!(route_key(Key::Char('y'), false, false, plan(), "   "), composer());
    }

    #[test]
    fn plan_pending_leaves_other_letters_to_the_composer() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('a'), false, false, plan(), ""), composer());
        assert_eq!(route_key(Key::Char('n'), false, false, plan(), ""), composer());
    }

    #[test]
    fn the_cursor_and_delete_keys_reach_the_composer_and_never_scroll_or_recall() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for draft in ["", "one line", "a\nb"] {
            for key in [Key::Left, Key::Right, Key::Delete] {
                let facts = KeyFacts { history_len: 3, ..NONE };
                assert_eq!(
                    route_key(key, false, false, facts, draft),
                    composer(),
                    "{key:?} {draft:?}"
                );
            }
        }
    }

    #[test]
    fn up_and_down_on_a_multi_line_draft_reach_the_composer_not_recall() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for key in [Key::Up, Key::Down] {
            let facts = KeyFacts { history_len: 3, ..NONE };
            assert_eq!(route_key(key, false, false, facts, "a\nb"), composer(), "{key:?}");
        }
    }

    /// Code in a reply is often tab-indented; a tab in a drawn row leaves
    /// characters behind on the terminal (`crate::painter`).
    #[cfg(terminal)]
    #[test]
    fn replies_reach_the_terminal_without_tabs_or_escapes() {
        let reply = "```go\n\tif err {\n```\na\tb \u{1b}[31mred";
        let s = ViewModelSnapshot {
            streaming_text: reply.into(),
            history: vec![RenderedRow {
                lines: vec![reply.into()],
                entry: TranscriptEntry::Assistant { text: reply.into() },
            }],
            ..ViewModelSnapshot::default()
        };
        let m = Model::from_snapshot(&s);
        assert_eq!(m.streaming, "```go\n    if err {\n```\na    b red");
        let lines: Vec<&str> = m.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(lines, ["\u{25cf}     if err {", "  a    b red"]);
        let spans = m.lines.iter().flat_map(|l| &l.spans);
        assert!(!spans.map(|s| s.text.as_str()).any(|t| t.contains(char::is_control)));
    }

    #[test]
    fn the_reasoning_tail_is_the_last_two_lines_and_only_when_opted_in() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = ViewModelSnapshot {
            streaming_reasoning: "one\ntwo\nthree".into(),
            ..Default::default()
        };
        assert_eq!(Model::from_snapshot(&s).reasoning, "", "off by default");
        s.show_reasoning = true;
        assert_eq!(Model::from_snapshot(&s).reasoning, "two\nthree");
    }

    #[test]
    fn the_header_shows_the_first_eight_characters_of_the_session() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let id = uuid::Uuid::from_u128(0x1234_abcd_0000_4000_8000_0000_0000_0000);
        let s = ViewModelSnapshot { session_id: Some(id), ..Default::default() };
        assert_eq!(Model::from_snapshot(&s).session, "1234abcd");
        assert_eq!(Model::from_snapshot(&ViewModelSnapshot::default()).session, "");
    }

    #[test]
    fn a_first_run_welcome_names_theme_and_help_above_the_closing_blank() {
        let s = ViewModelSnapshot { model: "m1".into(), ..Default::default() };
        let plain = welcome_banner(&s, false);
        let first = welcome_banner(&s, true);
        assert_eq!(first.len(), plain.len() + 1);
        let hint = &first[first.len() - 2];
        assert!(hint.contains("/theme") && hint.contains("/help"), "{hint}");
        assert_eq!(first.last().map(String::as_str), Some(""));
        assert!(!plain.iter().any(|l| l.contains("new here")));
    }

    #[cfg(terminal)]
    #[test]
    fn git_branch_reads_head_from_the_repo_or_a_worktree() {
        let root = std::env::temp_dir().join(format!("teumi-branch-{}", std::process::id()));
        let repo = root.join("repo");
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(git_branch(nested.to_str().unwrap()).as_deref(), Some("feature/x"));

        let tree = root.join("tree");
        let meta = root.join("meta");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(meta.join("HEAD"), "ref: refs/heads/task-1\n").unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", meta.display())).unwrap();
        assert_eq!(git_branch(tree.to_str().unwrap()).as_deref(), Some("task-1"));

        std::fs::write(repo.join(".git/HEAD"), "0123abcd\n").unwrap();
        assert_eq!(git_branch(repo.to_str().unwrap()), None, "a detached HEAD names no branch");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(terminal)]
    #[test]
    fn a_blank_idle_session_shows_the_welcome_banner() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let welcome = teumi_mobile_core::view::welcome_lines("m1", env!("CARGO_PKG_VERSION"));
        let blank = ViewModelSnapshot { model: "m1".into(), ..Default::default() };
        assert_eq!(Model::from_snapshot(&blank).lines.len(), welcome.len());
        let running = ViewModelSnapshot { model: "m1".into(), running: true, ..Default::default() };
        assert!(
            Model::from_snapshot(&running).lines.is_empty(),
            "a running blank session shows nothing"
        );
    }

    #[test]
    fn change_rows_in_the_tool_panel_take_the_diff_colours() {
        assert_eq!(tool_row_token("\u{2713} edit \u{2014} 12 B"), "success");
        assert_eq!(tool_row_token("    - old line"), "destructive");
        assert_eq!(tool_row_token("    + new line"), "success");
        assert_eq!(tool_row_token("    $ cargo test"), style_token(Style::Meta));
        assert_eq!(tool_row_token("\u{25cf} bash \u{2026}"), "tool");
    }

    #[test]
    fn slash_rows_align_the_command_column() {
        let items = suggest::Items {
            file: false,
            names: vec!["help".into(), "model".into()],
            rows: Vec::new(),
            columns: vec![
                ("/help".into(), "show help".into()),
                ("/model <name>".into(), "switch model".into()),
            ],
        };
        assert_eq!(
            slash_display_rows(&items),
            vec!["/help          show help", "/model <name>  switch model"]
        );
    }

    #[test]
    fn the_slash_footer_counts_rows_out_of_view() {
        assert_eq!(slash_more_label(5, 0, 8), "");
        assert_eq!(slash_more_label(20, 0, 8), "\u{2193} 12 more");
        assert_eq!(slash_more_label(20, 12, 8), "\u{2191} 12 more");
        assert_eq!(slash_more_label(20, 4, 8), "\u{2191} 4 \u{b7} \u{2193} 8 more");
    }

    #[test]
    fn a_live_row_that_does_not_change_says_for_how_long() {
        use std::time::Duration;
        let seen: RowsSeen = Mutex::new(Vec::new());
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let rows = |tool: &str| {
            vec![
                "✓ explore · a · done · 1 turn · 5 tok".to_string(),
                format!("⏵ explore · b · 1 turn · 9 tok · now {tool}"),
            ]
        };
        assert_eq!(aged_rows(&seen, &rows("read"), true, at(0)), rows("read"));
        assert_eq!(aged_rows(&seen, &rows("read"), true, at(4)), rows("read"));
        let stuck = aged_rows(&seen, &rows("read"), true, at(344));
        assert_eq!(stuck[0], rows("read")[0], "a finished row has no clock");
        assert!(stuck[1].ends_with("now read · no answer for 5m 44s"), "{stuck:?}");
        // The next step starts a new clock, and so does the next run.
        assert_eq!(aged_rows(&seen, &rows("thinking"), true, at(345)), rows("thinking"));
        aged_rows(&seen, &[], false, at(400));
        assert_eq!(aged_rows(&seen, &rows("thinking"), true, at(500)), rows("thinking"));
    }

    #[test]
    fn the_elapsed_label_counts_seconds_then_minutes() {
        use std::time::Duration;
        assert_eq!(elapsed_label(Duration::from_millis(900)), "0s");
        assert_eq!(elapsed_label(Duration::from_secs(42)), "42s");
        assert_eq!(elapsed_label(Duration::from_secs(65)), "1m 05s");
        assert_eq!(elapsed_label(Duration::from_secs(600)), "10m 00s");
    }

    #[test]
    fn the_header_hint_and_spinner_follow_the_running_state_only() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(hint_text(true, false, 0), RUNNING_HINT);
        assert_eq!(hint_text(false, true, 8), idle_hint(8));
        assert_eq!(hint_text(false, false, 8), "", "typing hides the idle hint");
        assert_eq!(spinner_text(false, 3), "", "the spinner stops when idle");
        assert_eq!(spinner_text(true, 1), spinner_frame(1));
    }

    #[test]
    fn a_restart_waits_for_what_it_would_stop_and_only_then() {
        let says = |owns, running, jobs, now, words: &str| {
            let why = restart_blocked(owns, running, jobs, now);
            assert!(why.as_ref().is_some_and(|why| why.contains(words)), "{why:?}");
        };
        assert_eq!(restart_blocked(true, false, 0, false), None);
        says(true, true, 0, true, "a task is running");
        says(true, false, 2, false, "/restart now");
        assert_eq!(restart_blocked(true, false, 2, true), None);
        assert_eq!(restart_blocked(false, true, 2, false), None, "that server goes on");
    }

    #[test]
    fn backspace_on_an_empty_composer_dequeues_the_last_message() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Backspace, false, false, queued(3), ""),
            Routed::Action(UiAction::Dequeue(2))
        );
        assert_eq!(
            route_key(Key::Backspace, false, false, queued(1), ""),
            Routed::Action(UiAction::Dequeue(0))
        );
    }

    #[test]
    fn backspace_does_nothing_with_an_empty_queue() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Backspace, false, false, NONE, ""), composer());
    }

    #[test]
    fn backspace_with_composer_text_edits_the_text() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Backspace, false, false, queued(2), "fix"), composer());
    }

    #[test]
    fn backspace_with_a_chord_is_the_composers() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Backspace, false, true, queued(2), ""), composer());
    }

    #[test]
    fn backspace_dequeues_while_an_approval_waits() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let both = KeyFacts { approval_options: Some(4), queued: 2, ..NONE };
        assert_eq!(
            route_key(Key::Backspace, false, false, both.clone(), ""),
            Routed::Action(UiAction::Dequeue(1))
        );
    }

    #[test]
    fn each_answer_on_the_plan_card_does_what_it_says() {
        let card = |mode| PlanBlock {
            lines: Vec::new(),
            labels: plan_answers(mode).map(|(label, _)| label.into()).into(),
            mode,
            hint: String::new(),
        };
        let asks = card(Some(ApprovalModeWire::Ask));
        assert!(asks.labels[1].contains("without asking"));
        assert_eq!(asks.picked(1), Some(UiAction::ApprovePlanIn(ApprovalModeWire::ApproveAll)));
        let alone = card(Some(ApprovalModeWire::ApproveAll));
        assert!(alone.labels[1].contains("ask before"));
        assert_eq!(alone.picked(1), Some(UiAction::ApprovePlanIn(ApprovalModeWire::Ask)));
        for card in [asks, alone] {
            assert!(matches!(card.picked(0), Some(UiAction::DecidePlan { approve: true, .. })));
            assert!(matches!(card.picked(2), Some(UiAction::DecidePlan { approve: false, .. })));
            assert_eq!(card.picked(3), Some(plan_action(PlanStep::Stop)));
            assert_eq!(card.picked(4), None);
        }
    }

    #[test]
    fn plan_answer_for_matches_the_key_rule() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            plan_answer_for(true, "note"),
            UiAction::DecidePlan { approve: true, note: None }
        );
        assert_eq!(
            plan_answer_for(false, " fix "),
            UiAction::DecidePlan { approve: false, note: Some("fix".into()) }
        );
    }

    fn sessions(filter_active: bool) -> KeyFacts {
        KeyFacts {
            screen: Screen::Sessions,
            filter_active,
            selected_session: Some(uuid::Uuid::from_u128(7)),
            ..NONE
        }
    }

    fn settings(enter: Option<UiAction>) -> KeyFacts {
        KeyFacts { screen: Screen::Settings, enter_setting: enter, ..NONE }
    }

    #[test]
    fn f2_opens_settings_and_ctrl_o_opens_sessions_from_any_screen() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for facts in [NONE, sessions(false), settings(None), approval(4)] {
            assert_eq!(
                route_key(Key::F2, false, false, facts.clone(), ""),
                Routed::Nav(NavStep::Open(Screen::Settings))
            );
            assert_eq!(
                route_key(Key::Char('o'), false, true, facts, ""),
                Routed::Nav(NavStep::Open(Screen::Sessions))
            );
        }
    }

    #[test]
    fn host_key_maps_arrows_and_f2_and_leaves_other_names_alone() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(host_key("ArrowUp"), Key::Up);
        assert_eq!(host_key("ArrowDown"), Key::Down);
        assert_eq!(host_key("F2"), Key::F2);
        assert_eq!(host_key("Enter"), Key::Enter);
        assert_eq!(host_key("ArrowLeft"), Key::Left);
        assert_eq!(host_key("PageDown"), Key::PageDown);
        assert_eq!(host_key("BackTab"), Key::BackTab);
        assert_eq!(host_key("F1"), Key::F1);
        assert_eq!(host_key("F5"), Key::Other);
    }

    #[test]
    fn alt_p_and_f3_switch_the_model_from_the_chat_and_back() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(host_key("F3"), Key::F3);
        let open = Routed::Nav(NavStep::Open(Screen::Models));
        let models = KeyFacts { screen: Screen::Models, ..KeyFacts::default() };
        for (key, alt) in [(Key::Char('p'), true), (Key::Char('\u{3c0}'), true), (Key::F3, false)] {
            // The web counts Alt as a chord; the terminal does not.
            for chord in [false, alt] {
                assert_eq!(route_key(key, alt, chord, NONE, "half a message"), open);
                let back = Routed::Nav(NavStep::Back);
                assert_eq!(route_key(key, alt, chord, models.clone(), ""), back);
            }
        }
        assert_eq!(route_key(Key::Char('p'), false, false, NONE, ""), Routed::Composer);
    }

    #[test]
    fn esc_clears_a_filter_before_it_closes_sessions() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Escape, false, false, sessions(true), ""),
            Routed::Nav(NavStep::ClearFilter)
        );
        assert_eq!(
            route_key(Key::Escape, false, false, sessions(false), ""),
            Routed::Nav(NavStep::Back)
        );
    }

    #[test]
    fn esc_closes_settings_and_interrupts_only_on_chat() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Escape, false, false, settings(None), ""),
            Routed::Nav(NavStep::Back)
        );
        assert_eq!(
            route_key(Key::Escape, false, false, running(), ""),
            Routed::Action(UiAction::Interrupt)
        );
    }

    #[test]
    fn sessions_typing_filters_and_n_or_jk_act_only_on_an_empty_filter() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Char('n'), false, false, sessions(false), ""),
            Routed::Nav(NavStep::NewSession)
        );
        assert_eq!(
            route_key(Key::Char('n'), false, false, sessions(true), ""),
            Routed::Nav(NavStep::Filter('n'))
        );
        assert_eq!(
            route_key(Key::Char('j'), false, false, sessions(false), ""),
            Routed::Nav(NavStep::Move(1))
        );
        assert_eq!(
            route_key(Key::Char('k'), false, false, sessions(false), ""),
            Routed::Nav(NavStep::Move(-1))
        );
        assert_eq!(
            route_key(Key::Char('j'), false, false, sessions(true), ""),
            Routed::Nav(NavStep::Filter('j'))
        );
        assert_eq!(
            route_key(Key::Char('x'), false, false, sessions(false), ""),
            Routed::Nav(NavStep::Filter('x'))
        );
    }

    #[test]
    fn enter_on_a_session_attaches_the_selected_row() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Enter, false, false, sessions(false), ""),
            Routed::Nav(NavStep::Attach(uuid::Uuid::from_u128(7)))
        );
        let empty = KeyFacts { screen: Screen::Sessions, ..NONE };
        assert_eq!(route_key(Key::Enter, false, false, empty, ""), Routed::Ignored);
    }

    #[test]
    fn enter_on_settings_sends_the_row_action_or_nothing() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let effort = UiAction::SetEffort(Some(Effort::Low));
        assert_eq!(
            route_key(Key::Enter, false, false, settings(Some(effort.clone())), ""),
            Routed::Action(effort)
        );
        assert_eq!(route_key(Key::Enter, false, false, settings(None), ""), Routed::Ignored);
    }

    #[test]
    fn arrows_move_on_sessions_and_settings() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for facts in [sessions(false), settings(None)] {
            assert_eq!(
                route_key(Key::Up, false, false, facts.clone(), ""),
                Routed::Nav(NavStep::Move(-1))
            );
            assert_eq!(
                route_key(Key::Down, false, false, facts, ""),
                Routed::Nav(NavStep::Move(1))
            );
        }
    }

    #[test]
    fn backspace_edits_the_sessions_filter_and_is_a_no_op_on_settings() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Backspace, false, false, sessions(true), ""),
            Routed::Nav(NavStep::FilterBack)
        );
        assert_eq!(
            route_key(Key::Backspace, false, false, settings(None), ""),
            Routed::Nav(NavStep::FilterBack)
        );
    }

    #[test]
    fn letters_on_settings_are_consumed_not_typed() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('a'), false, false, settings(None), ""), Routed::Ignored);
    }

    #[test]
    fn a_chord_passes_to_the_composer_on_every_screen() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Char('a'), false, true, sessions(false), ""), Routed::Composer);
        assert_eq!(route_key(Key::Escape, false, true, settings(None), ""), Routed::Composer);
    }

    #[test]
    fn chat_keys_are_unchanged_by_the_new_screens() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(route_key(Key::Up, false, false, NONE, ""), Routed::Ignored);
        assert_eq!(route_key(Key::Char('n'), false, false, NONE, ""), Routed::Composer);
    }
}

#[cfg(test)]
mod auth_key_tests {
    use super::*;

    fn auth(keying: bool) -> KeyFacts {
        KeyFacts { screen: Screen::Auth, auth_keying: keying, ..Default::default() }
    }

    #[test]
    fn enter_activates_a_row_and_esc_backs_out_unless_a_key_is_being_typed() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            route_key(Key::Enter, false, false, auth(false), ""),
            Routed::Nav(NavStep::Activate)
        );
        assert_eq!(
            route_key(Key::Escape, false, false, auth(false), ""),
            Routed::Nav(NavStep::Back)
        );
        assert_eq!(
            route_key(Key::Escape, false, false, auth(true), ""),
            Routed::Nav(NavStep::AuthCancelKey)
        );
    }

    #[test]
    fn u_reuses_another_tool_s_sign_in_and_is_typed_once_the_key_entry_is_open() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let on_row = KeyFacts { selected_index: 0, ..auth(false) };
        assert_eq!(
            route_key(Key::Char('u'), false, false, on_row, ""),
            Routed::Nav(NavStep::ReuseRow(0))
        );
        assert_eq!(route_key(Key::Char('u'), false, false, auth(true), ""), Routed::Composer);
    }

    #[test]
    fn k_opens_the_key_entry_on_any_row_and_the_key_is_typed_once_open() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let on_row = KeyFacts { selected_index: 1, ..auth(false) };
        assert_eq!(
            route_key(Key::Char('k'), false, false, on_row, ""),
            Routed::Nav(NavStep::KeyRow(1))
        );
        assert_eq!(route_key(Key::Char('k'), false, false, auth(true), ""), Routed::Composer);
    }

    #[test]
    fn while_a_key_is_typed_its_keys_go_to_the_masked_input() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for key in [Key::Char('s'), Key::Enter, Key::Backspace, Key::Up] {
            assert_eq!(route_key(key, false, false, auth(true), ""), Routed::Composer, "{key:?}");
        }
    }

    #[test]
    fn the_secret_key_never_prints() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let secret = SecretKey { provider: "openai".into(), key: "sk-live-1234".into() };
        let shown = format!("{secret:?}");
        assert!(shown.contains("openai"));
        assert!(!shown.contains("sk-live"), "{shown}");
        let action = UiAction::SetKey(secret);
        assert!(!format!("{action:?}").contains("sk-live"));
    }
}

#[cfg(test)]
mod first_run_tests {
    use super::*;
    use teumi_mobile_core::view::AUTH_NOT_CONFIGURED;
    use teumi_mobile_core::ViewModelSnapshot;
    use teumi_protocol::AuthProviderWire;

    /// The first-run screen opens over Chat on the first snapshot with rows,
    /// and Esc closes it on the terminal host's route (no connection needed).
    #[test]
    fn esc_closes_the_first_run_credentials_screen() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (mut host, _client) = link();
        let snapshot = ViewModelSnapshot {
            providers: vec![AuthProviderWire {
                id: "openai".into(),
                label: "OpenAI".into(),
                status: AUTH_NOT_CONFIGURED.into(),
                oauth_capable: false,
            }],
            // The session's provider comes with its snapshot (Nav::first_run).
            provider: "openai".into(),
            ..Default::default()
        };
        host.push(&snapshot);
        assert_eq!(host.screen(), Screen::Auth);
        host.route(Key::Escape, false, false);
        assert_eq!(host.screen(), Screen::Chat);
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::*;

    #[test]
    fn wheel_pixels_map_to_rows_toward_the_older_end() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(rows_for_pixels(0.0), 0);
        assert_eq!(rows_for_pixels(f64::NAN), 0);
        // Wheel up (negative delta) reads older rows: a positive row count.
        assert_eq!(rows_for_pixels(-100.0), 5);
        assert_eq!(rows_for_pixels(100.0), -5);
        // Less than one row still moves one row.
        assert_eq!(rows_for_pixels(-3.0), 1);
        assert_eq!(rows_for_pixels(3.0), -1);
    }

    #[test]
    fn a_scrolled_view_keeps_its_place_as_the_transcript_changes() {
        // Rows arrive or go below the view: the distance to the end follows.
        assert_eq!(rebased_offset(10, 100, 160, true, 130), 70);
        assert_eq!(rebased_offset(70, 160, 150, true, 120), 60);
        // Following stays following, and only the user goes back to it.
        assert_eq!(rebased_offset(0, 100, 160, true, 130), 0);
        assert_eq!(rebased_offset(3, 100, 90, true, 60), 1);
        // Never past the first row; nothing to scroll when all of it fits.
        assert_eq!(rebased_offset(65, 100, 40, true, 5), 5);
        assert_eq!(rebased_offset(10, 100, 4, true, 0), 0);
        // A narrower window wraps the rows into twice as many.
        assert_eq!(rebased_offset(10, 100, 200, false, 170), 20);
    }

    #[test]
    fn the_first_row_is_as_far_as_the_terminal_scrolls() {
        assert_eq!(top_offset(100, 35, false), 65);
        assert_eq!(top_offset(20, 35, false), 0);
        assert_eq!(top_offset(100, 35, true), 99, "the web's rows differ in height");
    }

    #[test]
    fn the_wheel_moves_a_list_a_row_a_step_and_waits_for_an_answer() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (mut host, _client) = link();
        let ids: Vec<uuid::Uuid> = (1..=9).map(uuid::Uuid::from_u128).collect();
        let sessions = ids.iter().map(|id| teumi_mobile_core::SessionMetaWire {
            forked_from: None,
            id: *id,
            title: format!("s{id}"),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: 1,
            task_branch: None,
            task_state: None,
            working_dir: None,
            pinned: false,
            subagent: false,
        });
        let mut snapshot = ViewModelSnapshot { sessions: sessions.collect(), ..Default::default() };
        snapshot.session_rows = snapshot.sessions.iter().map(|s| s.title.clone()).collect();
        host.push(&snapshot);
        host.nav_step(NavStep::Open(Screen::Sessions));
        host.wheel_steps(-3, 3);
        assert_eq!(host.nav.selected_session(), Some(ids[3]), "one row a step, not three");
        host.wheel_steps(1, 3);
        assert_eq!(host.nav.selected_session(), Some(ids[2]));
        // While it asks about this session, the wheel does not pick another.
        host.nav_step(NavStep::AskDelete(2));
        assert!(host.nav.confirming());
        host.wheel_steps(-4, 3);
        assert_eq!(host.nav.selected_session(), Some(ids[2]));
        assert_eq!(scroll_offset(), 0, "the chat behind the list stays");
    }
}

#[cfg(test)]
mod shell_input_tests {
    use super::*;
    use teumi_mobile_core::view::entry_lines;

    #[test]
    fn bang_is_shared_and_double_bang_is_private() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            submit_action("!ls -la"),
            UiAction::Shell { command: "ls -la".into(), private: false }
        );
        assert_eq!(submit_action("!!ls"), UiAction::Shell { command: "ls".into(), private: true });
        assert_eq!(
            submit_action("!!   pwd  "),
            UiAction::Shell { command: "pwd".into(), private: true }
        );
    }

    #[test]
    fn a_bare_bang_sends_an_empty_command_for_the_core_usage_refusal() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(submit_action("!"), UiAction::Shell { command: String::new(), private: false });
        assert_eq!(submit_action("!!"), UiAction::Shell { command: String::new(), private: true });
    }

    #[test]
    fn plain_text_and_commands_are_not_shell() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(submit_action("hello !x"), UiAction::Send("hello !x".into()));
        assert_eq!(submit_action("/help"), slash::run("/help"));
    }

    #[test]
    fn shell_rows_put_the_command_first_and_dim_the_output() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let entry = TranscriptEntry::Shell {
            command: "ls".into(),
            lines: vec!["a.txt".into(), "b.txt".into()],
            is_error: false,
            private: false,
        };
        let history = vec![RenderedRow { lines: entry_lines(&entry), entry }];
        let lines = transcript_lines(&history);
        let styles: Vec<Style> = lines.iter().map(|l| l.style).collect();
        assert_eq!(styles, vec![Style::Bold, Style::Dim, Style::Dim]);
        assert_eq!(lines[0].text, "$ ls");
    }

    #[test]
    fn private_rows_keep_the_shared_mark() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let entry = TranscriptEntry::Shell {
            command: "env".into(),
            lines: vec![],
            is_error: false,
            private: true,
        };
        let lines = entry_lines(&entry);
        assert_eq!(lines[0], format!("$ env [{}]", teumi_view::PRIVATE_SHELL_MARK));
    }
}

/// One image staged for the next submit (PARITY item 10): the chip's name and
/// size, and the wire attachment the core sends.
#[derive(Clone, Debug)]
pub struct Staged {
    pub name: String,
    pub bytes: u64,
    pub wire: Attachment,
    /// To look at, where it can be shown.
    pub picture: Option<std::sync::Arc<crate::picture::Picture>>,
}

impl Staged {
    /// An image file, or why it cannot go along.
    pub fn new(name: String, mime: &str, bytes: &[u8]) -> Result<Self, String> {
        let wire = teumi_mobile_core::attachment_from_bytes(&name, mime, bytes)?;
        let picture = crate::picture::read(mime, bytes);
        Ok(Self { name, bytes: bytes.len() as u64, wire, picture })
    }
}

/// The images staged for the next submit. The driver clears them only when
/// the submit is accepted, so a refused submit keeps its chips.
static STAGED: Mutex<Vec<Staged>> = Mutex::new(Vec::new());

/// The chip text: `[img name · size]`, the size through the shared formatter.
pub fn chip_label(name: &str, bytes: u64) -> String {
    format!("[img {name} \u{b7} {}]", teumi_view::human_bytes(bytes))
}

/// Stages an image for the next submit.
pub fn stage(item: Staged) {
    if let Ok(mut staged) = STAGED.lock() {
        staged.push(item);
    }
}

/// Removes the last staged image; true when one was removed.
pub fn unstage_last() -> bool {
    STAGED.lock().map(|mut s| s.pop().is_some()).unwrap_or(false)
}

/// Removes the staged image at `at`; true when there was one.
pub fn unstage(at: usize) -> bool {
    STAGED.lock().is_ok_and(|mut s| {
        let there = at < s.len();
        if there {
            s.remove(at);
        }
        there
    })
}

/// The staged images, in staging order.
pub fn staged() -> Vec<Staged> {
    STAGED.lock().map(|s| s.clone()).unwrap_or_default()
}

type Sent = Vec<(String, Vec<std::sync::Arc<crate::picture::Picture>>)>;
/// Pictures that went out from this window, by the words they went with: the
/// log has the words only.
static SENT: Mutex<Sent> = Mutex::new(Vec::new());
const SENT_KEPT: usize = 20;

/// Remembers what is staged as sent with `text`.
pub fn keep_sent(text: &str) {
    let pictures: Vec<_> = staged().into_iter().filter_map(|item| item.picture).collect();
    if pictures.is_empty() {
        return;
    }
    if let Ok(mut sent) = SENT.lock() {
        let extra = (sent.len() + 1).saturating_sub(SENT_KEPT);
        sent.drain(..extra);
        sent.push((text.trim().to_string(), pictures));
    }
}

/// The pictures that went with `text`.
pub fn sent_pictures(text: &str) -> Vec<std::sync::Arc<crate::picture::Picture>> {
    let sent = SENT.lock();
    let sent = sent.iter().flat_map(|sent| sent.iter().rev());
    let mut same = sent.filter(|(words, _)| words == text.trim());
    same.next().map(|(_, pictures)| pictures.clone()).unwrap_or_default()
}

/// Clears every staged image (after an accepted submit).
pub fn clear_staged() {
    crate::picture::set_large(false);
    if let Ok(mut staged) = STAGED.lock() {
        staged.clear();
    }
}

/// How many images are staged.
pub fn staged_count() -> usize {
    STAGED.lock().map(|s| s.len()).unwrap_or(0)
}

/// The wire attachments the next submit carries.
pub fn staged_wire() -> Vec<Attachment> {
    STAGED.lock().map(|s| s.iter().map(|i| i.wire.clone()).collect()).unwrap_or_default()
}

/// The chip labels, in staging order.
pub fn staged_labels() -> Vec<String> {
    STAGED
        .lock()
        .map(|s| s.iter().map(|i| chip_label(&i.name, i.bytes)).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[test]
    fn ctrl_v_pastes_and_backspace_drops_a_chip_before_a_queued_message() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let chip = KeyFacts { attachments: 1, queued: 2, ..Default::default() };
        assert_eq!(
            route_key(Key::Backspace, false, false, chip, ""),
            Routed::Action(UiAction::Detach)
        );
        let queued = KeyFacts { queued: 2, ..Default::default() };
        assert_eq!(
            route_key(Key::Backspace, false, false, queued, ""),
            Routed::Action(UiAction::Dequeue(1))
        );
        assert_eq!(
            route_key(Key::Char('v'), false, true, KeyFacts::default(), ""),
            Routed::Action(UiAction::Paste)
        );
    }

    #[test]
    fn chips_show_name_and_the_shared_size() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(chip_label("pic.png", 1229), "[img pic.png \u{b7} 1.2 KB]");
    }
}

#[cfg(test)]
mod view_floor_tests {
    use super::*;
    use crate::clock::Instant;
    use std::time::Duration;

    #[test]
    fn a_note_lasts_two_seconds_and_an_error_longer() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        assert!(!note_expired("saved", start, start + Duration::from_millis(1999)));
        assert!(note_expired("saved", start, start + Duration::from_millis(2000)));
        let long = "scheduled for Thu 09:00: look at the build. Teumi has to be open then";
        assert!(!note_expired(long, start, start + Duration::from_secs(3)));
        assert!(note_expired(long, start, start + Duration::from_secs(4)));
        assert!(!note_expired("loop done: 2 rounds", start, start + Duration::from_secs(9999)));
        assert!(!note_expired("posted: https://x", start, start + Duration::from_secs(19)));
        assert!(!error_expired("refused", start, start + Duration::from_millis(3999)));
        assert!(error_expired("refused", start, start + Duration::from_secs(4)));

        let raw = ViewModelSnapshot {
            last_note: Some("task created".into()),
            last_error: Some("refused".into()),
            ..Default::default()
        };
        assert_eq!(shown_copy(&raw, 0, false).last_note.as_deref(), Some("task created"));
        let expired = shown_copy(&raw, 0, true);
        assert_eq!(expired.last_note, None);
        assert_eq!(expired.last_error.as_deref(), Some("refused"));
    }

    #[test]
    fn the_yolo_notice_carries_no_error_mark() {
        let row = |text: &str| {
            let snapshot =
                ViewModelSnapshot { last_error: Some(text.into()), ..Default::default() };
            note_rows(&Model::from_snapshot(&snapshot)).pop().unwrap()
        };
        assert_eq!(row("refused"), format!("{ERROR_MARK}refused"));
        assert_eq!(row(teumi_view::YOLO_FIRST_RUN_NOTE), teumi_view::YOLO_FIRST_RUN_NOTE);
        assert_eq!(note_token(teumi_view::YOLO_FIRST_RUN_NOTE), style_token(Style::Meta));
    }

    #[test]
    fn clearing_past_the_end_of_the_history_hides_nothing_more() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let raw = ViewModelSnapshot::default();
        assert!(shown_copy(&raw, 5, false).history.is_empty());
    }

    #[test]
    fn the_clipboard_text_is_offered_once() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        offer_text("pasted".to_string());
        assert_eq!(take_offered_text().as_deref(), Some("pasted"));
        assert_eq!(take_offered_text(), None);
    }
}

#[cfg(test)]
mod esc_tests {
    use super::*;

    fn idle() -> KeyFacts {
        KeyFacts { screen: Screen::Chat, ..Default::default() }
    }

    fn esc(facts: KeyFacts, draft: &str) -> Routed {
        route_key(Key::Escape, false, false, facts, draft)
    }

    #[test]
    fn esc_precedence_covers_every_state() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // A pending approval is denied first, even with text in the composer.
        assert_eq!(esc(KeyFacts { approval_options: Some(4), ..idle() }, "hi"), Routed::Decide(3));
        // A pending plan takes nothing.
        assert_eq!(esc(KeyFacts { plan_pending: true, ..idle() }, "hi"), Routed::Ignored);
        // Open suggestions close; the text stays.
        assert_eq!(
            esc(KeyFacts { slash_len: 2, ..idle() }, "/co"),
            Routed::Nav(NavStep::SlashHide)
        );
        // A running turn is interrupted; the text stays.
        assert_eq!(
            esc(KeyFacts { running: true, ..idle() }, "hi"),
            Routed::Action(UiAction::Interrupt)
        );
        // Idle with text: the text is cleared.
        assert_eq!(esc(idle(), "hi"), Routed::ClearDraft);
        // Idle, recalling a sent input: the recalled text clears too.
        assert_eq!(
            esc(KeyFacts { recalling: true, history_len: 3, ..idle() }, "old"),
            Routed::ClearDraft
        );
        // Idle and empty: nothing.
        assert_eq!(esc(idle(), ""), Routed::Ignored);
    }

    #[test]
    fn esc_never_detaches_the_staged_chips() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Chips alone: nothing happens.
        assert_eq!(esc(KeyFacts { attachments: 2, ..idle() }, ""), Routed::Ignored);
        // Chips with text: only the text goes (Detach is Backspace's, never Esc's).
        assert_eq!(esc(KeyFacts { attachments: 2, ..idle() }, "hi"), Routed::ClearDraft);
    }
}

#[cfg(test)]
mod tick_tests {
    use super::*;

    #[test]
    fn a_running_turn_asks_for_the_animation_period_and_an_idle_app_asks_for_nothing() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(tick_deadline(true), Some(ANIM_PERIOD));
        assert_eq!(tick_deadline(false), None);
    }
}

#[cfg(test)]
mod credential_remove_key_tests {
    use super::*;

    #[test]
    fn d_on_the_credentials_screen_asks_to_remove_the_selected_row() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let facts = KeyFacts { screen: Screen::Auth, selected_index: 1, ..Default::default() };
        assert_eq!(
            route_key(Key::Char('d'), false, false, facts, ""),
            Routed::Nav(NavStep::AskAuthRemove(1))
        );
    }
}

#[cfg(test)]
mod vault_route_tests {
    use super::*;

    /// With the vault set, a key entry goes to the bridge (the portal queue);
    /// without it the key goes to the session as before (the terminal's way).
    #[test]
    fn a_key_entry_goes_to_the_vault_only_while_the_vault_is_set() {
        let _serial = super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let secret = || SecretKey { provider: "openai".into(), key: "sk-test".into() };
        let (mut host, client) = link();
        client.actions.send(UiAction::SetKey(secret())).ok();
        assert!(matches!(host.try_action(), Some(UiAction::SetKey(_))), "session route");
        assert!(host.take_portal().is_none());

        host.set_vault(Some(vec![("openai".into(), false)]));
        client.actions.send(UiAction::SetKey(secret())).ok();
        client.actions.send(UiAction::AuthRemove("openai".into())).ok();
        assert!(host.try_action().is_none(), "the vault takes both");
        assert!(matches!(host.take_portal(), Some(UiAction::SetKey(_))));
        assert!(matches!(host.take_portal(), Some(UiAction::AuthRemove(_))));
    }
}

/// Regression tests for the 2026-11-23 review's app findings.
#[cfg(test)]
mod review_tests {
    use super::*;
    use std::time::Duration;
    use teumi_mobile_core::{
        ConnectionState, DecisionOption, PendingApprovalView, DECISION_LABELS,
    };

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        super::tests::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn chat() -> KeyFacts {
        KeyFacts { screen: Screen::Chat, ..Default::default() }
    }

    fn note(text: &str) -> RenderedRow {
        RenderedRow {
            entry: TranscriptEntry::Note { text: text.into() },
            lines: vec![text.to_string()],
        }
    }

    fn connected() -> ViewModelSnapshot {
        ViewModelSnapshot {
            connection: ConnectionState::Connected,
            session_id: Some(Uuid::nil()),
            ..Default::default()
        }
    }

    fn approval(id: &str) -> ViewModelSnapshot {
        ViewModelSnapshot {
            pending_approval: Some(PendingApprovalView {
                request_id: id.into(),
                tool: "edit".into(),
                args_summary: "a.rs".into(),
                arguments: serde_json::json!({}),
                arguments_text: "{}".into(),
                options: DECISION_LABELS
                    .iter()
                    .map(|(decision, label)| DecisionOption {
                        decision: *decision,
                        label: (*label).into(),
                    })
                    .collect(),
                deadline_ms: None,
            }),
            ..connected()
        }
    }

    /// The newest snapshot the view was sent.
    fn shown(client: &mut Client) -> ViewModelSnapshot {
        let mut last = None;
        while let Ok(snapshot) = client.snapshots.try_recv() {
            last = Some(snapshot);
        }
        last.expect("a snapshot was sent")
    }

    /// A1: the plan keys decide on an untouched composer only. A leading
    /// space starts a note, so a note may begin with y or r; Enter sends it
    /// trimmed. The type-ahead guard follows the same rule.
    #[test]
    fn a_plan_note_can_start_with_a_plan_key_after_a_space() {
        let _serial = serial();
        let plan = || KeyFacts { plan_pending: true, ..chat() };
        let key = |c: char, draft: &str| route_key(Key::Char(c), false, false, plan(), draft);
        assert_eq!(
            key('y', ""),
            Routed::Action(UiAction::DecidePlan { approve: true, note: None })
        );
        assert_eq!(key(' ', ""), Routed::Composer, "the space starts the note");
        assert_eq!(key('y', " "), Routed::Composer);
        assert_eq!(key('r', " "), Routed::Composer);
        assert_eq!(
            route_key(Key::Enter, false, false, plan(), " yes, but split step 2"),
            Routed::Action(UiAction::DecidePlan {
                approve: false,
                note: Some("yes, but split step 2".into()),
            })
        );
        // A fresh prompt swallows a plan key typed ahead, but not a letter
        // of a note already under way.
        let fresh = || KeyFacts { guarded: true, ..plan() };
        assert_eq!(route_key(Key::Char('y'), false, false, fresh(), ""), Routed::Ignored);
        assert_eq!(route_key(Key::Char('y'), false, false, fresh(), " "), Routed::Composer);
        // Commands keep their meaning while a plan waits.
        assert_eq!(route_key(Key::Enter, false, false, plan(), "/help"), Routed::Composer);
        assert!(teumi_mobile_core::view::PLAN_NOTE_HINT.contains("space"));
    }

    /// A4: on the web the open panel leaves typing to the composer and keeps
    /// its close keys; the terminal panel still consumes other keys.
    #[test]
    fn the_web_tool_panel_does_not_take_the_composer_keys() {
        let _serial = serial();
        let web = || KeyFacts { tool_panel: true, web: true, ..chat() };
        let term = || KeyFacts { tool_panel: true, ..chat() };
        let key =
            |key: Key, facts: KeyFacts, draft: &str| route_key(key, false, false, facts, draft);
        assert_eq!(key(Key::Char('h'), web(), ""), Routed::Composer);
        assert_eq!(key(Key::Enter, web(), "hi"), Routed::Composer);
        assert_eq!(key(Key::Backspace, web(), "hi"), Routed::Composer);
        assert_eq!(key(Key::Escape, web(), "hi"), Routed::Tools(ToolsStep::Close));
        assert_eq!(key(Key::Up, web(), ""), Routed::Tools(ToolsStep::Move(-1)));
        assert_eq!(key(Key::Up, web(), "two\nlines"), Routed::Composer);
        assert_eq!(
            route_key(Key::Char('t'), false, true, web(), "hi"),
            Routed::Tools(ToolsStep::Toggle)
        );
        assert_eq!(key(Key::Char('h'), term(), ""), Routed::Ignored);
        assert_eq!(key(Key::Up, term(), "hi"), Routed::Tools(ToolsStep::Move(-1)));
    }

    /// A4: the panel's top row follows a list that got shorter.
    #[test]
    fn the_tool_panel_top_row_is_clamped_when_the_list_shrinks() {
        let _serial = serial();
        let (mut host, _client) = link();
        let rows = |n: usize| ViewModelSnapshot {
            tool_detail: (0..n).map(|i| format!("row {i}")).collect(),
            ..connected()
        };
        let slots = TOOL_PANEL_SLOTS;
        host.push(&rows(slots + 20));
        host.detail_step(ToolsStep::Toggle);
        assert_eq!(host.tool_panel, Some(20));
        host.push(&rows(slots + 2));
        assert_eq!(host.tool_panel, Some(2));
        host.push(&rows(3));
        assert_eq!(host.tool_panel, Some(0), "a short list shows from its first row");
        host.push(&rows(0));
        assert_eq!(host.tool_panel, None);
    }

    /// A4: the web's committed summary row that toggles the panel is the
    /// newest one, addressed by its line in the transcript.
    #[test]
    fn the_newest_committed_tool_summary_is_the_web_toggle_row() {
        let summary = |line: &str| RenderedRow {
            entry: TranscriptEntry::ToolSummary { line: line.into(), events: Vec::new() },
            lines: vec![line.to_string()],
        };
        let two_lines = RenderedRow {
            entry: TranscriptEntry::Note { text: "a\nb".into() },
            lines: vec!["a".into(), "b".into()],
        };
        assert_eq!(last_summary_line(&[note("hi")]), None);
        let history =
            vec![note("task"), summary("1 tool"), two_lines, summary("2 tools"), note("x")];
        assert_eq!(last_summary_line(&history), Some(4));
        assert_eq!(transcript_lines(&history)[4].text, "2 tools");
    }

    /// An error waits for the user: it leaves once they have gone on and had
    /// the time to read it, and not while it is still the case.
    #[test]
    fn an_error_leaves_when_the_user_goes_on() {
        let _serial = serial();
        let (mut host, _client) = link();
        set_draft("");
        let refused = |holds| ViewModelSnapshot {
            last_error: Some("No such model".into()),
            raw_error: Some("no such model".into()),
            error_holds: holds,
            ..connected()
        };
        let start = Instant::now();
        let later = start + Duration::from_secs(60);
        let next = |host: &mut Host, now| {
            host.expire_error(now);
            host.try_action()
        };
        let gone = Some(UiAction::DismissError("no such model".into()));
        // A key from before the error is no sign that it was read.
        host.route_at(Key::Char('a'), false, false, start);
        host.push(&refused(false));
        assert_eq!(next(&mut host, later), None, "nobody has been back yet");
        host.route_at(Key::Char('a'), false, false, start);
        assert_eq!(next(&mut host, start + Duration::from_secs(3)), None, "too soon");
        assert_eq!(next(&mut host, later), gone);
        assert_eq!(next(&mut host, later), None, "said once");
        // It happens again.
        host.push(&connected());
        host.push(&refused(false));
        assert_eq!(next(&mut host, later), None);
        // A message sent by a tap counts as well.
        host.act(UiAction::Send("go on".into()));
        assert_eq!(host.try_action(), Some(UiAction::Send("go on".into())));
        assert_eq!(next(&mut host, later), gone);
        // Still the case: it stays, and leaves when it no longer is.
        host.push(&connected());
        host.push(&refused(true));
        host.route_at(Key::Char('a'), false, false, start);
        assert_eq!(next(&mut host, later), None);
        host.push(&refused(false));
        assert_eq!(next(&mut host, later), gone);
    }

    /// A6: `/clear` hides the rows on screen and keeps its place while the
    /// core's history cap drains old rows: new rows still show.
    #[test]
    fn the_clear_floor_survives_the_history_cap() {
        let _serial = serial();
        let (mut host, mut client) = link();
        let full = |dropped: u64| ViewModelSnapshot {
            history: (0..500).map(|i| note(&format!("row {}", dropped + i))).collect(),
            history_dropped: dropped,
            ..connected()
        };
        host.push(&full(0));
        host.act(UiAction::Clear);
        assert_eq!(host.try_action(), None);
        assert!(shown(&mut client).history.is_empty(), "the view is cleared");
        // Three rows arrive at the cap: the three oldest are drained.
        host.push(&full(3));
        let view = shown(&mut client);
        let texts: Vec<&str> = view.history.iter().map(|r| r.lines[0].as_str()).collect();
        assert_eq!(texts, ["row 500", "row 501", "row 502"]);
        // Far past the floor every held row shows.
        host.push(&full(900));
        assert_eq!(shown(&mut client).history.len(), 500);
        // Pure: a floor below the drained count hides nothing.
        assert_eq!(shown_copy(&full(10), 4, false).history.len(), 500);
        assert_eq!(shown_copy(&full(10), 14, false).history.len(), 496);
    }

    /// A8: the turn and tool counts are parts of the shared status surface,
    /// so the terminal bar draws them and the web strip (which shows
    /// `status_line`) reads them.
    #[test]
    fn counts_reach_both_status_surfaces() {
        let _serial = serial();
        let vm = teumi_mobile_core::SessionViewModel {
            model: "m".into(),
            turns_completed: 3,
            tool_calls_total: 1,
            ..Default::default()
        };
        let snapshot = ViewModelSnapshot::from_vm(&vm);
        let model = Model::from_snapshot(&snapshot);
        let bar: Vec<String> = status_bar(&model).into_iter().map(|s| s.text).collect();
        for want in ["3 turns", "1 tool"] {
            assert!(bar.iter().any(|text| text == want), "{want} missing from {bar:?}");
            assert!(model.status_line.contains(want), "{want} missing from the web strip's line");
        }
    }

    /// A9a: Ctrl+A also works on the agent screen, where it opens the next
    /// agent.
    #[test]
    fn ctrl_a_on_the_agent_screen_opens_the_next_agent() {
        let _serial = serial();
        let facts = KeyFacts {
            screen: Screen::Agent,
            first_agent: Some("agent-2".into()),
            agent_live: true,
            ..Default::default()
        };
        assert_eq!(
            route_key(Key::Char('a'), false, true, facts, ""),
            Routed::Nav(NavStep::OpenAgent("agent-2".into()))
        );
    }

    #[test]
    fn ctrl_a_opens_the_overview_and_its_keys_are_its_own() {
        let _serial = serial();
        let facts =
            |screen| KeyFacts { screen, first_agent: Some("a".into()), ..Default::default() };
        let press = |key, chord, screen| route_key(key, false, chord, facts(screen), "");
        let nav = |step| Routed::Nav(step);
        assert_eq!(press(Key::Char('a'), true, Screen::Chat), nav(NavStep::OpenHelpers));
        for (key, chord, step) in [
            (Key::Char('a'), true, NavStep::OpenHelper),
            (Key::Enter, false, NavStep::OpenHelper),
            (Key::Down, false, NavStep::Move(1)),
            (Key::Up, false, NavStep::Move(-1)),
            (Key::Char('k'), false, NavStep::AskKill),
            (Key::Escape, false, NavStep::Back),
        ] {
            assert_eq!(press(key, chord, Screen::Helpers), nav(step));
        }
        assert_eq!(press(Key::Char('x'), false, Screen::Helpers), Routed::Ignored);
    }

    /// A9d: a plan longer than the block says how many lines it leaves out.
    #[test]
    fn a_long_plan_ends_with_the_more_row() {
        let lines: Vec<String> = (0..15).map(|i| format!("[ ] step {i}")).collect();
        assert_eq!(plan_rows(&lines[..12], 12), lines[..12].to_vec());
        let rows = plan_rows(&lines, 12);
        assert_eq!(rows.len(), 12);
        assert_eq!(rows[10], "[ ] step 10");
        assert_eq!(rows[11], teumi_mobile_core::view::more_row(4));
        assert_eq!(rows[11], "  \u{2026} 4 more");
    }

    /// A11: a decision names the request on screen, and an answer for a
    /// request that is no longer the shown one leaves the new prompt alone.
    #[test]
    fn a_decision_carries_the_request_the_user_saw() {
        let _serial = serial();
        let (mut host, mut client) = link();
        set_draft("");
        let start = Instant::now();
        host.push_at(&approval("req-1"), start);
        let later = start + Duration::from_secs(5);
        assert!(host.route_at(Key::Char('a'), false, false, later));
        let allow_all = DECISION_LABELS[1].0;
        assert_eq!(
            host.try_action(),
            Some(UiAction::Decide { request_id: "req-1".into(), decision: allow_all })
        );
        // Answered: the strip is hidden, and a second key decides nothing.
        assert!(shown(&mut client).pending_approval.is_none());
        host.route_at(Key::Char('y'), false, false, later);
        assert_eq!(host.try_action(), None);
        // The next call's prompt shows. A tap that was made on req-1's
        // sheet arrives now: it is passed on under req-1's id (the driver
        // drops it) and must not hide req-2.
        host.push_at(&approval("req-2"), later);
        let stale = UiAction::Decide { request_id: "req-1".into(), decision: allow_all };
        host.act(stale.clone());
        assert_eq!(host.try_action(), Some(stale));
        host.push_at(&approval("req-2"), later);
        let view = shown(&mut client);
        assert_eq!(view.pending_approval.map(|p| p.request_id), Some("req-2".to_string()));
        // The model's prompt builds the same action for a tap.
        let model = Model::from_snapshot(&approval("req-2"));
        assert_eq!(
            model.approval.and_then(|a| a.decide(3)),
            Some(UiAction::Decide { request_id: "req-2".into(), decision: DECISION_LABELS[3].0 })
        );
    }
}
