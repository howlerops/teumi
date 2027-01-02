//! teumi-protocol — the remote-control wire vocabulary (Phase 1).
//!
//! One [`Frame`] type in both directions: client commands and server
//! events ride the same envelope, tagged `type` in snake_case, with an
//! optional request `id` for correlation and a monotonic `seq` for server
//! stream ordering. Framing is transport-owned: NDJSON lines on the Unix
//! socket, one JSON document per WebSocket message remotely. JSON stays
//! the wire format for v1 (debuggable, adequate for text streams); a
//! binary codec can replace framing later without touching these types.
//!
//! Wire mirrors ([`WireDelta`], [`WireToolActivity`], [`WireRunSummary`])
//! exist because the frozen teumi-core equivalents predate serde and must
//! not change; conversions are total except [`WireDelta`] (the engine
//! never lets `ToolCallReady` reach sinks, so it has no wire form).
//! Display-shaped payloads reuse [`teumi_view`] types (`ToolEvent`) so
//! every client groups identically.

pub mod client;

use serde::{Deserialize, Serialize};
use teumi_types::{
    AgentState, Attachment, BackgroundJob, Effort, ModelRoles, Phase, PlanItem, RunSummary,
    SandboxPolicy, SessionEvent, SideTurn, StreamDelta, ToolActivity, ToolCall, Usage,
};
use teumi_view::{SwarmRow, ToolEvent};
use uuid::Uuid;

/// Bumped on incompatible wire changes; the `hello`/`welcome` handshake
/// compares it.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default TCP port for the remote WebSocket listener (loopback by
/// default; TLS terminates at tailscale/cloudflared in front of it).
pub const DEFAULT_PORT: u16 = 7699;

// ---------------------------------------------------------------------------
// Envelope
// ---------------------------------------------------------------------------

/// One protocol frame. `id` correlates a client request with its direct
/// response (`pong`, `sessions`, `error`); server-initiated event frames
/// leave it `None`. `session` scopes the frame to a session when one
/// applies. `seq` is the server's per-session event counter: gaps mean the
/// client missed frames and should re-`attach` from its `last_seq`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Frame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Uuid>,
    #[serde(default)]
    pub seq: u64,
    /// The role of the person behind a relayed client frame. It is set ONLY
    /// by a trusted relay (the cloud/bridge worker, for a connection it
    /// authenticated: the owner cookie, or a redeemed invite ticket). The
    /// relay overwrites any value the client sent. A server ignores it on
    /// every connection that is not an authenticated tunnel (local sockets,
    /// unix sockets, legacy share-link tunnels). Clients never set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RelayRole>,
    #[serde(flatten)]
    pub payload: Payload,
}

/// Who a relayed client frame speaks for (see [`Frame::role`]). `Owner`
/// is the portal owner, `Approver` an invite with the approve right,
/// `Viewer` a read-only invite. UI effect: none (a routing and
/// authorization field; no client renders it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayRole {
    Owner,
    Approver,
    Viewer,
}

impl Frame {
    /// A client request frame (correlated by id, seq always 0).
    pub fn request(id: u64, payload: Payload) -> Self {
        Self {
            id: Some(id),
            session: None,
            seq: 0,
            role: None,
            payload,
        }
    }

    /// A server event frame (ordered by seq, uncorrelated).
    pub fn event(session: Option<Uuid>, seq: u64, payload: Payload) -> Self {
        Self {
            id: None,
            session,
            seq,
            role: None,
            payload,
        }
    }
}

// ---------------------------------------------------------------------------
// Payload
// ---------------------------------------------------------------------------

/// Why a server-side failure happened (clients branch on this without
/// string matching: auto re-auth on Auth, retry on Busy, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Credentials missing/expired/revoked - re-auth fixes it.
    Auth,
    /// Unknown id / missing resource.
    NotFound,
    /// The request conflicts with live state (busy session, read-only).
    Conflict,
    /// The connection is not allowed to perform this request, e.g. a
    /// share-link tunnel asking for a server-wide action; re-auth does not
    /// help.
    Forbidden,
    /// Everything else (config errors, transport, internal).
    Other,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// A Snapshot carries the whole live state by value. Payloads are
