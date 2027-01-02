//! teumi-core — frozen contracts for the Teumi agent harness.
//!
//! This file is the single source of truth for cross-crate types and traits.
//! Worker agents implement *against* these contracts; they do not rewrite them.
//! See PLAN.md for architecture and LEDGER.md for the work ledger.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub mod agents;
pub mod auth;
pub mod b64;
pub mod bash_intercept;
pub mod bash_preflight;
pub mod bitmap_compact;
pub mod board;
pub mod budget;
pub mod builtin_skills;
pub mod changes;
pub mod compact;
pub mod context;
pub mod context_use;
mod corners;
pub mod credential_overlay;
pub mod delegation;
mod doubts;
pub mod engine;
pub mod first_read;
pub mod fsguard;
pub mod git_head;
pub mod goal;
pub mod handoff;
pub mod hooks;
pub mod instruction_guard;
pub mod instructions;
pub mod jobs;
pub mod judge;
pub mod known_keys;
pub mod leftover;
pub mod lessons;
pub mod line_diff;
pub mod live_output;
pub(crate) mod lockfile;
pub mod mcp_set;
pub mod memory;
pub mod mock_script;
pub mod moving;
pub mod other_agents;
pub mod output_styles;
pub mod parallel;
pub mod pause;
pub mod permissions;
mod plan_looks;
pub mod plan_review;
pub mod remembered;
pub mod review;
pub mod rewind;
pub mod rules;
pub mod sandbox;
pub mod screen;
pub mod secrets;
mod shell_class;
mod side;
pub use side::NOTHING_TO_HAND_OVER;
pub mod skills;
/// Speculative mid-stream execution subsystem (private to the crate; the
/// engine's run loop is the only client).
pub(crate) mod speculative;
mod stuck;
pub mod subagent;
pub mod team;
pub mod testing;
pub mod turn_changes;
pub mod workflow;
pub mod worktree;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config error: {0} — {1}")]
    Config(String, String),
    #[error("provider `{provider}` error: {message}")]
    Provider { provider: String, message: String },
    #[error("tool `{tool}` failed: {message}")]
    Tool { tool: String, message: String },
    #[error("budget exceeded: {0}")]
    Budget(String),
    #[error("session error: {0}")]
    Session(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

// ---------------------------------------------------------------------------
// Message / session data types
//
// The frozen data types (Role, Message, Attachment, ToolCall, StopReason,
// Usage, ToolSpec, ToolOutcome, SandboxPolicy, StreamDelta, SessionMeta,
// SessionEvent, ToolActivity, RunSummary) live in `teumi-types` (split out
// 2026-11-10 so wasm targets can share the view stack without the
// native-only engine); re-exported here so every `teumi_core::X` path
// keeps working.
// ---------------------------------------------------------------------------

pub use teumi_types::branch;
pub use teumi_types::brand;
pub use teumi_types::closing;
pub use teumi_types::folder;
pub use teumi_types::instances;
pub use teumi_types::{
    replayable_blocks, AgentState, Attachment, BackgroundJob, Effort, ForkOrigin, JobState,
    Message, ModelPick, ModelRoles, PlanItem, ProviderBlock, Role, RunSummary, SandboxPolicy,
    SessionEvent, SessionId, SessionMeta, StopReason, StreamDelta, ToolActivity, ToolCall,
    ToolOutcome, ToolSpec, ToolTiming, Usage,
};

/// Context handed to a tool execution.
#[derive(Clone, Debug)]
pub struct ToolCtx {
    pub working_dir: PathBuf,
    /// Sandbox policy the tool must honor for any subprocess it spawns
    /// (bash routes its shell through it; file tools don't spawn).
    pub sandbox: SandboxPolicy,
    /// Handle to the running engine (Phase 4): read-only subagent tools
    /// (`explore`) use it to spawn child agents. `None` in unit tests.
    pub engine: Option<Arc<Engine>>,
    /// The session the run executes in (2026-11-11): session-aware tools
    /// (`plan`) append events to the run's log. `None` in unit tests.
    pub session_id: Option<SessionId>,
}

impl ToolCtx {
    /// Unsandboxed context for a working dir (the common constructor).
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self {
            working_dir: working_dir.into(),
            sandbox: SandboxPolicy::Off,
            engine: None,
            session_id: None,
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Execute the tool. Errors mean "the tool could not run" (bug/misuse);
    /// expected failures (e.g. grep no matches) are `ToolOutcome::err`.
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome>;
    /// For a tool that sees or controls the user's screen: the program that
    /// does it. Such a call has rules of its own ([`screen`]).
    fn screen(&self) -> Option<Arc<dyn screen::ScreenServer>> {
        None
    }
    /// Files (relative to the working dir) this call will rewrite, for tools
    /// whose file set is only known by searching (`replace`). The engine
    /// records a pre-mutation checkpoint for each before the call runs.
    /// `None` (the default) means the engine derives the checkpoint from the
    /// call's `path` argument, as for `write` and `edit`.
    async fn checkpoint_paths(
        &self,
        _args: &serde_json::Value,
        _ctx: &ToolCtx,
    ) -> Option<Vec<String>> {
        None
    }
}

/// Files read this session (canonicalized paths), backing the hard
/// read-before-edit gate (Phase 13): `edit`/`write` refuse to touch an
/// existing file the run has not read first — blind edits are blocked.
/// With each file goes a print of what it held when the session last read or
/// wrote it, so `write` can tell that somebody else has changed it since.
/// Interior-mutable through `Arc` so every clone (and every `ToolCtx`
/// engine handle) shares one set.
#[derive(Clone, Default)]
pub struct ReadGate {
    read: std::sync::Arc<std::sync::Mutex<Prints>>,
}

/// The files each session has read, with their prints.
type Prints = HashMap<(Option<SessionId>, PathBuf), Option<u64>>;

/// The largest file whose content makes its print. A larger one is told by
/// its size and time; no tool shows one whole.
const PRINT_MAX_BYTES: u64 = 32 * 1024 * 1024;

impl ReadGate {
    fn key(session: Option<SessionId>, path: &std::path::Path) -> (Option<SessionId>, PathBuf) {
        // One that is gone keeps the name it had while it was there.
        let gone = || {
            let folder = std::fs::canonicalize(path.parent()?).ok()?;
            Some(folder.join(path.file_name()?))
        };
        let canonical = std::fs::canonicalize(path).ok().or_else(gone);
        (session, canonical.unwrap_or_else(|| path.to_path_buf()))
    }
    fn held(&self) -> std::sync::MutexGuard<'_, Prints> {
        self.read.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn print(content: &[u8]) -> u64 {
        use std::hash::Hasher as _;
        let mut hasher = std::hash::DefaultHasher::new();
        hasher.write(content);
        hasher.finish()
    }
    /// The print of a file as it is on the disk. `None` when it cannot be read.
    fn print_of(path: &std::path::Path) -> Option<u64> {
        use std::hash::{Hash as _, Hasher as _};
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        if meta.len() <= PRINT_MAX_BYTES {
            return Some(Self::print(&std::fs::read(path).ok()?));
        }
        let mut hasher = std::hash::DefaultHasher::new();
        (meta.len(), meta.modified().ok()).hash(&mut hasher);
        Some(hasher.finish())
    }
    /// Record a path as read by `session` (best-effort canonicalization).
    /// The ledger is per session: under `serve` and ACP one registry backs
    /// many sessions, and a read in one must not unlock a blind edit in
    /// another.
    pub fn mark_in(&self, session: Option<SessionId>, path: &std::path::Path) {
        let print = Self::print_of(path);
        self.held().insert(Self::key(session, path), print);
    }
    /// [`Self::mark_in`] for a caller that holds all of the file's content.
    pub fn saw_in(&self, session: Option<SessionId>, path: &std::path::Path, content: &[u8]) {
        let print = Some(Self::print(content));
        self.held().insert(Self::key(session, path), print);
    }
    /// `session` changed a part of the file. That tells it nothing of the
    /// rest: when it did not know what the file held `before`, or never read
    /// it, that stays so.
    pub fn changed_in(
        &self,
        session: Option<SessionId>,
        path: &std::path::Path,
        before: &[u8],
        after: &[u8],
    ) {
        if let Some(print) = self.held().get_mut(&Self::key(session, path)) {
            if *print == Some(Self::print(before)) {
                *print = Some(Self::print(after));
            }
        }
    }
    /// Has `session` read this exact file?
    pub fn seen_in(&self, session: Option<SessionId>, path: &std::path::Path) -> bool {
        self.held().contains_key(&Self::key(session, path))
    }
    /// Whether the file holds something else than when `session` last read or
    /// wrote it. Not for one it never read, nor when that cannot be told.
    pub fn stale_in(&self, session: Option<SessionId>, path: &std::path::Path) -> bool {
        let known = self.held().get(&Self::key(session, path)).copied();
        match known.flatten() {
            Some(known) => Self::print_of(path).is_some_and(|now| now != known),
            None => false,
        }
    }
    /// What tells whether another file holds what `path` held when `session`
    /// last read or wrote it: how to find one that was moved.
    pub fn held_by(
        &self,
        session: Option<SessionId>,
        path: &std::path::Path,
    ) -> Option<impl Fn(&std::path::Path) -> bool> {
        let known = self.held().get(&Self::key(session, path)).copied()??;
        Some(move |other: &std::path::Path| Self::print_of(other) == Some(known))
    }
    /// [`Self::mark_in`] for the session-less context.
    pub fn mark(&self, path: &std::path::Path) {
        self.mark_in(None, path);
    }
    /// [`Self::seen_in`] for the session-less context.
    pub fn seen(&self, path: &std::path::Path) -> bool {
        self.seen_in(None, path)
    }
    pub fn len(&self) -> usize {
        self.held().len()
    }
    pub fn is_empty(&self) -> bool {
        self.held().is_empty()
    }
}

/// Process-wide interrupt hooks: cleanup that must run when the user
/// interrupts a run (for example aborting detached background delegates).
/// Lower crates register here so UI crates that do not depend on them can
/// still trigger the cleanup.
pub mod interrupt {
    use std::sync::Mutex;

    static HOOKS: Mutex<Vec<fn() -> usize>> = Mutex::new(Vec::new());

    /// Register `hook` (idempotent per function). It returns how many
    /// things it stopped.
    pub fn on_interrupt(hook: fn() -> usize) {
        let mut hooks = HOOKS.lock().unwrap_or_else(|e| e.into_inner());
        if !hooks.iter().any(|h| std::ptr::fn_addr_eq(*h, hook)) {
            hooks.push(hook);
        }
    }

    /// Run every registered hook; returns the total they report.
    pub fn fire() -> usize {
        let hooks: Vec<fn() -> usize> = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        hooks.iter().map(|hook| hook()).sum()
    }
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    /// Shared per-session read ledger (see [`ReadGate`]).
    pub read_gate: ReadGate,
    /// Tools hidden from the system prompt and surfaced on demand via
    /// `tool_search` (Phase 13 dynamic discovery): registered and callable
    /// as usual, just not paid for on every turn.
    on_demand: std::collections::HashSet<String>,
    /// The MCP servers, whose tools join while the process works. They are
    /// all on-demand, and a registered tool of the same name wins.
    mcp: Arc<mcp_set::McpSet>,
    /// The MCP tools this registry may use, by name or by server
    /// ([`other_agents::lists_tool`]); `None` = all.
    mcp_only: Option<Arc<[String]>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let spec = tool.spec();
        self.tools.insert(spec.name.clone(), tool);
    }
    /// Mark a tool on-demand: hidden from the prompt, discoverable through
    /// `tool_search`. Unknown names are ignored (registration order races).
    pub fn mark_on_demand(&mut self, name: &str) {
        self.on_demand.insert(name.to_string());
    }
    /// Use the tools of these MCP servers too, those that join later included.
    pub fn set_mcp(&mut self, mcp: Arc<mcp_set::McpSet>) {
        self.mcp = mcp;
        self.mcp_only = None;
    }
    /// Use the MCP tools `parent` may use, narrowed to the names in `only`.
    pub fn share_mcp(&mut self, parent: &Self, only: Option<&[String]>) {
        self.mcp = Arc::clone(&parent.mcp);
        self.mcp_only = match (only, &parent.mcp_only) {
            (None, theirs) => theirs.clone(),
            (Some(only), None) => Some(only.into()),
            (Some(only), Some(theirs)) => {
                let both = only
                    .iter()
                    .filter(|name| other_agents::lists_tool(theirs, name));
                Some(both.cloned().collect())
            }
        };
    }
    /// Whether `name` is the tool of an MCP server.
    pub fn is_mcp(&self, name: &str) -> bool {
        self.may_use_mcp(name) && self.mcp.tool(name).is_some()
    }
    /// The MCP servers whose tools this registry has.
    pub fn mcp(&self) -> &Arc<mcp_set::McpSet> {
        &self.mcp
    }
    /// The MCP servers still starting that may bring this registry a tool.
    pub fn starting_mcp(&self) -> Vec<String> {
        let mut starting = self.mcp.starting();
        if let Some(only) = &self.mcp_only {
            starting.retain(|server| other_agents::lists_server(only, server));
        }
        starting
    }
    /// Those, and the ones that did not start and are being tried again.
    pub fn awaited_mcp(&self) -> Vec<String> {
        let mut awaited = self.starting_mcp();
        let servers = self.mcp.servers().into_iter().map(|server| server.name);
        awaited.extend(servers.filter(|name| {
            let only = self.mcp_only.as_ref();
            self.mcp.is_tried_again(name)
                && only.is_none_or(|only| other_agents::lists_server(only, name))
        }));
        awaited
    }
    fn may_use_mcp(&self, name: &str) -> bool {
        !self.tools.contains_key(name)
            && self
                .mcp_only
                .as_ref()
                .is_none_or(|only| other_agents::lists_tool(only, name))
    }
    /// The specs of the MCP tools here now.
    fn mcp_specs(&self) -> impl Iterator<Item = ToolSpec> + '_ {
        let tools = self.mcp.tools().into_iter().map(|tool| tool.spec());
        tools.filter(|spec| self.may_use_mcp(&spec.name))
    }
    /// Whether `name` is on-demand.
    pub fn is_on_demand(&self, name: &str) -> bool {
        self.on_demand.contains(name) || self.is_mcp(name)
    }
    /// Specs for the SYSTEM PROMPT: everything except on-demand tools.
    pub fn specs_prompt(&self) -> Vec<ToolSpec> {
        // On-demand tools ride the wire schema as STUBS: declared (so
        // structured tool-calling providers accept calls to them) at
        // ~10 tokens each, with the full schema discoverable via
        // `tool_search`. Dropping them entirely would make them
        // uncallable on strict providers; full schemas would pay their
        // cost on every request.
        let stub = |spec: ToolSpec| ToolSpec {
            description: "on-demand tool — call tool_search for its full schema and usage".into(),
            parameters: serde_json::json!({"type": "object"}),
            ..spec
        };
        let own = self.tools.values().map(|t| {
            let spec = t.spec();
            if self.on_demand.contains(&spec.name) {
                stub(spec)
            } else {
                spec
            }
        });
        let mut v: Vec<_> = own.chain(self.mcp_specs().map(stub)).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let own = self.tools.get(name).cloned();
        own.or_else(|| {
            self.may_use_mcp(name)
                .then(|| self.mcp.tool(name))
                .flatten()
        })
    }
    /// [`Self::get`], after a wait for the tool's MCP server when that one is
    /// still starting.
    pub async fn get_when_ready(&self, name: &str) -> Option<Arc<dyn Tool>> {
        match self.get(name) {
            None if self.may_use_mcp(name) => self.mcp.tool_when_ready(name).await,
            found => found,
        }
    }
    pub fn specs(&self) -> Vec<ToolSpec> {
        let own = self.tools.values().map(|t| t.spec());
        let mut v: Vec<_> = own.chain(self.mcp_specs()).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

// ---------------------------------------------------------------------------
// Provider types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct TurnRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    /// Reasoning effort (H7a). `None` = the provider default; every
    /// provider omits its effort field entirely in that case, so the request
    /// bytes match a build without the setting.
    pub effort: Option<Effort>,
    /// Ask the provider for a readable reasoning summary (default `false`).
    /// Only a provider that supports it acts on this (Anthropic, for the
    /// models in its supported table); every other provider ignores it.
    /// Display visibility only: it does not change billing or behaviour, and
    /// a model gets its own reasoning back without it too, where its
    /// provider asks for that.
    pub reasoning_summary: bool,
    /// How many trailing `messages` exist only in this request (a side
    /// question): the next turn will not repeat them. A
    /// provider with a prompt cache puts its conversation breakpoint just
    /// before them, so the next turn can read the conversation from cache.
    /// `0` = every message is part of the conversation.
    pub uncached_tail: usize,
    /// Where in a run this is: only the scripted test model
    /// ([`mock_script`]) reads it, and it is never sent. `None` for a request
    /// beside the turns of a run, such as a summary.
    pub place: Option<RunPlace>,
}

/// What the user (or the lead, for a sub-agent) asked for in a run, and how
/// many turns the model has had since.
#[derive(Clone, Debug)]
pub struct RunPlace {
    pub prompt: std::sync::Arc<str>,
    pub turns: u32,
    /// The harness has sent the model on since, with what a reviewer found
    /// or because its goal is not met: that message, and the turns after it.
    pub sent_on: Option<(std::sync::Arc<str>, u32)>,
}

#[derive(Clone, Debug)]
pub struct TurnResponse {
    /// Concatenated assistant text for this turn ("" if only tool calls).
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Provider-native blocks to keep with the assistant message (H7b-2).
    /// Empty for providers that keep nothing.
    pub provider_blocks: Vec<ProviderBlock>,
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// Stable identifier, e.g. "anthropic", "openai-compat", "mock".
    fn id(&self) -> &str;
    /// One model turn. Non-streaming for MVP; streaming is a later crate feature.
    /// Requests are shared by Arc: retries and escalation re-send the
    /// same turn without re-cloning the transcript (the request is
    /// immutable once built).
    async fn turn(&self, req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse>;
    /// Streaming variant (Phase-1b S1 lift, additive): sends `StreamDelta`s
    /// on `tx` while the turn runs and still returns the complete
    /// `TurnResponse`. Default: run [`Self::turn`] and emit one `Text` delta
    /// (mock providers and any provider without an SSE implementation get
    /// streaming-shaped behavior for free). It does not ask again when the
    /// stream dies: the retry layer around it does, and says so to `tx`.
    async fn turn_streaming(
        &self,
        req: std::sync::Arc<TurnRequest>,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        let _ = &tx;
        let response = self.turn(req).await?;
        let _ = tx.send(StreamDelta::Text(response.text.clone()));
        Ok(response)
    }
}

// ---------------------------------------------------------------------------
// Session store types
// ---------------------------------------------------------------------------

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create_session(&self, title: &str) -> Result<SessionMeta>;
    /// The session `id`, which a client named before it had anything to keep:
    /// made when it is not there, an error when it has a conversation.
    /// Required, so a wrapping store cannot forget to forward it.
    async fn create_session_as(&self, id: SessionId, title: &str) -> Result<SessionMeta>;
    async fn append(&self, id: SessionId, event: &SessionEvent) -> Result<()>;
    /// Full event log for a session.
    async fn load(&self, id: SessionId) -> Result<Vec<SessionEvent>>;
    async fn list(&self) -> Result<Vec<SessionMeta>>;
    /// Remove a session entirely (Phase 6a: vacuum/restart support).
    /// Returns whether it existed. Default: unsupported.
    async fn delete(&self, id: SessionId) -> Result<bool> {
        let _ = id;
        Ok(false)
    }
    /// Fork a session: copy the full event log under a fresh id and return
    /// it (Phase 14 /fork — branch a conversation). The source is untouched;
    /// both branches then evolve independently. Default: event-by-event
    /// copy through `load` + `append`, which every store already supports.
    async fn fork(&self, from: SessionId) -> Result<SessionId> {
        self.fork_at(from, None).await
    }
    /// Fork a session at user turn `turn` (1-based; `None` = the tip): the
    /// copy keeps the log up to the start of turn `turn + 1` (see
    /// [`rewind::fork_cut`]). Stores that keep lineage (`ForkOrigin`) must
    /// override this; the default copies events only and records no parent.
    async fn fork_at(&self, from: SessionId, turn: Option<u32>) -> Result<SessionId> {
        let events = self.load(from).await?;
        let (cut, _) = rewind::fork_cut(&events, turn)
            .map_err(|e| Error::Session(format!("fork of {from}: {e}")))?;
        let new = SessionId::new_v4();
        for event in &events[..cut] {
            self.append(new, event).await?;
        }
        Ok(new)
    }
    /// Change what the user set about a session: its title and whether it is
    /// pinned (`None` keeps the current value). Its last-update time stays,
    /// so a rename does not reorder the list. Required, so a wrapping store
    /// cannot forget to forward it.
    async fn update_meta(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> Result<SessionMeta>;
    /// Record that `id` is the session of a sub-agent of `lead`. Required, for
    /// the same reason.
    async fn set_agent_of(&self, id: SessionId, lead: SessionId) -> Result<()>;
    /// A run by hand begins in `id`: when it is a sub-agent's session, it is a
    /// chat of the user's from now on (`SessionMeta::taken_over`). Required,
    /// for the same reason; the store of a sub-agent itself does nothing.
    async fn take_over(&self, id: SessionId) -> Result<()>;
    /// Append many events under ONE meta write (fork of a large session:
    /// per-event appends meant O(n) tiny meta rewrites - cycle-2 audit
    /// H5). Default: loop [`Self::append`].
    async fn append_batch(&self, id: SessionId, events: &[SessionEvent]) -> Result<()> {
        for event in events {
            self.append(id, event).await?;
        }
        Ok(())
    }
    /// Load events while HOLDING the store's per-session append lock,
    /// returning the guard. `teumi serve`'s attach needs "no append can
    /// interleave between reading the disk and reading the seq
    /// watermark" - under this guard the watermark read is exact.
    /// Default: plain `load` under an unlocked guard (stores whose loads
    /// are inherently serialized against appends need nothing more).
    async fn load_snapshot_locked(
        &self,
        id: SessionId,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, Vec<SessionEvent>)> {
        let guard = Arc::new(tokio::sync::Mutex::new(())).lock_owned().await;
        let events = self.load(id).await?;
        Ok((guard, events))
    }
    /// The stricter approval mode saved with a session (`ask` or `deny`),
    /// if any. Whoever opens the session again starts it no looser than
    /// this. Default: nothing saved.
    fn saved_approval_mode(&self, id: SessionId) -> Option<ApprovalMode> {
        let _ = id;
        None
    }
    /// Save the approval mode chosen for a session. Yolo clears the saved
    /// value: a saved mode can only make a later run ask more, never less.
    /// Default: not kept.
    fn save_approval_mode(&self, id: SessionId, mode: ApprovalMode) -> Result<()> {
        let _ = (id, mode);
        Ok(())
    }
    /// The model picked for a session (`/model`), if any: whoever opens the
    /// session again goes on with it. Default: nothing saved.
    fn saved_model_pick(&self, id: SessionId) -> Option<teumi_types::ModelPick> {
        let _ = id;
        None
    }
    /// Save the model picked for a session; `None` clears it. Default: not
    /// kept.
    fn save_model_pick(&self, id: SessionId, pick: Option<teumi_types::ModelPick>) -> Result<()> {
        let _ = (id, pick);
        Ok(())
    }
    /// What the session works toward (`/goal`), if anything. Default: nothing.
    fn saved_goal(&self, id: SessionId) -> Option<String> {
        let _ = id;
        None
    }
    /// Save the goal of a session; `None` takes it off. Default: not kept.
    fn save_goal(&self, id: SessionId, goal: Option<String>) -> Result<()> {
        let _ = (id, goal);
        Ok(())
    }
    /// Whether the session only plans. Default: nothing saved.
    fn saved_plan_state(&self, id: SessionId) -> teumi_types::PlanState {
        let _ = id;
        Default::default()
    }
    /// Save it, in place of what was there. Default: not kept.
    fn save_plan_state(&self, id: SessionId, plan_state: teumi_types::PlanState) -> Result<()> {
        let _ = (id, plan_state);
        Ok(())
    }
    /// The folder the session works in. Default: nothing saved.
    fn saved_folder(&self, id: SessionId) -> Option<teumi_types::folder::SessionFolder> {
        let _ = id;
        None
    }
    /// Save it, in place of what was there. Default: not kept.
    fn save_folder(&self, id: SessionId, folder: teumi_types::folder::SessionFolder) -> Result<()> {
        let _ = (id, folder);
        Ok(())
    }
    /// The messages that wait in a session, oldest first: queued ones, and
    /// ones sent into a turn that has not taken them yet. Default: none.
    fn saved_waiting(&self, id: SessionId) -> Vec<String> {
        let _ = id;
        Vec::new()
    }
    /// Save them, in place of the ones before. Default: not kept.
    fn save_waiting(&self, id: SessionId, messages: &[String]) -> Result<()> {
        let _ = (id, messages);
        Ok(())
    }
    /// Keeps `texts` (file name, content) in a folder beside the session, for
    /// the model to read, and says where. Default: not kept.
    fn keep_texts(
        &self,
        id: SessionId,
        texts: &[(String, String)],
    ) -> Result<Option<std::path::PathBuf>> {
        let _ = (id, texts);
        Ok(None)
    }
    /// Number of parsed events in a session, cheaply. Default: a full
    /// `load` (correct everywhere). Stores with an on-disk log override
    /// this when callers ask repeatedly — the engine's checkpoint path
    /// asks once per mutating tool call, and a full parse there taxes
    /// every write-heavy turn (2026-11-12 audit perf fix).
    async fn event_count(&self, id: SessionId) -> Result<u64> {
        Ok(self.load(id).await?.len() as u64)
    }
}

// ---------------------------------------------------------------------------
// Model selection (routing)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActionKind {
    Chat,
    Search,
    Summarize,
    Plan,
    Edit,
}

#[derive(Clone, Debug)]
pub struct SelectRequest {
    pub task: String,
    pub action: ActionKind,
    /// Estimated context size for the coming turn.
    pub context_tokens: u64,
    /// Remaining USD budget for the run (Phase-3a R0, additive): set when a
    /// spend cap is configured; selectors may downgrade to stay inside it.
    pub budget_remaining_usd: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct ModelChoice {
    pub model: String,
    pub provider: String,
    /// Human-readable rationale; always populated (routing is auditable).
    pub reason: String,
    /// Whether the selector trusts this decision (Phase-3b M0, additive):
    /// `false` marks ambiguous calls that an async decision model (LLM
    /// judge, Kev/Jev) may second-guess. Default intent: `true`.
    pub confident: bool,
    /// The chosen model's context window (Phase 5i, additive): selectors
    /// fill it from the catalog so the engine can compact against the
    /// MODEL's window, not just the global cap. `None` = unknown.
    pub context_window: Option<u64>,
}

/// Synchronous, allocation-light, no I/O, <1ms. This is the seam where the
/// embedder router (Phase 3) and the Jev adapter plug in.
pub trait ModelSelector: Send + Sync {
    fn select(&self, req: &SelectRequest) -> ModelChoice;

    /// The model for one step of a message in the main loop. `req.task` is
    /// what the user asked and `req.action` what the step before it did. A
    /// selector that reads the message overrides this, so that all steps of a
    /// message run on one model: whoever reads the code also changes it, and
    /// the prompt cache holds. Default: [`Self::select`].
    fn select_step(&self, req: &SelectRequest) -> ModelChoice {
        self.select(req)
    }

    /// True when every selection is an explicit pin (`--model`, `--provider`,
    /// a `/model` pick or a persona's forced model). Configured
    /// [`ModelRoles`] yield to a pin (H7c precedence: pin > role > router).
    /// Default `false`.
    fn pinned(&self) -> bool {
        false
    }

    /// The one `(model, provider)` every selection names, when there is one.
    /// `None` = the model is chosen turn by turn, so no single name can be
    /// shown for the next turn (see [`Engine::next_model`]).
    fn fixed(&self) -> Option<(String, String)> {
        None
    }
}

/// A [`ModelSelector`] pinned to one model and provider by the user (a
/// `/model` switch or a saved default). `reason` is shown with the routed
/// model, so it says why this model runs, in the user's words.
#[derive(Clone, Debug)]
pub struct PinnedSelector {
    pub model: String,
    pub provider: String,
    pub reason: String,
}

/// The reason a `/model` switch pins its model with.
pub const PINNED_BY_MODEL_REASON: &str = "pinned by /model";
/// The reason a saved default model pins it with.
pub const PINNED_DEFAULT_REASON: &str = "saved default";

impl PinnedSelector {
    /// Pin every selection to `model` served by `provider`, shown with
    /// `reason`.
    pub fn new(
        model: impl Into<String>,
        provider: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            provider: provider.into(),
            reason: reason.into(),
        }
    }
}

impl ModelSelector for PinnedSelector {
    /// A `/model` pick is a pin. A saved default is only the default: the
    /// `[roles]` table, set beside it, still names other models for its work.
    fn pinned(&self) -> bool {
        self.reason != PINNED_DEFAULT_REASON
    }

    fn fixed(&self) -> Option<(String, String)> {
        Some((self.model.clone(), self.provider.clone()))
    }

    fn select(&self, _req: &SelectRequest) -> ModelChoice {
        ModelChoice {
            model: self.model.clone(),
            provider: self.provider.clone(),
            reason: self.reason.clone(),
            confident: true,
            context_window: None,
        }
    }
}

/// Verdict of an async decision model (Phase-3b M0): which tier should take
/// the task. Router-not-judge — it classifies complexity, never quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteVerdict {
    /// Mechanical work: search, read, list, summarize, look up.
    Mechanical,
    /// Judgment work: implement, fix, refactor, plan, design.
    Judgment,
}

