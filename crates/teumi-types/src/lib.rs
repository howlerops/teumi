//! teumi-types — the frozen session/transcript data types, split out of
//! `teumi-core` (2026-11-10) so wasm targets (the mobile shell's web
//! build) can consume the shared view stack without the native-only
//! engine (tokio net/process/fs, reqwest). `teumi-core` re-exports
//! every type here, so all `teumi_core::X` paths keep working; new
//! client-side code should depend on this crate directly.

use serde::{Deserialize, Serialize};

pub mod branch;
pub mod brand;
pub mod closing;
pub mod folder;
pub mod goal;
pub mod instances;
pub mod model_names;
pub mod remember;
pub mod secret;
mod timestamp;
pub mod update;
pub use timestamp::{shown_time, whole_days, Timestamp};

/// Session identifier (uuid v4 at creation time).
pub type SessionId = uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

/// One transcript message. Assistant messages may carry tool calls; tool
/// results are their own message with `tool_call_id` set and role `Tool`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// User-attached multimodal inputs (Phase 7): images and documents
    /// ride with the message; providers encode them per their wire format.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// Provider-native blocks kept for replay (H7b-2): Anthropic thinking
    /// and redacted-thinking blocks, OpenAI Responses reasoning items. Only
    /// the provider and api that produced a block replays it; clients never
    /// see this field (the server strips it at the send boundary).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_blocks: Vec<ProviderBlock>,
}

/// One provider-native content block, stored verbatim (H7b-2). `payload` is
/// the provider's JSON exactly as received, replayed unchanged and never
/// interpreted by the harness. `index` is the block's position in the
/// provider's content list for the turn, so replay keeps the original order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderBlock {
    /// Provider id that produced the block (e.g. "anthropic", "openai").
    pub provider: String,
    /// Wire api of that provider (e.g. "messages", "responses").
    pub api: String,
    /// Provider block type (e.g. "thinking", "redacted_thinking", "reasoning").
    pub kind: String,
    pub index: u32,
    pub payload: serde_json::Value,
    /// The account that can read it, by a name that gives nothing away, where
    /// only one can (additive; `None` in older logs: anybody is asked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl ProviderBlock {
    /// The one replay rule (H7b-2, PLAN 10.7 rule 3): a block goes back to a
    /// request only when the provider and api that produced it are the
    /// request's target. Every provider request builder filters through
    /// [`replayable_blocks`], which uses this predicate.
    pub fn replays_to(&self, provider: &str, api: &str) -> bool {
        self.provider == provider && self.api == api
    }
}

/// The blocks of `message` that may be replayed to `provider` / `api`, in
/// original order (ascending `index`, stable for equal indices).
pub fn replayable_blocks<'a>(
    message: &'a Message,
    provider: &str,
    api: &str,
) -> Vec<&'a ProviderBlock> {
    let mut blocks: Vec<&ProviderBlock> = message
        .provider_blocks
        .iter()
        .filter(|block| block.replays_to(provider, api))
        .collect();
    blocks.sort_by_key(|block| block.index);
    blocks
}

impl SessionEvent {
    /// Whether the event is there for the log's own reader only, and never
    /// leaves the server: an older client could not read it.
    pub fn is_log_only(&self) -> bool {
        matches!(
            self,
            SessionEvent::ToolStarted { .. }
                | SessionEvent::CommandStarted { .. }
                | SessionEvent::LongMessagesCut { .. }
        )
    }

    /// Drop what only the server needs before the event leaves it (H7b-2,
    /// PLAN 10.7 rule 6): the provider-native blocks of a message, the file
    /// content a checkpoint keeps, and a task's attachments. Snapshots, live frames and ACP call
    /// this at the send boundary; the stored line keeps them.
    pub fn strip_provider_blocks(&mut self) {
        match self {
            SessionEvent::Message { message, .. } => message.provider_blocks.clear(),
            SessionEvent::Task { attachments, .. } => attachments.clear(),
            SessionEvent::Checkpoint {
                prior_content_b64, ..
            } => *prior_content_b64 = None,
            _ => {}
        }
    }
}

/// A multimodal attachment on a user message (Phase 7), or a picture a tool
/// returned.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Attachment {
    /// An image, base64-encoded with its MIME type.
    Image {
        media_type: String,
        /// Raw base64 (no data: prefix).
        data: String,
    },
    /// A text document, extracted and inlined.
    Document {
        name: String,
        /// Extracted text (PDFs via pdftotext at the CLI layer, etc.).
        text: String,
    },
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
            provider_blocks: Vec::new(),
        }
    }
    /// A user message with multimodal attachments (Phase 7).
    pub fn user_with_attachments(content: impl Into<String>, attachments: Vec<Attachment>) -> Self {
        Self {
            attachments,
            ..Message::user(content)
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
            provider_blocks: Vec::new(),
        }
    }
    pub fn tool_result(call_id: impl Into<String>, outcome: &ToolOutcome) -> Self {
        Self {
            role: Role::Tool,
            content: outcome.content.clone(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            attachments: outcome.pictures.clone(),
            provider_blocks: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Arguments as parsed JSON (providers return a string; we parse eagerly).
    pub arguments: serde_json::Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other,
}

/// Provider-reported usage is ground truth for all accounting. Never replace
/// it with estimates in recorded data; estimates are pre-flight only.
///
/// One meaning for every provider (E3):
/// - `input_tokens` is ALL prompt tokens billed for the request, INCLUDING
///   cache reads and cache writes. Providers whose wire format reports
///   cache counts separately (Anthropic: `input_tokens` +
///   `cache_read_input_tokens` + `cache_creation_input_tokens`) sum them
///   before filling this field.
/// - `cached_input_tokens` is the cache-READ portion of `input_tokens`
///   (always `<= input_tokens` for well-formed provider data).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// All prompt tokens for the request, including cache reads and writes.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The cache-read subset of `input_tokens`.
    pub cached_input_tokens: u64,
}

impl Usage {
    /// Budget-facing total: prompt (including cache) plus output tokens.
    /// Saturates instead of overflowing on hostile or corrupt counts.
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object for the `parameters` the model should send.
    pub parameters: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// Usage spent BEHIND the tool's interface (Phase 5c A2: subagent
    /// delegates, explore). The engine folds this into the budget governor
    /// and usage events so delegated work never escapes honest accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Structured extras the engine consumes (Phase 13 self-improving
    /// memory): `memory_search` reports `{"memory_hits": [id, …]}` and the
    /// engine folds the run's outcome back into those memories' ledger at
    /// turn end. Tools that have nothing to report leave it `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
    /// Pictures the tool returned, such as one of the screen. They go to the
    /// model with the result while the run goes on, and nowhere else: not
    /// into the log, and not to a client.
    #[serde(skip)]
    pub pictures: Vec<Attachment>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            usage: None,
            meta: None,
            pictures: Vec::new(),
        }
    }
    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            usage: None,
            meta: None,
            pictures: Vec::new(),
        }
    }
}