// short-lived (built, serialized, dropped) and boxing one variant would
// change every construction site in four clients for no real saving.
#[allow(clippy::large_enum_variant)]
pub enum Payload {
    // ---- client -> server ----
    /// First frame on a connection. `token` authenticates remote
    /// connections (loopback/Unix-socket peers may omit it).
    Hello {
        client: String,
        protocol: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// Subscribe to a session's events. `last_seq` = the client's last
    /// seen seq (0 = full replay); the server answers with `snapshot` and
    /// then live frames.
    Attach {
        session_id: Uuid,
        #[serde(default)]
        last_seq: u64,
    },
    /// Stop receiving a session's events (the session keeps running).
    Detach {},
    /// Submit a task. `session_id: None` starts a new session; the
    /// server echoes the assigned id on subsequent frames.
    Submit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        task: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
    },
    /// Abort the session's active run (JoinHandle-abort parity with the
    /// TUI's Esc). With no run active it is answered by a `note`.
    Interrupt { session_id: Uuid },
    /// Run `command` in the session's shell, the terminal's `!command`
    /// passthrough. It executes where the session's tools run (the server
    /// host), under the same approval policy and permission rules as a
    /// model-issued `bash` call; it is never a model turn. Refused for a
    /// busy session (Conflict). Client effect: none until the server
    /// answers; the server's reply is an `Error` or a `Note` with the
    /// labelled output. `private` (`!!`) output is never sent to the model;
    /// shared (`!`) output joins the conversation. See PROTOCOL_V2 section
    /// 7b for who may send it and what is and is not checked.
    Shell {
        session_id: Uuid,
        command: String,
        /// `!!`: shown but never reaches the model (additive, default false).
        #[serde(default)]
        private: bool,
    },
    /// Steer one live sub-agent of a RUNNING session (PROTOCOL_V2 section 4,
    /// H3d): `text` joins that child's own transcript at its next safe
    /// boundary, so its next model turn carries it. `agent` is the swarm
    /// row's `id`. Errors (requester only) when no such live child exists.
    /// No broadcast on success: the swarm row is unchanged, the child's
    /// transcript shows the message. UI effect: a composer action on a row.
    SteerAgent {
        session_id: Uuid,
        agent: String,
        text: String,
    },
    /// Stop one live sub-agent (PROTOCOL_V2 section 4, H3d). Only that child
    /// ends: its parent run and siblings continue. The row turns `killed` in
    /// place (a `tool` frame), and the parent's `delegate` call (or
    /// `delegate_status`) reports the stop. Errors (requester only) when no
    /// such live child exists. A kill while an approval ask of that child is
    /// pending takes effect when the ask is answered or times out.
    KillAgent { session_id: Uuid, agent: String },
    /// Stop one background shell command of the session (PROTOCOL_V2
    /// section 13). `JobsChanged` follows once its processes are gone.
    /// Errors (requester only) when it does not exist or has already ended.
    StopJob { session_id: Uuid, job: String },
    /// Ask for the end of a background command's output; answered by
    /// `JobOutput` to the requester only.
    GetJobOutput { session_id: Uuid, job: String },
    /// Send a message to a RUNNING session: it is injected at the next safe
    /// boundary (between model turns, after pending tool results) and the
    /// run continues. An idle session refuses it (submit instead). Replies
    /// `Steered` on success; the injected text persists as a `Task` event.
    Steer { session_id: Uuid, text: String },
    /// Hold a message for the session's NEXT run. While a run is active the
    /// server keeps it in the session queue and starts it as a new run when
    /// the current run finishes successfully (never after a failure or an
    /// interrupt). Replies `QueueChanged` to the session's subscribers. An
    /// idle session starts the run at once, exactly like `Submit`.
    Enqueue { session_id: Uuid, text: String },
    /// Remove one queued message by its position (0 = next to run). Replies
    /// `QueueChanged`; an out-of-range index is an error.
    Dequeue { session_id: Uuid, index: u32 },
    /// Compact an IDLE session now (H9b, `/compact`): the older transcript is
    /// summarized by the same routine autocompaction uses, ignoring the
    /// threshold and the min-interval rule. Refused while a run is active
    /// (error "session busy - compact when idle"). Replies with a correlated
    /// `Note` (`compacted: N -> M tokens`, or the nothing-to-compact note),
    /// then `ContextChanged` with the refreshed gauge.
    /// `focus` (additive) is what the summary must keep in detail, in the
    /// user's words; absent on older clients.
    Compact {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// Arm a scheduled wake for the session (H5a). One wake per session: a
    /// new one replaces the old. Exactly one of `after_minutes` (one-shot,
    /// 1..=10080) or `every_minutes` (recurring, 5..=10080) must be set, and
    /// `prompt` must not be empty. When the wake fires on an idle session the
    /// prompt starts a run through the same path a queued follow-up uses; on
    /// a busy session it is queued. Replies by publishing `WakeChanged` to
    /// subscribers; bad arguments are an error.
    Wake {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_minutes: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every_minutes: Option<u32>,
        prompt: String,
    },
    /// `/loop` and `/schedule`, as typed: the server reads the time in its own
    /// time zone. Arms the session's one wake like `wake`; empty `text` asks
    /// what is armed and `off` removes it. Answered by a `note`.
    Timer {
        session_id: Uuid,
        /// `/loop`: rounds in this session, until a command succeeds.
        #[serde(default)]
        rounds: bool,
        text: String,
    },
    /// Cancel the session's armed wake (publishes `WakeChanged { wake: None }`).
    /// Errors when no wake is armed.
    CancelWake { session_id: Uuid },
    /// Answer a pending approval (first responder wins).
    Approve {
        request_id: String,
        decision: Decision,
    },
    /// Answer a proposed plan (H2b). `Approve` flips the session to `build`
    /// and starts a run that executes the plan (`note`, when present, is
    /// appended). `Revise` keeps `plan` and starts another plan run with the
    /// `note` as the task (required). Errors when no plan is pending. Replies
    /// with `PlanDecided` to subscribers, then the run's own frames.
    DecidePlan {
        session_id: Uuid,
        decision: PlanDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Mutate session/engine config for future turns.
    SetConfig { patch: ConfigPatch },
    /// Ask which permission rules decide a hypothetical tool call in this
    /// session (the rules as the session holds them now). `args` are the
    /// call's JSON arguments, e.g. `{"command": "rm -rf x"}`. Answered by a
    /// correlated `note` whose text is one line per rule (`matched` or `no
    /// match (reason)`) and a final `result: allow|ask|deny|no rule` line.
    /// UI effect: shows the note (the explain view / scrollback note); it
    /// changes nothing. Scoped like `steer`.
    ExplainRule {
        session_id: Uuid,
        tool: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    /// Fork a session: copy its log under a fresh id (engine `fork`). `turn`
    /// (Program V4, additive) forks after user turn n, 1-based; absent = the
    /// tip, which is what every pre-V4 client sends. The server refuses a
    /// turn outside 1..=turns with an `error` frame. The reply is a `note`
    /// (`forked <src> -> <new>`) on the requester's reply channel; the new
    /// session's lineage (`SessionMetaWire::forked_from`) reaches clients on
    /// the next `sessions` list.
    Fork {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u32>,
    },
    /// Create an empty session without submitting a task.
    NewSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// List sessions (answered by `sessions`).
    ListSessions {},
    /// Permanently delete a session (store-level). Refused while the
    /// session's run is active; answered by a correlated `note`.
    DeleteSession { session_id: Uuid },
    /// The session as a Markdown document (`/export`), built from its whole
    /// log. Answered to the requester by `session_export`.
    ExportSession { session_id: Uuid },
    /// Rename and/or pin a session; an absent field stays as it is. The title
    /// is trimmed to one line of at most 120 characters and may not be empty.
    /// Works while a run is active. Answered by a correlated `note`; the
    /// client lists the sessions again for the new row. UI effect: the
    /// session's row (its title, and pinned rows first).
    UpdateSession {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned: Option<bool>,
    },
    /// Create a task: a new session bound to a fresh git worktree and
    /// branch off `base` (default HEAD of the server's repo). Answered by
    /// a correlated `task_created`. With `session_id`, one that was moved to
    /// another project, it is that project's repo.
    CreateTask {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
    },
    /// Diff/branch status of a task session. Answered by `task_status`.
    GetTaskStatus { session_id: Uuid },
    /// Merge a task's branch back into the base it branched from
    /// (review-first: a conflicted merge aborts cleanly). Answered by
    /// `task_merged`.
    MergeTask {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// List automations (answered by `automations`).
    AutomationsList {},
    /// Add an automation: a prompt on an interval.
    AutomationAdd {
        name: String,
        prompt: String,
        interval_minutes: u32,
    },
    /// Remove an automation by name. Both mutations answer with the
    /// refreshed `automations` list.
    AutomationRemove { name: String },
    /// Open a remote-control tunnel for a session through a relay bridge
    /// (a deployed cloud/bridge worker). `bridge_url` is the relay's
    /// base (scheme + host). Answered by `remote_control_started` with
    /// the share URL to open on any device.
    RemoteControl {
        session_id: Uuid,
        bridge_url: String,
    },
    /// Publish an assistant answer as a shareable web page. Answered by
    /// `page_published` with the share URL.
    PublishPage {
        session_id: Uuid,
        title: String,
        content_md: String,
    },
    /// Publish a file of the project, a page the agent made (`/share <file>`):
    /// `.html` as it is, `.md` and `.txt` rendered. Shared again in the same
    /// session it keeps its address. Answered by `page_published`.
    ShareFile { session_id: Uuid, path: String },
    /// Ask for provider auth status rows (answered by `auth_providers`).
    /// (The reply-shaped `AuthProviders { rows: [] }` still works for
    /// older clients; new clients send this.)
    AuthProvidersReq {},

    /// Persist router defaults into the server's config.toml and apply
    /// them to future sessions. Answered by a correlated `note`.
    PersistRouter {
        cheap: String,
        strong: String,
        cheap_fallback: Option<String>,
        strong_fallback: Option<String>,
    },
    /// Save a default model and provider to the server's config.toml
    /// (`default_model` / `default_provider`) for FUTURE sessions. The
    /// session the user is in keeps its own model; an explicit save is the
    /// only way a default changes (decision 3, PLAN.md 10.2a). Local
    /// connections only. Answered by a correlated `note`, or an `error`
    /// when either value is empty, has a control character, or names a
    /// provider the server does not know.
    PersistDefaultModel { model: String, provider: String },
    /// Liveness check (answered by `pong`).
    Ping {},

    // ---- server -> client ----
    /// Handshake reply. `commands` (Program V, Part B, additive): the names
    /// of the project commands in the server's working directory
    /// (`.claude/commands/<name>.md`), sorted. Clients store them for the
    /// slash popup and send a `/name` line only when the name is listed;
    /// any other unknown `/word` is a local notice. Absent on servers that
    /// predate it, which reads as an empty list. The list is read once per
    /// connection: a command added later shows after a reconnect.
    /// `approval_mode` is the mode a session this connection starts would
    /// begin in. Clients show it on the status surface until a session is
    /// attached (its snapshot then says). Absent on servers that predate it,
    /// which start in `ask`.
    Welcome {
        server_version: String,
        protocol: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        commands: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_mode: Option<ApprovalModeWire>,
        /// The same names with a line on what each does, and the skills a
        /// user may start with `/name` (additive). Clients that read it use
        /// it in place of `commands`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        command_rows: Vec<CommandWire>,
    },
    /// Full or incremental catch-up state for an `attach`: replayable
    /// persisted events plus the live (non-persisted) view.
    Snapshot {
        session_id: Uuid,
        last_seq: u64,
        events: Vec<SessionEvent>,
        live: LiveState,
    },
    /// One persisted-transcript event, replayed or appended live.
    ///
    /// Effects by variant (the shared fold in teumi_view): every variant
    /// is folded in log order. `HandedOff` (C6c, ownership fact, additive)
    /// means this session moved to another host (`to`, `carrier_ref` name
    /// the target and the git ref). It is not model content: clients show
    /// one transcript note ([`teumi_view::handoff_note`]) and change no
    /// other state. The host that exported the session refuses runs on it
    /// until an import brings a longer log; that refusal arrives as an error
    /// reply, not as this event. `Progress` (team stage note, additive) is
    /// one transcript note in log order and changes no other state; it is
    /// never model content, compaction input, or a turn boundary (see
    /// docs/PROTOCOL_V2.md section 10).
    Event { event: SessionEvent },
    /// A streaming delta (text or reasoning; never tool-call items).
    Delta { delta: WireDelta },
    /// Tool or subagent activity.
    Tool { activity: WireToolActivity },
    /// A mutating tool call awaits a decision; all attached clients see it.
    /// `agent` names the asking sub-agent (H3b) and is absent for the run's
    /// own calls. UI effect: append to the approval FIFO; the front shows
    /// the ask, prefixed `[agent] ` when `agent` is present.
    ApprovalRequested {
        request_id: String,
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        /// Unix milliseconds after which the server auto-denies the request
        /// ("approval request timed out"); absent when the request never
        /// times out. UI effect: a strip may show the time left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_ms: Option<u64>,
    },
    /// The decision landed (echoed to every client).
    ApprovalResolved {
        request_id: String,
        decision: Decision,
    },
    /// A steer was accepted and queued for injection into the active run.
    /// UI effect: show `text` as a pending (dim) task echo until its
    /// persisted `Event { event: SessionEvent::Task }` arrives with the same
    /// text, which replaces the pending echo in transcript order.
    Steered { text: String },
    /// The session's queue changed (enqueue, dequeue, or a queued message
    /// starting its run). `queued` is the full list, front first.
    /// UI effect: REPLACE the queue chips above the composer with `queued`
    /// (an empty list clears them). Snapshot's `LiveState.queued` resets
    /// them the same way on attach.
    QueueChanged { queued: Vec<String> },
    /// The session's context occupancy was recomputed: after every run ends
    /// (success, failure or abort) and after a `Compact`. `used` is the
    /// estimated size of the next request in tokens; `window` is the
    /// effective per-turn input window it is measured against.
    /// UI effect: SET the status surface's context meter to `used / window`.
    /// This is the context figure; cumulative tokens are not context.
    /// Snapshot's `LiveState.context` shows the last value on attach.
    ContextChanged { used: u64, window: u64 },
    /// The number of changed paths in the session's working tree
    /// (`git status --porcelain` lines), recomputed after every run ends,
    /// with `ContextChanged`. Not sent when the directory is not a git
    /// repository. UI effect: SET the status surface's changed-files count
    /// (`*3`); 0 hides it. Snapshot's `LiveState.workspace_dirty` shows the
    /// last value on attach. Additive: older clients ignore the frame.
    WorkspaceChanged { dirty: u32 },
    /// The session's armed wake changed: set, replaced, cancelled, fired (a
    /// one-shot clears, a recurring one re-arms with a new `next_at_unix`).
    /// UI effect: SET the status surface's wake line from `wake` ("wakes in
    /// 12m", formatted client-side from `next_at_unix`); `None` clears it.
    /// Snapshot's `LiveState.wake` shows it on attach.
    WakeChanged { wake: Option<WakeWire> },
    /// An event worth a push for devices that are not attached (H5a). Never
    /// rendered in the transcript. UI effect: an attached client MAY show
    /// `text` as a toast; the relay turns the frame into a push for detached
    /// devices. Sent for run done / failed, proposed plans and fired wakes;
    /// never for an interrupt. Approval requests are not notified yet (the
    /// `approval` kind is reserved).
    Notify { kind: NotifyKind, text: String },
    /// A BACKGROUND sub-agent settled (PROTOCOL_V2 section 4, H3d): `agent`
    /// is its swarm-row id, `ok` is false for a failure or a user kill, and
    /// `brief` is the first 200 chars of its result. It comes with a
    /// `Notify` (`done` or `failed`, text `sub-agent <label> finished` or
    /// `... failed`). UI effect: the matching swarm row already shows its
    /// final state; an attached client raises a toast when that agent is not
    /// the focused view, and the last-note line takes the notify text.
    /// Foreground sub-agents never send it. `delegate_status` polling stays
    /// for the model.
    AgentFinished {
        agent: String,
        ok: bool,
        brief: String,
    },
    /// The session's background shell commands, oldest first, settled ones
    /// included (PROTOCOL_V2 section 13); sent whenever one starts or ends.
    /// UI effect: SET the command rows of the tasks screen and the running
    /// count on the status surface. Snapshot's `LiveState.jobs` seeds them.
    JobsChanged { jobs: Vec<BackgroundJob> },
    /// The last lines that the running command `call_id` printed so far,
    /// without terminal escapes (PROTOCOL_V2 section 21); sent every so often
    /// while they change, never for a sub-agent's command. UI effect: SET the
    /// lines under that running step; they go once its `Done` arrives, or the
    /// turn ends. Snapshot's `LiveState.turn_tools` seeds them.
    ToolOutput { call_id: String, text: String },
    /// Answer to `export_session`: a suggested file name (a bare name, no
    /// folder) and the whole session as Markdown. Private (`!!`) commands and
    /// tool output are left out. UI effect: the client saves it as a file.
    SessionExport { name: String, markdown: String },
    /// Answer to `get_job_output`: the last lines of the command's output,
    /// without terminal escapes. `cut` says earlier output was left out.
    /// UI effect: replaces the output shown under the selected command.
    JobOutput {
        job: String,
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    /// Config mutated (echo of the applied patch).
    /// UI effect: a `phase` in the patch updates the phase label on the
    /// status surface (`plan` / `build`); a `rules` list replaces the
    /// rules the settings view lists; the other fields as before.
    ConfigChanged { patch: ConfigPatch },
    /// A plan-phase run finished with a plan: the run is paused and waits
    /// for a decision. `items` is the proposed plan.
    /// UI effect: BLOCKS on a decision exactly like an approval (the strip,
    /// buttons or sheet per target), showing `items`. Queued follow-ups
    /// wait until the decision. Snapshot's `LiveState.plan_pending` shows it
    /// on attach.
    PlanProposed { items: Vec<PlanItem> },
    /// The plan decision landed (echoed to every client).
    /// UI effect: CLEARS the plan decision block opened by `PlanProposed`.
    PlanDecided { decision: PlanDecision },
    /// Answer to `list_sessions`.
    Sessions { sessions: Vec<SessionMetaWire> },
    /// Answer to `create_task`: the new session runs inside a dedicated
    /// worktree on its own branch.
    TaskCreated {
        session_id: Uuid,
        worktree: String,
        branch: String,
    },
    /// Answer to `task_status`: per-task diff/branch state.
    TaskStatus {
        session_id: Uuid,
        worktree: String,
        branch: String,
        running: bool,
        ahead: u64,
        files: Vec<TaskFileStat>,
    },
    /// Answer to `merge_task`: conflicted merges abort cleanly (ok=false
    /// with the conflicting paths) and the base stays untouched.
    TaskMerged {
        session_id: Uuid,
        ok: bool,
        summary: String,
    },
    /// Answer to `remote_control`: the tunnel is up; open `url` (web
    /// viewer) on any device to watch and drive the session.
    RemoteControlStarted { url: String },
    /// Answer to `automations_list` and both mutations.
    Automations { rows: Vec<AutomationWire> },
    /// Answer to `publish_page`: the share URL of the rendered page.
    PagePublished {
        url: String,
        /// What the user should know about it: something the page needs and
        /// does not have.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Answer to `auth_providers`: one row per registry provider. `setup`
    /// (additive) is present only while the server runs with no usable
    /// provider (it started without a key or sign-in): the provider it
    /// wanted and the one-line reason. Clients open their first-run setup
    /// (credentials, then the default model) on it. Absent once a
    /// credential saved through `auth_set_key` or a finished `auth_start`
    /// sign-in has made a provider usable, and from older servers.
    AuthProviders {
        rows: Vec<AuthProviderWire>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup: Option<ProviderSetupWire>,
    },
    /// A run completed.
    TurnDone { summary: WireRunSummary },
    /// A run errored.
    TurnFailed { error: String },
    /// A run was aborted (interrupt). `unread` are the steers it had not
    /// read yet, oldest first; they are not sent any more. UI effect: the
    /// client that asked for the stop puts them back into the composer.
    TurnAborted {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unread: Vec<String>,
    },
    /// OAuth sign-in progress (server-side flows stream status to remote
    /// clients: waiting URL, device code, outcome).
    OAuthProgress {
        provider: String,
        stage: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_code: Option<String>,
    },
    /// Start a provider's sign-in flow on the SERVER (the browser opens
    /// there); progress streams to `session_id` as `oauth_progress`
    /// frames and completion lands as a `note`. OAuth-capable providers
    /// only (anthropic, openai-compat, zai).
    AuthStart { session_id: Uuid, provider: String },
    /// Save an API key for a provider (the non-oauth path); answers with
    /// a `note`.
    AuthSetKey {
        session_id: Uuid,
        provider: String,
        key: String,
    },
    /// Give the session a secret (`value`), or take it away (`value`
    /// absent). Its shell commands get it as the environment variable
    /// `name`; the model, the session log and every client see
    /// `[secret <name>]` where the value would stand. It is held in the
    /// server's memory only: a restart forgets it. A value is refused over a
    /// remote-control tunnel (it would pass the bridge); taking one away is
    /// not. Answered by a correlated `note`, or an `error` that says why
    /// not. UI effect (every client, through `config_changed`'s `secrets`):
    /// the names listed under `/secret`.
    SetSecret {
        session_id: Uuid,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// Remove a provider's saved credential: the API key line in Teumi's
    /// env file and Teumi's own stored sign-in tokens. Never another
    /// tool's files; a credential that only another tool holds is refused.
    /// Answered by a correlated `note` (what was removed, or the refusal)
    /// and followed by a fresh `auth_providers` frame to the requester.
    /// UI effect (every client): the provider's credentials row returns to
    /// "not configured" (or to what remains, such as a shell-exported key),
    /// and the note is shown. Running sessions keep the provider object they
    /// were built with; removal does not stop them.
    AuthRemove { session_id: Uuid, provider: String },
    /// Reuse a sign-in another tool on the SERVER's machine already holds
    /// (Claude Code, Codex CLI), as listed in
    /// [`ProviderSetupWire::reusable`]: the server copies it into Teumi's
    /// own store and reloads its providers. Answered by a correlated `note`
    /// and followed by a fresh `auth_providers` frame, like `auth_set_key`.
    AuthReuse { session_id: Uuid, provider: String },
    /// Change which accounts a provider has, where it may have several, and
    /// their order ([`AccountChange`]). Local connections only, like
    /// `auth_set_key`. A sign-in streams its `oauth_progress` like that of
    /// `auth_start`; every change is answered by a correlated `note` (or an
    /// `error`) and followed by a fresh `auth_providers` frame. Clients offer
    /// it only for a row with `accounts`: an older server does not know it.
    AuthAccount {
        session_id: Uuid,
        provider: String,
        change: AccountChange,
    },
    /// The router's default-model picture: what is signed in, the
    /// derived recommendation, and the active fallback chains. The
    /// settings page prefills its defaults card from this.
    RouterDefaultsReq {},
    /// The reply to `router_defaults_req` (settings page, defaults card).
    RouterDefaults {
        authed: Vec<String>,
        recommended_cheap: Option<String>,
        recommended_strong: Option<String>,
        cheap_fallback: Vec<String>,
        strong_fallback: Vec<String>,
    },
    /// Ask for the model catalog (answered by `models`). Clients send it
    /// when a model picker opens.
    ModelsReq {},
    /// The reply to `models_req`. UI effect (every client): the model
    /// picker replaces its list with `models`, in the order given (the
    /// server sorts available rows first, then provider, then id). Rows
    /// with `available: false` are shown but cannot be selected; a
    /// selectable row is switched with `set_config` (`ConfigPatch.model`).
    Models { models: Vec<ModelWire> },
    /// Ask for the configured personas (`[agents.<name>]` in config.toml),
    /// answered by `personas`. Clients send it when a persona picker opens.
    /// With `session_id`, those of the folder that session works in.
    PersonasReq {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
    },
    /// The reply to `personas_req`. UI effect (every client): the persona
    /// picker replaces its list with `personas`, in the order given (the
    /// server sorts by name). The row whose name equals
    /// `LiveState.persona` is marked current. A persona is switched with
    /// `set_config` (`ConfigPatch.persona`); `ConfigChanged` echoes it. An
    /// empty name clears the persona (back to the default prompt and lists;
    /// a no-op when none is set).
    /// Each row carries a one-line summary, never the full system prompt.
    /// `styles` (additive) are the output styles `/style` picks from, sorted
    /// by name: switched with `ConfigPatch.style`, the current one marked
    /// from `LiveState.style`.
    Personas {
        personas: Vec<PersonaWire>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        styles: Vec<StyleWire>,
    },
    /// Ask for the skills of a session's directory (the server's own when
    /// `session_id` is absent), answered by `skills`. Clients send it when
    /// the `/skills` screen opens.
    SkillsReq {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
    },
    /// The reply to `skills_req` and `set_skill_hidden`. UI effect (every
    /// client): the `/skills` screen replaces its list, in the order given
    /// (project, personal, built-in), and the slash popup takes
    /// `command_rows` as `welcome` gives them.
    Skills {
        skills: Vec<SkillWire>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        command_rows: Vec<CommandWire>,
    },
    /// Hide a skill from the model, or show it again. Saved in config.toml
    /// (`[skills] hidden`) and applied to every session's next run; `/name`
    /// keeps working. Answered by `skills`.
    SetSkillHidden {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        name: String,
        hidden: bool,
    },
    /// Ask what the user's other coding agents have that Teumi could use too
    /// (`/sync`), answered by `sync`. Changes nothing.
    SyncReq {},
    /// Bring in the rows `ids` names, or take them out again (`on` false).
    /// The id `all` is every row that is new and is brought in without being
    /// picked by itself. Answered by `sync`, after the MCP servers started
    /// again when one of them changed.
    SyncSet { ids: Vec<String>, on: bool },
    /// The reply to `sync_req` and `sync_set`. UI effect (every client): the
    /// `/sync` screen replaces its list, `text` shows as a note, and the slash
    /// popup takes `command_rows` as `welcome` gives them.
    Sync {
        rows: Vec<SyncRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        command_rows: Vec<CommandWire>,
    },
    /// `/mcp`, `/browser` and `/computer`: act on the MCP servers. `name` is the
    /// server's, and for the last two what the user typed. Notes tell how it goes; the
    /// answer is a `note` or an `error`.
    Mcp {
        action: McpAction,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
    },
    /// `/reload`: read config.toml, agents and MCP servers again without a
    /// restart. Answered by `reloaded` or `error` (nothing changed then).
    Reload {},
    /// The reply to `reload`. `text` says what is loaded now. UI effect
    /// (every client): shows it as a note and takes `command_rows` as
    /// `welcome` gives them.
    Reloaded {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        command_rows: Vec<CommandWire>,
    },
    /// Read what a sub-agent of `session_id` did so far: `agent` is its own
    /// session (a swarm row's `session_id`), `after` the log events the client
    /// has. Answered by `agent_log`. Clients send it while the agent's page is
    /// open, and again as it works.
    AgentLogReq {
        session_id: Uuid,
        agent: Uuid,
        after: u64,
    },
    /// The reply to `agent_log_req`: the events after the first `after` of
    /// the agent's log, and how many there are now. UI effect (every client):
    /// the agent's page folds them as it folds a session's own. An answer
    /// that does not go on from what the client has starts over when `after`
    /// is 0 and is dropped otherwise.
    AgentLog {
        session_id: Uuid,
        agent: Uuid,
        after: u64,
        count: u64,
        events: Vec<SessionEvent>,
    },
    /// Ask what each step of a turn changed, and the session as a whole.
    /// `turn` is the id of any tool call of that turn, absent for the newest
    /// that has one. Answered by `work`. Clients send it while their list of
    /// steps shows, when a step changed files and when the turn is over.
    WorkReq {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<String>,
    },
    /// The reply to `work_req`, from what the log keeps for a rewind and the
    /// files as they are now. `turn` is as asked. UI effect (every client):
    /// the lists of files say what to read and what only got the change that
    /// many files got. Until it is there they have the names and counts of
    /// the calls.
    Work {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<String>,
        work: Box<teumi_view::filekinds::Work>,
    },
    /// Ask for the changed lines of one file that `work` lists, from the
    /// session's first change of it to now. Answered by `work_file`.
    WorkFileReq { session_id: Uuid, path: String },
    /// The reply to `work_file_req`. UI effect (every client): the file's
    /// page shows them. `more` lines are left out at the end.
    WorkFile {
        session_id: Uuid,
        file: teumi_view::filekinds::WorkFile,
        lines: Vec<teumi_view::filekinds::WorkLine>,
        #[serde(default)]
        more: u32,
    },
    /// Ask where a session can go back to, answered by `rewind_points`.
    /// Clients send it when the `/rewind` screen opens.
    RewindPointsReq { session_id: Uuid },
    /// The reply to `rewind_points_req`. UI effect (every client): the
    /// `/rewind` screen lists `points` in the order given (the
    /// conversation's messages, newest first, then the branches earlier
    /// rewinds left).
    RewindPoints {
        session_id: Uuid,
        points: Vec<RewindPointWire>,
    },
    /// Go back to just before log event `at` (a `rewind_points` row): the
    /// conversation, the files, or both. Refused while a run is active.
    /// Answered by `rewound`; every attached client gets a fresh `snapshot`.
    Rewind {
        session_id: Uuid,
        at: u64,
        conversation: bool,
        files: bool,
    },
    /// The reply to `rewind`. UI effect: `text` as a note, and `prompt` (the
    /// message the conversation is back before) goes into an empty composer,
    /// to send again or change. A client that asked nothing never gets it.
    Rewound {
        session_id: Uuid,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    /// Move the session to another folder on the server's machine (`/move`).
    /// `folder` is absolute, `~/...`, or from the session's folder on; `-` is
    /// the one it was in before, and empty asks where it is. Refused while a
    /// run or a sub-agent is at work. Answered by `session_moved`; every
    /// attached client gets a fresh `snapshot`.
    MoveSession { session_id: Uuid, folder: String },
    /// The reply to `move_session`. UI effect: `text` as a note. `folder` is
    /// where the session works now. A client that asked nothing never gets it.
    SessionMoved {
        session_id: Uuid,
        folder: String,
        text: String,
    },
    /// Ask something beside the conversation (`/btw`): answered from what the
    /// session knows, while a run goes on or not, without a trace in the
    /// conversation. The server keeps nothing: `earlier` is the side
    /// conversation so far, which the client holds. Answered by one
    /// `btw_answer`.
    Btw {
        session_id: Uuid,
        question: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        earlier: Vec<SideTurn>,
    },
    /// The reply to `btw`, to the asker only. `error` stands in for an
    /// `answer` that could not be had. UI effect: the side conversation
    /// shows it under `question`.
    BtwAnswer {
        question: String,
        #[serde(default)]
        answer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Where the conversation stands, in one sentence (`/recap`); answered
    /// by a correlated `note`.
    Recap { session_id: Uuid },
    /// A fresh session that starts from a summary of this one (`/handoff`),
    /// written with `focus` in mind when given. This session stays as it is.
    /// Answered by `handoff_ready`.
    Handoff {
        session_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// The reply to `handoff`. UI effect: the client opens `session_id`, the
    /// fresh session, and shows `text` as a note.
    HandoffReady { session_id: Uuid, text: String },
    /// Give `task` to a copy of the session's agent, which knows the
    /// conversation so far and works beside it (`/subtask`). It is a swarm
    /// row like any sub-agent (`steer_agent` and `kill_agent` take it), goes
    /// on when the session's run ends, and settles with `agent_finished`;
    /// the session's agent is told the result. Answered by a `note`.
    Subtask { session_id: Uuid, task: String },
    /// Run a workflow, a script that drives many agents (`/workflow`): its
    /// name, then its arguments. It is a background command of the session
    /// (`jobs_changed`); its agents are swarm rows like a `subtask`. Needs an
    /// idle session; without one it starts a new session, as `submit` does.
    /// Answered by a `note`.
    Workflow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        text: String,
    },
    /// Work in the owner's cloud (`/cloud`): `text` is what the user typed. A
    /// task starts a run of its own; `move` sends the session there and
    /// `back` brings it home. Answered by a `note`, and by a new `snapshot`
    /// when the session's log changed. Refused through a bridge.
    Cloud {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        text: String,
    },
    /// Have a change reviewed in a fresh context (`/review`), beside the
    /// session. `what` is what the user typed: `security` first looks for
    /// security problems only, then a pull request, a branch, a commit or a
    /// range (nothing: the uncommitted changes, or the branch), and the rest
    /// says what to look at. A swarm row like a `subtask`; the ranked findings
    /// join the conversation. Answered by a `note`.
    Review { session_id: Uuid, what: String },
    /// Ask for a change's diff (`/diff`); `what` names it as in `review`,
    /// without `security` or a note. Answered by `diff`.
    DiffReq { session_id: Uuid, what: String },
    /// The reply to `diff_req`: what the change is and its unified diff. UI
    /// effect: the diff screen shows it. `cut` says the end is missing.
    Diff {
        title: String,
        diff: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    /// Ask for a page to read (`/release-notes`). Answered by `page`. The
    /// session is absent before the first message.
    PageReq {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        page: PageKind,
    },
    /// The reply to `page_req`: lines of text, a heading starts with `#`. UI
    /// effect: the reader screen shows it.
    Page { title: String, text: String },
    /// Take old tool output out of what the model reads, without a model call
    /// (`/context drop`). Refused while a run goes on. Answered by a `note`.
    DropOutput { session_id: Uuid },
    /// Remove a remembered fact by its title (`/memory forget`). Answered by
    /// a `note`.
    ForgetFact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        title: String,
    },
    /// Ask for the rules the agent hears when it breaks them (`/rules`).
    /// Answered by `rules`, as are the three below.
    RulesReq {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
    },
    /// Have a model make a rule out of the user's words. Saves nothing: the
    /// answer's `draft` is for the user to look at. Words that start with the
    /// name of a rule and a colon change that one.
    RuleDraftReq {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        words: String,
    },
    /// Save a draft: over the rule its `source` names, else as a new one of
    /// the project or, `personal`, of the user.
    RuleSave {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        draft: HouseRule,
        personal: bool,
    },
    /// Delete the rule file `source` names.
    RuleRemove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        source: String,
    },
    /// The reply to the four above. UI effect: the `/rules` list takes `rows`,
    /// `draft` shows with the ways to save it, and `text` as a note.
    Rules {
        rows: Vec<HouseRule>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft: Option<HouseRule>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// Prepare feedback about Teumi for its issues on GitHub (`/feedback`).
    /// Posts nothing; answered by `feedback_draft`.
    Feedback {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        text: String,
    },
    /// The reply to `feedback`: exactly what would be posted, and the issues
    /// that may say it already. UI effect: a list to pick from; nothing goes
    /// out before the user picks. Without `can_post` a pick opens the browser.
    FeedbackDraft {
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        matches: Vec<FeedbackMatch>,
        can_post: bool,
        /// What went wrong while looking, if anything.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Post the draft as a new issue, or as a comment on `issue`. It is
    /// public and carries the user's GitHub name. Answered by a `note`.
    SendFeedback {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue: Option<u32>,
    },
    /// Hold the session's agent and every sub-agent before their next step,
    /// or let them go on (`/pause`). While nothing runs it is answered by a `note`; a run that
    /// starts, and one that ends with nothing left beside it, lifts it.
    /// Answered to everyone by `pause_changed`.
    Pause { session_id: Uuid, paused: bool },
    /// The session is held, or no longer. UI effect: SET the paused label on
    /// the status surface. Snapshot's `LiveState.paused` seeds it.
    PauseChanged { paused: bool },
    /// An informational toast/scrollback note (slash-command results).
    Note { text: String },
    /// Answer to `ping`.
    Pong {},
    /// A request failed (echoes the request `id`). `kind` lets clients
    /// react without string matching (e.g. auto re-auth on auth errors);
    /// absent on older servers.
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<ErrorKind>,
    },
}

// ---------------------------------------------------------------------------
// Shared payload types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Execute this call once.
    AllowOnce,
    /// Execute this call and every later mutating call this run (the
    /// TUI's sticky `a`).
    AllowAll,
    /// Execute this call and auto-approve every later call of the SAME tool
    /// for the rest of the session (additive). Distinct from `AllowAll`,
    /// which covers every tool, for the rest of the run only. UI effect:
    /// label `allow <tool> for session`, key `s` in the terminal.
    AllowTool,
    /// Execute this call and remember its command for the project: the same
    /// command no longer asks, in any session there, until it is removed
    /// (`ConfigPatch.forget_command`). Only for `bash` calls that
    /// `teumi_types::remember::offer` has an answer for, and only where
    /// `LiveState.remembered` is present. It is resolved as `allow_once`.
    /// UI effect: label `always allow <command> in this project`, key `c`
    /// in the terminal.
    AllowCommand,
    Deny,
}

/// The answer to a proposed plan (`DecidePlan` / `PlanDecided`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecision {
    /// Flip to `build` and execute the plan.
    Approve,
    /// Stay in `plan` and plan again with the note.
    Revise,
}

impl Decision {
    /// The decisions every approval offers, in protocol order (approval
    /// sheet and strip rows). `AllowCommand` is offered per call.
    pub const ALL: [Decision; 4] = [
        Decision::AllowOnce,
        Decision::AllowAll,
        Decision::AllowTool,
        Decision::Deny,
    ];

    /// The shared approval-decision words (AGENTS.md invariant 1).
    pub const fn label(self) -> &'static str {
        match self {
            Decision::AllowOnce => "allow once",
            Decision::AllowAll => "allow all",
            Decision::AllowTool => "allow tool for session",
            Decision::AllowCommand => "always allow command in this project",
            Decision::Deny => "deny",
        }
    }
}

/// One permission rule on the wire (`[permissions]` in config.toml, the
/// same grammar). `effect` is `"allow"`, `"ask"` or `"deny"`; `spec` is
/// `tool` or `tool(pattern)`, e.g. `bash(cargo test*)` or `read`.
///
/// UI effect: the settings view lists each rule as `effect spec`. The
/// server rejects a whole `ConfigPatch` when any entry does not parse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleWire {
    pub effect: String,
    pub spec: String,
}

/// Config mutations a client may request (all optional; `None` = leave).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxPolicy>,
    /// `ask` / `yolo` / `deny` (the /mode command).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalModeWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<String>>,
    /// Persona switch (the /agent command).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    /// Output style switch (the /style command): a style's name, or
    /// `default` (or empty) for none. An unknown name rejects the patch.
    /// Echoed in `ConfigChanged`; `LiveState.style` reports the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// What the session works toward, from its next task on; "" takes it off.
    /// A task `/goal <text>` sets it as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// The run phase for future runs: `plan` (read-only) or `build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    /// The whole permission rule set for future runs (`allow`/`ask`/`deny`
    /// rules). When present it REPLACES the session's rules; an empty list
    /// clears them. Any unparsable entry rejects the whole patch with an
    /// error that names that rule, and nothing changes. Echoed back in
    /// `ConfigChanged`; `LiveState.rules` reports the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<RuleWire>>,
    /// The reasoning effort for future turns (`low` .. `max`). Absent leaves
    /// it alone. UI effect (ConfigChanged, every client): shows
    /// `effort <label>` next to the model on the status surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Clears the session's effort back to the provider default (no label).
    /// The "unset" form, because `effort` alone cannot say "none". Wins over
    /// `effort` when both are sent. Absent or false leaves it alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_effort: bool,
    /// Ask supporting providers for a readable reasoning summary on future
    /// turns (H7b). Absent leaves it alone; `false` turns it off. Display
    /// only: it does not change billing. Echoed in `ConfigChanged`.
    /// UI effect: none on the status surface; clients still gate the
    /// reasoning DISPLAY on their own opt-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<bool>,
    /// The named model roles for future turns (H7c: `plan`, `subagent`,
    /// `critic`, `summary`). Present REPLACES the whole set; an all-unset
    /// value clears it. Absent leaves the roles alone. Echoed in
    /// `ConfigChanged`; `LiveState.roles` reports the result. UI effect
    /// (ConfigChanged, every client): the settings list shows the four roles
    /// and their model ids, with unset roles shown as `router`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Box<ModelRoles>>,
    /// The per-turn context cap for future turns (`max_input_tokens`), in
    /// tokens; the selected model's own window still applies when smaller.
    /// Below [`MIN_CONTEXT_LIMIT`] the whole patch is rejected. Absent
    /// leaves it alone. Echoed in `ConfigChanged`; `LiveState.max_input_tokens`
    /// reports the result. UI effect: the context meter's window follows on
    /// the next `ContextChanged`, and `/context` names the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    /// Turns autocompaction on or off for future turns (`[compaction]
    /// enabled`). Absent leaves it alone. UI effect: while off, the status
    /// line ends its context meter with `auto-compact off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<bool>,
    /// The autocompaction trigger for future turns, as a fraction of the
    /// context window (`[compaction] threshold_frac`), strictly between 0
    /// and 1; anything else rejects the whole patch. Absent leaves it alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<f64>,
    /// Turns `bash` output trimming on or off (`/trim`, `[tools]
    /// compress_output`). It is process-wide on the server: every session
    /// it hosts follows. Absent leaves it alone. UI effect: while off, the
    /// status line says `output trim off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_output: Option<bool>,
    /// Removes one remembered command of the session's project (an entry
    /// of `LiveState.remembered`, as listed there). An entry that is not
    /// there is no error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forget_command: Option<String>,
    /// Server to client only (a client's value is dropped): the project's
    /// remembered commands after an `allow_command` or a `forget_command`.
    /// UI effect: replaces the commands listed in settings and what the
    /// approvals that wait offer to remember.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remembered: Option<Vec<String>>,
    /// Server to client only (a client's value is dropped): the names of the
    /// session's secrets after a `set_secret`, never a value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<String>>,
    /// Server to client only (a client's value is dropped): the model the
    /// next turn starts on after this change, whatever moved it (`model`,
    /// `provider`, `persona`, `phase`, `roles`, or a first sign-in). UI
    /// effect: replaces the model and provider labels. Absent when the
    /// change cannot move the model, and from an older server: the client
    /// then takes `model` and `provider` as the labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving: Option<ServingWire>,
}

/// The model the next turn of a session starts on, as the server resolved
/// it (never what a setting merely names).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServingWire {
    pub model: String,
    pub provider: String,
    /// The router picks a model for each turn, so `model` (the configured
    /// default) is no promise. UI effect: an idle session says so instead
    /// of naming a model.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
}

/// The smallest context cap a `SetConfig` may set: below this the system
/// prompt and tool list alone would not fit.
pub const MIN_CONTEXT_LIMIT: u64 = 8_000;

/// The approval-mode knob (`ask`/`yolo`/`deny`), mirrored because the core
/// enum's serde names are fixed by config files (`approve_all`, not
/// `yolo`) and the wire uses the TUI's user-facing vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalModeWire {
    Deny,
    Ask,
    ApproveAll,
}

impl ApprovalModeWire {
    /// The approval-mode word shown in every client's status surface.
    pub const fn label(self) -> &'static str {
        match self {
            ApprovalModeWire::Deny => "deny",
            ApprovalModeWire::Ask => "ask",
            ApprovalModeWire::ApproveAll => "yolo",
        }
    }
}

/// Where a forked session came from (mirror of core `ForkOrigin`): the
/// parent session id and the number of user turns the fork kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkOriginWire {
    pub session_id: Uuid,
    pub turn: u32,
}