/// When an async decision model is consulted (Phase-3b M0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeMode {
    /// Only when the sync selector marks its choice unconfident.
    #[default]
    Ambiguous,
    /// Every decision (decision models are ~100-500ms; still far cheaper
    /// than a wrong strong-tier call).
    Always,
}

/// A named agent persona (Phase 5c A2): reusable delegate configuration.
/// The CLI resolves `provider` from the model catalog at parse time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaSpec {
    /// One line on when to use this agent. Listed to the model next to the
    /// name so it can pick one for `delegate` (additive, optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    /// Tools the child may use at all (a registry filter, not an approval
    /// grant). `None` = every parent tool. Agent files set this from `tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Default token budget when the `delegate` call names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u64>,
    /// Role instructions appended to the child's normal system prompt (an
    /// agent file's body). Unlike `system`, the tool list and memory stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Where the definition came from (`built-in`, `.teumi/agents`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Agents this one may start in turn (nesting). Empty = none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spawns: Vec<String>,
    /// Model turns the child may take per call. `None` =
    /// [`agents::DEFAULT_SUBAGENT_MAX_TURNS`]; capped at
    /// [`agents::MAX_SUBAGENT_MAX_TURNS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// The lead's conversation so far goes with every task handed to this
    /// agent (pair mode's partner), not only the task text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_context: Option<bool>,
    /// One session per lead session: each hand-off continues the agent's
    /// earlier work instead of starting fresh (pair mode's partner).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent: Option<bool>,
}