/// Filesystem/network sandbox for tool execution (Phase-1b A2, additive).
/// The approval gate (A1) decides *whether* a tool may run; the sandbox
/// constrains *what a run can touch* even when approved. Defense in depth.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPolicy {
    /// No OS sandbox; approval gates are the only control (default).
    #[default]
    Off,
    /// macOS Seatbelt via `sandbox-exec`: network denied, file writes
    /// limited to the working directory + system temp dirs.
    Seatbelt,
    /// Linux bubblewrap (`bwrap`): same posture — network denied via
    /// unshare-net, writes limited to the workspace + /tmp via tmpfs
    /// overlays and read-only binds (Phase 9).
    Bubblewrap,
}

/// Streaming progress from a model turn (Phase-1b S1 lift, additive).
/// Deltas are strictly ordered; `Done` is final and sent only on success.
/// Defined here so the frozen `ModelProvider` trait can carry the streaming
/// method; `teumi-providers` re-exports this type.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamDelta {
    /// A fragment of assistant text.
    Text(String),
    /// A fragment of extended-thinking / reasoning trace (never part of
    /// `TurnResponse`).
    Reasoning(String),
    /// A COMPLETE tool call item emitted mid-stream, before the turn's
    /// remaining items finish (multi-item streams complete items one at
    /// a time). The engine uses these to speculatively execute idempotent
    /// read tools while the rest of the turn still streams (oh-my-pi
    /// pattern); sinks never see this variant — the engine driver
    /// intercepts it.
    ToolCallReady(ToolCall),
    /// The model began to write a tool call: its arguments still stream, which
    /// takes a minute for a long file. `id` is that of the call to come, which
    /// may never come. UI effect: none needed.
    ToolCallBegun { id: String, name: String },
    /// The provider failed, and the turn will be sent again after a backoff.
    /// Its answer starts from the beginning: the text and reasoning of this
    /// turn that were already sent are void, and a consumer drops them.
    /// `retry` counts retries from 1; `wait_ms` is the backoff about to
    /// start. UI effect: a transient "retrying (n),
    /// waiting Xs" line until the next delta of the turn arrives. `reason`
    /// is why the last attempt failed, in a few words (`anthropic rate
    /// limited (429)`); empty when the provider gave none.
    Retrying {
        retry: u32,
        wait_ms: u64,
        reason: String,
    },
    /// Which of a provider's accounts is asked for what follows; only a
    /// provider with several sends it, before each of them. Whoever shows a run
    /// shows `line` when it is another `account` than before ([`AccountSeen`]).
    /// It goes to no client as it is: UI effect: a note in the conversation.
    Account {
        /// `chatgpt`, or the registry id of a provider with keys.
        provider: String,
        /// A name for the account that gives nothing of it away.
        account: String,
        /// It is the first in the user's order.
        first: bool,
        line: String,
    },
    /// The stream terminated cleanly.
    Done,
}

/// The account that answered a run last, by provider, for the
/// [`StreamDelta::Account`]s of the run.
#[derive(Debug, Default)]
pub struct AccountSeen(std::collections::HashMap<String, String>);

impl AccountSeen {
    /// The line to show for `delta`: none while nothing changes, nor for a
    /// start on the first account.
    pub fn line(&mut self, delta: &StreamDelta) -> Option<String> {
        let StreamDelta::Account {
            provider,
            account,
            first,
            line,
        } = delta
        else {
            return None;
        };
        let before = self.0.insert(provider.clone(), account.clone());
        let moved = before.map_or(!first, |before| before != *account);
        moved.then(|| line.clone())
    }
}