/// Session list row (mirror of core `SessionMeta`, which is serde-stable —
/// re-declared so the protocol owns its wire shape).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMetaWire {
    pub id: Uuid,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub message_count: u32,
    /// Set when the session is a worktree task: the task branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_branch: Option<String>,
    /// Lineage (Program V4, additive): the parent session and the turn a
    /// `/fork` branched at. Absent on sessions that were not forked and on
    /// servers that predate it. Clients show it in the session row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkOriginWire>,
    /// Task state as the server sees it (list-time snapshot): "running"
    /// or "ready" (has commits ahead of base).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_state: Option<String>,
    /// The folder the session runs in (the server's working dir, or a
    /// task's worktree). Clients group the session list by it; absent on
    /// older servers (pre-grouping wire snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// The user pinned the session (additive): clients list it first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// A sub-agent's session that nobody went on in by hand (additive; never
    /// set by older servers). A client that goes on with the last session
    /// passes it over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent: bool,
}

/// One configured persona on the wire (a `personas` row). The server sends
/// the summary, never the system prompt itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaWire {
    /// The `[agents.<name>]` key; the name `/agent <name>` selects.
    pub name: String,
    /// The forced model, when the persona sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// One line about the agent: its `description`, else the first line of
    /// its role instructions or system prompt. Sanitized for display and at
    /// most 80 characters. Empty when the agent has none of these.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Where the agent is defined (`built-in`, `.claude/agents`,
    /// `.teumi/agents`, `config.toml`, ...). Absent on older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// One output style on the wire (a `personas` row for `/style`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyleWire {
    pub name: String,
    /// One line, sanitized for display. Empty when the style has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Where it is defined (`built-in`, `.claude/output-styles`, ...).
    pub source: String,
}

/// One `/name` the server expands: a project command or a skill.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandWire {
    pub name: String,
    /// One line, sanitized for display. Empty when the file has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
}