/// Async decision-model seam (Phase-3b M0): consulted by the engine AFTER
/// the sync selector. Implementations: an LLM judge over any
/// OpenAI-compatible provider, and the Kev/Jev SystemOne client — both in
/// `teumi-providers`. Return `None` to keep the sync choice (parse
/// failure, low confidence, transport error).
#[async_trait]
pub trait AsyncRouter: Send + Sync {
    async fn route(&self, task: &str, action: ActionKind) -> Option<RouteVerdict>;
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Autocompaction policy (PLAN.md §4.10, LEDGER X0/X1). Additive amendment:
/// new struct plus a new `EngineConfig` field that defaults to these values.
///
/// When `enabled`, the engine may compact the transcript before a turn (never
/// the first): once the estimated context exceeds
/// `threshold_frac × max_input_tokens` and at least `min_interval_turns`
/// turns have passed since the last compaction, the older transcript is
/// summarized by a routed cheap-model call (`ActionKind::Summarize`), capped
/// at `summary_max_bytes`, while the `tail_messages` most recent transcript
/// items stay verbatim. Compact once, not continuously.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionPolicy {
    pub enabled: bool,
    /// Compaction trigger: estimated context > this fraction of
    /// `max_input_tokens`.
    pub threshold_frac: f64,
    /// Minimum main turns between compactions.
    pub min_interval_turns: u32,
    /// Recent transcript items kept verbatim after a compaction.
    pub tail_messages: usize,
    /// Hard byte cap on the stored summary (char-boundary truncation).
    pub summary_max_bytes: usize,
    /// Attach the pruned transcript as a pixel-font bitmap image alongside
    /// the summary (bitmap compaction, `bitmap_compact.rs`): vision-capable
    /// models read the full older conversation back from one image instead
    /// of a lossy re-summary. Kill-switch for configs that want summary
    /// text only; serde default keeps pre-field configs loading as `true`.
    #[serde(default = "default_bitmap_compaction")]
    pub bitmap_compaction: bool,
}