/// A model somebody picked and the provider that serves it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPick {
    pub model: String,
    pub provider: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: SessionId,
    pub title: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub message_count: u32,
    /// Lineage (Program V4, additive): set on a session created by `/fork`
    /// and absent on every other session, including all older meta files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkOrigin>,
    /// The approval mode somebody chose for this session, kept only when it
    /// is stricter than yolo (`ask` or `deny`), so a resumed session does
    /// not fall back to a looser default. Absent otherwise. Text, so a word
    /// from a newer version never makes the row unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<String>,
    /// The model somebody picked for this session (`/model`), so opening it
    /// again goes on with that model. Absent while it follows the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_pick: Option<ModelPick>,
    /// What the session works toward (`/goal`), until it is met or taken off
    /// (additive). A fork starts without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Whether it only plans (additive).
    #[serde(default, skip_serializing_if = "PlanState::is_empty")]
    pub plan_state: PlanState,
    /// The user pinned the session (additive): clients list it first and the
    /// clean-up of old sessions leaves it alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// A sub-agent's session, and whose (additive). What it spent also stands
    /// in that session's log, so totals over all sessions leave it out here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_of: Option<SessionId>,
    /// Somebody opened that sub-agent's session and went on in it (additive):
    /// it is a chat of theirs too from then on. See [`SessionMeta::is_chat`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub taken_over: bool,
    /// The folder it works in (additive), see [`folder`]. Absent for a
    /// session of an older version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<folder::SessionFolder>,
}

/// How far a session is with planning. Kept with it, so that it still holds
/// when the session is opened again, copied or handed over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanState {
    /// It only plans (`/plan`), until `/build` or a yes to the plan.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub planning: bool,
    /// Its newest plan waits for a decision.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub waits: bool,
}

impl PlanState {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl SessionMeta {
    /// Whether somebody talks to it, and not only the agent that started it.
    pub fn is_chat(&self) -> bool {
        self.agent_of.is_none() || self.taken_over
    }
}

/// The newest of `sessions` that is a chat: what "the last session" means
/// wherever no id is given. A sub-agent's session is not one, although it is
/// the newest there is when the turn that started the sub-agent was cut off.
pub fn newest_chat(sessions: impl IntoIterator<Item = SessionMeta>) -> Option<SessionMeta> {
    sessions
        .into_iter()
        .filter(SessionMeta::is_chat)
        .max_by_key(|meta| meta.updated_at)
}

/// Where a forked session came from: the parent session and the number of
/// user turns (tasks) the fork kept. `turn` 0 is a fork before any turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkOrigin {
    pub parent: SessionId,
    pub turn: u32,
}