/// What `mcp` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAction {
    /// Start every server again, reading the config afresh.
    Reconnect,
    /// Sign in to a server in the browser of the server's machine.
    Login,
    /// Forget that sign-in.
    Logout,
    /// `/browser`: give the agent a browser, or take it away.
    Browser,
    /// `/computer`: let the agent ask for this computer's screen, or not.
    Computer,
}

/// A page a client can ask for (`page_req`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    /// What the latest releases of Teumi changed.
    ReleaseNotes,
    /// What fills the session's context (`/context`).
    Context,
    /// Tokens and cost: the session, and the last days (`/usage`).
    Usage,
    /// What the agent is told at the start and what it remembers (`/memory`).
    Memory,
    /// The agent's list for the session, in full (`/todo`).
    Todo,
    /// Versions, settings and the last model calls (`/debug`).
    Debug,
    /// The MCP servers and how they stand (`/mcp`).
    Mcp,
    /// The workflows that can run here (`/workflow`).
    Workflows,
    /// The owner's cloud runs and schedules (`/cloud`). Refused through a
    /// bridge.
    Cloud,
    /// How the last week's work went, over all sessions (`/report`). Refused
    /// through a bridge.
    Report,
    /// The same with a model's advice, which costs one request.
    ReportAdvice,
}

/// A rule the agent hears when it breaks it (`/rules`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HouseRule {
    /// `.teumi/rules/no-unwrap.md`; empty for a draft of a new rule.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub name: String,
    /// The rule in words.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// What it looks at: `edit`, `command` or `answer`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on: String,
    /// The regular expression that finds it broken.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pattern: String,
    /// The files an `edit` rule is about; none is all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<String>,
    /// Of a draft: a line that breaks it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub breaks: String,
    /// Of a draft: where the project breaks it today, if it does.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub found: String,
    /// Why the file cannot be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrong: Option<String>,
}

/// An issue that may already say what the feedback says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackMatch {
    pub number: u32,
    pub title: String,
    pub open: bool,
}

/// One place to go back to (a `rewind_points` row).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindPointWire {
    /// What `rewind` takes.
    pub at: u64,
    /// The message, on one line and cut, sanitized for display. For a
    /// branch, its last message.
    pub text: String,
    /// The user turn, as `fork` counts them; 0 for a branch.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn: u32,
    /// How many messages a branch that a rewind left holds; absent for a
    /// message of the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<u32>,
    /// Files that differ now from how they stood then.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Where a [`SyncRow`] stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    /// Nothing of it is here yet.
    New,
    /// All of it is here.
    On,
    /// Some of it is here, the rest is new.
    Partly,
    /// An MCP server that is started in another way than the one agreed to:
    /// it stays off until it is brought in again.
    Changed,
    /// Teumi has it by itself, or something else by its name.
    Fixed,
    /// Teumi cannot use it; the detail says why.
    No,
}

impl SyncState {
    /// The mark in a list: `x` here, ` ` not here, `~` partly, `-` not the
    /// user's to change.
    pub fn mark(self) -> char {
        match self {
            Self::On => 'x',
            Self::New | Self::Changed => ' ',
            Self::Partly => '~',
            Self::Fixed | Self::No => '-',
        }
    }
}

/// `4 skills, 1 agent and 2 MCP servers` out of texts like a [`SyncRow`]'s.
pub fn sync_total<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    let mut kinds: Vec<(&str, usize)> = Vec::new();
    for text in texts {
        let counted = text
            .split_once(' ')
            .and_then(|(n, kind)| Some((kind.trim_end_matches('s'), n.parse().ok()?)));
        let (kind, n) = counted.unwrap_or(("MCP server", 1));
        match kinds.iter_mut().find(|(known, _)| *known == kind) {
            Some((_, sum)) => *sum += n,
            None => kinds.push((kind, n)),
        }
    }
    let mut said: Vec<String> = kinds
        .iter()
        .map(|(kind, n)| format!("{n} {kind}{}", if *n == 1 { "" } else { "s" }))
        .collect();
    let last = said.pop().unwrap_or_default();
    if said.is_empty() {
        return last;
    }
    format!("{} and {last}", said.join(", "))
}

/// Something another coding agent has (`/sync`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRow {
    /// What `sync_set` takes.
    pub id: String,
    /// Whose it is: `Codex`.
    pub from: String,
    /// `12 skills`, `MCP server github`.
    pub text: String,
    /// Which ones, or what the server is; never a key's value.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub state: SyncState,
    /// Bringing in all that is new takes this one too.
    #[serde(default)]
    pub main: bool,
    /// The MCP server that waits for the user's sign-in: `sync_set` with
    /// [`SYNC_LOGIN`] and this name starts it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign_in: String,
}

/// Before a server's name, the id of its sign-in in `sync_set`. With no name it
/// is the sign-in to every server that waits for one.
pub const SYNC_LOGIN: &str = "login:";

impl SyncRow {
    /// Whether bringing in all that is new would do something for it.
    pub fn is_new(&self) -> bool {
        self.main && matches!(self.state, SyncState::New | SyncState::Partly)
    }
}

/// One skill (a `skills` row).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillWire {
    pub name: String,
    /// One line, sanitized for display. Empty when the file has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Where it was found (`.claude/skills`, `~/.teumi/skills`, `built-in`).
    pub source: String,
    /// Estimated tokens its line costs in every request, 0 while hidden.
    pub prompt_tokens: u64,
    /// Estimated tokens its instructions cost when it is used.
    pub body_tokens: u64,
    /// The model does not see it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// The skill file itself hides it: `set_skill_hidden` cannot show it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden_by_file: bool,
    /// Whether `/name` runs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command: bool,
}

/// One changed file in a task's diff (from `git diff --numstat`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFileStat {
    pub path: String,
    pub added: u64,
    pub deleted: u64,
}

/// One scheduled automation (wire row).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationWire {
    pub name: String,
    pub prompt: String,
    pub interval_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<String>,
}

/// The router defaults picture for the settings page (reply to
/// `router_defaults_req`): authed catalog providers, the derived
/// recommendation, and the live fallback chains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterDefaults {
    pub authed: Vec<String>,
    pub recommended_cheap: Option<String>,
    pub recommended_strong: Option<String>,
    pub cheap_fallback: Vec<String>,
    pub strong_fallback: Vec<String>,
}

/// One model row of the catalog (reply to `models_req`). UI effect: a
/// picker row. `available` is whether the model's provider is signed in;
/// an unavailable row is shown dimmed and cannot be selected. `tier` is
/// the catalog's routing tier, shown as a hint when present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelWire {
    /// The canonical model name, as sent to the provider (`ConfigPatch.model`).
    pub id: String,
    /// The catalog provider id, e.g. `anthropic`.
    pub provider: String,
    /// The display name. The catalog has no display names, so this is the id.
    pub label: String,
    /// Advertised context window in tokens, when the catalog knows it.
    pub context_window: Option<u64>,
    /// The provider is signed in (a key or sign-in is present).
    pub available: bool,
    /// `"cheap"` or `"strong"` when the catalog marks the model's tier.
    pub tier: Option<String>,
}

/// The server has no usable provider (see `Payload::AuthProviders`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSetupWire {
    /// The provider the server tried to start (a pinned `--provider`, the
    /// configured default, or the built-in default).
    pub provider: String,
    /// One line for the setup screen, e.g. `anthropic: no API key - add one
    /// below`.
    pub reason: String,
    /// Sign-ins another tool on the server's machine holds that Teumi can
    /// reuse (`auth_reuse`) instead of a new sign-in. Empty when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reusable: Vec<ReusableSigninWire>,
}

/// A sign-in another tool holds (see [`ProviderSetupWire::reusable`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReusableSigninWire {
    /// The provider it signs in to, e.g. `anthropic`.
    pub provider: String,
    /// The tool that holds it, e.g. `Claude Code`.
    pub source: String,
}

/// What `auth_account` does. Its `Debug` does not show a key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum AccountChange {
    /// Sign in to one more account, used after those that are there.
    AddSignIn,
    /// Save one more API key, used after those that are there.
    AddKey { key: String },
    /// Use this one before all others of its kind. `label` is the one of its
    /// row: when the list has changed since, nothing is done.
    First {
        kind: AccountKind,
        number: u32,
        label: String,
    },
    /// Sign out of this one alone.
    Remove {
        kind: AccountKind,
        number: u32,
        label: String,
    },
}

impl std::fmt::Debug for AccountChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let one = |f: &mut std::fmt::Formatter<'_>, name, kind, number: &u32| {
            f.debug_tuple(name).field(kind).field(number).finish()
        };
        match self {
            Self::AddSignIn => f.write_str("AddSignIn"),
            Self::AddKey { .. } => f.write_str("AddKey(<redacted>)"),
            Self::First { kind, number, .. } => one(f, "First", kind, number),
            Self::Remove { kind, number, .. } => one(f, "Remove", kind, number),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    SignIn,
    Key,
}

/// One of a provider's sign-ins or keys. UI effect: with two or more of a kind,
/// a row of its own under the provider's, in this order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountWire {
    pub kind: AccountKind,
    /// Its place among those of its kind, from 1.
    pub number: u32,
    /// How the user knows it, masked: `ja...18@example.com (plus)`, `sk-...wxyz`.
    pub label: String,
    /// `in use`, `ready`, `used up until 14:05`.
    pub state: String,
    pub in_use: bool,
    /// It was refused, and only a new sign-in or key helps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
}

/// One provider row for the onboarding/settings surfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProviderWire {
    pub id: String,
    pub label: String,
    /// "api key" | "subscription (oauth)" | "not configured"
    pub status: String,
    pub oauth_capable: bool,
    /// Its sign-ins and keys, in the order they are used in (additive; empty
    /// from older servers, which keep one of each).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountWire>,
}

/// The session's context occupancy on the wire (H9b): the estimated size of
/// the next request (`used`) and the effective window it is measured
/// against (`window`), both in tokens. Mirror of core `ContextGauge`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextGaugeWire {
    pub used: u64,
    pub window: u64,
}

/// The live (non-persisted) half of a snapshot: what a fresh attach needs
/// to render the in-flight state a late joiner would otherwise miss.
///
/// UI effects on attach (Snapshot handling, every client):
/// - `approval_mode`: sets the approval-mode label (`ask`/`yolo`/`deny`)
///   through the same mapping ConfigChanged uses. Absent keeps the
///   client's default label (`ask`).
/// - `sandbox`: sets the sandbox label (`off`/`seatbelt`/`bwrap`) through
///   the same mapping ConfigChanged uses. Absent keeps the default (`off`).
/// - `allow` / `deny`: replace the client's copy of the server's tool
///   allow and deny lists (the TUI's `RemoteLists`, the mobile tool
///   editor). Absent means the server has no entries, so the copy is
///   emptied; a SetConfig sends the whole list back.
/// - `rules`: replace the client's copy of the permission rules (the
///   settings view lists them as `effect spec`). Empty or absent means
///   the session has no rules; a SetConfig `rules` patch sends the whole
///   set back.
///
/// The four config fields are optional on the wire (`skip_serializing_if`
/// and serde defaults), so an older peer that omits them still parses,
/// and a newer server talking to an older client is ignored by it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveState {
    /// A run is executing right now.
    pub running: bool,
    /// In-flight assistant text buffer (committed on turn end).
    pub streaming_text: String,
    /// In-flight reasoning buffer (rendered only when shown).
    pub streaming_reasoning: String,
    /// Grouped per-turn tool view (the expandable panel's content).
    pub turn_tools: Vec<ToolEvent>,
    /// Live swarm rows.
    pub subagents: Vec<WireSwarmRow>,
    /// Additive: the sub-agents of the turns before, oldest first. UI effect
    /// (every client): the overview of sub-agents lists them after the ones
    /// at work, and what each did can still be read. An older server sends
    /// none, and has them all in `subagents`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub past_subagents: Vec<WireSwarmRow>,
    /// The MCP server through which the run controls the user's screen now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<String>,
    /// The approval at the front of the queue, if any. Always filled when
    /// one is waiting, whatever `pending_approvals` holds: older clients
    /// read only this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingApproval>,
    /// Every approval awaiting a decision, oldest first, when more than one
    /// is waiting (a parent and its background children can ask at the same
    /// time). Its first entry is `pending_approval`. UI effect on attach:
    /// the client's approval queue is replaced by this list, in order, so
    /// each request is shown as the ones before it resolve; no
    /// `ApprovalRequested` is sent again for them. Omitted when zero or one
    /// is waiting, and by older servers: the client then queues
    /// `pending_approval` alone. An older client ignores the field and
    /// shows only the front request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approvals: Vec<PendingApproval>,
    /// Cumulative usage across the session.
    pub cumulative_usage: Usage,
    /// The model and provider the next turn starts on (see `ServingWire`);
    /// a running turn's model is the log's newest `ModelSelected`.
    pub model: String,
    pub provider: String,
    /// `ServingWire::auto`. Omitted when false, and by older servers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_auto: bool,
    /// What the session works toward (`/goal`); "" without one.
    pub goal: String,
    /// Messages held for the next run, front first (see `Enqueue`). UI
    /// effect: the queue chips above the composer; `QueueChanged` replaces
    /// them. Omitted on the wire when empty (older peers never send it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<String>,
    /// The session's context occupancy (see `ContextChanged`). UI effect:
    /// sets the context meter on the status surface (`used / window`);
    /// absent until the session has run or been compacted on this server,
    /// and the client keeps its meter hidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextGaugeWire>,
    /// Changed paths in the working tree (see `WorkspaceChanged`); absent
    /// until the server has counted them, and for a non-git directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dirty: Option<u32>,
    /// The server's approval mode (see the struct docs: sets the label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalModeWire>,
    /// The server's sandbox policy (see the struct docs: sets the label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxPolicy>,
    /// The server's tool allow list (see the struct docs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// The server's tool deny list (see the struct docs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    /// The session's permission rules, in evaluation order (see
    /// `RuleWire`). UI effect: replaces the rules listed in settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<RuleWire>,
    /// The commands the user allowed for good in the session's project, in
    /// the order they were added (`teumi_types::remember` says what an
    /// entry covers). Absent when the server cannot remember commands:
    /// clients then never offer `allow_command`. UI effect: listed in
    /// settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remembered: Option<Vec<String>>,
    /// The names of the session's secrets (`set_secret`), never a value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// The session is held by `pause`. UI effect: the paused label.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// The session's run phase. UI effect: sets the phase label on the
    /// status surface through the same mapping ConfigChanged uses. Absent
    /// keeps the client's default (`build`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    /// The reasoning effort for future turns. UI effect: shows
    /// `effort <label>` next to the model on the status surface through the
    /// same mapping ConfigChanged uses. Absent means the provider default
    /// and no label. Older peers omit it and still parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Whether future turns ask for a reasoning summary (H7b). Omitted when
    /// off; older peers omit it and still parse. UI effect: none on the
    /// status surface.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reasoning_summary: bool,
    /// The named model roles in force (H7c). UI effect: the settings list
    /// shows each role and its model id, unset roles as `router`. Omitted
    /// when every role is unset; older peers omit it and still parse.
    #[serde(default, skip_serializing_if = "ModelRoles::is_empty")]
    pub roles: ModelRoles,
    /// The per-turn context cap in force (`max_input_tokens`). UI effect:
    /// `/context` names it. Older peers omit it and still parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    /// Whether autocompaction is on. UI effect: while off, the status line
    /// says `auto-compact off`. Older peers omit it and still parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<bool>,
    /// The autocompaction trigger as a fraction of the window. UI effect:
    /// `/context` names it as a percent. Older peers omit it and still parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<f64>,
    /// Whether `bash` output trimming is on. UI effect: while off, the
    /// status line says `output trim off`. Older peers omit it and still
    /// parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_output: Option<bool>,
    /// A proposed plan awaits a decision (see `PlanProposed`). UI effect:
    /// shows the plan decision block on attach. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan_pending: bool,
    /// The session's armed wake (see `WakeChanged`). UI effect: the wake
    /// line on the status surface. Absent when no wake is armed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<WakeWire>,
    /// Background shell commands (see `JobsChanged`). Omitted when empty;
    /// older peers omit it and still parse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<BackgroundJob>,
    /// The session's current persona name (`/agent <name>`), absent when
    /// none was switched to on this server. UI effect: marks the current
    /// row in the persona picker; a Snapshot replaces the client's value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    /// The session's output style (`/style <name>`), absent when none is
    /// set. UI effect: marks the current row in the style picker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// The folder the session works in. UI effect: the folder on the status
    /// surface and in the list of sessions. Older peers omit it and still
    /// parse: the client then goes by the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The project commands and skills of a session that was moved to another
    /// folder than the server's (`move_session`), in place of `Welcome`'s
    /// while the client shows this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandWire>>,
}