/// Serde default for [`CompactionPolicy::bitmap_compaction`] — on by design
/// (the bitmap is additive; the text summary is always kept either way).
fn default_bitmap_compaction() -> bool {
    true
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_frac: 0.8,
            min_interval_turns: 4,
            tail_messages: 6,
            summary_max_bytes: 8192,
            bitmap_compaction: true,
        }
    }
}

/// Tool-approval posture (Phase-1b, LEDGER A1). Gates the *mutating* tool
/// class (`bash`, `write`, `edit`) before execution; read-only tools
/// (`read`, `glob`, `grep`, `remember`) are never gated.
///
/// [`ApprovalMode::Ask`] with no approver attached (a scripted run) behaves
/// as Deny-with-message: there is no one to ask, so the tool is blocked with
/// an actionable hint naming `--approve-all`, and the model adapts.
///
/// The type's default is `Ask`, the safe value for code that embeds the
/// engine. The `teumi` binary picks its own default (`ApproveAll`, "yolo")
/// for sessions started on the user's machine; see
/// [`ApprovalPolicy::mode_defaulted`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Mutating tools are always blocked (the model sees the block and can
    /// adapt, e.g. propose read-only work).
    Deny,
    /// Ask the approver before each mutating tool; with none attached,
    /// block with an actionable "how to allow" message.
    #[default]
    Ask,
    /// Mutating tools execute without prompting.
    ApproveAll,
}

impl ApprovalMode {
    /// The word users type and read (`ask` / `yolo` / `deny`).
    pub fn word(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Ask => "ask",
            Self::ApproveAll => "yolo",
        }
    }

    /// The mode a word names. `approve_all` is the serde name of yolo.
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "deny" => Some(Self::Deny),
            "ask" => Some(Self::Ask),
            "yolo" | "approve_all" | "approve-all" => Some(Self::ApproveAll),
            _ => None,
        }
    }

    /// The stricter of two modes: deny, then ask, then yolo.
    pub fn stricter(self, other: Self) -> Self {
        let rank = |mode| match mode {
            Self::Deny => 0,
            Self::Ask => 1,
            Self::ApproveAll => 2,
        };
        if rank(other) < rank(self) {
            other
        } else {
            self
        }
    }
}

/// A switch the owner of an engine shares with its runs: while it is on,
/// yolo behaves as Ask, in a run that is already going too. `teumi serve`
/// turns it on when somebody who is not at this machine starts to act in a
/// session whose yolo mode nobody chose (see
/// [`ApprovalPolicy::mode_defaulted`]).
#[derive(Clone, Debug, Default)]
pub struct ApprovalHold(Arc<std::sync::atomic::AtomicBool>);

impl ApprovalHold {
    pub fn is_on(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Sets the switch; returns the value it had.
    pub fn set(&self, on: bool) -> bool {
        self.0.swap(on, std::sync::atomic::Ordering::SeqCst)
    }
}

/// What the owner of an engine changes in a session whose run may be going on:
/// the run and its sub-agents see it from their next step on. What was not
/// changed is as the config says. `teumi acp` and the server give each session
/// its own; for every other engine nothing is ever set here.
#[derive(Clone, Debug, Default)]
pub struct LiveSettings(Arc<std::sync::Mutex<Changed>>);

#[derive(Clone, Debug, Default)]
struct Changed {
    mode: Option<(ApprovalMode, Phase)>,
    effort: Option<Option<Effort>>,
    model: Option<PinnedSelector>,
}

impl LiveSettings {
    fn changed(&self) -> std::sync::MutexGuard<'_, Changed> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: ApprovalMode, phase: Phase) {
        self.changed().mode = Some((mode, phase));
    }

    /// `None` is the provider's own default.
    pub fn set_effort(&self, effort: Option<Effort>) {
        self.changed().effort = Some(effort);
    }

    /// The model every turn takes from now on; `None` goes back to the
    /// engine's own choice.
    pub fn set_model(&self, model: Option<PinnedSelector>) {
        self.changed().model = model;
    }

    pub fn mode(&self) -> Option<(ApprovalMode, Phase)> {
        self.changed().mode
    }

    pub fn effort(&self) -> Option<Option<Effort>> {
        self.changed().effort
    }

    pub fn model(&self) -> Option<PinnedSelector> {
        self.changed().model.clone()
    }
}

/// The engine's own selector until a model is set in [`LiveSettings`].
pub struct LiveSelector {
    pub base: Arc<dyn ModelSelector>,
    pub live: LiveSettings,
}

impl ModelSelector for LiveSelector {
    fn select(&self, req: &SelectRequest) -> ModelChoice {
        match self.live.model() {
            Some(picked) => picked.select(req),
            None => self.base.select(req),
        }
    }

    fn select_step(&self, req: &SelectRequest) -> ModelChoice {
        match self.live.model() {
            Some(picked) => picked.select(req),
            None => self.base.select_step(req),
        }
    }

    fn pinned(&self) -> bool {
        match self.live.model() {
            Some(picked) => picked.pinned(),
            None => self.base.pinned(),
        }
    }

    fn fixed(&self) -> Option<(String, String)> {
        match self.live.model() {
            Some(picked) => picked.fixed(),
            None => self.base.fixed(),
        }
    }
}

/// One approval question: the pending call plus WHO is asking. `agent` is
/// `None` for the top-level run and `Some(label)` for a delegated child (the
/// same label the swarm rows use, e.g. `delegate` or `persona`). Clients show
/// it so a child's ask is never mistaken for the parent's own call.
#[derive(Debug, Clone, Copy)]
pub struct ApprovalAsk<'a> {
    pub call: &'a ToolCall,
    pub agent: Option<&'a str>,
    /// Set when the call would change a file that steers the agent
    /// (`EngineConfig::ask_for_instructions`). Only a person may answer such a
    /// question, each time, whatever was allowed before.
    pub instructions: Option<&'a instructions::ProposedWrite>,
}

/// Why an interactive approver said no. The approver's signature returns a
/// bare `bool`, so the reason travels on the calling thread: the approver
/// notes it just before returning, the engine takes it right after (both run
/// synchronously on the same thread, so there is no cross-call race).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDenial {
    /// The user (or an interrupt) answered deny.
    Denied,
    /// Nobody answered before the approval deadline.
    TimedOut,
    /// Nobody was asked: the change cannot be shown.
    NotShown,
}

thread_local! {
    static APPROVAL_DENIAL: std::cell::Cell<Option<ApprovalDenial>> =
        const { std::cell::Cell::new(None) };
}

/// Record why the approver on this thread is about to return `false`.
pub fn note_approval_denial(reason: ApprovalDenial) {
    APPROVAL_DENIAL.with(|cell| cell.set(Some(reason)));
}

/// Take (and clear) the reason noted by the approver that just returned.
pub fn take_approval_denial() -> Option<ApprovalDenial> {
    APPROVAL_DENIAL.with(std::cell::Cell::take)
}

/// Interactive approver for Ask-mode mutating tools (Phase-1c I2): given the
/// pending ask, return `true` to execute it. The CLI wires a `/dev/tty`
/// y/N/a prompt; `None` keeps the block-and-explain behavior.
pub type Approver = dyn Fn(&ApprovalAsk<'_>) -> bool + Send + Sync;

/// H3c: identifies one live top-level run of one session. A token is taken
/// while the spawning run is executing; its child's asks are forwarded to the
/// parent approver only while that same run is still live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunToken {
    session: SessionId,
    run: u64,
}

impl RunToken {
    /// The session this run belongs to (H3d: sub-agents register under it).
    pub fn session(&self) -> SessionId {
        self.session
    }
}

/// H3c: the registry of live top-level runs. It is process-wide rather than
/// held on `EngineConfig`: the server clones one template config into every
/// session, so an engine-held handle would be shared across sessions. Runs
/// are keyed by session and numbered from a process-unique counter, so runs
/// of different sessions never match each other and a finished run's number
/// is never reused.
pub struct RunScope {
    next: std::sync::atomic::AtomicU64,
    active: std::sync::Mutex<std::collections::BTreeMap<SessionId, u64>>,
}

static RUN_SCOPE: RunScope = RunScope {
    next: std::sync::atomic::AtomicU64::new(1),
    active: std::sync::Mutex::new(std::collections::BTreeMap::new()),
};

/// The process-wide run registry (see [`RunScope`]).
pub fn run_scope() -> &'static RunScope {
    &RUN_SCOPE
}