/// Append-only session events. `parent_id` (index of the event this one
/// branches from) enables session trees; MVP may always use `None`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    /// What the user asked. `attachments` are the pictures and documents sent
    /// with it (additive: older logs have none, and a task without any is
    /// written as before). Clients get the event without them.
    Task {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
    },
    /// A shell command the user ran with `!` or `!!` (not a model tool
    /// call). A non-private entry joins the model context as a labelled user
    /// message. A `private` entry (`!!`) is shown in the transcript but never
    /// reaches the model, the compaction summary, or any other context
    /// builder. Additive variant: older logs carry such commands as `Task`
    /// text and load unchanged.
    UserShell {
        command: String,
        output: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        private: bool,
    },
    Message {
        parent_id: Option<u64>,
        message: Message,
    },
    ToolResult {
        call_id: String,
        outcome: ToolOutcome,
    },
    /// A call that may change something begins to run now: every question
    /// about it is answered (additive). When its `ToolResult` never comes,
    /// this tells "may have run" from "never began". It stays in the log:
    /// clients do not get it ([`SessionEvent::is_log_only`]).
    ToolStarted {
        call_id: String,
    },
    /// The `Task` right before came while the run was at work, and the run
    /// took it along (additive): it goes on with the turn and starts none.
    Steered {},
    /// A shell command that runs for longer than a moment (additive, log
    /// only): its process id, when that process began in the system's own
    /// unit, and what it is. When Teumi is killed the command goes on, and
    /// whoever continues the log can find it.
    CommandStarted {
        pid: u32,
        started: u64,
        command: String,
    },
    ModelSelected {
        model: String,
        reason: String,
        /// Action kind the selector saw (Phase-3a R5, additive; serde default
        /// keeps Phase-0 logs loadable).
        #[serde(default)]
        action: Option<String>,
        /// Estimated context tokens at decision time (Phase-3a R5).
        #[serde(default)]
        context_tokens: Option<u64>,
    },
    Usage {
        model: String,
        usage: Usage,
    },
    /// Emitted when the engine compacts the transcript (PLAN.md §4.10).
    /// `summary` is the compact state that replaces everything older than the
    /// recent tail; `summarized_events` counts the transcript items
    /// (`Task`/`Message`/`ToolResult`) that went into the summary. Additive
    /// variant: Phase-0 logs without it still load unchanged.
    Compaction {
        summary: String,
        summarized_events: u32,
    },
    /// Harness observability record (2026-11, additive): one per model
    /// turn (verifier/failure_label None), one per finish-gate run
    /// (verifier Some), and one terminal record carrying the run's stop
    /// label. Fields follow the "minimal trace record" literature (run
    /// id = the session, task id = the Task event, step index = turn):
    /// versions, prompt/config hash for prefix-stability auditing
    /// (cache discipline), latency, cost, verifier verdict, failure
    /// label. `None`-heavy records stay small; serde defaults keep old
    /// logs loadable.
    TurnTrace {
        turn: u32,
        harness_version: String,
        provider: String,
        model: String,
        /// sha256 over (system prompt bytes + tool-spec wire bytes).
        #[serde(default)]
        prompt_hash: Option<String>,
        #[serde(default)]
        latency_ms: Option<u64>,
        #[serde(default)]
        cost_usd: Option<f64>,
        #[serde(default)]
        usage: Option<Usage>,
        /// "pass" | "fail" — the finish gate's verification verdict.
        #[serde(default)]
        verifier: Option<String>,
        /// Terminal stop label for the run's final record:
        /// "max_turns", "spend_cap", "budget_exhausted", "stuck", "end_turn".
        #[serde(default)]
        failure_label: Option<String>,
        /// Harness overhead of every tool call the run made (additive,
        /// G7): carried on the terminal record, empty elsewhere.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_timings: Vec<ToolTiming>,
    },
    /// The standing plan (2026-11-11, the measurable-subtask primitive):
    /// the model decomposes a goal into subtasks with measurable done
    /// criteria via the `plan` tool; each write replaces the whole plan.
    /// Every turn's context re-injects the latest plan so the run stays
    /// on track; the finish gate and UIs read it too. Additive variant:
    /// older logs load unchanged.
    Plan {
        items: Vec<PlanItem>,
    },
    /// Pre-mutation file snapshot (Phase-1b C1, additive): captured before
    /// `write`/`edit` execute. Three states (D8):
    /// - `prior_content_b64: None, uncaptured: false` = the file did not
    ///   exist; rewind deletes it.
    /// - `prior_content_b64: Some(b64)` = the prior bytes; rewind restores.
    /// - `prior_content_b64: None, uncaptured: true` = the original was not
    ///   a regular file, exceeded the 256KB snapshot cap, or was unreadable;
    ///   rewind refuses and changes nothing.
    ///
    /// A shell command's and a merge's files are recorded once it has ended,
    /// before its `ToolResult`.
    Checkpoint {
        path: String,
        prior_content_b64: Option<String>,
        event_index: u64,
        /// Absent in older logs: `#[serde(default)]` reads them as `false`.
        #[serde(default)]
        uncaptured: bool,
    },
    /// Independent reviewer verdict (H4a), appended once per reviewer round
    /// at normal run completion. `Skipped` records that no review ran
    /// (no diff, provider error, unparsable output). Additive variant: older
    /// logs without it load unchanged.
    Review {
        verdict: ReviewVerdict,
        #[serde(default)]
        findings: Vec<Finding>,
        model: String,
    },
    /// Ownership fact (C6c, additive): this host handed the session to another
    /// host with `teumi handoff export`. Appended as the LAST line of the
    /// exporting host's log only; the bundle never carries it. While it is
    /// the last event the host refuses runs, compaction and `!` commands on
    /// the session (see `teumi_core::handoff`). An import of a longer log
    /// that continues past this line clears it. `to` is the optional target
    /// host name; `carrier_ref` is the git ref the bundle was pushed to.
    /// Clients fold it as a transcript note and nothing else.
    HandedOff {
        #[serde(default)]
        to: Option<String>,
        at: Timestamp,
        carrier_ref: String,
    },
    /// Team-mode stage note (additive): one short line at each stage boundary
    /// of a team run (plan done, round started, merging, verifying,
    /// reviewing, round result). It exists for the transcript only. It is not
    /// model content, compaction input, handoff ownership, or a turn boundary
    /// (`fork_cut` counts `Task` events), and a provider request never sees
    /// it. Clients fold it as one transcript note. Logs without it load
    /// unchanged; a binary that predates the variant skips such a line as a
    /// corrupt one (the store's usual warn-and-skip).
    Progress {
        text: String,
    },
    /// The user rewound the session (additive): the conversation, the files
    /// or both. The log keeps everything; see [`branch`].
    ///
    /// `at` is the log index whose earlier state the conversation goes on
    /// from; `None` leaves the conversation alone (only files went back).
    /// `files` are the paths put back. `note` is for the model: what it must
    /// know about the files that the conversation does not say; empty = the
    /// two match. The files' content just before the rewind is in the
    /// `Checkpoint` events right above, so a rewind can be undone.
    Rewound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
    },
    /// The user took the output of these tool calls out of what the model
    /// reads (`/context drop`, additive). The results stay in the log and in
    /// the transcript; the model gets a short note in their place. Clients
    /// fold it as one transcript note.
    OutputDropped {
        call_ids: Vec<String>,
    },
    /// The user had the chat summed up (`/compact`, additive): long messages
    /// of theirs before this, mostly pasted, are cut in the middle in what
    /// the model reads. `folder` has each of them whole, when they could be
    /// kept. The log and the clients keep them as they are.
    LongMessagesCut {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    /// What a finished run changed on disk, taken together (additive): each
    /// file it touched as the run found it against what it holds at the end.
    /// Appended once, right before the run's last `TurnTrace`; none for a run
    /// that touched no file, was stopped or failed, nor for a sub-agent's.
    /// The model never gets it. Clients show the files with their lines at
    /// the end of the turn; logs without it name the files alone, as before.
    Changes {
        files: Vec<ChangedFile>,
    },
    /// The chat goes on in another folder (additive): the user moved it
    /// (`/move`), or it was opened in another one. Paths before this are from
    /// `from` on, those after it from `to` on; see [`folder`]. `note` is what
    /// the model is told. Clients fold it as one transcript note: `text`, or
    /// without it where the chat is now.
    Moved {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
    },
}

/// A file of [`SessionEvent::Changes`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// From the session's folder on, with `/`.
    pub path: String,
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub removed: u32,
    /// The hunks of a unified diff, with one line around each change; the end
    /// may be missing. Empty when the file is no text, too large or not kept.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub diff: String,
    /// The run left it as it found it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same: bool,
}

/// The reviewer's verdict for one review round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Pass,
    NeedsFix,
    Skipped,
}

/// Reviewer finding severity (P0 = most severe).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    P0,
    P1,
    P2,
    P3,
}

impl Severity {
    /// Upper-case wire label (`P0`..`P3`) for model-facing text.
    pub fn code(self) -> &'static str {
        match self {
            Severity::P0 => "P0",
            Severity::P1 => "P1",
            Severity::P2 => "P2",
            Severity::P3 => "P3",
        }
    }
}