/// A scheduled wake on the wire (H5a): when it next fires and what it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeWire {
    /// Epoch seconds of the next firing.
    pub next_at_unix: u64,
    /// Recurrence in minutes; absent for a one-shot wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_minutes: Option<u32>,
    /// The task the wake runs when it fires.
    pub prompt: String,
    /// The next firing on the server's clock, for people (`Thu 17:30`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub at: String,
    /// `/loop`: the most rounds it runs; 0 for a wake that is no loop. A loop
    /// without `every_minutes` starts the next round as soon as one ends.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rounds: u32,
    /// Rounds started so far.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub round: u32,
    /// The command that ends the loop when it succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
}

impl WakeWire {
    /// What it does, in one line: `loop, 2 of 10 rounds, every 5 min: check
    /// the build`, `scheduled for Thu 17:30: tidy up`.
    pub fn told(&self) -> String {
        let every = self.every_minutes.map(|every| match every {
            every if every % (24 * 60) == 0 => format!("every {} d", every / (24 * 60)),
            every if every % 60 == 0 => format!("every {} h", every / 60),
            every => format!("every {every} min"),
        });
        let line = |text: &str| teumi_view::short(&teumi_view::sanitize_display(text), 80);
        let task = line(&self.prompt);
        if self.rounds == 0 {
            let every = every.map(|every| format!(", {every}")).unwrap_or_default();
            return format!("scheduled for {}{every}: {task}", line(&self.at));
        }
        let mut out = format!("loop, {} of {} rounds", self.round, self.rounds);
        if let Some(every) = every {
            out.push_str(&format!(", {every}"));
        }
        if let Some(until) = &self.until {
            out.push_str(&format!(", until `{}` succeeds", line(until)));
        }
        format!("{out}: {task}")
    }
}

/// Why a `Notify` frame was sent (snake_case on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyKind {
    /// An approval is waiting for a decision. Reserved: not sent yet.
    Approval,
    /// A run completed.
    Done,
    /// A run failed.
    Failed,
    /// A plan is ready for review.
    Plan,
    /// A scheduled wake fired.
    Wake,
}

/// An approval awaiting a decision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub request_id: String,
    pub call: ToolCall,
    /// The asking sub-agent's label, when a child asked (H3b).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Unix milliseconds of the auto-deny deadline, when one applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// Wire mirrors of non-serde core types
// ---------------------------------------------------------------------------

/// Mirror of core `StreamDelta` minus `ToolCallReady` (engine-internal;
/// sinks never see it), `ToolCallBegun` (no client of this protocol shows
/// it) and `Account` (the server makes a `note` of it).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireDelta {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    /// The provider failed and the turn is being sent again (additive): what
    /// it streamed so far is void. UI effect: that is taken back, and a transient "retrying (n), waiting Xs"
    /// line, cleared by the turn's next delta.
    Retrying {
        retry: u32,
        wait_ms: u64,
        /// Why the last attempt failed, in a few words (additive; absent
        /// from older servers).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
    },
    Done,
}

impl WireDelta {
    /// The wire form of a sink-visible delta; `ToolCallReady` and `ToolCallBegun`
    /// -> `None`.
    pub fn from_core(delta: &StreamDelta) -> Option<Self> {
        match delta {
            StreamDelta::Text(text) => Some(Self::Text { text: text.clone() }),
            StreamDelta::Reasoning(text) => Some(Self::Reasoning { text: text.clone() }),
            StreamDelta::ToolCallReady(_)
            | StreamDelta::ToolCallBegun { .. }
            | StreamDelta::Account { .. } => None,
            StreamDelta::Retrying {
                retry,
                wait_ms,
                reason,
            } => Some(Self::Retrying {
                retry: *retry,
                wait_ms: *wait_ms,
                reason: reason.clone(),
            }),
            StreamDelta::Done => Some(Self::Done),
        }
    }

    /// Back into a core delta (total).
    pub fn to_core(&self) -> StreamDelta {
        match self {
            Self::Text { text } => StreamDelta::Text(text.clone()),
            Self::Reasoning { text } => StreamDelta::Reasoning(text.clone()),
            Self::Retrying {
                retry,
                wait_ms,
                reason,
            } => StreamDelta::Retrying {
                retry: *retry,
                wait_ms: *wait_ms,
                reason: reason.clone(),
            },
            Self::Done => StreamDelta::Done,
        }
    }
}

/// Mirror of core `ToolActivity`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireToolActivity {
    Start {
        name: String,
        /// The model's tool-call id. Absent on frames from older peers and
        /// omitted when `None`, so pre-LM JSON parses and round-trips.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    Done {
        name: String,
        is_error: bool,
        bytes: u64,
        /// Matches the `call_id` of the `Start` it completes (see `Start`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    SubagentStarted {
        id: String,
        label: String,
        /// Additive: the agent the child runs (`general`, `explore`, ...).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        /// Additive: the subagent that started this one; absent for a child
        /// of the main run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Additive: the first line of the child's task, capped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
    },
    SubagentProgress {
        id: String,
        label: String,
        turns: u32,
        tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_tool: Option<String>,
        /// Additive: what `last_tool` acts on (the command, the file). UI
        /// effect (every client): stands after the tool on the agent's row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_title: Option<String>,
        /// Additive: the child's own session id, once it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    SubagentFinished {
        id: String,
        label: String,
        tokens: u64,
        turns: u32,
        is_error: bool,
        /// Additive: the child's own session id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// Mirror of core `ToolActivity::SubagentState` (H3d): the row's state
    /// word updates in place.
    SubagentState {
        id: String,
        label: String,
        state: AgentState,
    },
    /// Mirror of core `ToolActivity::BackgroundFinished` (H3d).
    BackgroundFinished {
        id: String,
        label: String,
        ok: bool,
        brief: String,
    },
    /// Mirror of core `ToolActivity::Job`.
    Job { job: BackgroundJob },
    /// Mirror of core `ToolActivity::Screen`: whether the run controls the
    /// user's screen. UI effect: SET the status surface's warning that it does.
    /// Snapshot's `LiveState.screen` shows the same on attach.
    Screen {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server: Option<String>,
    },
}

impl From<&ToolActivity> for WireToolActivity {
    fn from(a: &ToolActivity) -> Self {
        match a {
            ToolActivity::Start { name, call_id, .. } => Self::Start {
                name: name.clone(),
                call_id: call_id.clone(),
            },
            ToolActivity::Done {
                name,
                is_error,
                bytes,
                call_id,
                output: _,
            } => Self::Done {
                name: name.clone(),
                is_error: *is_error,
                bytes: *bytes as u64,
                call_id: call_id.clone(),
            },
            ToolActivity::SubagentStarted {
                id,
                label,
                agent,
                parent_id,
                task,
            } => Self::SubagentStarted {
                id: id.clone(),
                label: label.clone(),
                agent: agent.clone(),
                parent_id: parent_id.clone(),
                task: task.clone(),
            },
            ToolActivity::SubagentProgress {
                id,
                label,
                turns,
                tokens,
                last_tool,
                last_title,
                session_id,
            } => Self::SubagentProgress {
                id: id.clone(),
                label: label.clone(),
                turns: *turns,
                tokens: *tokens,
                last_tool: last_tool.clone(),
                last_title: last_title.clone(),
                session_id: session_id.clone(),
            },
            ToolActivity::SubagentFinished {
                id,
                label,
                tokens,
                turns,
                is_error,
                session_id,
            } => Self::SubagentFinished {
                id: id.clone(),
                label: label.clone(),
                tokens: *tokens,
                turns: *turns,
                is_error: *is_error,
                session_id: session_id.clone(),
            },
            ToolActivity::SubagentState { id, label, state } => Self::SubagentState {
                id: id.clone(),
                label: label.clone(),
                state: *state,
            },
            ToolActivity::BackgroundFinished {
                id,
                label,
                ok,
                brief,
            } => Self::BackgroundFinished {
                id: id.clone(),
                label: label.clone(),
                ok: *ok,
                brief: brief.clone(),
            },
            ToolActivity::Job { job } => Self::Job { job: job.clone() },
            ToolActivity::Screen { server } => Self::Screen {
                server: server.clone(),
            },
        }
    }
}

impl From<WireToolActivity> for ToolActivity {
    fn from(w: WireToolActivity) -> Self {
        match w {
            WireToolActivity::Start { name, call_id } => Self::Start {
                name,
                call_id,
                arguments: None,
            },
            WireToolActivity::Done {
                name,
                is_error,
                bytes,
                call_id,
            } => Self::Done {
                name,
                is_error,
                bytes: bytes as usize,
                call_id,
                output: None,
            },
            WireToolActivity::SubagentStarted {
                id,
                label,
                agent,
                parent_id,
                task,
            } => Self::SubagentStarted {
                id,
                label,
                agent,
                parent_id,
                task,
            },
            WireToolActivity::SubagentProgress {
                id,
                label,
                turns,
                tokens,
                last_tool,
                last_title,
                session_id,
            } => Self::SubagentProgress {
                id,
                label,
                turns,
                tokens,
                last_tool,
                last_title,
                session_id,
            },
            WireToolActivity::SubagentFinished {
                id,
                label,
                tokens,
                turns,
                is_error,
                session_id,
            } => Self::SubagentFinished {
                id,
                label,
                tokens,
                turns,
                is_error,
                session_id,
            },
            WireToolActivity::SubagentState { id, label, state } => {
                Self::SubagentState { id, label, state }
            }
            WireToolActivity::BackgroundFinished {
                id,
                label,
                ok,
                brief,
            } => Self::BackgroundFinished {
                id,
                label,
                ok,
                brief,
            },
            WireToolActivity::Job { job } => Self::Job { job },
            WireToolActivity::Screen { server } => Self::Screen { server },
        }
    }
}

/// Mirror of core `RunSummary` (non-serde in core).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireRunSummary {
    pub session_id: Uuid,
    pub answer: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub usage: Usage,
    pub models_used: Vec<String>,
}

impl From<&RunSummary> for WireRunSummary {
    fn from(s: &RunSummary) -> Self {
        Self {
            session_id: s.session_id,
            answer: s.answer.clone(),
            turns: s.turns,
            tool_calls: s.tool_calls,
            usage: s.usage,
            models_used: s.models_used.clone(),
        }
    }
}

impl From<WireRunSummary> for RunSummary {
    fn from(w: WireRunSummary) -> Self {
        Self {
            // Not on the wire: a client reads it from the run's last trace.
            stop_label: "end_turn",
            goal: None,
            session_id: w.session_id,
            answer: w.answer,
            turns: w.turns,
            tool_calls: w.tool_calls,
            usage: w.usage,
            models_used: w.models_used,
        }
    }
}

/// Mirror of the TUI's swarm row (no `Instant`; wire-safe).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSwarmRow {
    pub id: String,
    pub label: String,
    pub turns: u32,
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// Additive: what `last_tool` acts on (see `SubagentProgress`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_title: Option<String>,
    /// `None` = still running.
    pub done: Option<bool>,
    /// Additive: how long it has run, or ran, in milliseconds. A length and
    /// no time of day, since the clocks of two machines differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// Lifecycle state (H3d): `running`, `waiting_approval`, `done`,
    /// `failed` or `killed`. Absent from older servers, where it reads as
    /// running (the `done` flag still decides done and failed).
    #[serde(default)]
    pub state: AgentState,
    /// Additive: the agent the row runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Additive: the subagent that started this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Additive: the child's own session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Additive: the first line of the child's task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

impl From<&SwarmRow> for WireSwarmRow {
    fn from(row: &SwarmRow) -> Self {
        Self {
            id: row.id.clone(),
            label: row.label.clone(),
            turns: row.turns,
            tokens: row.tokens,
            last_tool: row.last_tool.clone(),
            last_title: row.last_title.clone(),
            done: row.done,
            ms: row.ran_ms(teumi_view::now_epoch_ms()),
            state: row.state,
            agent: row.agent.clone(),
            parent_id: row.parent_id.clone(),
            session_id: row.session_id.clone(),
            task: row.task.clone(),
        }
    }
}