impl RunScope {
    fn live(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<SessionId, u64>> {
        self.active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Mark a run of `session` live until the returned guard drops. The run
    /// loop holds the guard for its whole body, so every exit (normal end,
    /// `?` error, panic, task abort) ends the run.
    pub(crate) fn begin(&self, session: SessionId) -> RunGuard {
        let run = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.live().insert(session, run);
        RunGuard { session, run }
    }

    /// The token of the run `session` is executing right now, if any.
    pub fn token(&self, session: SessionId) -> Option<RunToken> {
        self.live()
            .get(&session)
            .map(|&run| RunToken { session, run })
    }

    /// True only while the token's own run is still the live run of its
    /// session. A later run, or no run, makes it false.
    pub fn is_live(&self, token: RunToken) -> bool {
        self.live().get(&token.session) == Some(&token.run)
    }
}

/// Ends its run on drop (see [`RunScope::begin`]). A guard whose run was
/// already superseded removes nothing.
#[must_use = "dropping the guard ends the run"]
pub(crate) struct RunGuard {
    session: SessionId,
    run: u64,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut live = run_scope().live();
        if live.get(&self.session) == Some(&self.run) {
            live.remove(&self.session);
            drop(live);
            screen::run_ended(self.session);
        }
    }
}

/// Live-delta sink for streaming turns (Phase-1c I1): called for each
/// [`StreamDelta`] as the provider emits it. Never blocks the engine; the
/// sink runs on a Tokio task, so keep it cheap and non-panicking.
pub type DeltaSink = dyn Fn(StreamDelta) + Send + Sync;

/// Sink for [`ToolActivity`] (see `EngineConfig::on_tool_event`).
pub type ToolActivitySink = dyn Fn(ToolActivity) + Send + Sync;

/// Sink for `SessionEvent::Checkpoint`s (see `EngineConfig::on_checkpoint`).
pub type CheckpointSink = dyn Fn(&SessionEvent) + Send + Sync;

/// How the engine gates mutating tools ([`ApprovalMode`]) plus the
/// non-interactivity flag (set by the CLI so hooks/logic can tell a TTY run
/// from a scripted one; v1: informational).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPolicy {
    pub mode: ApprovalMode,
    /// True when nobody chose `mode`: no flag, no config key, no saved
    /// session choice. Yolo by default is for the person at the machine, so
    /// a server does not extend a defaulted yolo to remote clients.
    #[serde(default)]
    pub mode_defaulted: bool,
    pub non_interactive: bool,
    /// Tools explicitly allowed (bypass Ask mode; Phase 4). Deny wins.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Tools always blocked, whatever the mode says (any tool class).
    #[serde(default)]
    pub deny: Vec<String>,
    /// Permission rules (`allow` / `ask` / `deny` patterns, see
    /// [`permissions`]). Evaluated per call with its arguments, after the
    /// deny list and before the mode fast path. Not serialized: the CLI builds
    /// it from the `[permissions]` config table at startup.
    #[serde(default, skip)]
    pub rules: permissions::RuleSet,
}

impl ApprovalPolicy {
    /// Whether the deny list blocks `tool`. An MCP server can be named for all
    /// its tools ([`other_agents::lists_tool`]).
    pub fn denies(&self, tool: &str) -> bool {
        self.deny.iter().any(|entry| entry == tool)
            || (tool.starts_with("mcp__") && other_agents::lists_tool(&self.deny, tool))
    }
}

/// Pricing hook for USD spend caps (Phase-1b A3): given a model name, return
/// `(input_usd_per_m, output_usd_per_m)`. The CLI wires the router catalog;
/// `None` from the lookup means "no price known" — that turn counts as $0
/// with a warning, never a made-up number.
pub type PriceLookup = dyn Fn(&str) -> Option<(f64, f64)> + Send + Sync;

/// Share of the input price charged for a cache-READ input token. Anthropic,
/// OpenAI and DeepSeek all bill cache hits at about a tenth of the input
/// rate; one shared factor keeps the spend meter close without a per-model
/// cache column in the catalog.
pub const CACHED_INPUT_PRICE_FRACTION: f64 = 0.1;

/// USD for `usage` at `price` (input and output $ per 1M tokens). Cache
/// reads are charged at [`CACHED_INPUT_PRICE_FRACTION`] of the input rate.
pub fn usage_cost_usd(price: (f64, f64), usage: &Usage) -> f64 {
    let (in_per_m, out_per_m) = price;
    let cached = usage.cached_input_tokens.min(usage.input_tokens);
    let fresh = usage.input_tokens - cached;
    (fresh as f64 + cached as f64 * CACHED_INPUT_PRICE_FRACTION) / 1_000_000.0 * in_per_m
        + usage.output_tokens as f64 / 1_000_000.0 * out_per_m
}

/// Output-limit hook: given a model name, return the most output tokens one
/// turn of that model may produce. Wired by the embedder from whatever
/// per-model data it has (the router catalog carries no output limit yet);
/// `None` from the lookup, or no lookup, keeps the engine's 8192 default.
/// See [`EngineConfig::output_limit_lookup`].
pub type OutputLimitLookup = dyn Fn(&str) -> Option<u32> + Send + Sync;

/// Input-cap hook: given a model name, how many tokens a conversation may
/// fill with it. `None` from the lookup, or no lookup, keeps
/// [`EngineConfig::max_input_tokens`]. See [`EngineConfig::input_cap_lookup`].
pub type InputCapLookup = dyn Fn(&str) -> Option<u64> + Send + Sync;

/// Model-to-provider lookup for the configured model roles (`roles`,
/// `review_model`, `escalate_on_check_failure`): given a model id, return the
/// provider id that serves it. The CLI wires the router catalog, so teumi-core
/// never depends on teumi-router. `None` from the lookup keeps the provider
/// the selector chose for the turn. See [`EngineConfig::provider_lookup`].
pub type ProviderLookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// Messages typed while a run is active. The engine drains this at safe
/// boundaries (between model turns) and appends each as a user message.
#[derive(Default)]
pub struct SteerInbox(std::sync::Mutex<std::collections::VecDeque<String>>);

impl SteerInbox {
    /// Empty inbox.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue one steer message (FIFO).
    pub fn push(&self, text: String) {
        self.lock().push_back(text);
    }

    /// Take every queued message, oldest first, leaving the inbox empty.
    pub fn drain(&self) -> Vec<String> {
        self.lock().drain(..).collect()
    }

    /// The messages that wait, oldest first.
    pub fn waiting(&self) -> Vec<String> {
        self.lock().iter().cloned().collect()
    }

    /// How many messages wait.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// True when no message is waiting.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::VecDeque<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The run's phase (H2a): defined in teumi-types so the protocol can
/// carry it; re-exported here so every `teumi_core::Phase` path keeps working.
pub use teumi_types::Phase;

/// Independent reviewer configuration (H4a). `model` is a model id resolved
/// through the run's selector provider (the escalation path); `max_rounds`
/// bounds how many `NeedsFix` findings are fed back to the main model per
/// run (default 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewerConfig {
    pub model: String,
    pub max_rounds: u32,
}

impl Default for ReviewerConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            max_rounds: 1,
        }
    }
}

/// Auto delegation policy (see [`EngineConfig::delegation_policy`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegationPolicy {
    /// Independent units at which the steer fires.
    pub min_units: usize,
    /// The partner agent the steer names.
    pub agent: String,
}

/// [`EngineConfig::max_turns`] of a run that goes on until the model is done.
pub const NO_TURN_LIMIT: u32 = u32::MAX;
/// [`EngineConfig::max_total_tokens`] of a run without a token budget.
pub const NO_TOKEN_LIMIT: u64 = u64::MAX;

/// Injected reviewer diff source (see [`EngineConfig::review_diff_source`]).
pub type ReviewDiffSource = dyn Fn() -> Option<String> + Send + Sync;