/// One reviewer finding: a real defect the diff introduces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    pub text: String,
}

/// What one tool call cost the harness (G7). `wall_us` is the time the
/// harness spent on the call (intercept, preflight, hooks, checkpoint, the
/// tool itself) without any wait for the user's approval; `wait_us` is the
/// part the call spent waiting on a child process or other IO the tool
/// reports; `overhead_us` is the difference, the harness's own cost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTiming {
    /// The model turn that issued the call.
    pub turn: u32,
    pub tool: String,
    pub wall_us: u64,
    pub wait_us: u64,
    pub overhead_us: u64,
}

/// One measurable subtask of the standing plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    /// The subtask in one line (imperative).
    pub text: String,
    /// The measurable done criterion ("tests X pass", "curl returns 200").
    pub done_criteria: String,
    /// "pending" | "active" | "done" | "blocked".
    #[serde(default = "default_plan_status")]
    pub status: String,
}

impl PlanItem {
    pub fn is_done(&self) -> bool {
        self.status == "done"
    }
}

fn default_plan_status() -> String {
    "pending".to_string()
}

/// The newest plan of a log; no items when there is none.
pub fn newest_plan(events: &[SessionEvent]) -> &[PlanItem] {
    let plan = events.iter().rev().find_map(|event| match event {
        SessionEvent::Plan { items } => Some(items.as_slice()),
        _ => None,
    });
    plan.unwrap_or_default()
}

/// The run's phase (H2a). `Build` is the normal mode. `Plan` is an
/// engine-enforced read-only phase: every approval-gated tool is refused
/// (even under ApproveAll or an allow rule), ungated read-only tools still
/// run, the finish gate is skipped, and every turn carries the current plan
/// plus a phase line as a transient tail message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Build,
    Plan,
}

/// Reasoning effort (H7a): how hard the model should think on a turn.
/// `None` on a request means the provider default (no field is sent).
/// Providers map the five levels onto their own wire vocabulary (see each
/// provider module); `label()` is the canonical user-facing word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    /// The canonical word: `low`, `medium`, `high`, `xhigh` or `max`.
    pub const fn label(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl std::str::FromStr for Effort {
    /// The message names the five accepted values.
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Effort::Low),
            "medium" => Ok(Effort::Medium),
            "high" => Ok(Effort::High),
            "xhigh" => Ok(Effort::Xhigh),
            "max" => Ok(Effort::Max),
            _ => Err(format!(
                "unknown effort `{raw}` (use low, medium, high, xhigh or max)"
            )),
        }
    }
}

/// Named model roles (H7c): one optional model id per kind of work, so a
/// run can pin different work to different models. `None` = the role is
/// unset and the router decides as before. Precedence (see the engine):
/// a pin (`--provider`, a persona's forced model) > a role > the router.
/// Model ids resolve through the run's selector provider, the same way the
/// escalation and reviewer turns do; an unresolvable id falls back to the
/// router with a warning.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoles {
    /// Main-loop turns while the run phase is `plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Default model for `delegate` children without a persona model.
    /// `explore` is not affected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    /// Independent reviewer pass model. Setting it enables one review round
    /// when no explicit reviewer is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critic: Option<String>,
    /// Compaction summary model (instead of the cheap-tier route).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl ModelRoles {
    /// True when no role is set (the router decides everything).
    pub fn is_empty(&self) -> bool {
        self.plan.is_none()
            && self.subagent.is_none()
            && self.critic.is_none()
            && self.summary.is_none()
    }
}

/// Lifecycle state of one sub-agent (PROTOCOL_V2 section 4, H3d). Snake case
/// on the wire. `Running` is the default, so older rows without the field
/// read as running until their finish arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    #[default]
    Running,
    /// The child's approval ask is pending with the parent's approver.
    WaitingApproval,
    Done,
    Failed,
    /// Stopped by a user `KillAgent`. Sticky: a later finish keeps it.
    Killed,
}

/// The longest title a tool block shows; longer ones end in `...`.
pub const TOOL_TITLE_CHARS: usize = 80;