impl From<&WireSwarmRow> for SwarmRow {
    fn from(row: &WireSwarmRow) -> Self {
        // One at work goes on from the time it has run.
        let live = row.done.is_none();
        let start = |ms: u64| Some(teumi_view::now_epoch_ms()?.saturating_sub(ms));
        Self {
            id: row.id.clone(),
            label: row.label.clone(),
            turns: row.turns,
            tokens: row.tokens,
            last_tool: row.last_tool.clone(),
            last_title: row.last_title.clone(),
            done: row.done,
            started_ms: row.ms.filter(|_| live).and_then(start),
            ms: row.ms.filter(|_| !live),
            state: row.state,
            agent: row.agent.clone(),
            parent_id: row.parent_id.clone(),
            session_id: row.session_id.clone(),
            task: row.task.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teumi_types::Message;

    #[test]
    fn fork_frame_carries_an_optional_turn() {
        let id = Uuid::from_u128(9);
        let at = Frame::request(
            1,
            Payload::Fork {
                session_id: id,
                turn: Some(2),
            },
        );
        let json = serde_json::to_value(&at).unwrap();
        assert!(json.to_string().contains("\"turn\":2"), "{json}");
        match roundtrip(&at).payload {
            Payload::Fork { session_id, turn } => {
                assert_eq!(session_id, id);
                assert_eq!(turn, Some(2));
            }
            other => panic!("fork did not round trip: {other:?}"),
        }
        // A tip fork omits the key, and a pre-V4 client's frame (no key)
        // reads as the tip.
        let tip = Frame::request(
            2,
            Payload::Fork {
                session_id: id,
                turn: None,
            },
        );
        assert!(!serde_json::to_string(&tip).unwrap().contains("turn"));
        let old = serde_json::to_string(&tip).unwrap();
        let parsed: Frame = serde_json::from_str(&old).unwrap_or_else(|e| panic!("{e}: {old}"));
        assert!(matches!(parsed.payload, Payload::Fork { turn: None, .. }));
    }

    #[test]
    fn session_row_lineage_is_optional_on_the_wire() {
        let parent = Uuid::from_u128(0xabc);
        let mut row = SessionMetaWire {
            id: Uuid::from_u128(1),
            title: "fork".into(),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: 4,
            task_branch: None,
            task_state: None,
            working_dir: None,
            forked_from: Some(ForkOriginWire {
                session_id: parent,
                turn: 2,
            }),
            pinned: false,
            subagent: false,
        };
        let back: SessionMetaWire =
            serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
        assert_eq!(back, row);
        // An older server's row has no key: it reads as not forked.
        row.forked_from = None;
        let json = serde_json::to_string(&row).unwrap();
        assert!(!json.contains("forked_from"), "{json}");
        let old: SessionMetaWire = serde_json::from_str(&json).unwrap();
        assert_eq!(old.forked_from, None);
    }

    fn roundtrip(frame: &Frame) -> Frame {
        let json = serde_json::to_string(frame).expect("serialize");
        serde_json::from_str(&json).expect("deserialize")
    }

    #[test]
    fn shared_label_words_are_stable() {
        assert_eq!(Decision::AllowOnce.label(), "allow once");
        assert_eq!(Decision::AllowAll.label(), "allow all");
        assert_eq!(Decision::AllowTool.label(), "allow tool for session");
        assert_eq!(Decision::Deny.label(), "deny");
        assert_eq!(ApprovalModeWire::Deny.label(), "deny");
        assert_eq!(ApprovalModeWire::Ask.label(), "ask");
        assert_eq!(ApprovalModeWire::ApproveAll.label(), "yolo");
    }

    /// `auth_reuse` uses its snake_case tag, and a setup mark with no
    /// reusable sign-ins reads the same as an older server's.
    #[test]
    fn auth_reuse_and_the_reusable_list_roundtrip() {
        let payload = Payload::AuthReuse {
            session_id: Uuid::new_v4(),
            provider: "anthropic".into(),
        };
        let tag = serde_json::to_value(&payload).unwrap();
        assert_eq!(tag["type"], "auth_reuse");
        let mut setup = ProviderSetupWire {
            provider: "anthropic".into(),
            reason: "no key".into(),
            reusable: vec![ReusableSigninWire {
                provider: "anthropic".into(),
                source: "Claude Code".into(),
            }],
        };
        let json = serde_json::to_string(&setup).unwrap();
        assert_eq!(
            serde_json::from_str::<ProviderSetupWire>(&json).unwrap(),
            setup
        );
        setup.reusable.clear();
        let json = serde_json::to_string(&setup).unwrap();
        assert!(!json.contains("reusable"), "{json}");
        let older: ProviderSetupWire =
            serde_json::from_str(r#"{"provider":"anthropic","reason":"no key"}"#).unwrap();
        assert_eq!(older, setup);
    }

    /// `auth_remove` carries the session and provider id intact and uses the
    /// snake_case tag the relay table and clients match on.
    #[test]
    fn auth_remove_roundtrips_with_snake_case_tag() {
        let session = Uuid::new_v4();
        let frame = Frame::request(
            9,
            Payload::AuthRemove {
                session_id: session,
                provider: "anthropic".into(),
            },
        );
        let tag = serde_json::to_value(&frame.payload).unwrap();
        assert_eq!(tag["type"], "auth_remove");
        match roundtrip(&frame).payload {
            Payload::AuthRemove {
                session_id,
                provider,
            } => {
                assert_eq!(session_id, session);
                assert_eq!(provider, "anthropic");
            }
            _ => panic!("auth_remove did not round-trip to AuthRemove"),
        }
    }

    /// The model catalog frames use snake_case tags clients branch on, and
    /// both round-trip with every row field intact.
    #[test]
    fn models_frames_roundtrip_with_snake_case_tags() {
        let req = Frame::request(5, Payload::ModelsReq {});
        let tag = serde_json::to_value(&req.payload).unwrap();
        assert_eq!(tag["type"], "models_req");
        assert!(matches!(roundtrip(&req).payload, Payload::ModelsReq {}));

        let row = ModelWire {
            id: "claude-haiku-4-5".into(),
            provider: "anthropic".into(),
            label: "claude-haiku-4-5".into(),
            context_window: Some(200_000),
            available: true,
            tier: Some("cheap".into()),
        };
        let reply = Frame {
            id: Some(5),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Models {
                models: vec![
                    row.clone(),
                    ModelWire {
                        id: "llama-3.3-70b".into(),
                        provider: "ollama".into(),
                        label: "llama-3.3-70b".into(),
                        context_window: None,
                        available: false,
                        tier: None,
                    },
                ],
            },
        };
        let tag = serde_json::to_value(&reply.payload).unwrap();
        assert_eq!(tag["type"], "models");
        match roundtrip(&reply).payload {
            Payload::Models { models } => {
                assert_eq!(models.len(), 2);
                assert_eq!(models[0], row);
                assert!(!models[1].available);
                assert_eq!(models[1].context_window, None);
                assert_eq!(models[1].tier, None);
            }
            other => panic!("expected models, got {other:?}"),
        }
    }

    /// The persona frames use snake_case tags, round-trip every row field,
    /// and never carry more than the name, model and one-line summary.
    #[test]
    fn personas_frames_roundtrip_with_snake_case_tags() {
        let req = Frame::request(9, Payload::PersonasReq { session_id: None });
        let tag = serde_json::to_value(&req.payload).unwrap();
        assert_eq!(tag["type"], "personas_req");
        assert!(matches!(
            roundtrip(&req).payload,
            Payload::PersonasReq { .. }
        ));

        let rows = vec![
            PersonaWire {
                name: "reviewer".into(),
                model: Some("claude-haiku-4-5".into()),
                summary: "You review diffs for correctness.".into(),
                source: None,
            },
            PersonaWire {
                name: "writer".into(),
                model: None,
                summary: String::new(),
                source: None,
            },
        ];
        let reply = Frame {
            id: Some(9),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Personas {
                personas: rows.clone(),
                styles: vec![StyleWire {
                    name: "concise".into(),
                    summary: String::new(),
                    source: "built-in".into(),
                }],
            },
        };
        let tag = serde_json::to_value(&reply.payload).unwrap();
        assert_eq!(tag["type"], "personas");
        match roundtrip(&reply).payload {
            Payload::Personas { personas, styles } => {
                assert_eq!(personas, rows);
                assert_eq!(styles[0].name, "concise");
            }
            other => panic!("expected personas, got {other:?}"),
        }
        // An absent model and an empty summary stay off the wire.
        let json = serde_json::to_value(&rows[1]).unwrap();
        assert!(json.get("model").is_none());
        assert!(json.get("summary").is_none());
    }

    /// `LiveState.persona` is optional: a snapshot from an older server
    /// (no key) parses to `None`, and a set persona round-trips.
    #[test]
    fn live_state_persona_is_optional_on_the_wire() {
        let old: LiveState = serde_json::from_str(r#"{"running":false}"#).unwrap();
        assert_eq!(old.persona, None);
        let json = serde_json::to_value(&old).unwrap();
        assert!(json.get("persona").is_none());

        let live = LiveState {
            persona: Some("reviewer".into()),
            ..LiveState::default()
        };
        let json = serde_json::to_value(&live).unwrap();
        assert_eq!(json["persona"], "reviewer");
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back.persona.as_deref(), Some("reviewer"));
    }

    /// The relayed role is optional and omitted when unset, so frames from
    /// older clients (no `role` key) parse unchanged and new frames without a
    /// role serialize exactly as before.
    #[test]
    fn relay_role_roundtrips_and_is_absent_when_unset() {
        let old: Frame = serde_json::from_str(r#"{"type":"ping","id":3}"#).unwrap();
        assert_eq!(old.role, None);
        assert!(matches!(old.payload, Payload::Ping {}));

        let plain = Frame::request(3, Payload::Ping {});
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("role").is_none(), "{json}");

        for (text, role) in [
            ("owner", RelayRole::Owner),
            ("approver", RelayRole::Approver),
            ("viewer", RelayRole::Viewer),
        ] {
            let parsed: Frame =
                serde_json::from_str(&format!(r#"{{"type":"ping","id":4,"role":"{text}"}}"#))
                    .unwrap();
            assert_eq!(parsed.role, Some(role));
            let back = roundtrip(&parsed);
            assert_eq!(back.role, Some(role));
        }
        let bad = serde_json::from_str::<Frame>(r#"{"type":"ping","role":"admin"}"#);
        assert!(bad.is_err(), "an unknown role is not a frame");
    }

    /// `forbidden` is a wire name clients can branch on: it serializes as
    /// the bare string and round-trips inside an error frame.
    #[test]
    fn forbidden_error_kind_roundtrips_as_forbidden() {
        assert_eq!(
            serde_json::to_string(&ErrorKind::Forbidden).unwrap(),
            "\"forbidden\""
        );
        let frame = Frame {
            id: Some(9),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Error {
                message: "not allowed on a share link".into(),
                kind: Some(ErrorKind::Forbidden),
            },
        };
        let json = serde_json::to_value(&frame).unwrap();
        assert_eq!(json["kind"], "forbidden");
        let back: Frame = serde_json::from_value(json).unwrap();
        match back.payload {
            Payload::Error { kind, .. } => assert_eq!(kind, Some(ErrorKind::Forbidden)),
            other => panic!("expected an error frame, got {other:?}"),
        }
    }

    /// Equality via the wire: core payload types do not implement
    /// PartialEq, so roundtrip checks compare serialized JSON.
    fn assert_roundtrip(frame: &Frame) {
        let back = roundtrip(frame);
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(frame).unwrap(),
            "roundtrip: {:?}",
            frame.payload
        );
    }

    #[test]
    fn handshake_frames_roundtrip_with_tags() {
        let hello = Frame::request(
            1,
            Payload::Hello {
                client: "modron-tui".into(),
                protocol: PROTOCOL_VERSION,
                token: None,
            },
        );
        let json = serde_json::to_string(&hello).unwrap();
        assert!(
            json.contains("\"type\":\"hello\""),
            "tag must be snake_case type: {json}"
        );
        assert_roundtrip(&hello);

        let welcome = Frame::event(
            None,
            0,
            Payload::Welcome {
                server_version: "0.1.2".into(),
                protocol: PROTOCOL_VERSION,
                commands: Vec::new(),
                approval_mode: None,
                command_rows: Vec::new(),
            },
        );
        assert_roundtrip(&welcome);
    }

    #[test]
    fn client_commands_roundtrip() {
        let session = Uuid::new_v4();
        let frames = vec![
            Frame::request(
                2,
                Payload::Attach {
                    session_id: session,
                    last_seq: 42,
                },
            ),
            Frame::request(3, Payload::Detach {}),
            Frame::request(
                4,
                Payload::Submit {
                    session_id: Some(session),
                    task: "fix the bug".into(),
                    attachments: vec![Attachment::Image {
                        media_type: "image/png".into(),
                        data: "aGk=".into(),
                    }],
                },
            ),
            Frame::request(
                5,
                Payload::Interrupt {
                    session_id: session,
                },
            ),
            Frame::request(
                6,
                Payload::Approve {
                    request_id: "req-1".into(),
                    decision: Decision::AllowAll,
                },
            ),
            Frame::request(
                7,
                Payload::SetConfig {
                    patch: ConfigPatch {
                        model: Some("gpt-5.6-sol".into()),
                        ..ConfigPatch::default()
                    },
                },
            ),
            Frame::request(
                8,
                Payload::Fork {
                    session_id: session,
                    turn: None,
                },
            ),
            Frame::request(9, Payload::NewSession { title: None }),
            Frame::request(10, Payload::ListSessions {}),
            Frame::request(11, Payload::Ping {}),
        ];
        for frame in &frames {
            let back = roundtrip(frame);
            assert_eq!(
                serde_json::to_value(&back).unwrap(),
                serde_json::to_value(frame).unwrap(),
                "roundtrip: {:?}",
                frame.payload
            );
        }
    }

    /// Steer (client) and Steered (server) carry their text and round-trip
    /// with the snake_case tags the other clients use.
    #[test]
    fn steer_frames_roundtrip_with_tags() {
        let session = Uuid::new_v4();
        let steer = Frame::request(
            9,
            Payload::Steer {
                session_id: session,
                text: "use the other crate".into(),
            },
        );
        assert_roundtrip(&steer);
        let json = serde_json::to_value(&steer).unwrap();
        assert_eq!(json["type"], "steer");
        assert_eq!(json["text"], "use the other crate");

        let steered = Frame::event(
            Some(session),
            10,
            Payload::Steered {
                text: "use the other crate".into(),
            },
        );
        assert_roundtrip(&steered);
        let json = serde_json::to_value(&steered).unwrap();
        assert_eq!(json["type"], "steered");
        assert_eq!(json["text"], "use the other crate");
    }

    /// Enqueue / Dequeue (client) and QueueChanged (server) round-trip with
    /// snake_case tags, and an older LiveState without `queued` still loads.
    #[test]
    fn queue_frames_roundtrip_with_tags() {
        let session = Uuid::new_v4();
        let enqueue = Frame::request(
            11,
            Payload::Enqueue {
                session_id: session,
                text: "then run the tests".into(),
            },
        );
        assert_roundtrip(&enqueue);
        let json = serde_json::to_value(&enqueue).unwrap();
        assert_eq!(json["type"], "enqueue");
        assert_eq!(json["text"], "then run the tests");

        let dequeue = Frame::request(
            12,
            Payload::Dequeue {
                session_id: session,
                index: 1,
            },
        );
        assert_roundtrip(&dequeue);
        let json = serde_json::to_value(&dequeue).unwrap();
        assert_eq!(json["type"], "dequeue");
        assert_eq!(json["index"], 1);

        let changed = Frame::event(
            Some(session),
            13,
            Payload::QueueChanged {
                queued: vec!["a".into(), "b".into()],
            },
        );
        assert_roundtrip(&changed);
        let json = serde_json::to_value(&changed).unwrap();
        assert_eq!(json["type"], "queue_changed");
        assert_eq!(json["queued"], serde_json::json!(["a", "b"]));
    }

    /// Compact (client) and ContextChanged (server) round-trip with snake_case
    /// tags and carry their fields by name.
    #[test]
    fn compact_frames_roundtrip_with_tags() {
        let session = Uuid::new_v4();
        let compact = Frame::request(
            14,
            Payload::Compact {
                session_id: session,
                focus: None,
            },
        );
        assert_roundtrip(&compact);
        let json = serde_json::to_value(&compact).unwrap();
        assert_eq!(json["type"], "compact");
        assert_eq!(json["session_id"], session.to_string());

        let changed = Frame::event(
            Some(session),
            15,
            Payload::ContextChanged {
                used: 41_000,
                window: 128_000,
            },
        );
        assert_roundtrip(&changed);
        let json = serde_json::to_value(&changed).unwrap();
        assert_eq!(json["type"], "context_changed");
        assert_eq!(json["used"], 41_000);
        assert_eq!(json["window"], 128_000);

        let dirty = Frame::event(Some(session), 16, Payload::WorkspaceChanged { dirty: 3 });
        assert_roundtrip(&dirty);
        let json = serde_json::to_value(&dirty).unwrap();
        assert_eq!(json["type"], "workspace_changed");
        assert_eq!(json["dirty"], 3);
    }

    /// Wake / CancelWake (client) and WakeChanged / Notify (server) round-trip
    /// with snake_case tags; the optional arguments stay off the wire when
    /// unset, and NotifyKind uses snake_case names.
    #[test]
    fn wake_and_notify_frames_roundtrip_with_tags() {
        let session = Uuid::new_v4();
        let after = Frame::request(
            20,
            Payload::Wake {
                session_id: session,
                after_minutes: Some(15),
                every_minutes: None,
                prompt: "check the build".into(),
            },
        );
        assert_roundtrip(&after);
        let json = serde_json::to_value(&after).unwrap();
        assert_eq!(json["type"], "wake");
        assert_eq!(json["after_minutes"], 15);
        assert!(json.get("every_minutes").is_none());

        let every = Frame::request(
            21,
            Payload::Wake {
                session_id: session,
                after_minutes: None,
                every_minutes: Some(30),
                prompt: "poll".into(),
            },
        );
        assert_roundtrip(&every);
        let json = serde_json::to_value(&every).unwrap();
        assert_eq!(json["every_minutes"], 30);
        assert!(json.get("after_minutes").is_none());

        let cancel = Frame::request(
            22,
            Payload::CancelWake {
                session_id: session,
            },
        );
        assert_roundtrip(&cancel);
        assert_eq!(
            serde_json::to_value(&cancel).unwrap()["type"],
            "cancel_wake"
        );

        let changed = Frame::event(
            Some(session),
            23,
            Payload::WakeChanged {
                wake: Some(WakeWire {
                    next_at_unix: 1_800_000_000,
                    every_minutes: Some(30),
                    prompt: "poll".into(),
                    ..WakeWire::default()
                }),
            },
        );
        assert_roundtrip(&changed);
        let json = serde_json::to_value(&changed).unwrap();
        assert_eq!(json["type"], "wake_changed");
        assert_eq!(json["wake"]["next_at_unix"], 1_800_000_000u64);
        assert_eq!(json["wake"]["every_minutes"], 30);

        let cleared = Frame::event(Some(session), 24, Payload::WakeChanged { wake: None });
        assert_roundtrip(&cleared);
        let json = serde_json::to_value(&cleared).unwrap();
        assert_eq!(json["type"], "wake_changed");
        assert!(json["wake"].is_null());

        for (kind, tag) in [
            (NotifyKind::Approval, "approval"),
            (NotifyKind::Done, "done"),
            (NotifyKind::Failed, "failed"),
            (NotifyKind::Plan, "plan"),
            (NotifyKind::Wake, "wake"),
        ] {
            let frame = Frame::event(
                Some(session),
                25,
                Payload::Notify {
                    kind,
                    text: "done: abc".into(),
                },
            );
            assert_roundtrip(&frame);
            let json = serde_json::to_value(&frame).unwrap();
            assert_eq!(json["type"], "notify");
            assert_eq!(json["kind"], tag);
            assert_eq!(json["text"], "done: abc");
        }
    }

    /// S6: the list of queued approvals is additive. It is absent when
    /// empty, a snapshot from an older server (no list) still loads, and an
    /// older client that knows only `pending_approval` still finds it.
    #[test]
    fn live_state_pending_approvals_is_optional_on_the_wire() {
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
        let one = LiveState {
            pending_approval: Some(ask("a")),
            ..LiveState::default()
        };
        let json = serde_json::to_value(&one).unwrap();
        assert!(json.get("pending_approvals").is_none());

        let two = LiveState {
            pending_approval: Some(ask("a")),
            pending_approvals: vec![ask("a"), ask("b")],
            ..LiveState::default()
        };
        let json = serde_json::to_value(&two).unwrap();
        assert_eq!(json["pending_approval"]["request_id"], "a");
        assert_eq!(json["pending_approvals"][1]["request_id"], "b");
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back, two);

        let old: LiveState = serde_json::from_value(serde_json::json!({
            "pending_approval": serde_json::to_value(ask("a")).unwrap()
        }))
        .unwrap();
        assert!(old.pending_approvals.is_empty());
        assert_eq!(old.pending_approval.unwrap().request_id, "a");
    }

    /// A WakeWire omits `every_minutes` for a one-shot, and LiveState.wake is
    /// absent when no wake is armed; an older LiveState without `wake` loads.
    #[test]
    fn live_state_wake_is_optional_on_the_wire() {
        let empty = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty.get("wake").is_none());

        let filled = LiveState {
            wake: Some(WakeWire {
                next_at_unix: 42,
                every_minutes: None,
                prompt: "later".into(),
                ..WakeWire::default()
            }),
            ..LiveState::default()
        };
        let json = serde_json::to_value(&filled).unwrap();
        assert_eq!(json["wake"]["next_at_unix"], 42);
        assert!(json["wake"].get("every_minutes").is_none());
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back.wake, filled.wake);

        let old: LiveState = serde_json::from_value(serde_json::json!({"running": false})).unwrap();
        assert!(old.wake.is_none());
    }

    /// Wake frames that omit the optional arguments still parse (an older
    /// client), and a Notify without a known kind is rejected.
    #[test]
    fn wake_frame_arguments_default_to_none() {
        let session = Uuid::new_v4();
        let json = serde_json::json!({
            "type": "wake",
            "session_id": session,
            "prompt": "ping"
        });
        let back: Payload = serde_json::from_value(json).unwrap();
        match back {
            Payload::Wake {
                after_minutes,
                every_minutes,
                prompt,
                ..
            } => {
                assert!(after_minutes.is_none() && every_minutes.is_none());
                assert_eq!(prompt, "ping");
            }
            other => panic!("expected wake, got {other:?}"),
        }
        let bad = serde_json::json!({"type": "notify", "kind": "nope", "text": "x"});
        assert!(serde_json::from_value::<Payload>(bad).is_err());
    }

    #[test]
    fn live_state_context_is_omitted_when_none_and_optional_on_read() {
        let empty = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty.get("context").is_none());

        let filled = LiveState {
            context: Some(ContextGaugeWire {
                used: 6_000,
                window: 200_000,
            }),
            ..LiveState::default()
        };
        let json = serde_json::to_value(&filled).unwrap();
        assert_eq!(json["context"]["used"], 6_000);
        assert_eq!(json["context"]["window"], 200_000);
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(
            back.context,
            Some(ContextGaugeWire {
                used: 6_000,
                window: 200_000,
            })
        );

        // A LiveState from an older peer (no `context` key) still loads.
        let old: LiveState =
            serde_json::from_str(r#"{"running":false,"model":"m"}"#).expect("old live state loads");
        assert!(old.context.is_none());
    }

    #[test]
    fn live_state_queued_is_omitted_when_empty_and_optional_on_read() {
        let empty = LiveState::default();
        let json = serde_json::to_value(&empty).unwrap();
        assert!(json.get("queued").is_none());

        let filled = LiveState {
            queued: vec!["next".into()],
            ..LiveState::default()
        };
        let json = serde_json::to_value(&filled).unwrap();
        assert_eq!(json["queued"], serde_json::json!(["next"]));
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back.queued, vec!["next".to_string()]);

        // A LiveState from an older peer (no `queued` key) still loads.
        let old: LiveState =
            serde_json::from_str(r#"{"running":true,"model":"m"}"#).expect("old live state loads");
        assert!(old.running);
        assert!(old.queued.is_empty());
    }

    #[test]
    fn server_events_roundtrip() {
        let session = Uuid::new_v4();
        let frames = vec![
            Frame::event(
                Some(session),
                1,
                Payload::Snapshot {
                    session_id: session,
                    last_seq: 1,
                    events: vec![SessionEvent::Task {
                        text: "hello".into(),
                        attachments: Vec::new(),
                    }],
                    live: LiveState {
                        running: true,
                        streaming_text: "partial".into(),
                        ..LiveState::default()
                    },
                },
            ),
            Frame::event(
                Some(session),
                2,
                Payload::Delta {
                    delta: WireDelta::Text {
                        text: "chunk".into(),
                    },
                },
            ),
            Frame::event(
                Some(session),
                3,
                Payload::Tool {
                    activity: WireToolActivity::Done {
                        name: "bash".into(),
                        is_error: false,
                        bytes: 120,
                        call_id: None,
                    },
                },
            ),
            Frame::event(
                Some(session),
                4,
                Payload::ApprovalRequested {
                    request_id: "req-9".into(),
                    call: ToolCall {
                        id: "c1".into(),
                        name: "edit".into(),
                        arguments: serde_json::json!({"path": "a.rs"}),
                    },
                    agent: None,
                    deadline_ms: None,
                },
            ),
            Frame::event(
                Some(session),
                5,
                Payload::ApprovalResolved {
                    request_id: "req-9".into(),
                    decision: Decision::Deny,
                },
            ),
            Frame::event(
                Some(session),
                6,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        approval_mode: Some(ApprovalModeWire::ApproveAll),
                        ..ConfigPatch::default()
                    },
                },
            ),
            Frame::event(Some(session), 7, Payload::Sessions { sessions: vec![] }),
            Frame::event(
                Some(session),
                8,
                Payload::TurnDone {
                    summary: WireRunSummary {
                        session_id: session,
                        answer: "done".into(),
                        turns: 3,
                        tool_calls: 5,
                        usage: Usage {
                            input_tokens: 10,
                            output_tokens: 2,
                            cached_input_tokens: 0,
                        },
                        models_used: vec!["m".into()],
                    },
                },
            ),
            Frame::event(
                Some(session),
                9,
                Payload::TurnFailed {
                    error: "boom".into(),
                },
            ),
            Frame::event(Some(session), 10, Payload::TurnAborted { unread: vec![] }),
            Frame::event(
                Some(session),
                11,
                Payload::OAuthProgress {
                    provider: "chatgpt".into(),
                    stage: "waiting".into(),
                    message: "enter the code".into(),
                    url: Some("https://auth.openai.com".into()),
                    user_code: Some("ABCD-1234".into()),
                },
            ),
            Frame::event(
                Some(session),
                12,
                Payload::Note {
                    text: "model switched".into(),
                },
            ),
            Frame::event(None, 0, Payload::Pong {}),
            Frame {
                id: Some(4),
                session: None,
                seq: 0,
                role: None,
                payload: Payload::Error {
                    message: "no such session".into(),
                    kind: None,
                },
            },
        ];
        for frame in &frames {
            let back = roundtrip(frame);
            assert_eq!(
                serde_json::to_value(&back).unwrap(),
                serde_json::to_value(frame).unwrap(),
                "roundtrip: {:?}",
                frame.payload
            );
        }
    }