#[derive(Clone)]
pub struct EngineConfig {
    pub working_dir: PathBuf,
    pub system: String,
    pub default_model: String,
    pub default_provider: String,
    /// The model or the provider came from a flag of this very start: it wins
    /// over the model a session picked before.
    pub model_flagged: bool,
    /// Model turns for one message; [`NO_TURN_LIMIT`] unless the user sets one.
    pub max_turns: u32,
    /// Per-turn assembled-context cap (pre-flight estimate).
    pub max_input_tokens: u64,
    /// A cap per model, in place of [`Self::max_input_tokens`]. The embedder
    /// leaves it out when the user set a cap: theirs holds for every model.
    pub input_cap_lookup: Option<Arc<InputCapLookup>>,
    /// Cumulative token budget for a whole task run; [`NO_TOKEN_LIMIT`]
    /// unless the user sets one.
    pub max_total_tokens: u64,
    /// Autocompaction policy (defaults to enabled at 80% of the input cap).
    pub compaction: CompactionPolicy,
    /// Root of the per-workspace user memory (`~/.teumi/memory`), Phase-1a
    /// lead amendment (additive, `None` by default). When set, the engine
    /// appends the workspace's user-memory section to the system prompt (see
    /// `context::load_user_memory`); `None` keeps runs memory-free (tests,
    /// embedding uses).
    pub memory_root: Option<std::path::PathBuf>,
    /// Tool-approval gate for mutating tools (Phase-1b A1, additive:
    /// default `Ask` + `non_interactive: false`, which in this tranche
    /// blocks-and-explains exactly like `Deny` — see [`ApprovalMode`]).
    pub approvals: ApprovalPolicy,
    /// While this switch is on, yolo asks (see [`ApprovalHold`]). Shared
    /// with running turns and with sub-agents. Off by default.
    pub approval_hold: ApprovalHold,
    /// What was changed while the session goes on (see [`LiveSettings`]).
    /// Shared with running turns and with sub-agents. Empty by default.
    pub live: LiveSettings,
    /// USD spend cap for the run (Phase-1b A3, additive). Cost is computed
    /// per turn from provider-reported usage via [`Self::price_lookup`].
    /// `None` (default) = unlimited.
    pub max_cost_usd: Option<f64>,
    /// Per-model pricing source for [`Self::max_cost_usd`] (in/out $/M
    /// tokens). `None` = no pricing known; caps cannot trip (with a warning
    /// if a cap was requested).
    pub price_lookup: Option<Arc<PriceLookup>>,
    /// Which provider serves a configured model role (`roles`, the reviewer
    /// and the escalation model). `None` (default) keeps every role on the
    /// turn's provider, as before. Precedence: an explicit `provider::model`
    /// in the config string > this lookup (only when that provider is
    /// registered) > the turn's provider.
    pub provider_lookup: Option<Arc<ProviderLookup>>,
    /// Output-token cap sent with every turn request, for every model
    /// (additive). `None` (default) = the model's limit from
    /// [`Self::output_limit_lookup`], else 8192.
    pub max_output_tokens: Option<u32>,
    /// Per-model output-token limit (additive), used when
    /// [`Self::max_output_tokens`] is unset. `None` (default) = 8192.
    pub output_limit_lookup: Option<Arc<OutputLimitLookup>>,
    /// USD the owning run had already spent when this engine handle was
    /// given to a tool (additive, set by the run loop on the `ToolCtx`
    /// engine only). A child spawned through the handle gets what is left of
    /// [`Self::max_cost_usd`], not the whole cap again.
    pub spent_usd: f64,
    /// Lifecycle hooks around every tool call (Phase-1b H1, additive).
    /// `None` commands = no hooks, no behavior change.
    pub hooks: hooks::HookConfig,
    /// Resume transcript reconstruction from this event index onward
    /// (Phase-1b C2, additive): used by `teumi rewind` — events before it
    /// are history, events after it stay in the append-only log but never
    /// re-enter context. `None` = full-log resume.
    pub resume_from_event: Option<u64>,
    /// End (exclusive) of the range a rewind abandoned, paired with
    /// `resume_from_event` as its start: events in `[cut, end)` never
    /// re-enter context, while events appended AFTER the rewind (index
    /// `>= end`) do. `None` with a cut set keeps the old meaning (everything
    /// from the cut onward is dropped).
    pub resume_skip_end: Option<u64>,
    /// Ranges `[start, end)` abandoned by EARLIER rewinds of this session.
    /// They stay out of context when a later rewind is recorded, so a
    /// second rewind cannot let the first abandoned range back in.
    pub resume_skip_ranges: Vec<(u64, u64)>,
    /// Force one self-check turn before ending when no verify tool exists.
    pub self_check_on_finish: bool,
    /// `[verify] corners`: one more turn when what a run added looks like a
    /// shortcut (unfinished code, tests or checks switched off).
    pub catch_corners: bool,
    /// Teumi itself looks at a small job first, and asks the model to look
    /// again only at what gives reason to doubt ([`doubts`]).
    pub look_first: bool,
    /// `[verify] spec_checks`: one scratch-script turn on spec-driven runs
    /// (see [`SpecChecks`]). Default [`SpecChecks::Off`].
    pub spec_checks: SpecChecks,
    /// Refuse bash commands that are plainly file IO (`cat file`, `sed -i`,
    /// heredoc writes) with a pointer to `read`/`edit`/`write`
    /// ([`bash_intercept`]). `[tools] bash_interceptor = false` turns it off.
    pub bash_interceptor: bool,
    /// Let the model start another coding agent (`claude -p`, `codex exec`)
    /// from the shell without the user having asked for that one
    /// ([`other_agents`]). `[tools] other_agents = true` turns it on.
    pub other_agents: bool,
    /// The session whose user a subagent works for; `None` = its own.
    pub asked_in: Option<SessionId>,
    /// `[tools] preflight = true`: static checks before a model-issued bash
    /// command runs ([`bash_preflight`]); a command that cannot work is
    /// refused with a one-line reason. Default `false`.
    pub shell_preflight: bool,
    /// Verify-failure escalation (additive, `None` by default): when the
    /// finish gate exhausts its feedback rounds (`MAX_VERIFY_ROUNDS` in
    /// `engine.rs` — verification still failing), the run gets ONE extra
    /// model turn on this model id (selector provider kept, the
    /// `resolve_provider` fallback ladder unchanged — the persona
    /// ForcedSelector path). The escalated answer replaces the run answer on
    /// success; any failure keeps the pre-escalation answer. Bound: one per
    /// run (a resume grants a fresh bound, like the gate rounds).
    pub escalate_on_check_failure: Option<String>,
    /// Independent reviewer pass (H4a, additive, `None` = off). At normal
    /// run completion, when a file-mutating tool ran in a Build-phase run,
    /// one tool-less provider call on `model` reviews the `git diff`; a
    /// `NeedsFix` verdict feeds its findings back for up to `max_rounds`
    /// rounds. See [`ReviewerConfig`].
    pub reviewer: Option<ReviewerConfig>,
    /// `[review] independent`: the end-of-run review is a fresh-context
    /// agent run (task, full diff, spec files; read-only tools and a bash
    /// limited to test/verify commands) instead of one tool-less call, on the
    /// reviewer model when one is set, else the lead model. It replaces the
    /// same-context self-check. Default `false`.
    pub review_independent: bool,
    /// `[review] independent = "delegated" | "spec" | "auto"`: the independent
    /// review (above) runs only when the gate opens (see [`ReviewGate`]), and
    /// not at all for a tiny, already verified change. Ignored when
    /// `review_independent` is set. Default `None`.
    pub review_gate: Option<ReviewGate>,
    /// `[review] min_files`: with `auto`, a diff touching more files than this
    /// opens the gate. Default 4.
    pub review_min_files: usize,
    /// `[review] skip_max_lines`: in a gated mode, a change of at most this
    /// many changed lines is not reviewed once a verification command passed
    /// after it. Default 3.
    pub review_skip_max_lines: usize,
    /// `[review] plan`: which plans readers in fresh contexts look at before
    /// they are built from ([`plan_review`]). Default [`PlanReview::Off`];
    /// the binary turns it on for tasks that are not simple.
    ///
    /// [`PlanReview::Off`]: plan_review::PlanReview::Off
    pub plan_review: plan_review::PlanReview,
    /// The goal a session gets with its next task ([`goal`]; `--goal`, and
    /// what a client holds). `None` (default) leaves the session's own.
    pub goal: Option<String>,
    /// Rounds a run spends on a goal ([`goal::DEFAULT_ROUNDS`]).
    pub goal_rounds: u32,
    /// `[pair] policy = "auto"` (pair mode only): after a turn whose tool
    /// output shows at least this many independent units (failing test files,
    /// search-hit files), send the lead ONE steer suggesting a parallel
    /// `delegate` batch. `None` (default) = off.
    pub delegation_policy: Option<DelegationPolicy>,
    /// `[pair] intercom = "claims" | "branches"` (G8): the run board shared
    /// by the lead and its partners, and a partner's seat on it. `None`
    /// (default) = off.
    pub intercom: Option<board::IntercomCtx>,
    /// `[review] max_rounds`: feedback rounds an independent review may ask
    /// for (default: the reviewer's own, else 1).
    pub review_max_rounds: Option<u32>,
    /// Test seam for the reviewer's diff (H4a). `None` (default) runs
    /// `git diff --no-color` in `working_dir`; `Some` returns the diff text
    /// (or `None` for "no diff") without touching git.
    pub review_diff_source: Option<Arc<ReviewDiffSource>>,
    /// OS sandbox applied to mutating tool subprocesses (Phase-1b A2,
    /// additive; default [`SandboxPolicy::Off`]).
    pub sandbox: SandboxPolicy,
    /// Interactive approver for Ask mode (Phase-1c I2, additive). When set,
    /// each mutating tool call is offered to it before the block decision;
    /// `None` (default) keeps block-and-explain.
    pub approver: Option<Arc<Approver>>,
    /// Live streaming sink (Phase-1c I1, additive). When set, the engine
    /// drives providers through `turn_streaming` and forwards every delta;
    /// `None` uses the plain non-streaming path.
    pub on_delta: Option<Arc<DeltaSink>>,
    /// The approver puts a write to `AGENTS.md` or `CLAUDE.md` before a person
    /// each time it is asked (`ApprovalAsk::instructions`), so a run may ask.
    /// Off: such a write is refused outside of `/init`. No setting turns it on.
    pub ask_for_instructions: bool,
    /// What a shell command, or a tool of an MCP server, does to these files is
    /// put back, and stays so without a person's yes
    /// ([`instruction_guard`]). Set by `teumi acp`.
    pub guard_instructions: bool,
    /// Tool-activity sink (Phase-1d T0, additive): fired around every tool
    /// execution. `None` = silent.
    pub on_tool_event: Option<Arc<ToolActivitySink>>,
    /// Told what a running command printed last ([`live_output`]). Not told of
    /// a sub-agent's. `None` = silent.
    pub on_output: Option<Arc<live_output::OutputSink>>,
    /// Told of each checkpoint once it is saved: a file that a tool is about
    /// to change, or that a command has just changed, with what it held
    /// before. Between the `Start` and the `Done` of the tool, so a client
    /// can show what a step changed. Not told of a sub-agent's. `None` =
    /// silent.
    pub on_checkpoint: Option<Arc<CheckpointSink>>,
    /// Async decision model (Phase-3b M0, additive): consulted per the
    /// JudgeMode when set. `None` = sync routing only.
    pub async_router: Option<(Arc<dyn AsyncRouter>, JudgeMode)>,
    /// Named personas available to the `delegate` tool (Phase 5c A2,
    /// additive). The CLI fills these from `[agents.*]` with catalog-resolved
    /// providers.
    pub personas: std::collections::BTreeMap<String, PersonaSpec>,
    /// Role instructions appended to the assembled system prompt (a
    /// subagent's agent-file body; additive, empty by default).
    pub role_prompt: String,
    /// The output style (`/style`), added to the system prompt. A subagent
    /// does not inherit it.
    pub style: Option<output_styles::OutputStyle>,
    /// The user's skills: their personal folders and the names they hid
    /// from the model. Shared by every session that clones this config.
    pub skills: skills::SkillSettings,
    /// Shell commands the user allowed for good, per project: a `bash` call
    /// that would be asked about runs when they cover it. An `ask` or `deny`
    /// rule comes first, and deny mode refuses as before.
    pub remembered: remembered::RememberedCommands,
    /// The session's secrets (`/secret`): `bash` gets them as environment
    /// variables. Hiding them from the model and the log is the work of the
    /// providers and the store ([`secrets::SessionSecrets::guard`]).
    pub secrets: secrets::SessionSecrets,
    /// Holds the run and its sub-agents still (`/pause`).
    pub pause: pause::PauseGate,
    /// How deep this engine runs as a subagent: 0 for the session itself,
    /// 1 for its children, 2 for theirs. A child gets `delegate` only when
    /// its agent lists `spawns` and the next level stays within
    /// [`subagent::MAX_SUBAGENT_DEPTH`].
    pub subagent_depth: u8,
    /// Ordered per-tier fallback candidates (remote-control hardening,
    /// additive; `None` by default). Index 0 of each list is the tier's
    /// PRIMARY model; the rest are same-tier alternates on other
    /// providers, most-preferred first. When a turn fails with an
    /// AUTH-class provider error on a tier's primary (dead token, revoked
    /// grant), the engine retries the turn ONCE on the first candidate
    /// whose provider is registered — and keeps that model for the rest
    /// of the run. Set by the CLI from `derive_tier_candidates` in
    /// auto-routing mode only; explicit pins (`[router]` overrides,
    /// `--model`, `--provider`) leave it `None`, so an explicit choice is
    /// never silently swapped.
    pub tier_fallbacks: Option<Arc<TierFallbacks>>,
    /// Background-delegate registry (Phase 5i I2, additive): the `delegate`
    /// tool's detached children report into this map, and `delegate_status`
    /// reads it. Engine-held so it survives across chat turns.
    pub background_subagents:
        Arc<std::sync::Mutex<std::collections::HashMap<String, BackgroundDelegate>>>,
    /// Background shell commands (see [`jobs`]) keep running after a run
    /// ends. Set for server sessions, whose agent is woken when one ends;
    /// `false` (default) stops them with the run: nobody would be told.
    pub jobs_outlive_run: bool,
    /// Steer inbox (additive): messages pushed here while a run is active
    /// are drained between model turns and appended as user messages (see
    /// `Engine::run_loop`). `None` (default) = no steering.
    pub steer: Option<Arc<SteerInbox>>,
    /// Run phase (H2a, additive; default [`Phase::Build`]). `Phase::Plan`
    /// makes the engine refuse every approval-gated tool and skip the finish
    /// gate; see [`Phase`]. Applies to the runs started after the config is
    /// set (the TUI/CLI sets it per run).
    pub phase: Phase,
    /// Reasoning effort for the main, self-check and escalation turns (H7a,
    /// default `None` = provider default). Not sent on compaction, reviewer
    /// or router/judge requests. Sub-agents inherit it from the parent.
    pub effort: Option<Effort>,
    /// Named model roles (H7c, additive; default empty = the router decides
    /// everything). See [`ModelRoles`] for each role's semantics.
    pub roles: ModelRoles,
    /// Ask supporting providers for a readable reasoning summary on the
    /// main, self-check and escalation turns (default `false`). Set from
    /// config `reasoning_summary` and the session's `ConfigPatch`. Sub-agents
    /// inherit it. Not sent on compaction, reviewer or router/judge requests.
    /// Changes the displayed thinking only, never billing.
    pub reasoning_summary: bool,
    /// Cache keep-warm (default `None` = off; the binary turns it on). When
    /// this long has passed since a turn's request was sent and the next one
    /// has not gone out, because the answer or its tools take long, the
    /// engine sends the request again with `max_tokens: 1`, once per
    /// interval, so the provider's prompt cache is still there. Anthropic
    /// only: other providers keep no cache this would refresh. Sub-agents
    /// never inherit it.
    pub keep_warm: Option<std::time::Duration>,
    /// Count `max_total_tokens` by price weight (cache reads x0.1, output
    /// x5; see [`budget::cost_weighted_tokens`]) instead of raw tokens.
    /// Set for delegated children only (default `false`: the lead counts
    /// every raw token).
    pub weighted_budget: bool,
    /// When the run stops at `max_turns` or `max_total_tokens`, make one
    /// tool-less turn asking the model for a short status (what is done,
    /// what is left), which becomes the run's answer. Set for `delegate`
    /// children so a paused child checks in with its lead (default `false`).
    pub limit_check_in: bool,
    /// `stuck_check`: ask a run that goes round in circles what it will do
    /// differently, and stop it for the user when that does not help
    /// ([`stuck`]). For the lead only: a sub-agent has limits of its own.
    /// Default `false`; the binary turns it on.
    pub stuck_check: bool,
    /// `lessons`: count the commands that cannot work in this project over the
    /// chats, and ask the user to save the fix of one that comes back
    /// ([`lessons`]). `None`: neither.
    pub lessons: Option<lessons::Lessons>,
}