/// What a tool call acted on, read from its arguments: a bash command's
/// first line, a file path, a search pattern (with its path), an address,
/// a query or a sub-agent's task. `None` when no such argument is present.
pub fn tool_title(name: &str, args: &serde_json::Value) -> Option<String> {
    let field = |key: &str| {
        args.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let raw = match name {
        "grep" | "glob" => field("pattern").map(|pattern| match field("path") {
            Some(path) => format!("{pattern} in {path}"),
            None => pattern.to_string(),
        }),
        _ => [
            "command",
            "path",
            "file_path",
            "pattern",
            "url",
            "query",
            "task",
            "name",
        ]
        .into_iter()
        .find_map(field)
        .map(str::to_string),
    }?;
    let first = raw.lines().next().unwrap_or_default().trim();
    let more = raw.trim().lines().count() > 1;
    let cut = first.chars().count() > TOOL_TITLE_CHARS;
    let mut title: String = first.chars().take(TOOL_TITLE_CHARS).collect();
    if cut || more {
        title.push_str("...");
    }
    Some(title)
}

/// Tool-activity notification (Phase-1d T0, additive): fired around every
/// tool execution so UIs can render `● Bash …` lines live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolActivity {
    /// A tool call is about to execute. `call_id` is the model's tool-call
    /// id (`ToolCall.id`), `None` when the peer or provider supplied none;
    /// consumers pair a `Done` with its `Start` by `call_id` when present.
    /// `arguments` is what the model asked for, as it wrote it: it can hold a
    /// key, so it stays in this process (the wire has no field for it) and
    /// whoever shows it cleans it first. `None` from a peer.
    Start {
        name: String,
        call_id: Option<String>,
        arguments: Option<serde_json::Value>,
    },
    /// The tool finished; `bytes` is the (already reduced) result size.
    /// `call_id` mirrors the matching `Start` (see above). `output` is the
    /// result itself, for whoever has to tell of it together with the end:
    /// the log gets it a little later. Like `arguments` it can hold a key and
    /// stays in this process.
    Done {
        name: String,
        is_error: bool,
        bytes: usize,
        call_id: Option<String>,
        output: Option<String>,
    },
    /// A subagent began (Phase 5h): `label` is "agent · what it does".
    /// `agent` names the agent it runs (`general`, `explore`, a file's
    /// name), `parent_id` the subagent that started it (`None` for a child
    /// of the main run), `task` the first line of its task, capped.
    SubagentStarted {
        id: String,
        label: String,
        agent: Option<String>,
        parent_id: Option<String>,
        task: Option<String>,
    },
    /// Subagent heartbeat (Phase 5h): emitted after each child turn so UIs
    /// can render live per-agent progress rows.
    SubagentProgress {
        id: String,
        label: String,
        turns: u32,
        tokens: u64,
        last_tool: Option<String>,
        /// What `last_tool` acts on ([`tool_title`]): the command, the file.
        last_title: Option<String>,
        /// The child's own session, once it has one, so a client can open
        /// its transcript.
        session_id: Option<String>,
    },
    /// A subagent settled.
    SubagentFinished {
        id: String,
        label: String,
        tokens: u64,
        turns: u32,
        is_error: bool,
        /// The child's own session (see `SubagentProgress`).
        session_id: Option<String>,
    },
    /// A subagent's state changed (H3d): `WaitingApproval` while its ask is
    /// pending, `Running` once answered, `Killed` just before a user stop's
    /// finish. Row UI effect: the swarm row's state word updates in place.
    SubagentState {
        id: String,
        label: String,
        state: AgentState,
    },
    /// A BACKGROUND subagent settled (H3d): `ok` is false for a failure and
    /// for a kill. `brief` is the first 200 chars of its result. Drives the
    /// `AgentFinished` push and its `Notify`; a foreground child never sends it.
    BackgroundFinished {
        id: String,
        label: String,
        ok: bool,
        brief: String,
    },
    /// A background shell command started or settled (see
    /// [`BackgroundJob`]). Not a swarm-row or tool-strip change.
    Job { job: BackgroundJob },
    /// The run took the user's screen, through the MCP server named, or let go
    /// of it (`None`). UI effect: a warning in the status line while it has it.
    Screen { server: Option<String> },
}

/// How a background shell command stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobState {
    Running,
    /// It ended by itself; `code` is `None` when a signal ended it.
    Exited {
        code: Option<i32>,
    },
    /// The user, or the end of the session, stopped it.
    Stopped,
}

/// One shell command that runs beside the agent: started with `background`,
/// or moved there when it outlived its `timeout_ms`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJob {
    /// `bg1`, `bg2`, ... per session.
    pub id: String,
    pub command: String,
    pub started_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_unix: Option<u64>,
    /// The file on the server's machine that holds its output.
    pub log: String,
    pub state: JobState,
}

/// One answered question of a side conversation (`/btw`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideTurn {
    pub question: String,
    pub answer: String,
}

/// The agent name of a `/subtask`: it leads its row's label. It works beside
/// the session's run, so its frames say nothing about one.
pub const SUBTASK_AGENT: &str = "subtask";

/// The agent name of a `/review`; as [`SUBTASK_AGENT`].
pub const REVIEW_AGENT: &str = "review";

/// The agent name of a workflow's agents (`/workflow`); as [`SUBTASK_AGENT`].
pub const WORKFLOW_AGENT: &str = "workflow";

/// How the message starts that tells a conversation what became of a
/// `/subtask` or a `/review`; its first line names it, the answer follows.
pub const SUBTASK_NOTICE_PREFIXES: [&str; 2] = ["[subtask ", "[review "];

/// Whether a sub-agent's row label is one of the user's own (a `/subtask`, a
/// `/review`, a workflow's agent), which work without a run.
pub fn is_beside_run(label: &str) -> bool {
    let agent = label.split_whitespace().next().unwrap_or_default();
    [SUBTASK_AGENT, REVIEW_AGENT, WORKFLOW_AGENT].contains(&agent)
}

/// Ahead of a sub-agent's own task, after what its caller handed it to read.
pub const AGENT_TASK_HEADING: &str = "## Your task\n";

/// How the first message to a `/subtask` starts, after the conversation it is
/// a copy of. Its last paragraphs are what the user typed.
pub const SUBTASK_TASK_PREFIX: &str = "[subtask] ";

/// What a sub-agent was asked to do, out of the first message it got: without
/// the context its caller put ahead of it or the words a `/subtask` starts
/// with.
pub fn agent_task(text: &str) -> &str {
    if let Some((_, own)) = text.rsplit_once(AGENT_TASK_HEADING) {
        return own;
    }
    match text.strip_prefix(SUBTASK_TASK_PREFIX) {
        Some(rest) => rest.split_once("\n\n").map_or(rest, |(_, own)| own),
        None => text,
    }
}