    #[test]
    fn delta_mirror_skips_tool_call_ready() {
        assert!(WireDelta::from_core(&StreamDelta::ToolCallReady(ToolCall {
            id: "c".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
        }))
        .is_none());
        let text = StreamDelta::Text("hi".into());
        let wire = WireDelta::from_core(&text).unwrap();
        assert_eq!(wire.to_core(), text);
        let done = StreamDelta::Done;
        assert_eq!(WireDelta::from_core(&done).unwrap().to_core(), done);
        let retry = StreamDelta::Retrying {
            retry: 2,
            wait_ms: 2000,
            reason: String::new(),
        };
        let wire = WireDelta::from_core(&retry).unwrap();
        assert_eq!(wire.to_core(), retry);
        assert_eq!(
            serde_json::to_value(&wire).unwrap(),
            serde_json::json!({"kind": "retrying", "retry": 2, "wait_ms": 2000})
        );
    }

    #[test]
    fn tool_activity_mirror_roundtrips_every_variant() {
        let variants = vec![
            ToolActivity::Start {
                name: "read".into(),
                call_id: None,
                arguments: None,
            },
            ToolActivity::Start {
                name: "read".into(),
                call_id: Some("call_1".into()),
                arguments: None,
            },
            ToolActivity::Done {
                name: "bash".into(),
                is_error: true,
                bytes: 4_000_000_000usize,
                call_id: None,
                output: None,
            },
            ToolActivity::Done {
                name: "bash".into(),
                is_error: false,
                bytes: 7,
                call_id: Some("call_1".into()),
                output: None,
            },
            ToolActivity::SubagentStarted {
                id: "a".into(),
                label: "explore".into(),
                agent: None,
                parent_id: None,
                task: None,
            },
            ToolActivity::SubagentProgress {
                id: "a".into(),
                label: "explore".into(),
                turns: 3,
                tokens: 900,
                last_tool: Some("grep".into()),
                last_title: Some("limiter".into()),
                session_id: None,
            },
            ToolActivity::SubagentFinished {
                id: "a".into(),
                label: "explore".into(),
                tokens: 900,
                turns: 3,
                is_error: false,
                session_id: None,
            },
            ToolActivity::SubagentState {
                id: "a".into(),
                label: "explore".into(),
                state: AgentState::WaitingApproval,
            },
            ToolActivity::BackgroundFinished {
                id: "a".into(),
                label: "explore".into(),
                ok: false,
                brief: "stopped".into(),
            },
        ];
        for v in &variants {
            let wire = WireToolActivity::from(v);
            let back: ToolActivity = wire.clone().into();
            assert_eq!(&back, v);
            let json = serde_json::to_string(&wire).unwrap();
            let parsed: WireToolActivity = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, wire);
        }
    }

    #[test]
    fn tool_activity_call_id_is_optional_on_the_wire() {
        // Pre-LM JSON (no call_id) still parses, to call_id None.
        let old_start: WireToolActivity =
            serde_json::from_str(r#"{"kind":"start","name":"read"}"#).unwrap();
        assert_eq!(
            old_start,
            WireToolActivity::Start {
                name: "read".into(),
                call_id: None,
            }
        );
        let old_done: WireToolActivity =
            serde_json::from_str(r#"{"kind":"done","name":"read","is_error":false,"bytes":3}"#)
                .unwrap();
        assert_eq!(
            ToolActivity::from(old_done),
            ToolActivity::Done {
                name: "read".into(),
                is_error: false,
                bytes: 3,
                call_id: None,
                output: None,
            }
        );
        // None is never serialized, so old peers see the exact old shape.
        let json = serde_json::to_string(&WireToolActivity::Start {
            name: "read".into(),
            call_id: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"start","name":"read"}"#);
        // Some round-trips and is serialized.
        let with_id = WireToolActivity::Done {
            name: "read".into(),
            is_error: false,
            bytes: 3,
            call_id: Some("call_9".into()),
        };
        let json = serde_json::to_string(&with_id).unwrap();
        assert!(json.contains(r#""call_id":"call_9""#), "{json}");
        assert_eq!(
            serde_json::from_str::<WireToolActivity>(&json).unwrap(),
            with_id
        );
    }

    #[test]
    fn run_summary_mirror_roundtrips() {
        let summary = RunSummary {
            session_id: Uuid::new_v4(),
            answer: "ok".into(),
            turns: 2,
            tool_calls: 1,
            usage: Usage::default(),
            models_used: vec!["m".into()],
            stop_label: "end_turn",
            goal: None,
        };
        let wire = WireRunSummary::from(&summary);
        let back: RunSummary = wire.into();
        assert_eq!(back.session_id, summary.session_id);
        assert_eq!(back.answer, summary.answer);
        assert_eq!(back.turns, summary.turns);
    }

    #[test]
    fn agent_frames_roundtrip_with_tags() {
        let session = Uuid::new_v4();
        let steer = Frame::request(
            3,
            Payload::SteerAgent {
                session_id: session,
                agent: "a1".into(),
                text: "narrow it".into(),
            },
        );
        assert_roundtrip(&steer);
        let json = serde_json::to_value(&steer).unwrap();
        assert_eq!(json["type"], "steer_agent");
        assert_eq!(json["agent"], "a1");

        let kill = Frame::request(
            4,
            Payload::KillAgent {
                session_id: session,
                agent: "a1".into(),
            },
        );
        assert_roundtrip(&kill);
        assert_eq!(serde_json::to_value(&kill).unwrap()["type"], "kill_agent");

        let finished = Frame::event(
            Some(session),
            7,
            Payload::AgentFinished {
                agent: "a1".into(),
                ok: false,
                brief: "stopped".into(),
            },
        );
        assert_roundtrip(&finished);
        let json = serde_json::to_value(&finished).unwrap();
        assert_eq!(json["type"], "agent_finished");
        assert_eq!(json["ok"], false);
        assert_eq!(json["brief"], "stopped");
    }

    #[test]
    fn subagent_linkage_fields_are_additive() {
        let old: WireToolActivity =
            serde_json::from_str(r#"{"kind":"subagent_started","id":"a1","label":"explore"}"#)
                .unwrap();
        assert_eq!(
            old,
            WireToolActivity::SubagentStarted {
                id: "a1".into(),
                label: "explore".into(),
                agent: None,
                parent_id: None,
                task: None,
            }
        );
        let json = serde_json::to_value(&old).unwrap();
        assert!(
            json.get("parent_id").is_none(),
            "absent fields stay off the wire"
        );
        let finished = WireToolActivity::SubagentFinished {
            id: "a1".into(),
            label: "explore".into(),
            tokens: 5,
            turns: 1,
            is_error: false,
            session_id: Some("s1".into()),
        };
        let back: ToolActivity = finished.clone().into();
        assert_eq!(WireToolActivity::from(&back), finished, "round trip");
    }

    #[test]
    fn swarm_row_state_is_additive_on_the_wire() {
        let row = WireSwarmRow {
            id: "a1".into(),
            label: "delegate".into(),
            turns: 0,
            tokens: 0,
            last_tool: None,
            last_title: None,
            ms: None,
            done: None,
            state: AgentState::WaitingApproval,
            agent: None,
            parent_id: None,
            session_id: None,
            task: None,
        };
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["state"], "waiting_approval");
        assert_eq!(
            serde_json::from_value::<WireSwarmRow>(json).unwrap(),
            row,
            "round trip"
        );

        // A row from an older server has no state: it reads as running and
        // keeps its done flag.
        let old: WireSwarmRow = serde_json::from_value(serde_json::json!({
            "id": "a1",
            "label": "explore",
            "turns": 2,
            "tokens": 5,
            "done": true
        }))
        .expect("old row loads");
        assert_eq!(old.state, AgentState::Running);
        assert_eq!(old.done, Some(true));
        assert_eq!((old.last_title, old.ms), (None, None));
        let live: LiveState = serde_json::from_value(serde_json::json!({
            "running": false,
            "streaming_text": "",
            "streaming_reasoning": "",
            "turn_tools": [],
            "subagents": [],
            "pending_approval": null
        }))
        .expect("the live state of an older server loads");
        assert!(live.past_subagents.is_empty());
        let json = serde_json::to_value(LiveState::default()).unwrap();
        assert!(json.get("past_subagents").is_none(), "absent while empty");
    }

    /// The clocks of two machines differ, so a row carries how long it ran.
    #[test]
    fn a_swarm_row_goes_on_from_the_time_it_has_run() {
        let now = teumi_view::now_epoch_ms().unwrap();
        let live = SwarmRow {
            id: "a1".into(),
            last_tool: Some("bash".into()),
            last_title: Some("npm test".into()),
            started_ms: Some(now - 60_000),
            ..SwarmRow::default()
        };
        let wire = WireSwarmRow::from(&live);
        assert!((60_000..70_000).contains(&wire.ms.unwrap()));
        let back = SwarmRow::from(&wire);
        let ran = back.ran_ms(Some(now)).unwrap();
        assert!((50_000..70_000).contains(&ran), "{ran}");
        assert_eq!(back.last_title.as_deref(), Some("npm test"));

        let over = SwarmRow {
            done: Some(true),
            ms: Some(41_000),
            ..SwarmRow::default()
        };
        let back = SwarmRow::from(&WireSwarmRow::from(&over));
        assert_eq!((back.ms, back.started_ms), (Some(41_000), None));
    }

    #[test]
    fn killed_state_and_background_settlement_serialize_snake_case() {
        let killed = WireToolActivity::SubagentState {
            id: "a1".into(),
            label: "delegate".into(),
            state: AgentState::Killed,
        };
        let json = serde_json::to_value(&killed).unwrap();
        assert_eq!(json["kind"], "subagent_state");
        assert_eq!(json["state"], "killed");
        let settled = WireToolActivity::BackgroundFinished {
            id: "a1".into(),
            label: "delegate".into(),
            ok: true,
            brief: "ok".into(),
        };
        assert_eq!(
            serde_json::to_value(&settled).unwrap()["kind"],
            "background_finished"
        );
    }

    #[test]
    fn snapshot_reuses_view_tool_events() {
        let frame = Frame::event(
            None,
            1,
            Payload::Snapshot {
                session_id: Uuid::new_v4(),
                last_seq: 0,
                events: vec![],
                live: LiveState {
                    turn_tools: vec![ToolEvent {
                        name: "read".into(),
                        bytes: Some(64),
                        is_error: false,
                        done: true,
                        call_id: None,
                        ..Default::default()
                    }],
                    ..LiveState::default()
                },
            },
        );
        let json = serde_json::to_string(&frame).unwrap();
        assert!(json.contains("\"turn_tools\":[{\"name\":\"read\""));
        assert_roundtrip(&frame);
    }

    #[test]
    fn partial_live_state_deserializes_with_defaults() {
        // Forward/backward tolerance: a peer that omits newer LiveState
        // fields still deserializes.
        let json = format!(
            r#"{{"seq":1,"type":"snapshot","session_id":"{u}","last_seq":0,"events":[],"live":{{"running":true}}}}"#,
            u = Uuid::new_v4()
        );
        let frame: Frame = serde_json::from_str(&json).expect("partial live state loads");
        match frame.payload {
            Payload::Snapshot { live, .. } => {
                assert!(live.running);
                assert_eq!(live.streaming_text, "");
                assert_eq!(live.model, "");
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    #[test]
    fn live_state_config_fields_round_trip() {
        // C5: the server's mode, sandbox and allow/deny lists ride the
        // snapshot so a fresh attach shows the real labels.
        let frame = Frame::event(
            None,
            1,
            Payload::Snapshot {
                session_id: Uuid::new_v4(),
                last_seq: 0,
                events: vec![],
                live: LiveState {
                    approval_mode: Some(ApprovalModeWire::ApproveAll),
                    sandbox: Some(SandboxPolicy::Bubblewrap),
                    allow: vec!["diagnostics".into()],
                    deny: vec!["bash".into(), "write".into()],
                    ..LiveState::default()
                },
            },
        );
        let json = serde_json::to_string(&frame).unwrap();
        assert!(json.contains("\"approval_mode\":\"approve_all\""));
        assert!(json.contains("\"sandbox\":\"bubblewrap\""));
        assert!(json.contains("\"allow\":[\"diagnostics\"]"));
        assert!(json.contains("\"deny\":[\"bash\",\"write\"]"));
        assert_roundtrip(&frame);
    }

    #[test]
    fn live_state_config_fields_are_omitted_when_unset() {
        // An unset LiveState writes none of the C5 keys, so an older
        // client sees exactly the bytes it always did.
        let value = serde_json::to_value(LiveState::default()).unwrap();
        let object = value.as_object().unwrap();
        for key in ["approval_mode", "sandbox", "allow", "deny"] {
            assert!(!object.contains_key(key), "{key} should be omitted");
        }
    }

    #[test]
    fn snapshot_without_config_fields_still_parses() {
        // A pre-C5 server's snapshot: no approval_mode, sandbox, allow or
        // deny. The fields default to unset / empty.
        let json = format!(
            r#"{{"seq":1,"type":"snapshot","session_id":"{u}","last_seq":0,"events":[],"live":{{"running":false,"model":"m","provider":"p"}}}}"#,
            u = Uuid::new_v4()
        );
        let frame: Frame = serde_json::from_str(&json).expect("old snapshot loads");
        match frame.payload {
            Payload::Snapshot { live, .. } => {
                assert_eq!(live.approval_mode, None);
                assert_eq!(live.sandbox, None);
                assert!(live.allow.is_empty());
                assert!(live.deny.is_empty());
                assert_eq!(live.model, "m");
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    /// DecidePlan (client) and PlanProposed / PlanDecided (server) round-trip
    /// with snake_case tags; `note` is omitted when absent.
    #[test]
    fn plan_frames_roundtrip_with_tags() {
        let session = Uuid::new_v4();
        let decide = Frame::request(
            14,
            Payload::DecidePlan {
                session_id: session,
                decision: PlanDecision::Revise,
                note: Some("split step 2".into()),
            },
        );
        assert_roundtrip(&decide);
        let json = serde_json::to_value(&decide).unwrap();
        assert_eq!(json["type"], "decide_plan");
        assert_eq!(json["decision"], "revise");
        assert_eq!(json["note"], "split step 2");

        let bare = Frame::request(
            15,
            Payload::DecidePlan {
                session_id: session,
                decision: PlanDecision::Approve,
                note: None,
            },
        );
        assert_roundtrip(&bare);
        let json = serde_json::to_value(&bare).unwrap();
        assert_eq!(json["decision"], "approve");
        assert!(json.get("note").is_none());

        let items = vec![PlanItem {
            text: "add the parser".into(),
            done_criteria: "parser tests pass".into(),
            status: "pending".into(),
        }];
        let proposed = Frame::event(
            Some(session),
            16,
            Payload::PlanProposed {
                items: items.clone(),
            },
        );
        assert_roundtrip(&proposed);
        let json = serde_json::to_value(&proposed).unwrap();
        assert_eq!(json["type"], "plan_proposed");
        assert_eq!(json["items"][0]["text"], "add the parser");

        let decided = Frame::event(
            Some(session),
            17,
            Payload::PlanDecided {
                decision: PlanDecision::Approve,
            },
        );
        assert_roundtrip(&decided);
        let json = serde_json::to_value(&decided).unwrap();
        assert_eq!(json["type"], "plan_decided");
        assert_eq!(json["decision"], "approve");
    }

    /// The phase rides ConfigPatch and LiveState; unset, both stay off the
    /// wire, and older JSON without them still parses.
    #[test]
    fn phase_and_plan_pending_are_optional_on_the_wire() {
        let patch = ConfigPatch {
            phase: Some(Phase::Plan),
            ..ConfigPatch::default()
        };
        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(json["phase"], "plan");
        let back: ConfigPatch = serde_json::from_value(json).unwrap();
        assert_eq!(back.phase, Some(Phase::Plan));

        let unset = serde_json::to_value(ConfigPatch::default()).unwrap();
        assert!(unset.get("phase").is_none());
        let old: ConfigPatch = serde_json::from_str(r#"{"model":"m"}"#).expect("old patch loads");
        assert_eq!(old.phase, None);
        assert_eq!(old.model.as_deref(), Some("m"));

        let live = LiveState {
            phase: Some(Phase::Build),
            plan_pending: true,
            ..LiveState::default()
        };
        let json = serde_json::to_value(&live).unwrap();
        assert_eq!(json["phase"], "build");
        assert_eq!(json["plan_pending"], true);
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back.phase, Some(Phase::Build));
        assert!(back.plan_pending);

        let empty = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty.get("phase").is_none());
        assert!(empty.get("plan_pending").is_none());

        // A LiveState / ConfigPatch from an older peer (no plan fields).
        let old_live: LiveState =
            serde_json::from_str(r#"{"running":false,"model":"m"}"#).expect("old live loads");
        assert_eq!(old_live.phase, None);
        assert!(!old_live.plan_pending);
    }

    #[test]
    fn message_helpers_exist_for_attachment_path() {
        // Guard that Submit's attachment type matches the core Message
        // attachment path (compile-time pairing).
        let attachments = vec![Attachment::Document {
            name: "notes.md".into(),
            text: "# notes".into(),
        }];
        let message = Message::user_with_attachments("see attached", attachments);
        assert_eq!(message.attachments.len(), 1);
    }

    /// Permission rules ride ConfigPatch (replace-all), LiveState (report)
    /// and ExplainRule (client request, correlated Note reply). Unset rules
    /// stay off the wire, and older JSON without them still parses.
    #[test]
    fn rules_frames_roundtrip_and_stay_optional() {
        let session = Uuid::new_v4();
        let rule = |effect: &str, spec: &str| RuleWire {
            effect: effect.into(),
            spec: spec.into(),
        };

        let patch = ConfigPatch {
            rules: Some(vec![rule("deny", "bash(rm -rf*)"), rule("allow", "read")]),
            ..ConfigPatch::default()
        };
        let set = Frame::request(
            21,
            Payload::SetConfig {
                patch: patch.clone(),
            },
        );
        assert_roundtrip(&set);
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(json["patch"]["rules"][0]["effect"], "deny");
        assert_eq!(json["patch"]["rules"][0]["spec"], "bash(rm -rf*)");
        assert_eq!(json["patch"]["rules"][1]["spec"], "read");

        // An absent rules field is "leave alone", and an empty list is a
        // real clear: the two must stay distinct on the wire.
        let unset = serde_json::to_value(ConfigPatch::default()).unwrap();
        assert!(unset.get("rules").is_none());
        let cleared = serde_json::to_value(ConfigPatch {
            rules: Some(Vec::new()),
            ..ConfigPatch::default()
        })
        .unwrap();
        assert_eq!(cleared["rules"], serde_json::json!([]));

        let live = LiveState {
            rules: vec![rule("ask", "bash(git push*)")],
            ..LiveState::default()
        };
        let json = serde_json::to_value(&live).unwrap();
        assert_eq!(json["rules"][0]["effect"], "ask");
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back, live);
        let empty = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty.get("rules").is_none());

        let explain = Frame::request(
            22,
            Payload::ExplainRule {
                session_id: session,
                tool: "bash".into(),
                args: serde_json::json!({"command": "rm -rf x"}),
            },
        );
        assert_roundtrip(&explain);
        let json = serde_json::to_value(&explain).unwrap();
        assert_eq!(json["type"], "explain_rule");
        assert_eq!(json["tool"], "bash");
        assert_eq!(json["args"]["command"], "rm -rf x");

        // `args` may be omitted; it then reads as JSON null.
        let bare: Payload = serde_json::from_value(serde_json::json!({
            "type": "explain_rule",
            "session_id": session,
            "tool": "read",
        }))
        .unwrap();
        match bare {
            Payload::ExplainRule { args, tool, .. } => {
                assert_eq!(tool, "read");
                assert!(args.is_null());
            }
            _ => panic!("expected explain_rule"),
        }

        let note = Frame::event(
            Some(session),
            23,
            Payload::Note {
                text: "allow read: matched\nresult: allow".into(),
            },
        );
        assert_roundtrip(&note);
    }

    /// JSON written before the rules fields existed (a SetConfig without
    /// `rules`, a Snapshot LiveState without `rules`) still deserializes.
    #[test]
    fn rules_absent_from_older_json_still_parses() {
        let patch: ConfigPatch =
            serde_json::from_str(r#"{"model":"m1","approval_mode":"ask"}"#).unwrap();
        assert_eq!(patch.model.as_deref(), Some("m1"));
        assert_eq!(patch.rules, None);

        let live: LiveState =
            serde_json::from_str(r#"{"running":false,"model":"m1","provider":"mock"}"#).unwrap();
        assert!(live.rules.is_empty());
    }

    /// H3b: `agent` is additive. Old JSON (no field) parses as a top-level
    /// ask; a child's ask keeps its label through a roundtrip.
    #[test]
    fn approval_requested_agent_is_additive() {
        let old: Payload = serde_json::from_str(
            r#"{"type":"approval_requested","request_id":"r1",
                "call":{"id":"c1","name":"edit","arguments":{}}}"#,
        )
        .unwrap();
        match old {
            Payload::ApprovalRequested { agent, .. } => assert!(agent.is_none()),
            other => panic!("unexpected payload {other:?}"),
        }
        let child = Payload::ApprovalRequested {
            request_id: "r2".into(),
            call: ToolCall {
                id: "c2".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
            },
            agent: Some("delegate".into()),
            deadline_ms: None,
        };
        let json = serde_json::to_value(&child).unwrap();
        assert_eq!(json["agent"], "delegate");
        let top = serde_json::json!({"type":"approval_requested","request_id":"r3",
            "call":{"id":"c3","name":"bash","arguments":{}}});
        let back: Payload = serde_json::from_value(top).unwrap();
        let reserialized = serde_json::to_value(&back).unwrap();
        assert!(reserialized.get("agent").is_none(), "absent when None");
    }

    /// H7c: the roles fields round-trip, unset roles stay off the wire, an
    /// empty roles value clears, and older peers' JSON (no roles) parses.
    #[test]
    fn roles_fields_round_trip_and_stay_optional_on_the_wire() {
        let roles = ModelRoles {
            plan: Some("plan-model".into()),
            subagent: None,
            critic: None,
            summary: Some("summary-model".into()),
        };
        let patch = ConfigPatch {
            roles: Some(Box::new(roles.clone())),
            ..ConfigPatch::default()
        };
        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(json["roles"]["plan"], "plan-model");
        assert!(
            json["roles"].get("critic").is_none(),
            "unset roles are omitted"
        );
        let back: ConfigPatch = serde_json::from_value(json).unwrap();
        assert_eq!(back.roles, Some(Box::new(roles.clone())));

        let unset = serde_json::to_value(ConfigPatch::default()).unwrap();
        assert!(
            unset.get("roles").is_none(),
            "absent roles stay off the wire"
        );
        let clear = serde_json::to_value(ConfigPatch {
            roles: Some(Box::new(ModelRoles::default())),
            ..ConfigPatch::default()
        })
        .unwrap();
        assert_eq!(clear["roles"], serde_json::json!({}));
        let old: ConfigPatch = serde_json::from_value(serde_json::json!({"model": "m"})).unwrap();
        assert_eq!(old.roles, None);

        let empty_live = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty_live.get("roles").is_none());
        let filled = LiveState {
            roles,
            ..LiveState::default()
        };
        let json = serde_json::to_value(&filled).unwrap();
        assert_eq!(json["roles"]["summary"], "summary-model");
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back.roles.summary.as_deref(), Some("summary-model"));
        let old_live: LiveState = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(old_live.roles.is_empty());
    }

    /// H7a: the effort fields round-trip, an unset patch stays off the wire,
    /// and an older peer's JSON (no effort keys) still parses.
    #[test]
    fn effort_fields_round_trip_and_stay_optional_on_the_wire() {
        let patch = ConfigPatch {
            effort: Some(Effort::Xhigh),
            ..ConfigPatch::default()
        };
        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(json["effort"], "xhigh");
        assert!(json.get("clear_effort").is_none(), "false is omitted");
        let back: ConfigPatch = serde_json::from_value(json).unwrap();
        assert_eq!(back, patch);

        let clear = ConfigPatch {
            clear_effort: true,
            ..ConfigPatch::default()
        };
        let json = serde_json::to_value(&clear).unwrap();
        assert_eq!(json["clear_effort"], true);
        assert!(json.get("effort").is_none());

        let old: ConfigPatch = serde_json::from_value(serde_json::json!({"model": "m"})).unwrap();
        assert_eq!(old.effort, None);
        assert!(!old.clear_effort);
    }

    /// H7b: the reasoning-summary opt-in stays off the wire when unset and
    /// round-trips when set; an older peer's JSON still parses.
    #[test]
    fn reasoning_summary_fields_round_trip_and_stay_optional_on_the_wire() {
        let on = ConfigPatch {
            reasoning_summary: Some(true),
            ..ConfigPatch::default()
        };
        let json = serde_json::to_value(&on).unwrap();
        assert_eq!(json["reasoning_summary"], true);
        let back: ConfigPatch = serde_json::from_value(json).unwrap();
        assert_eq!(back, on);
        let unset = serde_json::to_value(ConfigPatch::default()).unwrap();
        assert!(unset.get("reasoning_summary").is_none());
        let old: ConfigPatch = serde_json::from_value(serde_json::json!({"model": "m"})).unwrap();
        assert_eq!(old.reasoning_summary, None);

        let empty = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty.get("reasoning_summary").is_none(), "false is omitted");
        let live = LiveState {
            reasoning_summary: true,
            ..LiveState::default()
        };
        let json = serde_json::to_value(&live).unwrap();
        assert_eq!(json["reasoning_summary"], true);
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert!(back.reasoning_summary);
        let old: LiveState = serde_json::from_value(serde_json::json!({"running": false})).unwrap();
        assert!(!old.reasoning_summary);
    }

    #[test]
    fn live_state_effort_is_omitted_when_unset_and_optional_on_read() {
        let empty = serde_json::to_value(LiveState::default()).unwrap();
        assert!(empty.get("effort").is_none());
        let filled = LiveState {
            effort: Some(Effort::Max),
            ..LiveState::default()
        };
        let json = serde_json::to_value(&filled).unwrap();
        assert_eq!(json["effort"], "max");
        let back: LiveState = serde_json::from_value(json).unwrap();
        assert_eq!(back.effort, Some(Effort::Max));
        let old: LiveState = serde_json::from_value(serde_json::json!({"running": false})).unwrap();
        assert_eq!(old.effort, None);
    }
}