/// Per-tier ordered fallback candidates for [`EngineConfig::tier_fallbacks`].
#[derive(Clone, Debug)]
pub struct TierFallbacks {
    /// `(model, provider)` pairs, the tier's primary first.
    pub cheap: Vec<(String, String)>,
    /// `(model, provider)` pairs, the tier's primary first.
    pub strong: Vec<(String, String)>,
}

/// A detached subagent's state (Phase 5i I2).
#[derive(Clone, Debug)]
pub struct BackgroundDelegate {
    pub label: String,
    /// The session whose run started it. The map is shared by every session
    /// of a server, and only this one pays.
    pub lead: Option<SessionId>,
    pub status: BackgroundStatus,
    /// What the child spent, set when it settles (done, failed or killed).
    /// Its lead's log holds the same usage from then on; this copy is for the
    /// totals and the USD cap of the lead's run, which takes it once, whether
    /// or not anyone asks for the child's result.
    pub uncharged: Option<subagent::ChildSpend>,
}

/// In front of a document's name, the path under which `read` finds a document
/// that came with a message of the session.
pub const ATTACHMENT_PATH: &str = "attachment:";

/// The text of the newest document called `name` in a session's log.
pub fn document_in<'a>(events: &'a [SessionEvent], name: &str) -> Option<&'a str> {
    events.iter().rev().find_map(|event| {
        let SessionEvent::Task { attachments, .. } = event else {
            return None;
        };
        attachments.iter().rev().find_map(|a| match a {
            Attachment::Document { name: n, text } if n == name => Some(text.as_str()),
            _ => None,
        })
    })
}

#[derive(Clone, Debug, Default)]
pub enum BackgroundStatus {
    #[default]
    Running,
    Done {
        brief: String,
        tokens: u64,
        turns: u32,
        is_error: bool,
    },
    /// Stopped by a user `KillAgent` (H3d): `delegate_status` reports it as
    /// killed, with the tokens and turns it spent before the stop.
    Killed {
        brief: String,
        tokens: u64,
        turns: u32,
    },
}

/// When a gated independent review runs (`[review] independent`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewGate {
    /// A delegate call (pair partner or sub-agent) changed files; the review
    /// is scoped to those files.
    Delegated,
    /// The task text, or a changed file's doc comment, cites a spec or
    /// contract.
    Spec,
    /// Spec, or delegated, or the diff touches more than `review_min_files`
    /// files.
    Auto,
}

/// `[verify] spec_checks`: whether a spec-driven run gets one extra turn
/// that writes a throwaway script for the spec rules the visible tests miss.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpecChecks {
    /// Never.
    #[default]
    Off,
    /// Spec-driven runs only, and not when an independent review runs anyway
    /// (the reviewer covers the same ground).
    Auto,
    /// Spec-driven runs, whether or not a reviewer runs too.
    Always,
}

impl EngineConfig {
    /// A gated independent review is configured (the full
    /// `independent = true` review takes precedence).
    pub fn review_gate_active(&self) -> Option<ReviewGate> {
        self.review_gate.filter(|_| !self.review_independent)
    }
}

impl EngineConfig {
    /// The approval mode and the phase in force now, as one was set with the
    /// other: those of [`Self::live`], else the configured ones, except that
    /// yolo is Ask while [`Self::approval_hold`] is on.
    pub fn mode_and_phase(&self) -> (ApprovalMode, Phase) {
        let live = self.live.mode();
        match live.unwrap_or((self.approvals.mode, self.phase)) {
            (ApprovalMode::ApproveAll, phase) if self.approval_hold.is_on() => {
                (ApprovalMode::Ask, phase)
            }
            both => both,
        }
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.mode_and_phase().0
    }

    pub fn phase(&self) -> Phase {
        self.mode_and_phase().1
    }

    /// The reasoning effort in force now.
    pub fn effort(&self) -> Option<Effort> {
        self.live.effort().unwrap_or(self.effort)
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            working_dir: PathBuf::from("."),
            system: String::new(),
            default_model: "claude-sonnet-5-6".to_string(),
            default_provider: "anthropic".to_string(),
            model_flagged: false,
            max_turns: NO_TURN_LIMIT,
            max_input_tokens: 180_000,
            input_cap_lookup: None,
            max_total_tokens: NO_TOKEN_LIMIT,
            compaction: CompactionPolicy::default(),
            memory_root: None,
            approvals: ApprovalPolicy::default(),
            approval_hold: ApprovalHold::default(),
            live: LiveSettings::default(),
            max_cost_usd: None,
            price_lookup: None,
            provider_lookup: None,
            max_output_tokens: None,
            output_limit_lookup: None,
            spent_usd: 0.0,
            hooks: hooks::HookConfig::default(),
            resume_from_event: None,
            resume_skip_end: None,
            resume_skip_ranges: Vec::new(),
            self_check_on_finish: false,
            catch_corners: false,
            look_first: false,
            spec_checks: SpecChecks::Off,
            bash_interceptor: true,
            other_agents: false,
            asked_in: None,
            shell_preflight: false,
            escalate_on_check_failure: None,
            reviewer: None,
            review_independent: false,
            review_gate: None,
            review_min_files: 4,
            review_skip_max_lines: 3,
            delegation_policy: None,
            intercom: None,
            review_max_rounds: None,
            plan_review: plan_review::PlanReview::Off,
            goal: None,
            goal_rounds: goal::DEFAULT_ROUNDS,
            review_diff_source: None,
            sandbox: SandboxPolicy::Off,
            approver: None,
            on_delta: None,
            on_tool_event: None,
            on_output: None,
            on_checkpoint: None,
            ask_for_instructions: false,
            guard_instructions: false,
            async_router: None,
            personas: Default::default(),
            role_prompt: String::new(),
            style: None,
            skills: Default::default(),
            remembered: Default::default(),
            secrets: Default::default(),
            pause: Default::default(),
            subagent_depth: 0,
            tier_fallbacks: None,
            background_subagents: Arc::new(std::sync::Mutex::new(Default::default())),
            jobs_outlive_run: false,
            steer: None,
            phase: Phase::Build,
            effort: None,
            roles: ModelRoles::default(),
            reasoning_summary: false,
            keep_warm: None,
            weighted_budget: false,
            limit_check_in: false,
            stuck_check: false,
            lessons: None,
        }
    }
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `price_lookup` is an unnameable closure type — summarize it rather
        // than derive Debug (which cannot hold `Arc<dyn Fn>`.
        f.debug_struct("EngineConfig")
            .field("working_dir", &self.working_dir)
            .field("default_model", &self.default_model)
            .field("default_provider", &self.default_provider)
            .field("max_turns", &self.max_turns)
            .field("max_input_tokens", &self.max_input_tokens)
            .field("input_cap_lookup", &self.input_cap_lookup.is_some())
            .field("max_total_tokens", &self.max_total_tokens)
            .field("compaction", &self.compaction)
            .field("memory_root", &self.memory_root)
            .field("approvals", &self.approvals)
            .field("max_cost_usd", &self.max_cost_usd)
            .field("price_lookup", &self.price_lookup.is_some())
            .field("provider_lookup", &self.provider_lookup.is_some())
            .field("max_output_tokens", &self.max_output_tokens)
            .field("output_limit_lookup", &self.output_limit_lookup.is_some())
            .field("spent_usd", &self.spent_usd)
            .field("hooks", &self.hooks)
            .field("resume_from_event", &self.resume_from_event)
            .field("resume_skip_end", &self.resume_skip_end)
            .field("resume_skip_ranges", &self.resume_skip_ranges)
            .field("escalate_on_check_failure", &self.escalate_on_check_failure)
            .field("reviewer", &self.reviewer)
            .field("review_diff_source", &self.review_diff_source.is_some())
            .field("sandbox", &self.sandbox)
            .field("approver", &self.approver.is_some())
            .field("on_delta", &self.on_delta.is_some())
            .field("on_tool_event", &self.on_tool_event.is_some())
            .field("on_output", &self.on_output.is_some())
            .field("on_checkpoint", &self.on_checkpoint.is_some())
            .field("ask_for_instructions", &self.ask_for_instructions)
            .field("guard_instructions", &self.guard_instructions)
            .field("async_router", &self.async_router.is_some())
            .field("personas", &self.personas.keys().collect::<Vec<_>>())
            .field("effort", &self.effort)
            .field("roles", &self.roles)
            .field("reasoning_summary", &self.reasoning_summary)
            .field("tier_fallbacks", &self.tier_fallbacks.is_some())
            .field(
                "background_subagents",
                &self.background_subagents.lock().unwrap().len(),
            )
            .finish()
    }
}