/// What a request beside the conversation (`/btw`, `/recap`, `/handoff`, a
/// `/subtask`, a workflow) is logged as: `<what> (<model>)`. It is no part of
/// a turn.
pub const SIDE_USAGE: [&str; 6] = [
    "btw",
    "recap",
    "handoff",
    SUBTASK_AGENT,
    "/review",
    WORKFLOW_AGENT,
];

/// Whether a usage label is one of [`SIDE_USAGE`].
pub fn is_side_usage(label: &str) -> bool {
    label
        .split_once(" (")
        .is_some_and(|(what, _)| SIDE_USAGE.contains(&what))
}

/// How every message the harness writes about a background command starts.
/// Clients show such a message as a harness note, not as the user's words.
pub const JOB_NOTICE_PREFIX: &str = "[background command";

/// How the notes begin in which the harness shows the model its plan, the
/// phase and the MCP servers still starting. They stay in the conversation
/// where they were sent; clients leave them out, since they show the plan
/// itself.
pub const PLAN_NOTE_PREFIXES: [&str; 4] = [
    "Current plan:",
    "This session is in plan phase",
    "Phase: ",
    "(MCP servers still starting:",
];

/// Whether a user message is one of those notes.
pub fn is_plan_note(text: &str) -> bool {
    PLAN_NOTE_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// How a message or note of the review of a plan begins.
pub const PLAN_REVIEW_PREFIX: &str = "Plan review:";

/// The task that a yes to a plan starts. What the user adds follows it.
pub const APPROVED_PLAN_TASK: &str = "Execute the approved plan.";

/// How the task that `/retry` sends begins. Clients show it as a harness
/// note, not as the user's words.
pub const RETRY_PREFIX: &str = "[retry]";

/// An output style's name as `/style` takes it: lower case, spaces as dashes.
pub fn style_name(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

/// The opening tag of a skill inside an expanded `/skill-name` task. Clients
/// show the task up to it: the line the user typed (see [`typed_task`]).
pub const SKILL_BLOCK_OPEN: &str = "\n\n<skill name=\"";
/// What closes it; the expanded task ends here.
pub const SKILL_BLOCK_CLOSE: &str = "\n</skill>";

/// What `/plan <task>` puts under the task.
pub const PLAN_SUFFIX: &str = "(Plan first: produce a concrete, step-by-step plan with file references. Do NOT edit any files yet \u{2014} wait for approval.)";
/// How the note begins and ends that a goal put under each task until Teumi
/// 0.1.22. Sessions of then still have it.
pub const GOAL_NOTE_OPEN: &str = "\n\n(Goal for this run: ";
pub const GOAL_NOTE_CLOSE: &str = "with the exact line: GOAL COMPLETE)";

/// What a client shows of a task: the line the user typed, without what
/// `/plan`, a goal or an expanded `/skill-name` put under it. Any other task
/// is unchanged.
pub fn typed_task(text: &str) -> &str {
    let mut text = text;
    if text.ends_with(GOAL_NOTE_CLOSE) {
        text = text
            .rsplit_once(GOAL_NOTE_OPEN)
            .map_or(text, |(typed, _)| typed);
    }
    if let Some(typed) = text.strip_suffix(PLAN_SUFFIX) {
        text = typed.trim_end();
    }
    if !text.starts_with('/') || !text.trim_end().ends_with(SKILL_BLOCK_CLOSE) {
        return text;
    }
    text.split_once(SKILL_BLOCK_OPEN)
        .map_or(text, |(typed, _)| typed)
}

#[derive(Clone, Debug)]
pub struct RunSummary {
    pub session_id: SessionId,
    pub answer: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub usage: Usage,
    pub models_used: Vec<String>,
    /// Why the run ended, as in its last `TurnTrace`: `end_turn`, a limit
    /// (`max_turns`, `budget_exhausted`, `spend_cap`) or `stuck`.
    pub stop_label: &'static str,
    /// How the work toward the session's goal stands; `None` without a goal,
    /// and when a limit ended the run.
    pub goal: Option<goal::GoalEnd>,
}

impl RunSummary {
    /// The agent went round in circles, so the run stopped for the user
    /// (`stuck_check`). The answer says what it needs.
    pub fn stuck(&self) -> bool {
        self.stop_label == "stuck"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn progress_line_round_trips_and_older_lines_still_parse() {
        // The new line shape is pinned: `{"type":"progress","text":...}`.
        let line = serde_json::to_string(&SessionEvent::Progress {
            text: "team plan: 2 item(s)".into(),
        })
        .unwrap();
        assert_eq!(line, r#"{"type":"progress","text":"team plan: 2 item(s)"}"#);
        let back: SessionEvent = serde_json::from_str(&line).unwrap();
        assert!(matches!(back, SessionEvent::Progress { text } if text == "team plan: 2 item(s)"));
        // Lines written before the variant existed load unchanged.
        let old = [
            r#"{"type":"task","text":"make it"}"#,
            r#"{"type":"message","parent_id":null,"message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"handed_off","at":"2026-11-01T00:00:00Z","carrier_ref":"refs/x"}"#,
        ];
        for text in old {
            serde_json::from_str::<SessionEvent>(text)
                .unwrap_or_else(|e| panic!("old line {text}: {e}"));
        }
    }

    fn thinking_block(provider: &str, api: &str, index: u32) -> ProviderBlock {
        ProviderBlock {
            provider: provider.into(),
            api: api.into(),
            kind: "thinking".into(),
            index,
            payload: json!({"type": "thinking", "thinking": "t", "signature": "S/+=="}),
            account: None,
        }
    }

    #[test]
    fn replay_keeps_only_the_producing_provider_and_api_in_order() {
        let mut message = Message::assistant("done");
        message.provider_blocks = vec![
            thinking_block("anthropic", "messages", 2),
            thinking_block("chatgpt", "responses", 0),
            thinking_block("anthropic", "messages", 0),
            thinking_block("anthropic", "legacy", 1),
        ];
        let kept = replayable_blocks(&message, "anthropic", "messages");
        assert_eq!(kept.iter().map(|b| b.index).collect::<Vec<_>>(), vec![0, 2]);
        assert!(replayable_blocks(&message, "openai-compat", "chat").is_empty());
        assert_eq!(replayable_blocks(&message, "chatgpt", "responses").len(), 1);
    }

    #[test]
    fn provider_blocks_are_stored_but_absent_when_empty() {
        let plain = serde_json::to_string(&Message::assistant("hi")).unwrap();
        assert!(!plain.contains("provider_blocks"), "{plain}");
        let mut with = Message::assistant("hi");
        with.provider_blocks = vec![thinking_block("anthropic", "messages", 0)];
        let line = serde_json::to_string(&SessionEvent::Message {
            parent_id: None,
            message: with,
        })
        .unwrap();
        assert!(line.contains("\"provider_blocks\""), "{line}");
        assert!(line.contains("S/+=="), "signature bytes stored: {line}");
    }

    /// The Message shape as it was before H7b-2 (no provider_blocks field).
    #[derive(Deserialize)]
    struct OldMessage {
        role: Role,
        content: String,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        tool_call_id: Option<String>,
        #[serde(default)]
        attachments: Vec<Attachment>,
    }

    #[test]
    fn a_line_written_with_blocks_parses_in_a_build_without_the_field() {
        // Forward compatibility: an old binary reads a new line, ignoring the
        // unknown field, and loses only the blocks.
        let mut with = Message::assistant("answer");
        with.provider_blocks = vec![thinking_block("anthropic", "messages", 0)];
        let line = serde_json::to_string(&with).unwrap();
        let old: OldMessage = serde_json::from_str(&line).expect("old shape reads new line");
        assert_eq!(old.content, "answer");
        assert_eq!(old.role, Role::Assistant);
        assert!(old.tool_calls.is_empty() && old.tool_call_id.is_none());
        assert!(old.attachments.is_empty());
    }

    #[test]
    fn strip_removes_blocks_from_the_wire_form_only() {
        let mut with = Message::assistant("answer");
        with.provider_blocks = vec![thinking_block("anthropic", "messages", 0)];
        let stored = SessionEvent::Message {
            parent_id: None,
            message: with,
        };
        let mut wire = stored.clone();
        wire.strip_provider_blocks();
        let wire_line = serde_json::to_string(&wire).unwrap();
        assert!(!wire_line.contains("provider_blocks"), "{wire_line}");
        let stored_line = serde_json::to_string(&stored).unwrap();
        assert!(stored_line.contains("provider_blocks"), "{stored_line}");
    }

    /// A task's pictures are for the log and the model. A client does not get
    /// them, and a task without any is the line it always was.
    #[test]
    fn a_task_keeps_its_attachments_in_the_log_only() {
        let task = |attachments| SessionEvent::Task {
            text: "look".into(),
            attachments,
        };
        let stored = task(vec![Attachment::Image {
            media_type: "image/png".into(),
            data: "aGk=".into(),
        }]);
        let line = serde_json::to_string(&stored).unwrap();
        match serde_json::from_str(&line).unwrap() {
            SessionEvent::Task { attachments, .. } => assert_eq!(attachments.len(), 1),
            other => panic!("unexpected event: {other:?}"),
        }
        let old = r#"{"type":"task","text":"look"}"#;
        let mut wire = stored;
        wire.strip_provider_blocks();
        assert_eq!(serde_json::to_string(&wire).unwrap(), old);
        assert_eq!(serde_json::to_string(&task(vec![])).unwrap(), old);
        assert!(matches!(
            serde_json::from_str(old).unwrap(),
            SessionEvent::Task { attachments, .. } if attachments.is_empty()
        ));
    }

    #[test]
    fn an_old_format_line_loads_with_no_blocks() {
        let line = r#"{"role":"assistant","content":"hi","tool_calls":[]}"#;
        let message: Message = serde_json::from_str(line).unwrap();
        assert!(message.provider_blocks.is_empty());
        let old_line =
            r#"{"type":"message","parent_id":null,"message":{"role":"assistant","content":"hi"}}"#;
        match serde_json::from_str::<SessionEvent>(old_line).unwrap() {
            SessionEvent::Message { message, .. } => assert!(message.provider_blocks.is_empty()),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// The session log format is the wire/replay contract: an event must
    /// round-trip without change (serde defaults keep old logs loadable).
    #[test]
    fn session_event_round_trips() {
        let event = SessionEvent::Message {
            parent_id: None,
            message: Message::assistant("hi"),
        };
        let json = serde_json::to_string(&event).unwrap();
        let back: SessionEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }

    #[test]
    fn usage_totals() {
        assert_eq!(Usage::default().total(), 0);
        assert_eq!(
            Usage {
                input_tokens: 2,
                output_tokens: 3,
                cached_input_tokens: 5,
            }
            .total(),
            5
        );
    }

    #[test]
    fn usage_total_saturates_instead_of_overflowing() {
        let usage = Usage {
            input_tokens: u64::MAX,
            output_tokens: 10,
            cached_input_tokens: 0,
        };
        assert_eq!(usage.total(), u64::MAX);
        let normal = Usage {
            input_tokens: 3,
            output_tokens: 4,
            cached_input_tokens: 1,
        };
        assert_eq!(normal.total(), 7);
    }
}