/// The session's context occupancy (H9b): what the NEXT provider request
/// would carry, against the effective per-turn input window. `used` is the
/// pre-flight estimate (system prompt + tool specs + the transcript a resume
/// would rebuild); `window` is the cap the compaction trigger uses
/// (the selected model's window, never above `max_input_tokens`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextGauge {
    pub used: u64,
    pub window: u64,
}

/// Result of a manual compaction ([`Engine::compact_session`]). `compacted`
/// is false when there was nothing older than the kept tail to summarize;
/// nothing is written in that case. `usage` is the summarizer call's
/// provider-reported usage (zero when no call was made); it is also
/// persisted as a `Usage` event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactOutcome {
    pub compacted: bool,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub usage: Usage,
    pub note: String,
}

#[derive(Clone)]
pub struct Engine {
    pub selector: Arc<dyn ModelSelector>,
    pub providers: HashMap<String, Arc<dyn ModelProvider>>,
    pub tools: Arc<ToolRegistry>,
    pub store: Arc<dyn SessionStore>,
    pub config: EngineConfig,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .field("tools", &self.tools.specs().len())
            .field("config", &self.config)
            .finish()
    }
}

/// One configured MCP server, as it was when it was last started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    /// Reached over HTTP, else a program on this machine.
    pub remote: bool,
    /// From the project's files, else from config.toml.
    pub from_project: bool,
    /// The user signed in to it in the browser.
    pub signed_in: bool,
    /// Another agent's sign-in that it uses (`Claude Code's sign-in`), or why
    /// there is one that it does not. Empty with neither.
    pub note: String,
    pub state: McpState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpState {
    /// It has not answered yet; what needs it waits, nothing else does.
    Starting,
    Ready {
        tools: Vec<String>,
        /// What the tools' descriptions cost when all are read.
        tokens: u64,
    },
    /// It wants a sign-in: `/mcp login <name>`.
    SignIn,
    Failed {
        reason: String,
    },
    /// It is the server `name` by another name, and runs once.
    Same {
        name: String,
    },
    /// Another coding agent or this project's files have it, and the user has
    /// not brought it in (`/sync`).
    Known {
        from: String,
    },
}

/// Marks how long a provider asked to wait, at the end of its error's text:
/// ` [retry-after=<seconds>s]`.
pub const RETRY_AFTER_TAG: &str = " [retry-after=";

/// The seconds a provider's error asks to wait (see [`RETRY_AFTER_TAG`]).
pub fn retry_after_seconds(error: &str) -> Option<u64> {
    let start = error.rfind(RETRY_AFTER_TAG)? + RETRY_AFTER_TAG.len();
    error[start..].strip_suffix("s]")?.parse().ok()
}

/// What a user-issued `!command` produced (see [`Engine::run_user_shell`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserShellOutcome {
    /// Whether the command passed every gate and the bash tool ran it.
    pub allowed: bool,
    /// The bash tool's output (exit code line included), capped. Empty when
    /// the command did not run.
    pub output: String,
    /// The bash tool reported an error (non-zero exit, timeout), or the
    /// command was refused.
    pub is_error: bool,
    /// Why the command did not run: the deny list or a deny rule, a vetoing
    /// hook, a missing bash tool, or an empty command. Approval mode, ask
    /// rules and the plan phase never refuse a user-typed command.
    pub refused_reason: Option<String>,
}

impl UserShellOutcome {
    /// An outcome for a command that did not run.
    pub fn refused(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            output: String::new(),
            is_error: true,
            refused_reason: Some(reason.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Token estimation (pre-flight only; provider usage is ground truth)
// ---------------------------------------------------------------------------

/// ~4 chars/token heuristic. Good enough for budget pre-flight checks.
pub fn estimate_tokens(s: &str) -> u64 {
    (s.len() as u64).div_ceil(4)
}

#[cfg(test)]
mod tests {
    #[test]
    fn cache_reads_cost_a_tenth_of_input() {
        let usage = crate::Usage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cached_input_tokens: 500_000,
        };
        // 500k fresh at $2 + 500k cached at $0.20 + 1M out at $10.
        let usd = crate::usage_cost_usd((2.0, 10.0), &usage);
        assert!((usd - 11.1).abs() < 1e-9, "{usd}");
        // Corrupt counts never charge a negative fresh share.
        let odd = crate::Usage {
            input_tokens: 10,
            output_tokens: 0,
            cached_input_tokens: 99,
        };
        assert!(crate::usage_cost_usd((1.0, 1.0), &odd) >= 0.0);
    }

    #[test]
    fn read_gate_is_per_session() {
        let gate = super::ReadGate::default();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let a = Some(uuid::Uuid::new_v4());
        let b = Some(uuid::Uuid::new_v4());
        gate.mark_in(a, &file);
        assert!(gate.seen_in(a, &file));
        assert!(
            !gate.seen_in(b, &file),
            "a read in one session must not unlock another"
        );
        assert!(!gate.seen(&file));
    }

    #[test]
    fn read_gate_tells_what_somebody_else_changed() {
        let gate = super::ReadGate::default();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let write = |text: &str| std::fs::write(&file, text).unwrap();
        write("one\ntwo\n");
        assert!(!gate.stale_in(None, &file), "never read");
        gate.changed_in(None, &file, b"one\n2\n", b"one\ntwo\n");
        assert!(!gate.seen(&file), "a change of a part is no read");
        gate.mark(&file);
        write("one\ntwo\n");
        assert!(!gate.stale_in(None, &file), "saved again as it was");
        // Its own change, from a state it knew.
        write("ONE\ntwo\n");
        assert!(gate.stale_in(None, &file));
        gate.changed_in(None, &file, b"one\ntwo\n", b"ONE\ntwo\n");
        assert!(!gate.stale_in(None, &file));
        // Somebody adds a line, and the session changes another one: that
        // does not tell it of the new line.
        write("ONE\ntwo\nmine\n");
        write("ONE\nTWO\nmine\n");
        gate.changed_in(None, &file, b"ONE\ntwo\nmine\n", b"ONE\nTWO\nmine\n");
        assert!(gate.stale_in(None, &file));
        gate.saw_in(None, &file, b"ONE\nTWO\nmine\n");
        assert!(!gate.stale_in(None, &file));
    }

    #[test]
    fn interrupt_hooks_run_once_each_and_sum() {
        fn two() -> usize {
            2
        }
        super::interrupt::on_interrupt(two);
        super::interrupt::on_interrupt(two); // idempotent
        assert!(super::interrupt::fire() >= 2);
    }

    use super::*;

    #[test]
    fn estimate_tokens_is_sane() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens(&"x".repeat(4000)), 1000);
    }

    #[test]
    fn registry_roundtrip() {
        #[derive(Default)]
        struct Dummy;
        #[async_trait]
        impl Tool for Dummy {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "dummy".into(),
                    description: "d".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _ctx: &ToolCtx,
            ) -> Result<ToolOutcome> {
                Ok(ToolOutcome::ok("hi"))
            }
        }
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Dummy));
        assert_eq!(reg.specs().len(), 1);
        assert!(reg.get("dummy").is_some());
        assert!(reg.get("nope").is_none());
    }

    #[test]
    fn prompt_prefix_is_wire_stable_across_registries() {
        // Cache discipline: provider prompt caches key on the byte prefix
        // of (system + tools). Tool specs must serialize IDENTICALLY
        // regardless of registration order — this test pins that property
        // (a HashMap-iteration ordering regression would bust every
        // provider's cache on every turn).
        #[derive(Default, Clone)]
        struct Named(&'static str);
        #[async_trait]
        impl Tool for Named {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: self.0.into(),
                    description: format!("tool {}", self.0),
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": {"x": {"type": "string"}}
                    }),
                }
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _ctx: &ToolCtx,
            ) -> Result<ToolOutcome> {
                Ok(ToolOutcome::ok("hi"))
            }
        }
        let names = ["zeta", "alpha", "mid", "beta"];
        let mut a = ToolRegistry::new();
        for n in names {
            a.register(Arc::new(Named(n)));
        }
        let mut b = ToolRegistry::new();
        for n in names.iter().rev() {
            b.register(Arc::new(Named(n)));
        }
        let wire_a = serde_json::to_string(&a.specs_prompt()).unwrap();
        let wire_b = serde_json::to_string(&b.specs_prompt()).unwrap();
        assert_eq!(wire_a, wire_b, "tool spec wire order must be deterministic");
        let specs: Vec<String> = a.specs_prompt().iter().map(|s| s.name.clone()).collect();
        assert_eq!(specs, vec!["alpha", "beta", "mid", "zeta"]);
    }
}
