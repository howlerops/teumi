//! SessionHub — the remote-control session server core (Phase 2).
//!
//! Every live session sits behind a [`SessionHandle`]: one broadcast
//! channel (capacity 1024) that N attached clients subscribe to, a
//! per-session monotonic `seq` for stream ordering, the session's own
//! [`Engine`] clone carrying the hub's sinks, and the approval/interrupt
//! state. Engines need zero changes to reach the wire: they already append
//! every event to their store, and the store here is a
//! [`BroadcastingStore`] decorator that persists, then notifies the hub.
//!
//! Frame ordering: [`SessionHandle::publish`] assigns `seq` and sends under
//! one mutex, so frames from any task (engine sinks, approval resolutions)
//! are strictly ordered per session.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::wake::{ArmedWake, LoopStep};
use async_trait::async_trait;
use teumi_core::instances::{self, ClaimError, ServerRecord, SessionLease};
use teumi_core::lessons;
use teumi_core::permissions::{Rule, RuleEffect, RuleSet};
use teumi_core::secrets::SessionSecrets;
use teumi_core::{
    ApprovalAsk, ContextGauge, Engine, Phase, PlanItem, RunSummary, SessionEvent, SessionId,
    SessionMeta, SessionStore, SteerInbox, StreamDelta, ToolActivity, ToolCall, Usage,
    UserShellOutcome,
};
use teumi_protocol::{
    ApprovalModeWire, ConfigPatch, ContextGaugeWire, Decision, Frame, LiveState, NotifyKind,
    Payload, PendingApproval, PlanDecision, RuleWire, WakeWire, WireDelta, WireRunSummary,
    WireSwarmRow, WireToolActivity,
};
use teumi_view::{ActivityTracker, SwarmRow};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Broadcast-channel capacity per session (frames, not bytes). A client
/// slower than 1024 queued frames is lagged and must re-attach.
const CHANNEL_CAPACITY: usize = 1024;

/// Maximum messages held in a session's follow-up queue (`Enqueue`).
pub const QUEUE_CAP: usize = 20;

/// Error text for an enqueue that would exceed [`QUEUE_CAP`].
pub const QUEUE_FULL: &str = "queue full";

/// Error text for a plan decision when no plan is awaiting one (H2b).
pub const NO_PLAN_PENDING: &str = "no plan is pending";

/// Starts a queued message as a new run for the session. Installed once by
/// the dispatch layer (it owns the run-building path). The hub calls it
/// only after every hub lock is released, from the completed run's task.
pub type RunStarter = Arc<dyn Fn(SessionId, String) + Send + Sync>;

/// How long an unanswered approval waits before it is auto-denied. A client
/// is attached and a person is deciding, so this is generous; the engine
/// words the result as a timeout, not a refusal.
pub const DEFAULT_APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// The approval wait for a new session: `TEUMI_APPROVAL_TIMEOUT_SECS`
/// (seconds; `0` = wait forever) or [`DEFAULT_APPROVAL_TIMEOUT`].
pub fn default_approval_timeout() -> Option<std::time::Duration> {
    match teumi_core::brand::env_var("TEUMI_APPROVAL_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        Some(0) => None,
        Some(secs) => Some(std::time::Duration::from_secs(secs)),
        None => Some(DEFAULT_APPROVAL_TIMEOUT),
    }
}

pub(crate) fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Lock a mutex, recovering from poisoning. The hub's data stays usable
/// after a panic elsewhere — same convention as `teumi_core::testing`.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// BroadcastingStore — persisted events reach the wire with zero engine changes
// ---------------------------------------------------------------------------

/// [`SessionStore`] decorator: persists to the inner store, then notifies
/// the hub so attached clients receive a `Payload::Event` frame for every
/// persisted event. The engine's own `store` is this decorator, so its
/// appends fan out untouched.
pub struct BroadcastingStore {
    inner: Arc<dyn SessionStore>,
    hub: SessionHub,
    /// Per-session append serialization: the JSONL store's
    /// write-then-rename meta update is not safe under concurrent appends
    /// for one session, and the abort window of a run can overlap the
    /// next run's first writes. `create_session` shares the same lock so
    /// transcript creation cannot interleave with an append.
    locks: tokio::sync::Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
}

impl BroadcastingStore {
    pub fn new(inner: Arc<dyn SessionStore>, hub: SessionHub) -> Self {
        Self {
            inner,
            hub,
            locks: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The wrapped store (sessions on disk, without the hub hop).
    pub fn inner(&self) -> &Arc<dyn SessionStore> {
        &self.inner
    }

    /// The per-session write lock (the lock map itself is tiny and
    /// uncontended; clone the Arc and release the map before awaiting).
    async fn write_lock(&self, id: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks.entry(id).or_default().clone()
    }
}

#[async_trait]
impl SessionStore for BroadcastingStore {
    async fn create_session(&self, title: &str) -> teumi_core::Result<SessionMeta> {
        // Creation interleaves with appends only through the run adoption
        // path; serialize under the (not-yet-known) session's lock is
        // impossible pre-id, and the append side takes its own lock — the
        // inner store's create is atomic per file, so no extra guard.
        self.inner.create_session(title).await
    }

    async fn create_session_as(
        &self,
        id: SessionId,
        title: &str,
    ) -> teumi_core::Result<SessionMeta> {
        self.inner.create_session_as(id, title).await
    }

    async fn append(&self, id: SessionId, event: &SessionEvent) -> teumi_core::Result<()> {
        let lock = self.write_lock(id).await;
        let _guard = lock.lock().await;
        self.inner.append(id, event).await?;
        self.hub.on_persisted(id, event);
        Ok(())
    }

    async fn append_batch(&self, id: SessionId, events: &[SessionEvent]) -> teumi_core::Result<()> {
        let lock = self.write_lock(id).await;
        let _guard = lock.lock().await;
        self.inner.append_batch(id, events).await?;
        for event in events {
            self.hub.on_persisted(id, event);
        }
        Ok(())
    }

    async fn load(&self, id: SessionId) -> teumi_core::Result<Vec<SessionEvent>> {
        self.inner.load(id).await
    }

    /// Hold the per-session APPEND lock across the read: attach's
    /// watermark read is then exact (an append blocked on this lock can
    /// neither write to disk nor publish) - the cycle-2 F1 fix.
    async fn load_snapshot_locked(
        &self,
        id: SessionId,
    ) -> teumi_core::Result<(tokio::sync::OwnedMutexGuard<()>, Vec<SessionEvent>)> {
        let lock = self.write_lock(id).await;
        let guard = lock.clone().lock_owned().await;
        let events = self.inner.load(id).await?;
        Ok((guard, events))
    }

    async fn update_meta(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> teumi_core::Result<SessionMeta> {
        self.inner.update_meta(id, title, pinned).await
    }

    async fn set_agent_of(&self, id: SessionId, lead: SessionId) -> teumi_core::Result<()> {
        self.inner.set_agent_of(id, lead).await
    }

    async fn take_over(&self, id: SessionId) -> teumi_core::Result<()> {
        self.inner.take_over(id).await
    }

    async fn list(&self) -> teumi_core::Result<Vec<SessionMeta>> {
        self.inner.list().await
    }

    async fn delete(&self, id: SessionId) -> teumi_core::Result<bool> {
        // Serialize the delete with appends, then drop the per-session lock
        // entry: the map must not keep one lock per deleted session forever.
        let lock = self.write_lock(id).await;
        let _guard = lock.lock().await;
        let removed = self.inner.delete(id).await?;
        self.locks.lock().await.remove(&id);
        Ok(removed)
    }

    async fn event_count(&self, id: SessionId) -> teumi_core::Result<u64> {
        self.inner.event_count(id).await
    }

    fn saved_approval_mode(&self, id: SessionId) -> Option<teumi_core::ApprovalMode> {
        self.inner.saved_approval_mode(id)
    }

    fn save_approval_mode(
        &self,
        id: SessionId,
        mode: teumi_core::ApprovalMode,
    ) -> teumi_core::Result<()> {
        self.inner.save_approval_mode(id, mode)
    }

    fn saved_waiting(&self, id: SessionId) -> Vec<String> {
        self.inner.saved_waiting(id)
    }

    fn keep_texts(
        &self,
        id: SessionId,
        texts: &[(String, String)],
    ) -> teumi_core::Result<Option<std::path::PathBuf>> {
        self.inner.keep_texts(id, texts)
    }

    fn save_waiting(&self, id: SessionId, messages: &[String]) -> teumi_core::Result<()> {
        self.inner.save_waiting(id, messages)
    }

    fn saved_model_pick(&self, id: SessionId) -> Option<teumi_types::ModelPick> {
        self.inner.saved_model_pick(id)
    }

    fn saved_goal(&self, id: SessionId) -> Option<String> {
        self.inner.saved_goal(id)
    }

    fn save_goal(&self, id: SessionId, goal: Option<String>) -> teumi_core::Result<()> {
        self.inner.save_goal(id, goal.clone())?;
        self.hub.on_goal(id, goal.unwrap_or_default());
        Ok(())
    }

    fn saved_folder(&self, id: SessionId) -> Option<teumi_types::folder::SessionFolder> {
        self.inner.saved_folder(id)
    }

    fn save_folder(
        &self,
        id: SessionId,
        folder: teumi_types::folder::SessionFolder,
    ) -> teumi_core::Result<()> {
        self.inner.save_folder(id, folder)
    }

    fn saved_plan_state(&self, id: SessionId) -> teumi_types::PlanState {
        self.inner.saved_plan_state(id)
    }

    fn save_plan_state(
        &self,
        id: SessionId,
        plan_state: teumi_types::PlanState,
    ) -> teumi_core::Result<()> {
        self.inner.save_plan_state(id, plan_state)
    }

    fn save_model_pick(
        &self,
        id: SessionId,
        pick: Option<teumi_types::ModelPick>,
    ) -> teumi_core::Result<()> {
        self.inner.save_model_pick(id, pick)
    }

    /// Fork at a user turn (V4). The inner store creates the new transcript
    /// and copies the kept prefix; this wrapper only forwards it. The copy
    /// bypasses `append`, so attached clients of the fork get the full log
    /// via their attach Snapshot instead of a replay.
    async fn fork_at(&self, from: SessionId, turn: Option<u32>) -> teumi_core::Result<SessionId> {
        self.inner.fork_at(from, turn).await
    }
}

/// Per-run store: adopts a pre-created session. `Submit` on the server
/// reserves the session id synchronously (so the hub handle exists before
/// any frame flows) and the engine's own `create_session` — the first store
/// call of `run_task_with_attachments` — is answered with the reserved
/// session instead of opening a second one.
struct PinnedCreateStore {
    inner: Arc<dyn SessionStore>,
    pin: Mutex<Option<SessionId>>,
}

impl PinnedCreateStore {
    fn new(inner: Arc<dyn SessionStore>, pinned: Option<SessionId>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            pin: Mutex::new(pinned),
        })
    }
}

#[async_trait]
impl SessionStore for PinnedCreateStore {
    async fn create_session(&self, title: &str) -> teumi_core::Result<SessionMeta> {
        let pinned = lock(&self.pin).take();
        match pinned {
            // Adoption: the caller pre-created this session; hand back its
            // existing meta instead of opening a second one. If the session
            // has vanished in the meantime, fall through to a fresh create.
            Some(id) => {
                // Existence probe via event_count - cheap after the store's
                // one-time seed (a full list() parsed every meta on disk
                // per adopted submit; cycle-2 audit H14).
                let exists = self.inner.event_count(id).await;
                match exists {
                    Ok(_) => self
                        .inner
                        .list()
                        .await?
                        .into_iter()
                        .find(|m| m.id == id)
                        .ok_or_else(|| {
                            teumi_core::Error::Session(format!(
                                "pinned session {id} metadata unreadable"
                            ))
                        }),
                    // Adoption of a vanished session must fail LOUDLY: the
                    // old fallback minted a brand-new uuid the caller's
                    // sinks do not know - a run with zero live frames under
                    // a surprise id (cycle-2 audit L4).
                    Err(e) => Err(teumi_core::Error::Session(format!(
                        "pinned session {id} vanished before adoption: {e}"
                    ))),
                }
            }
            None => self.inner.create_session(title).await,
        }
    }

    async fn create_session_as(
        &self,
        id: SessionId,
        title: &str,
    ) -> teumi_core::Result<SessionMeta> {
        self.inner.create_session_as(id, title).await
    }

    async fn append(&self, id: SessionId, event: &SessionEvent) -> teumi_core::Result<()> {
        self.inner.append(id, event).await
    }

    async fn append_batch(&self, id: SessionId, events: &[SessionEvent]) -> teumi_core::Result<()> {
        self.inner.append_batch(id, events).await
    }

    async fn load(&self, id: SessionId) -> teumi_core::Result<Vec<SessionEvent>> {
        self.inner.load(id).await
    }

    async fn update_meta(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> teumi_core::Result<SessionMeta> {
        self.inner.update_meta(id, title, pinned).await
    }

    async fn set_agent_of(&self, id: SessionId, lead: SessionId) -> teumi_core::Result<()> {
        self.inner.set_agent_of(id, lead).await
    }

    async fn take_over(&self, id: SessionId) -> teumi_core::Result<()> {
        self.inner.take_over(id).await
    }

    async fn list(&self) -> teumi_core::Result<Vec<SessionMeta>> {
        self.inner.list().await
    }

    async fn event_count(&self, id: SessionId) -> teumi_core::Result<u64> {
        self.inner.event_count(id).await
    }

    fn saved_approval_mode(&self, id: SessionId) -> Option<teumi_core::ApprovalMode> {
        self.inner.saved_approval_mode(id)
    }

    fn save_approval_mode(
        &self,
        id: SessionId,
        mode: teumi_core::ApprovalMode,
    ) -> teumi_core::Result<()> {
        self.inner.save_approval_mode(id, mode)
    }

    fn saved_waiting(&self, id: SessionId) -> Vec<String> {
        self.inner.saved_waiting(id)
    }

    fn keep_texts(
        &self,
        id: SessionId,
        texts: &[(String, String)],
    ) -> teumi_core::Result<Option<std::path::PathBuf>> {
        self.inner.keep_texts(id, texts)
    }

    fn save_waiting(&self, id: SessionId, messages: &[String]) -> teumi_core::Result<()> {
        self.inner.save_waiting(id, messages)
    }

    fn saved_model_pick(&self, id: SessionId) -> Option<teumi_types::ModelPick> {
        self.inner.saved_model_pick(id)
    }

    fn saved_goal(&self, id: SessionId) -> Option<String> {
        self.inner.saved_goal(id)
    }

    fn save_goal(&self, id: SessionId, goal: Option<String>) -> teumi_core::Result<()> {
        self.inner.save_goal(id, goal)
    }

    fn saved_folder(&self, id: SessionId) -> Option<teumi_types::folder::SessionFolder> {
        self.inner.saved_folder(id)
    }

    fn save_folder(
        &self,
        id: SessionId,
        folder: teumi_types::folder::SessionFolder,
    ) -> teumi_core::Result<()> {
        self.inner.save_folder(id, folder)
    }

    fn saved_plan_state(&self, id: SessionId) -> teumi_types::PlanState {
        self.inner.saved_plan_state(id)
    }

    fn save_plan_state(
        &self,
        id: SessionId,
        plan_state: teumi_types::PlanState,
    ) -> teumi_core::Result<()> {
        self.inner.save_plan_state(id, plan_state)
    }

    fn save_model_pick(
        &self,
        id: SessionId,
        pick: Option<teumi_types::ModelPick>,
    ) -> teumi_core::Result<()> {
        self.inner.save_model_pick(id, pick)
    }

    async fn fork_at(&self, from: SessionId, turn: Option<u32>) -> teumi_core::Result<SessionId> {
        self.inner.fork_at(from, turn).await
    }
}

// ---------------------------------------------------------------------------
// SessionHandle — one live session
// ---------------------------------------------------------------------------

/// The boxed engine future a `Submit` produces (which `Engine::run_task*`
/// variant to drive for this run).
pub type RunFuture = Pin<Box<dyn Future<Output = teumi_core::Result<RunSummary>> + Send>>;

/// A user-issued `!command` run (PARITY-C), occupying the run slot like a
/// turn but ending with no Notify.
pub type ShellRunFuture =
    Pin<Box<dyn Future<Output = teumi_core::Result<UserShellOutcome>> + Send>>;

/// How a run ended, as the terminal frame sees it. A turn may notify; a
/// shell run never does.
pub enum RunEnd {
    Turn(teumi_core::Result<RunSummary>),
    Shell(teumi_core::Result<UserShellOutcome>),
}

/// Error text for a steer sent while the session has no active run.
pub const STEER_IDLE: &str = "session idle - submit instead";

/// One fanned-out live frame: identity plus the JSON already serialized
/// once at publish (every attached connection sends the same bytes).
#[derive(Clone, Debug)]
pub struct LiveFrame {
    pub session: SessionId,
    pub seq: u64,
    pub json: std::sync::Arc<str>,
}

/// The run occupying a session's run slot.
struct ActiveRun {
    /// Unique per run on its handle; `complete` must present the same one.
    generation: u64,
    task: JoinHandle<()>,
}

/// One live session: broadcast channel + seq counter + run state + the
/// per-session [`Engine`] clone carrying the hub's sinks.
///
/// Field locking discipline: every mutex is short-lived and never held
/// across an await. `seq` guards publish ordering; `run` doubles as the
/// busy flag AND the terminal-frame lock (see [`SessionHandle::complete`]).
///
/// Lock order (outermost first): `run` -> `gate_order` -> `seq` -> every
/// state mutex (`engine`, `tracker`, `text`, `reasoning`, `live_approval`,
/// `usage`, `pending`, labels). Every sink mutates its state and publishes
/// under `seq` in one scope, so a snapshot read under `seq` is consistent
/// with the watermark it reports (LG-d). Nothing takes `run` below `seq`.
pub struct SessionHandle {
    pub id: SessionId,
    tx: broadcast::Sender<LiveFrame>,
    seq: Mutex<u64>,
    /// The active run's task; `Some` = busy. Taken by whoever emits the
    /// terminal frame (interrupt on abort, the run task on completion).
    /// The slot records which run holds it: a run that an interrupt already
    /// ended can still reach `complete` (an abort only lands at an await),
    /// and must not take the slot of the run that started after it (S12).
    run: Mutex<Option<ActiveRun>>,
    /// The generation the next run gets. Read and bumped under the slot lock.
    next_run: AtomicU64,
    /// Set by [`SessionHandle::interrupt`](Self::interrupt) before the
    /// abort lands, so the completing run knows a TurnAborted was already
    /// published on its behalf.
    /// request_id -> decision channel; the engine parks on the receiver
    /// inside its approver (`block_in_place`, the TUI's pattern).
    pending: Mutex<HashMap<String, std::sync::mpsc::Sender<bool>>>,
    /// Orders "insert into pending + publish the request" against
    /// interrupt's "drain pending + publish resolutions + abort": a
    /// request frame can never land after TurnAborted (cycle-3 F3 - the
    /// cycle-2 fix narrowed this race but the drain could still land
    /// between the gate's insert and its publish).
    gate_order: Mutex<()>,
    /// Set by interrupt (under gate_order): gates that arrive afterwards
    /// decline silently instead of publishing into a dead run. Written only
    /// with the run slot held, so an interrupt and a new run's start cannot
    /// interleave their writes (LG-c).
    aborted: AtomicBool,
    /// The last run stopped because its agent went round in circles.
    stuck: AtomicBool,
    /// How the last run ended: its error, or `None` when it went well.
    failed: Mutex<Option<String>>,
    /// When the rate limit that stopped a run ends, as the provider said.
    limit_ends: Mutex<Option<u64>>,
    /// Mirror of the run slot's occupancy, written under the slot lock, so
    /// [`live_state`](Self::live_state) reads it without taking the slot
    /// (the snapshot holds the seq lock and must not nest under the slot).
    busy: AtomicBool,
    /// Set by [`SessionHub::begin_delete`]: no run may start until the
    /// delete settles. Written and read under the run-slot lock.
    deleting: AtomicBool,
    /// A `/rewind` is under way: no run may start.
    rewinding: AtomicBool,
    /// The shared broadcasting store, kept so a submit can re-arm the
    /// adoption pin ([`set_adoption`](Self::set_adoption)).
    shared_store: Arc<dyn SessionStore>,
    /// The session's secrets (`/secret`); its engine's config, providers and
    /// store hold the same list.
    secrets: SessionSecrets,
    /// Approval wait before an auto-deny (injectable for tests; prod = 30s).
    approval_timeout: Mutex<Option<std::time::Duration>>,
    /// Sticky approve-rest (the TUI's `a` answer): every later mutating
    /// call in this session auto-approves.
    allow_rest: AtomicBool,
    /// Tools the user allowed for the rest of the session (the `s`
    /// answer): later calls of these tools auto-approve, in any run.
    allow_tools: Mutex<std::collections::HashSet<String>>,
    /// In a folder of another project than the server's (see `crate::moving`).
    elsewhere: AtomicBool,
    /// The commands and skills of its folder, when that is not the server's.
    commands: Mutex<Option<Vec<teumi_protocol::CommandWire>>>,
    /// Canonical grouped tool view for Snapshot `live`.
    tracker: Mutex<ActivityTracker>,
    /// In-flight streaming buffers (cleared on the `Done` delta).
    text: Mutex<String>,
    reasoning: Mutex<String>,
    /// Approvals awaiting a decision, oldest first (H3b: concurrent child
    /// asks queue here). The Snapshot shows the front
    /// (`live.pending_approval`).
    live_approval: Mutex<VecDeque<PendingApproval>>,
    /// Cumulative provider-reported usage (folded from Usage events).
    usage: Mutex<Usage>,
    /// Status-line labels.
    goal: Mutex<String>,
    /// The persona last switched to (`/agent <name>`, a ConfigPatch
    /// `persona`); `None` until one is set on this server.
    persona: Mutex<Option<String>>,
    /// The config the first persona switch replaced; `None` while no
    /// persona is set. Restored by `persona: ""`.
    persona_base: Mutex<Option<PersonaBase>>,
    /// This session's engine clone (sinks + adoption store wired in
    /// [`SessionHub::ensure_session`]). Mutex-guarded so a concurrent
    /// SetConfig can never interleave with a Submit cloning it.
    engine: Mutex<Engine>,
    /// Steer messages waiting for the run loop (the same inbox as
    /// `engine.config.steer`). Created with the handle; never replaced.
    steer: Arc<SteerInbox>,
    /// Follow-up messages (`Enqueue`), front = next to run. Held across
    /// interrupts; popped only when a run completes successfully. Lock
    /// order: `run` -> `seq` -> `queue`.
    queue: Mutex<VecDeque<String>>,
    /// The queued message whose run is starting: it waits until the run has
    /// it in the log.
    starting: Mutex<Option<String>>,
    /// The waiting messages as they were last saved with the session (see
    /// [`SessionHandle::keep_waiting`], which takes the queue's lock in it).
    waiting_saved: Mutex<Vec<String>>,
    /// The newest `SessionEvent::Plan` this handle has seen via
    /// `on_persisted` (H2b). Read when a plan-phase run completes.
    plan: Mutex<Vec<PlanItem>>,
    /// A proposed plan awaits a decision (H2b). Set when a plan-phase run
    /// completes with a plan; cleared only by `decide_plan`.
    plan_pending: AtomicBool,
    /// What was last saved of the phase and the plan that waits.
    plan_state_saved: Mutex<teumi_types::PlanState>,
    /// The last context gauge computed for this session (H9b). `None`
    /// until a run or a `Compact` on this handle computes one. Written
    /// under the seq lock together with its `ContextChanged` frame.
    context: Mutex<Option<ContextGauge>>,
    /// Changed paths in the working tree after the last run (`git status
    /// --porcelain` lines); `None` until counted and for a non-git dir.
    /// Written under the seq lock together with its `WorkspaceChanged`.
    workspace_dirty: Mutex<Option<u32>>,
    /// The armed scheduled wake (H5a), if any. Written under the seq lock
    /// together with its `WakeChanged` frame (see `arm_wake`).
    wake: Mutex<Option<ArmedWake>>,
    /// The labels of the `/subtask`s at work. The user gave them their task,
    /// so they outlive the run beside them and may ask at any time.
    subtasks: Mutex<Vec<String>>,
}

/// What a pause or an interrupt says when no run is active.
pub(crate) const NOTHING_RUNS: &str = "nothing is running";

/// Subtasks a session may have at work at once.
const MAX_SUBTASKS: usize = 4;

/// One `/subtask` at work (see [`SessionHandle::subtask_slot`]).
pub(crate) struct SubtaskSlot {
    handle: Arc<SessionHandle>,
    pub label: String,
}

impl Drop for SubtaskSlot {
    fn drop(&mut self) {
        let left = {
            let mut subtasks = lock(&self.handle.subtasks);
            if let Some(at) = subtasks.iter().position(|label| *label == self.label) {
                subtasks.remove(at);
            }
            subtasks.len()
        };
        if left == 0 && !self.handle.busy.load(Ordering::Relaxed) {
            self.handle.set_paused(false);
        }
    }
}

/// What a session's config held before its first persona switch, so
/// `persona: ""` can put it back exactly (the persona's system prompt, model,
/// provider and the allow/deny entries it added).
#[derive(Clone)]
struct PersonaBase {
    system: String,
    role_prompt: String,
    model: String,
    provider: String,
    selector: Arc<dyn teumi_core::ModelSelector>,
    tier_fallbacks: Option<Arc<teumi_core::TierFallbacks>>,
    /// The selector a persona's own model put in place, while it stands: a
    /// `/model` pick made since is not a persona's to undo.
    forced: Option<Arc<dyn teumi_core::ModelSelector>>,
    allow: Vec<String>,
    deny: Vec<String>,
}

/// Held while a session is rewound (see [`SessionHandle::fence_for_rewind`]).
pub struct RewindFence(Arc<SessionHandle>);

impl Drop for RewindFence {
    fn drop(&mut self) {
        self.0.rewinding.store(false, Ordering::Relaxed);
    }
}

impl SessionHandle {
    /// Locked access to the session's engine.
    pub fn engine_cell(&self) -> MutexGuard<'_, Engine> {
        lock(&self.engine)
    }

    /// A provider reload (see [`SessionHub::apply_reload`]) for this session.
    fn adopt_reload(&self, fresh: &Engine) {
        let adopted = {
            let mut slot = self.engine_cell();
            // The session's own providers sit behind its secrets.
            let mut fresh = fresh.clone();
            for provider in fresh.providers.values_mut() {
                *provider = self.secrets.guard_provider(Arc::clone(provider));
            }
            adopt_reload(&mut slot, &fresh)
        };
        if adopted {
            self.publish(Payload::ConfigChanged {
                patch: ConfigPatch {
                    serving: Some(self.serving()),
                    ..ConfigPatch::default()
                },
            });
        }
    }

    /// Set the adoption pin, with which the next engine `create_session` on
    /// this handle adopts this session, or clear it. The pin is single-use: after a first run
    /// that wrote no event, a later submit on the still-empty session would
    /// otherwise open a second session id with no live handle (LG-e).
    /// Called before each submit to a known session; clones already taken
    /// by running engines keep their own store.
    pub fn set_adoption(&self, adopt: bool) {
        let mut engine = self.engine_cell();
        engine.store = self.secrets.guard_store(PinnedCreateStore::new(
            Arc::clone(&self.shared_store),
            adopt.then_some(self.id),
        ));
    }

    /// The engine for agents the user starts beside the session's runs. A
    /// session it creates is the agent's own, also while this one is empty
    /// and waits to be adopted by its first run.
    pub(crate) fn engine_beside(&self) -> Engine {
        let mut engine = self.engine_cell().clone();
        let store = PinnedCreateStore::new(Arc::clone(&self.shared_store), None);
        engine.store = self.secrets.guard_store(store);
        engine
    }

    /// Assign the next seq and broadcast. The seq lock spans the send so
    /// concurrent publishers cannot reorder frames.
    pub fn publish(&self, payload: Payload) {
        let mut seq = lock(&self.seq);
        self.publish_locked(&mut seq, payload);
    }

    /// Publish while the caller holds the seq lock (and has already applied
    /// the state change the frame reports, under that same lock).
    fn publish_locked(&self, seq: &mut u64, payload: Payload) {
        *seq += 1;
        // Serialize ONCE for all viewers (2026-11-12 audit: the broadcast
        // used to deep-clone the Frame per subscriber and every connection
        // re-serialized it; large ToolResult events multiplied by viewer
        // count). No viewers = no serialization either.
        if self.tx.receiver_count() > 0 {
            let frame = Frame::event(Some(self.id), *seq, payload);
            let frame = self.secrets.clean(&frame).unwrap_or(frame);
            if let Ok(json) = serde_json::to_string(&frame) {
                let _ = self.tx.send(LiveFrame {
                    session: self.id,
                    seq: *seq,
                    json: std::sync::Arc::from(json.as_str()),
                });
            }
        }
    }

    /// Send every attached client the whole conversation again: a rewind
    /// changed what came before. The caller holds the append lock, so
    /// `events` is the log as of this frame.
    pub fn publish_snapshot(&self, events: Vec<SessionEvent>) {
        let mut seq = lock(&self.seq);
        *lock(&self.plan) = teumi_types::newest_plan(&events).to_vec();
        self.plan_pending.store(false, Ordering::Relaxed);
        self.keep_plan_state();
        self.publish_events(&mut seq, events);
    }

    fn publish_events(&self, seq: &mut u64, events: Vec<SessionEvent>) {
        let payload = Payload::Snapshot {
            session_id: self.id,
            last_seq: *seq + 1,
            events,
            live: self.live_state(),
        };
        self.publish_locked(seq, payload);
    }

    /// Send the conversation again as it is, because a value in it became a
    /// secret: the clients still show it. `events` as for
    /// [`publish_snapshot`](Self::publish_snapshot).
    pub fn publish_hidden(&self, events: Vec<SessionEvent>) {
        self.publish_events(&mut lock(&self.seq), events);
    }

    /// The session's secrets (`/secret`).
    pub fn secrets(&self) -> &SessionSecrets {
        &self.secrets
    }

    /// Keep runs from starting while the session is rewound; refused while
    /// one is active. Lifted when the guard drops.
    pub fn fence_for_rewind(self: &Arc<Self>) -> Result<RewindFence, String> {
        let slot = lock(&self.run);
        if slot.is_some() {
            return Err("a run is active; stop it first, then rewind".to_string());
        }
        if self.deleting.load(Ordering::Relaxed) || self.rewinding.swap(true, Ordering::Relaxed) {
            return Err("the session is being rewound or deleted".to_string());
        }
        Ok(RewindFence(Arc::clone(self)))
    }

    /// Room for one more `/subtask`, under `label`, until the slot drops.
    pub(crate) fn subtask_slot(self: &Arc<Self>, label: String) -> Result<SubtaskSlot, String> {
        let subtasks = lock(&self.subtasks);
        let own = |label: &&String| !label.starts_with(teumi_types::WORKFLOW_AGENT);
        if subtasks.iter().filter(own).count() >= MAX_SUBTASKS {
            return Err(format!(
                "{MAX_SUBTASKS} subtasks are at work already; wait for one or stop one in /tasks"
            ));
        }
        drop(subtasks);
        Ok(self.beside(label))
    }

    /// The same for an agent of a workflow, which counts its own.
    pub(crate) fn beside(self: &Arc<Self>, label: String) -> SubtaskSlot {
        lock(&self.subtasks).push(label.clone());
        SubtaskSlot {
            handle: Arc::clone(self),
            label,
        }
    }

    /// Refuses what a `/subtask` at work would trip over.
    pub(crate) fn no_subtasks(&self) -> Result<(), String> {
        match lock(&self.subtasks).first() {
            Some(label) => Err(format!("{label} is at work; wait for it or stop it first")),
            None => Ok(()),
        }
    }

    /// Refuses what a sub-agent that goes on beside the conversation would
    /// trip over.
    pub(crate) fn no_helpers(&self) -> Result<(), String> {
        let helpers = Arc::clone(&self.engine_cell().config.background_subagents);
        let helpers = lock(&helpers);
        let at_work = helpers.values().find(|helper| {
            helper.lead == Some(self.id)
                && matches!(helper.status, teumi_core::BackgroundStatus::Running)
        });
        match at_work {
            Some(helper) => Err(format!(
                "the helper {} is at work; wait for it or stop it first",
                helper.label
            )),
            None => Ok(()),
        }
    }

    /// Where the session works now (see `crate::moving`).
    pub(crate) fn set_place(&self, opened: &crate::moving::Opened) {
        self.elsewhere.store(opened.elsewhere, Ordering::Relaxed);
        *lock(&self.commands) = opened.commands.clone();
    }

    /// Whether the user said "allow for this session" to anything.
    pub(crate) fn has_allowed(&self) -> bool {
        !lock(&self.allow_tools).is_empty()
    }

    /// Takes back "allow for this session".
    pub(crate) fn forget_allowed(&self) {
        lock(&self.allow_tools).clear();
    }

    /// The persona the session works as.
    pub(crate) fn persona_name(&self) -> Option<String> {
        lock(&self.persona).clone()
    }

    /// Ends the persona the session works as, if any.
    pub(crate) fn drop_persona(&self) {
        if self.persona_name().is_none() {
            return;
        }
        let patch = ConfigPatch {
            persona: Some(String::new()),
            ..ConfigPatch::default()
        };
        if let Err(error) = self.apply_config(&patch) {
            tracing::warn!(session = %self.id, %error, "the persona stays");
        }
    }

    /// Whether `agent` is a `/subtask` at work.
    fn is_subtask(&self, agent: Option<&str>) -> bool {
        agent.is_some_and(|agent| lock(&self.subtasks).iter().any(|label| label == agent))
    }

    /// Hold the session's agents, or let them go on (`/pause`).
    pub fn pause(&self, paused: bool) -> Result<(), String> {
        let slot = lock(&self.run);
        if paused && slot.is_none() && lock(&self.subtasks).is_empty() {
            return Err(NOTHING_RUNS.to_string());
        }
        self.set_paused(paused);
        drop(slot);
        Ok(())
    }

    fn set_paused(&self, paused: bool) {
        let gate = self.engine_cell().config.pause.clone();
        let mut seq = lock(&self.seq);
        if gate.set(paused) {
            self.publish_locked(&mut seq, Payload::PauseChanged { paused });
        }
    }

    /// Deny the approvals that wait, but for those of a `/subtask`: it goes
    /// on without the run (caller holds `gate_order` and the seq lock).
    fn deny_parked_locked(&self, seq: &mut u64) {
        self.deny_locked(seq, |agent| !self.is_subtask(agent));
    }

    /// Deny the approvals that wait and whose agent `whose` picks (caller
    /// holds `gate_order` and the seq lock).
    fn deny_locked(&self, seq: &mut u64, whose: impl Fn(Option<&str>) -> bool) {
        let mut asked = lock(&self.live_approval);
        asked.retain(|ask| !whose(ask.agent.as_deref()));
        let kept: Vec<String> = asked.iter().map(|ask| ask.request_id.clone()).collect();
        drop(asked);
        let mut denied = Vec::new();
        lock(&self.pending).retain(|request_id, respond| {
            let keep = kept.contains(request_id);
            if !keep {
                let _ = respond.send(false);
                denied.push(request_id.clone());
            }
            keep
        });
        for request_id in denied {
            self.publish_locked(
                seq,
                Payload::ApprovalResolved {
                    request_id,
                    decision: Decision::Deny,
                },
            );
        }
    }

    /// The seq watermark a Snapshot should carry.
    pub fn current_seq(&self) -> u64 {
        *lock(&self.seq)
    }

    /// The seq watermark and the live state, read under ONE seq-lock scope.
    /// Every sink applies its state change and publishes under the seq lock,
    /// so the live state here includes exactly the frames at or below the
    /// returned watermark: a client that applies the snapshot and then only
    /// frames with `seq > watermark` neither loses nor repeats a delta.
    pub fn snapshot_point(&self) -> (u64, LiveState) {
        let seq = lock(&self.seq);
        let watermark = *seq;
        let live = self.live_state();
        (watermark, live)
    }

    /// Subscribe to this session's frame stream (attach step 1: subscribe
    /// BEFORE loading the snapshot so no live frame is missed).
    pub fn subscribe(&self) -> broadcast::Receiver<LiveFrame> {
        self.tx.subscribe()
    }

    /// Busy = a run task is parked in the slot.
    pub fn is_busy(&self) -> bool {
        lock(&self.run).is_some()
    }

    /// The working dir this session's engine runs in (worktree tasks run
    /// inside their worktree).
    pub fn working_dir(&self) -> PathBuf {
        lock(&self.engine).config.working_dir.clone()
    }

    /// The live (non-persisted) half of a snapshot.
    pub fn live_state(&self) -> LiveState {
        // The effective config is the source of truth for the mode,
        // sandbox, phase and allow/deny lists (apply_config writes it, the
        // session's engine clone carries it). Copy them out and drop the
        // engine lock before taking the tracker lock.
        let (approval_mode, sandbox, allow, deny, rules, phase, effort, reasoning_summary) = {
            let engine = self.engine_cell();
            let config = &engine.config;
            (
                Some(mode_wire(config.approval_mode())),
                Some(config.sandbox),
                config.approvals.allow.clone(),
                config.approvals.deny.clone(),
                config
                    .approvals
                    .rules
                    .rules()
                    .iter()
                    .map(rule_wire)
                    .collect::<Vec<_>>(),
                Some(config.phase),
                config.effort,
                config.reasoning_summary,
            )
        };
        // The context cap and compaction knobs, read under one engine lock
        // that is dropped before the tracker lock (as above).
        let (max_input_tokens, auto_compact, compact_threshold, style) = {
            let engine = self.engine_cell();
            let config = &engine.config;
            (
                engine.context_window(0),
                config.compaction.enabled,
                config.compaction.threshold_frac,
                config.style.as_ref().map(|s| s.name.clone()),
            )
        };
        let serving = self.serving();
        let remembered = self.remembered();
        let paused = self.engine_cell().config.pause.is_paused();
        let folder = self.working_dir().display().to_string();
        let tracker = lock(&self.tracker);
        let approvals: Vec<PendingApproval> = lock(&self.live_approval).iter().cloned().collect();
        let live = LiveState {
            secrets: self.secrets.names(),
            paused,
            approval_mode,
            remembered,
            sandbox,
            allow,
            deny,
            rules,
            phase,
            effort,
            reasoning_summary,
            roles: self.engine_cell().config.roles.clone(),
            max_input_tokens: Some(max_input_tokens),
            auto_compact: Some(auto_compact),
            compact_threshold: Some(compact_threshold),
            trim_output: Some(teumi_tools::compress::enabled()),
            plan_pending: self.plan_pending.load(Ordering::Relaxed),
            running: self.busy.load(Ordering::Relaxed),
            streaming_text: lock(&self.text).clone(),
            streaming_reasoning: lock(&self.reasoning).clone(),
            turn_tools: tracker.turn_tools.clone(),
            subagents: tracker.subagents.iter().map(WireSwarmRow::from).collect(),
            past_subagents: tracker.past.iter().map(WireSwarmRow::from).collect(),
            screen: tracker.screen.clone(),
            pending_approval: approvals.first().cloned(),
            // The whole queue rides along only when the single field cannot
            // say it all (S6): a client that attaches while two are queued
            // gets no second ApprovalRequested.
            pending_approvals: if approvals.len() > 1 {
                approvals
            } else {
                Vec::new()
            },
            cumulative_usage: *lock(&self.usage),
            model: serving.model,
            provider: serving.provider,
            model_auto: serving.auto,
            goal: lock(&self.goal).clone(),
            persona: lock(&self.persona).clone(),
            style,
            queued: lock(&self.queue).iter().cloned().collect(),
            context: lock(&self.context).map(|gauge| ContextGaugeWire {
                used: gauge.used,
                window: gauge.window,
            }),
            workspace_dirty: *lock(&self.workspace_dirty),
            wake: self.wake_wire(),
            jobs: teumi_core::jobs::list(self.id),
            folder: Some(folder),
            commands: lock(&self.commands).clone(),
        };
        self.secrets.clean(&live).unwrap_or(live)
    }

    /// Delta sink: convert to the wire form, buffer the streaming state,
    /// clear buffers on `Done` (the per-turn boundary), publish.
    pub fn on_stream_delta(&self, delta: StreamDelta) {
        // Buffer mutation and publish share one seq scope (see snapshot_point).
        match WireDelta::from_core(&delta) {
            Some(WireDelta::Text { text }) => {
                let mut seq = lock(&self.seq);
                if self.stopped_locked(&seq) {
                    return;
                }
                lock(&self.text).push_str(&text);
                self.publish_locked(
                    &mut seq,
                    Payload::Delta {
                        delta: WireDelta::Text { text },
                    },
                );
            }
            Some(WireDelta::Reasoning { text }) => {
                let mut seq = lock(&self.seq);
                if self.stopped_locked(&seq) {
                    return;
                }
                lock(&self.reasoning).push_str(&text);
                self.publish_locked(
                    &mut seq,
                    Payload::Delta {
                        delta: WireDelta::Reasoning { text },
                    },
                );
            }
            Some(WireDelta::Done) => {
                let mut seq = lock(&self.seq);
                *lock(&self.text) = String::new();
                *lock(&self.reasoning) = String::new();
                lock(&self.tracker).clear_turn();
                self.publish_locked(
                    &mut seq,
                    Payload::Delta {
                        delta: WireDelta::Done,
                    },
                );
            }
            // Transient: nothing to buffer, a late joiner never needs it. The
            // turn starts over, so what it streamed goes.
            Some(delta @ WireDelta::Retrying { .. }) => {
                let mut seq = lock(&self.seq);
                lock(&self.text).clear();
                lock(&self.reasoning).clear();
                if !self.stopped_locked(&seq) {
                    self.publish_locked(&mut seq, Payload::Delta { delta });
                }
            }
            // `ToolCallReady` never reaches sinks (engine intercepts it).
            None => {}
        }
    }

    /// Whether the run was interrupted, and its `TurnAborted` is out or
    /// next. Its task goes on until it waits for something: denied its
    /// approval, it starts the next tools first. Clients take a tool's start
    /// or a piece of text for a run in progress, and none would ever end, so
    /// what such a run still says is dropped. (`interrupt` sets the flag
    /// before it takes the seq lock, which the caller holds.)
    fn stopped_locked(&self, _seq: &u64) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }

    /// The turn is over: its tools are in the log, and its sub-agents join
    /// the ones of the turns before, as every client does with them.
    fn end_tracked_turn(&self) {
        let mut tracker = lock(&self.tracker);
        tracker.clear_turn();
        tracker.keep_agents();
    }

    /// Lists sub-agents that an earlier server process ran, read from their
    /// logs, before any that ran since.
    pub fn recall_agents(&self, mut rows: Vec<SwarmRow>) {
        let mut tracker = lock(&self.tracker);
        let known = |row: &SwarmRow| {
            let mut all = tracker.past.iter().chain(&tracker.subagents);
            all.any(|other| other.session_id == row.session_id)
        };
        rows.retain(|row| !known(row));
        rows.append(&mut tracker.past);
        tracker.past = rows;
    }

    /// Tool-activity sink: feed the session's tracker, publish.
    pub fn on_tool_activity(&self, activity: ToolActivity) {
        let mut seq = lock(&self.seq);
        if matches!(activity, ToolActivity::Start { .. }) && self.stopped_locked(&seq) {
            return;
        }
        lock(&self.tracker).on_tool(&activity);
        // H3d: a background child's settlement is pushed (AgentFinished plus
        // its Notify) instead of being a swarm-row change.
        if let ToolActivity::BackgroundFinished {
            id,
            label,
            ok,
            brief,
        } = &activity
        {
            self.publish_locked(
                &mut seq,
                Payload::AgentFinished {
                    agent: id.clone(),
                    ok: *ok,
                    brief: brief.clone(),
                },
            );
            self.publish_locked(
                &mut seq,
                Payload::Notify {
                    kind: if *ok {
                        NotifyKind::Done
                    } else {
                        NotifyKind::Failed
                    },
                    text: notify_agent_text(label, *ok),
                },
            );
            return;
        }
        self.publish_locked(
            &mut seq,
            Payload::Tool {
                activity: WireToolActivity::from(&activity),
            },
        );
    }

    /// What the running command `call_id` printed last: kept for whoever
    /// attaches while it runs, and published.
    pub fn on_tool_output(&self, call_id: &str, text: &str) {
        let mut seq = lock(&self.seq);
        if self.stopped_locked(&seq) || !lock(&self.tracker).on_output(call_id, text) {
            return;
        }
        self.publish_locked(
            &mut seq,
            Payload::ToolOutput {
                call_id: call_id.to_string(),
                text: text.to_string(),
            },
        );
    }

    /// The session approver (Ask mode). Sticky allow-rest short-circuits;
    /// otherwise register the request, broadcast it to every attached
    /// client, and park the engine task on a sync channel until a client
    /// answers (or an interrupt drains the pending map with denials, or
    /// the approval timeout elapses (10 minutes by default,
    /// `TEUMI_APPROVAL_TIMEOUT_SECS`, 0 = never) — an unanswered request
    /// cannot wedge the session forever).
    /// Override the approval wait (tests: prove the timeout path without
    /// a 30s sleep).
    pub fn set_approval_timeout(&self, timeout: std::time::Duration) {
        *lock(&self.approval_timeout) = Some(timeout);
    }

    /// Never auto-deny an unanswered approval (the default is
    /// [`DEFAULT_APPROVAL_TIMEOUT`]).
    pub fn clear_approval_timeout(&self) {
        *lock(&self.approval_timeout) = None;
    }

    fn approval_timeout(&self) -> Option<std::time::Duration> {
        *lock(&self.approval_timeout)
    }

    /// `agent` is `Some(label)` for a delegated child's ask (H3b). A child
    /// ask is honoured only while the run is live: a background child that
    /// outlives its parent run is refused, never parked. Top-level asks come
    /// from the run itself, so they skip that check.
    pub fn approve_gate(&self, call: &ToolCall, agent: Option<&str>) -> bool {
        // `/init` and `/learn` ask before each write, whatever was allowed,
        // and so does a run that wants the user's screen or saves a lesson.
        let lesson = call.name == lessons::ASK;
        // The work is done: no message waits for this, and nobody is asked who
        // is not there.
        if lesson && (self.tx.receiver_count() == 0 || !lock(&self.queue).is_empty()) {
            teumi_core::note_approval_denial(teumi_core::ApprovalDenial::NotShown);
            return false;
        }
        let always = asks_the_owner(&call.name)
            || teumi_core::instructions::asks_first(Some(self.id), &call.name, &call.arguments);
        if !always
            && agent.is_none()
            && (self.allow_rest.load(Ordering::Relaxed)
                || lock(&self.allow_tools).contains(&call.name))
        {
            return true;
        }
        let approval_timeout = match (self.approval_timeout(), lesson) {
            (wait, false) => wait,
            (wait, true) => Some(wait.map_or(lessons::WAIT, |wait| wait.min(lessons::WAIT))),
        };
        let deadline_ms =
            approval_timeout.map(|t| unix_ms_now().saturating_add(t.as_millis() as u64));
        let request_id = format!("req-{}", Uuid::new_v4());
        let (respond, receive) = std::sync::mpsc::channel::<bool>();
        // The insert + publish pair is atomic against interrupt(): if the
        // run was already aborted (slot taken), the request is never
        // published at all; otherwise any interrupt drain is ordered
        // AFTER this publish, so the client sees request -> resolution ->
        // abort, never request-after-abort (cycle-3 F3).
        let order_guard = lock(&self.gate_order);
        let subtask = self.is_subtask(agent);
        if !subtask && self.aborted.load(Ordering::Relaxed) {
            // Interrupt already published its resolutions + abort: a late
            // gate must not re-open the strip (cycle-3 F3).
            return false;
        }
        if !subtask && agent.is_some() && !self.busy.load(Ordering::Relaxed) {
            // The run ended (complete() clears `busy` under gate_order):
            // no approver may outlive its run.
            return false;
        }
        if !always
            && (self.allow_rest.load(Ordering::Relaxed)
                || lock(&self.allow_tools).contains(&call.name))
        {
            // Sticky allow-all of this run covers its children too: they
            // all ask through this one gate, and so does a tool the user
            // allowed for the session.
            return true;
        }
        {
            let mut seq = lock(&self.seq);
            lock(&self.pending).insert(request_id.clone(), respond);
            lock(&self.live_approval).push_back(PendingApproval {
                request_id: request_id.clone(),
                call: call.clone(),
                agent: agent.map(str::to_string),
                deadline_ms,
            });
            self.publish_locked(
                &mut seq,
                Payload::ApprovalRequested {
                    request_id: request_id.clone(),
                    call: call.clone(),
                    agent: agent.map(str::to_string),
                    deadline_ms,
                },
            );
            self.publish_locked(
                &mut seq,
                Payload::Notify {
                    kind: NotifyKind::Approval,
                    text: notify_approval_text(&call.name),
                },
            );
        }
        drop(order_guard);
        // The whole round-trip is blocking inside an async context:
        // block_in_place frees the runtime's other workers while this task
        // waits for a decision.
        // A TIMEOUT is a Deny the client never saw resolved: without the
        // frame the desktop's approval strip stays up on a dead request
        // until the next abort (cycle-2 audit M2). An explicit resolve()
        // publishes its own echo - only the timeout path publishes here.
        use std::sync::mpsc::RecvTimeoutError;
        let (allowed, timed_out) = tokio::task::block_in_place(|| match approval_timeout {
            Some(limit) => match receive.recv_timeout(limit) {
                Ok(allowed) => (allowed, false),
                Err(RecvTimeoutError::Timeout) => (false, true),
                Err(RecvTimeoutError::Disconnected) => (false, false),
            },
            None => (receive.recv().unwrap_or(false), false),
        });
        if !allowed {
            // The engine words the tool result from this (it runs on this
            // same thread): a timeout is not a denial by the user.
            teumi_core::note_approval_denial(if timed_out {
                teumi_core::ApprovalDenial::TimedOut
            } else {
                teumi_core::ApprovalDenial::Denied
            });
        }
        {
            let mut seq = lock(&self.seq);
            let was_resolved = lock(&self.pending).remove(&request_id).is_none();
            lock(&self.live_approval).retain(|p| p.request_id != request_id);
            if timed_out && !was_resolved {
                self.publish_locked(
                    &mut seq,
                    Payload::ApprovalResolved {
                        request_id: request_id.clone(),
                        decision: teumi_protocol::Decision::Deny,
                    },
                );
            }
        }
        allowed
    }

    /// The waiting request, when it is one of [`asks_the_owner`].
    pub(crate) fn asked_of_owner(&self, request_id: &str) -> Option<String> {
        let asked = lock(&self.live_approval);
        let it = asked.iter().find(|p| p.request_id == request_id)?;
        asks_the_owner(&it.call.name).then(|| it.call.name.clone())
    }

    /// Whether the patch newly lets runs use the user's screen unasked.
    pub(crate) fn gives_the_screen(&self, patch: &ConfigPatch) -> bool {
        let engine = self.engine_cell();
        let approvals = &engine.config.approvals;
        let allows = |rule: &&RuleWire| rule.effect == "allow";
        let new = patch.rules.iter().flatten().filter(allows);
        let new = new.filter(|rule| {
            let has = |r: &Rule| r.effect == RuleEffect::Allow && r.spec() == rule.spec.trim();
            !approvals.rules.rules().iter().any(has)
        });
        let names = patch.allow.iter().flatten();
        new.map(|rule| rule.spec.split('(').next().unwrap_or_default().trim())
            .chain(
                names
                    .map(String::as_str)
                    .filter(|name| !approvals.allow.iter().any(|have| have == name)),
            )
            .any(|name| {
                engine
                    .tools
                    .get(name)
                    .is_some_and(|tool| tool.screen().is_some())
            })
    }

    /// Apply a client's decision (first responder wins). `AllowAll` also
    /// sets the sticky allow-rest flag. Broadcasts the resolution so every
    /// attached client sees it.
    pub fn resolve(&self, request_id: &str, decision: Decision) -> Result<(), String> {
        let mut seq = lock(&self.seq);
        let respond = lock(&self.pending)
            .remove(request_id)
            .ok_or_else(|| format!("unknown or already-resolved request id {request_id}"))?;
        // A yes to one of these is for that one and nothing wider.
        let decision = match decision {
            Decision::Deny => decision,
            _ if self.asked_of_owner(request_id).is_some() => Decision::AllowOnce,
            _ => decision,
        };
        if decision == Decision::AllowAll {
            self.allow_rest.store(true, Ordering::Relaxed);
        }
        if decision == Decision::AllowTool {
            if let Some(tool) = lock(&self.live_approval)
                .iter()
                .find(|p| p.request_id == request_id)
                .map(|p| p.call.name.clone())
            {
                lock(&self.allow_tools).insert(tool);
            }
        }
        // Saved before the call is let go, so a run of the same command
        // right behind it already finds the entry.
        let kept = (decision == Decision::AllowCommand).then(|| self.remember_command(request_id));
        lock(&self.live_approval).retain(|p| p.request_id != request_id);
        let _ = respond.send(decision != Decision::Deny);
        self.publish_locked(
            &mut seq,
            Payload::ApprovalResolved {
                request_id: request_id.to_string(),
                // The older word: what a client learns here is that the
                // call runs, and one that predates remembered commands
                // could not read the frame.
                decision: match decision {
                    Decision::AllowCommand => Decision::AllowOnce,
                    other => other,
                },
            },
        );
        match kept {
            Some(Ok(entries)) => self.publish_locked(
                &mut seq,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        remembered: Some(entries),
                        ..ConfigPatch::default()
                    },
                },
            ),
            Some(Err(why)) => self.publish_locked(
                &mut seq,
                Payload::Note {
                    text: format!("allowed once, not remembered: {why}"),
                },
            ),
            None => {}
        }
        Ok(())
    }

    /// Keep the command of the waiting request `request_id` for the
    /// project; returns the project's entries.
    fn remember_command(&self, request_id: &str) -> Result<Vec<String>, String> {
        let command = lock(&self.live_approval)
            .iter()
            .find(|p| p.request_id == request_id && p.call.name == "bash")
            .and_then(|p| p.call.arguments.get("command")?.as_str().map(String::from))
            .ok_or("only a shell command can be remembered")?;
        let (store, dir) = {
            let config = &self.engine_cell().config;
            (config.remembered.clone(), config.working_dir.clone())
        };
        if store.allows(&dir, &command) {
            return Ok(store.list(&dir));
        }
        store.remember(&dir, &command)
    }

    /// The commands remembered for the session's project; `None` when this
    /// server keeps none.
    pub fn remembered(&self) -> Option<Vec<String>> {
        let (store, dir) = {
            let config = &self.engine_cell().config;
            (config.remembered.clone(), config.working_dir.clone())
        };
        store.is_kept().then(|| store.list(&dir))
    }

    /// Abort the active run. Publishes `TurnAborted` exactly once (the
    /// aborted task's own completion path is suppressed via the slot), and
    /// denies every pending approval so a parked approver always releases
    /// — even in the degenerate no-run case, which must not leave a
    /// blocking approver wedged. Returns whether a run was aborted.
    pub fn interrupt(&self) -> bool {
        // The run slot stays locked for the whole interrupt, including the
        // `aborted` store: start_run takes the same lock, so a new run can
        // never start between taking the slot and marking it aborted (LG-c;
        // the old ordering let the new run inherit aborted = true).
        let mut slot = lock(&self.run);
        let task = slot.take();
        let had_run = task.is_some();
        self.busy.store(false, Ordering::Relaxed);
        if let Some(run) = task {
            run.task.abort();
        }
        // Publish each drained gate's resolution BEFORE TurnAborted so a
        // client never renders a phantom approval for an already-dead run
        // (the gate task could otherwise publish ApprovalRequested after
        // the abort - cycle-2 audit M3).
        // The gate_order lock spans drain + resolutions + the abort frame:
        // a gate either published before we locked (we drain its echo) or
        // sees the empty run slot and publishes nothing (cycle-3 F3).
        let order_guard = lock(&self.gate_order);
        self.aborted.store(true, Ordering::Relaxed);
        // Steers the run did not read go back to whoever stopped it; the
        // queue, if any, stays as it is.
        let unread = self.steer.drain();
        self.keep_waiting();
        let mut seq = lock(&self.seq);
        self.deny_parked_locked(&mut seq);
        if had_run {
            self.end_tracked_turn();
            self.publish_locked(&mut seq, Payload::TurnAborted { unread });
        }
        drop(seq);
        self.set_paused(false);
        drop(order_guard);
        drop(slot);
        had_run
    }

    /// Steer one of this session's live sub-agents (H3d; see
    /// [`teumi_core::subagent::steer_agent`]). Errors when `agent` is not live.
    pub fn steer_agent(&self, agent: &str, text: String) -> Result<(), String> {
        teumi_core::subagent::steer_agent(self.id, agent, text)
    }

    /// Stop one of this session's live sub-agents (H3d; see
    /// [`teumi_core::subagent::kill_agent`]). Errors when `agent` is not live.
    pub fn kill_agent(&self, agent: &str) -> Result<(), String> {
        let label = teumi_core::subagent::kill_agent(self.id, agent)?;
        self.withdraw_asks_of(&label);
        Ok(())
    }

    /// Deny what the agent `label` asks right now: it is being stopped, and
    /// would wait for the answer first.
    pub(crate) fn withdraw_asks_of(&self, label: &str) {
        let _order = lock(&self.gate_order);
        let mut seq = lock(&self.seq);
        self.deny_locked(&mut seq, |agent| agent == Some(label));
    }

    /// Queue a steer for the active run and echo it to subscribers. Holds
    /// the run slot across the push and the publish, so an interrupt either
    /// sees the message (and hands it back) or the steer sees no run.
    pub fn steer_message(&self, text: String) -> Result<(), String> {
        let slot = lock(&self.run);
        if slot.is_none() {
            return Err(STEER_IDLE.to_string());
        }
        self.steer.push(text.clone());
        self.keep_waiting();
        let mut seq = lock(&self.seq);
        self.publish_locked(&mut seq, Payload::Steered { text });
        drop(seq);
        drop(slot);
        Ok(())
    }

    /// The session's title from the store, for the done `Notify`. An async
    /// read: callers must hold no hub lock. `None` when the store has no
    /// such session or the read fails (the done text then uses the id).
    pub async fn notify_title(&self) -> Option<String> {
        match self.shared_store.list().await {
            Ok(metas) => metas
                .into_iter()
                .find(|meta| meta.id == self.id)
                .map(|meta| meta.title),
            Err(error) => {
                tracing::warn!(session = %self.id, %error, "notify title read failed");
                None
            }
        }
    }

    /// The run task calls this after its engine future settles. Whoever
    /// successfully takes the run slot owns the terminal frame; if
    /// [`interrupt`](Self::interrupt) already took it, TurnAborted was
    /// published there and this is a no-op. `title` is the session title
    /// read by [`notify_title`](Self::notify_title) before the slot is taken.
    ///
    /// Returns the front queued message when the run SUCCEEDED and the queue
    /// was non-empty (it is popped and `QueueChanged` is published under the
    /// same locks as TurnDone). The caller must start it after this returns:
    /// every lock and the run slot are released by then. Failed and aborted
    /// runs return `None` and leave the queue intact.
    ///
    /// `generation` names the run that is completing (see [`ActiveRun`]). A
    /// slot that is empty, or held by another run, means an interrupt already
    /// published this run's TurnAborted: nothing is taken or published.
    pub(crate) fn complete(
        &self,
        generation: u64,
        end: RunEnd,
        title: Option<String>,
    ) -> Option<String> {
        let mut slot = lock(&self.run);
        // Interrupted: the slot (and the terminal frame) went to the
        // interrupt, and a newer run may hold the slot by now (S12).
        if slot.as_ref().map(|run| run.generation) != Some(generation) {
            return None;
        }
        *slot = None;
        // Run end (H3b): clear `busy` and deny every parked ask under
        // gate_order, so a background child asking after this point is
        // refused by approve_gate and none parked here outlives the run.
        let order_guard = lock(&self.gate_order);
        self.busy.store(false, Ordering::Relaxed);
        let mut seq = lock(&self.seq);
        self.deny_parked_locked(&mut seq);
        drop(order_guard);
        // The slot stays locked through the terminal frame, so a run that
        // starts next cannot publish ahead of this turn's end.
        // Clear the live buffers on the terminal frame: a provider error
        // after text deltas otherwise leaves the stale prefix glued to the
        // NEXT turn's stream for every late attacher (cycle-2 audit L1).
        lock(&self.text).clear();
        lock(&self.reasoning).clear();
        self.end_tracked_turn();
        *lock(&self.failed) = match &end {
            RunEnd::Turn(Err(error)) | RunEnd::Shell(Err(error)) => Some(error.to_string()),
            _ => None,
        };
        let stuck = matches!(&end, RunEnd::Turn(Ok(summary)) if summary.stuck());
        self.stuck.store(stuck, Ordering::Relaxed);
        let looping = lock(&self.wake)
            .as_ref()
            .is_some_and(|armed| armed.wire.rounds > 0);
        if lock(&self.subtasks).is_empty() && self.engine_cell().config.pause.set(false) {
            self.publish_locked(&mut seq, Payload::PauseChanged { paused: false });
        }
        match end {
            RunEnd::Shell(Ok(outcome)) => {
                // A refused command says why; a command that ran shows its
                // output through the persisted Task event, not here.
                if let Some(reason) = outcome.refused_reason.as_deref() {
                    self.publish_locked(
                        &mut seq,
                        Payload::Note {
                            text: format!("shell refused: {reason}"),
                        },
                    );
                }
                self.publish_locked(
                    &mut seq,
                    Payload::TurnDone {
                        summary: shell_summary(self.id, &outcome),
                    },
                );
                self.next_after_run_locked(&mut seq)
            }
            RunEnd::Shell(Err(error)) => {
                self.publish_locked(
                    &mut seq,
                    Payload::TurnFailed {
                        error: error.to_string(),
                    },
                );
                None
            }
            RunEnd::Turn(Ok(summary)) => {
                self.publish_locked(
                    &mut seq,
                    Payload::TurnDone {
                        summary: WireRunSummary::from(&summary),
                    },
                );
                // A loop says when it ends, not after every round.
                if !looping {
                    self.publish_locked(
                        &mut seq,
                        Payload::Notify {
                            kind: NotifyKind::Done,
                            text: match stuck {
                                true => notify_stuck_text(self.id, title.as_deref()),
                                false => notify_done_text(self.id, title.as_deref()),
                            },
                        },
                    );
                }
                // A plan-phase run that produced a plan waits for its
                // decision: the queue stays put until `decide_plan`.
                if self.propose_plan_locked(&mut seq) {
                    return None;
                }
                self.next_after_run_locked(&mut seq)
            }
            RunEnd::Turn(Err(error)) => {
                self.publish_locked(
                    &mut seq,
                    Payload::TurnFailed {
                        error: error.to_string(),
                    },
                );
                self.publish_locked(
                    &mut seq,
                    Payload::Notify {
                        kind: NotifyKind::Failed,
                        text: notify_failed_text(&error.to_string()),
                    },
                );
                if let Some(note) = self.limit_note(&error.to_string(), looping) {
                    self.publish_locked(&mut seq, Payload::Note { text: note });
                }
                None
            }
        }
    }

    /// A rate limit with a known end stopped the run: remember the end and say
    /// how to go on then.
    fn limit_note(&self, error: &str, looping: bool) -> Option<String> {
        let wait = teumi_core::retry_after_seconds(error)?;
        let clock = jiff::Zoned::now();
        let ends = u64::try_from(clock.timestamp().as_second())
            .ok()?
            .saturating_add(wait);
        *lock(&self.limit_ends) = Some(ends);
        (wait >= 60 && !looping).then(|| {
            format!(
                "the limit ends at {}: /schedule reset goes on then",
                crate::when::shown(ends, &clock)
            )
        })
    }

    /// When the rate limit that stopped a run ends.
    pub(crate) fn limit_ends(&self) -> Option<u64> {
        *lock(&self.limit_ends)
    }

    /// Why a loop does not go on after the run that just ended: the user
    /// stopped it, or it waits for a decision on its plan.
    pub(crate) fn loop_stopper(&self) -> Option<&'static str> {
        if self.aborted.load(Ordering::Relaxed) {
            Some("you stopped the run")
        } else if self.deleting.load(Ordering::Relaxed) || self.rewinding.load(Ordering::Relaxed) {
            Some("the session changed")
        } else if self.plan_pending() {
            Some("a plan waits for your decision")
        } else if self.stuck.load(Ordering::Relaxed) {
            Some("the agent went round in circles and needs you")
        } else {
            None
        }
    }

    /// The error of the last run, when it failed.
    pub(crate) fn last_failure(&self) -> Option<String> {
        lock(&self.failed).clone()
    }

    /// What a finished run leaves to do (caller holds the seq lock): the
    /// front queued message, else a background command that ended after the
    /// run's last look at the notices.
    fn next_after_run_locked(&self, seq: &mut u64) -> Option<String> {
        self.pop_queued_locked(seq)
            .or_else(|| teumi_core::jobs::has_notices(self.id).then(teumi_core::jobs::wake_text))
    }

    /// Hold a message for the next run. Only meaningful while a run is
    /// active: an idle session refuses it (the caller submits instead). The
    /// run slot is held across the push and the publish, like steer.
    pub fn enqueue_message(&self, text: String) -> Result<(), String> {
        let slot = lock(&self.run);
        if slot.is_none() {
            return Err(STEER_IDLE.to_string());
        }
        let mut seq = lock(&self.seq);
        let queued = {
            let mut queue = lock(&self.queue);
            if queue.len() >= QUEUE_CAP {
                return Err(QUEUE_FULL.to_string());
            }
            queue.push_back(text);
            queue.iter().cloned().collect::<Vec<_>>()
        };
        self.keep_waiting();
        self.publish_locked(&mut seq, Payload::QueueChanged { queued });
        drop(seq);
        drop(slot);
        Ok(())
    }

    /// Remove the queued message at `index` (0 = next to run) and publish
    /// the new list.
    pub fn dequeue_message(&self, index: usize) -> Result<(), String> {
        let mut seq = lock(&self.seq);
        let queued = {
            let mut queue = lock(&self.queue);
            if index >= queue.len() {
                return Err(format!("queue index {index} out of range"));
            }
            queue.remove(index);
            queue.iter().cloned().collect::<Vec<_>>()
        };
        self.keep_waiting();
        self.publish_locked(&mut seq, Payload::QueueChanged { queued });
        Ok(())
    }

    /// Plan gate (H2b, caller holds the seq lock): a successful run in the
    /// `plan` phase with a non-empty recorded plan proposes it and waits.
    /// Returns true when the plan was proposed.
    fn propose_plan_locked(&self, seq: &mut u64) -> bool {
        let phase = lock(&self.engine).config.phase;
        if phase != Phase::Plan {
            return false;
        }
        let items = lock(&self.plan).clone();
        if items.is_empty() {
            return false;
        }
        self.plan_pending.store(true, Ordering::Relaxed);
        self.keep_plan_state();
        self.publish_locked(seq, Payload::PlanProposed { items });
        self.publish_locked(
            seq,
            Payload::Notify {
                kind: NotifyKind::Plan,
                text: NOTIFY_PLAN_TEXT.to_string(),
            },
        );
        true
    }

    /// Store a computed context gauge and publish `ContextChanged` (H9b).
    /// Stored and published under the seq lock, like every other sink.
    fn set_context(&self, gauge: ContextGauge) {
        let mut seq = lock(&self.seq);
        *lock(&self.context) = Some(gauge);
        self.publish_locked(
            &mut seq,
            Payload::ContextChanged {
                used: gauge.used,
                window: gauge.window,
            },
        );
    }

    /// Recompute the context gauge from the session's log and publish it
    /// (H9b). The engine is cloned under its lock, and that lock is released
    /// before the await, so no hub lock is held across the store read. A
    /// failed read keeps the previous gauge and logs; it never fails a run.
    pub async fn refresh_context(&self) {
        let engine = self.engine_cell().clone();
        match engine.context_gauge(self.id).await {
            Ok(gauge) => self.set_context(gauge),
            Err(error) => {
                tracing::warn!(session = %self.id, %error, "context gauge refresh failed");
            }
        }
    }

    /// Count the changed paths in the session's working directory and
    /// publish `WorkspaceChanged` when the count moved. A directory that is
    /// not a git repository (or no git) publishes nothing. Detached: a slow
    /// `git status` never holds a run's end or an interrupt.
    pub fn refresh_workspace_detached(self: &Arc<Self>) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let handle = Arc::clone(self);
            runtime.spawn(async move { handle.refresh_workspace().await });
        }
    }

    async fn refresh_workspace(&self) {
        let dir = self.working_dir();
        let folder = dir.clone();
        let counted =
            teumi_core::fsguard::run_within(&folder, WORKSPACE_LIMIT, move || changed_paths(&dir));
        let Ok(Some(dirty)) = counted.await else {
            return;
        };
        let mut seq = lock(&self.seq);
        let moved = lock(&self.workspace_dirty).replace(dirty) != Some(dirty);
        if moved {
            self.publish_locked(&mut seq, Payload::WorkspaceChanged { dirty });
        }
    }

    /// [`Self::refresh_context`] without awaiting it, for paths that cannot
    /// await: interrupt aborts the run task, so the run's own refresh never
    /// runs. Does nothing outside a tokio runtime.
    pub fn refresh_context_detached(self: &Arc<Self>) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let handle = Arc::clone(self);
            runtime.spawn(async move { handle.refresh_context().await });
        }
        self.refresh_workspace_detached();
    }

    /// Whether a proposed plan awaits a decision (H2b).
    pub fn plan_pending(&self) -> bool {
        self.plan_pending.load(Ordering::Relaxed)
    }

    /// Record a decision on the pending plan (H2b): clears `plan_pending`
    /// and echoes `PlanDecided`. Errors when no plan is pending. The caller
    /// applies the phase change (before this, so the echo order is
    /// ConfigChanged then PlanDecided) and starts the follow-up run.
    pub fn decide_plan(&self, decision: PlanDecision) -> Result<(), String> {
        let mut seq = lock(&self.seq);
        if !self.plan_pending.swap(false, Ordering::Relaxed) {
            return Err(NO_PLAN_PENDING.to_string());
        }
        self.keep_plan_state();
        self.publish_locked(&mut seq, Payload::PlanDecided { decision });
        Ok(())
    }

    /// The plan phase was left without an answer to its plan: it waits no
    /// more. `Some` = a message that waited behind it and runs now.
    pub(crate) fn drop_plan(&self) -> Option<String> {
        if !self.plan_pending() {
            return None;
        }
        // The answer that every client knows; what it means after the phase
        // is over they tell by the phase.
        self.decide_plan(PlanDecision::Revise).ok()?;
        if self.is_busy() {
            return None;
        }
        self.next_after_run_locked(&mut lock(&self.seq))
    }

    /// The armed wake as it reads on the wire (LiveState, persistence).
    pub(crate) fn wake_wire(&self) -> Option<WakeWire> {
        lock(&self.wake).as_ref().map(|armed| armed.wire.clone())
    }

    /// The armed wake's wire when `token` still names it (the timer checks
    /// this before every firing: a replaced or cancelled wake goes quiet).
    pub(crate) fn wake_if_current(&self, token: u64) -> Option<WakeWire> {
        lock(&self.wake)
            .as_ref()
            .filter(|armed| armed.token == token)
            .map(|armed| armed.wire.clone())
    }

    /// Arm `wire` as the session's one wake, replacing (and aborting the
    /// timer of) any armed wake, and publish `WakeChanged`. `start` builds
    /// the timer task; it runs under the seq and wake locks, so the timer
    /// can never observe a half-installed wake.
    pub(crate) fn arm_wake(
        &self,
        token: u64,
        wire: WakeWire,
        start: impl FnOnce() -> JoinHandle<()>,
    ) {
        let mut seq = lock(&self.seq);
        let mut slot = lock(&self.wake);
        if let Some(old) = slot.take() {
            old.task.abort();
        }
        let task = start();
        *slot = Some(ArmedWake {
            wire: wire.clone(),
            step: LoopStep::default(),
            token,
            task,
        });
        drop(slot);
        self.publish_locked(&mut seq, Payload::WakeChanged { wake: Some(wire) });
    }

    /// A firing settled. `next` re-arms the same wake (recurring) with its
    /// new time; `None` clears it (one-shot). Returns false, changing
    /// nothing, when `token` is no longer the armed wake.
    pub(crate) fn settle_wake(&self, token: u64, next: Option<WakeWire>) -> bool {
        self.settle_as(token, next, LoopStep::Waiting)
    }

    /// [`Self::settle_wake`] for a loop whose next round starts now.
    pub(crate) fn start_round(&self, token: u64, next: WakeWire) -> bool {
        self.settle_as(token, Some(next), LoopStep::Round)
    }

    /// Notes what the armed loop does now.
    pub(crate) fn loop_step(&self, token: u64, step: LoopStep) {
        let mut slot = lock(&self.wake);
        if let Some(armed) = slot.as_mut().filter(|armed| armed.token == token) {
            armed.step = step;
        }
    }

    fn settle_as(&self, token: u64, next: Option<WakeWire>, step: LoopStep) -> bool {
        let mut seq = lock(&self.seq);
        let mut slot = lock(&self.wake);
        if !slot.as_ref().is_some_and(|armed| armed.token == token) {
            return false;
        }
        let wake = match next {
            Some(wire) => {
                if let Some(armed) = slot.as_mut() {
                    armed.wire = wire.clone();
                    armed.step = step;
                }
                Some(wire)
            }
            None => {
                *slot = None;
                None
            }
        };
        drop(slot);
        self.publish_locked(&mut seq, Payload::WakeChanged { wake });
        true
    }

    /// Cancel the armed wake: abort its timer and publish
    /// `WakeChanged { wake: None }`. False when none was armed.
    pub(crate) fn cancel_wake(&self) -> bool {
        self.take_wake().is_some()
    }

    /// [`Self::cancel_wake`], and what was armed: another session goes on
    /// with it.
    pub(crate) fn take_wake(&self) -> Option<(WakeWire, LoopStep)> {
        let mut seq = lock(&self.seq);
        let armed = lock(&self.wake).take()?;
        armed.task.abort();
        self.publish_locked(&mut seq, Payload::WakeChanged { wake: None });
        Some((armed.wire, armed.step))
    }

    /// Pop the front follow-up (caller holds the seq lock) and publish the
    /// remaining queue. `None` when the queue is empty.
    fn pop_queued_locked(&self, seq: &mut u64) -> Option<String> {
        let (next, queued) = {
            let mut queue = lock(&self.queue);
            let next = queue.pop_front()?;
            (next, queue.iter().cloned().collect::<Vec<_>>())
        };
        *lock(&self.starting) = Some(next.clone());
        self.publish_locked(seq, Payload::QueueChanged { queued });
        Some(next)
    }

    /// Saves the messages that wait, when they are others than the last time,
    /// so that a session has them again after a crash or when its window was
    /// closed. They come back as the queue: the user decides about them.
    fn keep_waiting(&self) {
        let mut saved = lock(&self.waiting_saved);
        let mut waiting = self.steer.waiting();
        waiting.extend(lock(&self.starting).clone());
        waiting.extend(lock(&self.queue).iter().cloned());
        for text in &mut waiting {
            if let Some(clean) = self.secrets.clean_text(text) {
                *text = clean;
            }
        }
        if *saved == waiting {
            return;
        }
        match self.shared_store.save_waiting(self.id, &waiting) {
            Ok(()) => *saved = waiting,
            Err(error) => tracing::warn!(session = %self.id, %error, "messages not saved"),
        }
    }

    /// Fold one persisted event into the live view (usage accounting) and
    /// broadcast it as a seq'd `Event` frame.
    pub fn on_persisted(&self, event: &SessionEvent) {
        if event.is_log_only() {
            return;
        }
        // What was sent into the turn, or started this run, waits no more.
        if matches!(event, SessionEvent::Task { .. }) {
            lock(&self.starting).take();
            self.keep_waiting();
        }
        let mut seq = lock(&self.seq);
        if let SessionEvent::Usage { usage, .. } = event {
            let mut total = lock(&self.usage);
            total.input_tokens += usage.input_tokens;
            total.output_tokens += usage.output_tokens;
            total.cached_input_tokens += usage.cached_input_tokens;
        }
        if let SessionEvent::Plan { items } = event {
            *lock(&self.plan) = items.clone();
        }
        // Provider blocks never leave the server (H7b-2): strip at the send.
        let mut wire = event.clone();
        wire.strip_provider_blocks();
        self.publish_locked(&mut seq, Payload::Event { event: wire });
    }

    /// Tell the clients of a goal that is new to them.
    fn show_goal(&self, goal: String) {
        if std::mem::replace(&mut *lock(&self.goal), goal.clone()) == goal {
            return;
        }
        let patch = ConfigPatch {
            goal: Some(goal),
            ..ConfigPatch::default()
        };
        self.publish(Payload::ConfigChanged { patch });
    }

    /// The `explain` lines for a hypothetical call under the session's
    /// current permission rules (the wire's `ExplainRule`), joined by
    /// newlines. Read-only.
    pub fn explain_rule(&self, tool: &str, args: &serde_json::Value) -> String {
        self.engine_cell()
            .config
            .approvals
            .rules
            .explain(tool, args)
            .join("\n")
    }

    /// The model and provider this session's next turn starts on (the
    /// status labels), read from the engine that will run it.
    pub fn serving(&self) -> teumi_protocol::ServingWire {
        let engine = self.engine_cell();
        let next = engine.next_model();
        let auto = next.is_none();
        let (model, provider) = next.unwrap_or_else(|| {
            (
                engine.config.default_model.clone(),
                engine.config.default_provider.clone(),
            )
        });
        teumi_protocol::ServingWire {
            model,
            provider,
            auto,
        }
    }

    /// [`Self::serving`] after `patch` was applied, when it holds something
    /// that can move the model; what a client put there itself is dropped.
    pub fn moved_serving(&self, patch: &ConfigPatch) -> Option<teumi_protocol::ServingWire> {
        (patch.model.is_some()
            || patch.provider.is_some()
            || patch.persona.is_some()
            || patch.phase.is_some()
            || patch.roles.is_some())
        .then(|| self.serving())
    }

    /// Somebody who is not at this machine is about to act in this session.
    /// Yolo that nobody chose is meant for the person at the machine, so it
    /// becomes `ask` here, in a run that is already going too, and stays that
    /// way until someone sets a mode. A chosen yolo (flag, config or `/mode`)
    /// is left alone. Tells every attached client when the mode changes.
    pub fn hold_for_guest(&self) {
        let defaulted_yolo = {
            let config = &self.engine_cell().config;
            config.approvals.mode_defaulted
                && config.approvals.mode == teumi_core::ApprovalMode::ApproveAll
                && !config.approval_hold.set(true)
        };
        if !defaulted_yolo {
            return;
        }
        self.save_mode(teumi_core::ApprovalMode::Ask);
        self.publish(Payload::ConfigChanged {
            patch: ConfigPatch {
                approval_mode: Some(ApprovalModeWire::Ask),
                ..ConfigPatch::default()
            },
        });
        self.publish(Payload::Note {
            text: teumi_view::GUEST_ASK_NOTE.into(),
        });
    }

    /// Keep the session's mode for the next time it is opened (see
    /// `SessionStore::save_approval_mode`). A failure costs only that.
    fn save_mode(&self, mode: teumi_core::ApprovalMode) {
        if let Err(error) = self.shared_store.save_approval_mode(self.id, mode) {
            tracing::warn!(session = %self.id, %error, "the approval mode was not saved with the session");
        }
    }

    /// Keep whether the session only plans for the next time it is opened (see
    /// `SessionStore::save_plan_state`), when it changed. A failure costs only
    /// that. The caller does not hold the engine.
    fn keep_plan_state(&self) {
        let plan_state = teumi_types::PlanState {
            planning: self.engine_cell().config.phase == Phase::Plan,
            waits: self.plan_pending(),
        };
        let mut saved = lock(&self.plan_state_saved);
        if *saved == plan_state {
            return;
        }
        match self.shared_store.save_plan_state(self.id, plan_state) {
            Ok(()) => *saved = plan_state,
            Err(error) => {
                tracing::warn!(session = %self.id, %error, "the plan phase was not saved with the session");
            }
        }
    }

    /// The plan in the log of a session that was opened again.
    pub(crate) fn recall_plan(&self, events: &[SessionEvent]) {
        let mut plan = lock(&self.plan);
        if plan.is_empty() {
            *plan = teumi_types::newest_plan(events).to_vec();
        }
    }

    /// Mutate the session's engine config for future turns (the wire's
    /// `SetConfig`). The model/provider switch follows the TUI's /model:
    /// provider follows the catalog (or the explicit patch), and the
    /// selector is pinned so the router cannot route elsewhere. Returns a
    /// human note (published as `ConfigChanged` by the caller).
    pub fn apply_config(&self, patch: &ConfigPatch) -> anyhow::Result<()> {
        // Validate and compute everything first, then commit the config, the
        // selector together (LG-a): a rejected patch leaves both exactly as
        // they were. The engine lock spans the
        // whole read-modify-write so two SetConfigs cannot interleave.
        let mut slot = self.engine_cell();
        let mut engine = slot.clone();
        let mut config = engine.config.clone();
        // A model or a provider somebody picked, saved with the session once
        // the patch commits.
        let mut pick: Option<teumi_types::ModelPick> = None;

        // The provider beside a persona is the label this server announced
        // with it, sent back by an app that restarted: not a pick.
        let provider_picked = patch.provider.is_some() && patch.persona.is_none();
        if patch.model.is_some() || provider_picked {
            // Without a model, the provider's own default model, unless the session's model is already one of its.
            let model = patch.model.as_ref().map(|model| {
                // A retired or short name: today's model, unless the pick
                // names the provider that is to take it as it is.
                let today = teumi_router::names::renamed(model, |provider| {
                    teumi_router::serves(provider) && engine.providers.contains_key(provider)
                });
                match today {
                    Some(new) if patch.provider.is_none() => new.model,
                    _ => model.clone(),
                }
            });
            let model = model.unwrap_or_else(|| {
                let current = engine
                    .next_model()
                    .map_or_else(|| config.default_model.clone(), |(model, _)| model);
                let provider = patch.provider.as_deref().unwrap_or_default();
                match teumi_router::lookup(&current) {
                    Some(info) if info.provider == provider => current,
                    _ => teumi_router::default_model(provider).map_or(current, |m| m.name.clone()),
                }
            });
            // Provider follows the model through the catalog unless the
            // patch names one explicitly.
            let provider = patch
                .provider
                .clone()
                .or_else(|| teumi_router::lookup(&model).map(|info| info.provider.clone()))
                .unwrap_or_else(|| config.default_provider.clone());
            pin_pick(&mut engine, &mut config, &model, &provider);
            pick = Some(teumi_types::ModelPick { model, provider });
        }
        if let Some(sandbox) = patch.sandbox {
            if !teumi_core::sandbox::is_supported(sandbox) {
                anyhow::bail!(
                    "sandbox policy {sandbox:?} is not supported on the server's platform"
                );
            }
            config.sandbox = sandbox;
        }
        if let Some(mode) = patch.approval_mode {
            config.approvals.mode = match mode {
                teumi_protocol::ApprovalModeWire::Deny => teumi_core::ApprovalMode::Deny,
                teumi_protocol::ApprovalModeWire::Ask => teumi_core::ApprovalMode::Ask,
                teumi_protocol::ApprovalModeWire::ApproveAll => {
                    teumi_core::ApprovalMode::ApproveAll
                }
            };
            config.approvals.mode_defaulted = false;
        }
        let chosen_mode = patch.approval_mode.map(|_| config.approvals.mode);
        if let Some(phase) = patch.phase {
            config.phase = phase;
        }
        let new_mode = (chosen_mode.is_some() || patch.phase.is_some())
            .then_some((config.approvals.mode, config.phase));
        // `clear_effort` wins over `effort` (see ConfigPatch docs).
        if patch.clear_effort {
            config.effort = None;
        } else if let Some(effort) = patch.effort {
            config.effort = Some(effort);
        }
        // H7b: the reasoning-summary opt-in for future turns (absent = alone).
        if let Some(on) = patch.reasoning_summary {
            config.reasoning_summary = on;
        }
        // H7c: a roles patch replaces the whole set (all-unset clears it).
        if let Some(roles) = &patch.roles {
            config.roles = (**roles).clone();
        }
        // The context cap and autocompaction knobs (/max-tokens,
        // /autocompact): validated here so a bad value rejects the patch.
        if let Some(limit) = patch.max_input_tokens {
            if limit < teumi_protocol::MIN_CONTEXT_LIMIT {
                anyhow::bail!(
                    "context limit {limit} is too small (the least is {})",
                    teumi_protocol::MIN_CONTEXT_LIMIT
                );
            }
            config.max_input_tokens = limit;
            config.input_cap_lookup = None;
        }
        if let Some(on) = patch.auto_compact {
            config.compaction.enabled = on;
        }
        if let Some(frac) = patch.compact_threshold {
            if !(frac.is_finite() && frac > 0.0 && frac < 1.0) {
                anyhow::bail!("auto-compact threshold {frac} must be between 0 and 1");
            }
            config.compaction.threshold_frac = frac;
        }
        if let Some(allow) = &patch.allow {
            config.approvals.allow = allow.clone();
        }
        if let Some(deny) = &patch.deny {
            config.approvals.deny = deny.clone();
        }
        if let Some(rules) = &patch.rules {
            // Parsed before commit: one bad entry rejects the whole patch.
            config.approvals.rules = parse_rule_set(rules).map_err(anyhow::Error::msg)?;
        }
        // Some(None) clears the saved base, Some(Some(base)) saves one; the
        // commit below applies it with the rest of the patch.
        let mut persona_base_commit: Option<Option<PersonaBase>> = None;
        if patch.persona.as_deref() == Some("") {
            // `persona: ""` clears the persona: the config the first switch
            // replaced comes back. With no persona set this is a no-op.
            if let Some(base) = lock(&self.persona_base).clone() {
                let forces = base.forces(&engine);
                config.system = base.system;
                config.role_prompt = base.role_prompt;
                if forces {
                    config.default_model = base.model;
                    config.default_provider = base.provider;
                    config.tier_fallbacks = base.tier_fallbacks;
                    engine.selector = base.selector;
                }
                config.approvals.allow = base.allow;
                config.approvals.deny = base.deny;
            }
            persona_base_commit = Some(None);
        } else if let Some(persona) = &patch.persona {
            // The /agent pattern: system prompt + model/provider/allow/deny
            // follow the configured persona when set.
            let spec = config.personas.get(persona).cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown persona `{persona}` — configured: {}",
                    if config.personas.is_empty() {
                        "(none)".to_string()
                    } else {
                        config
                            .personas
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                )
            })?;
            // The first switch saves what it is about to replace; later
            // switches keep that original base.
            let saved = lock(&self.persona_base).clone();
            let mut base = saved.unwrap_or_else(|| PersonaBase {
                system: config.system.clone(),
                role_prompt: config.role_prompt.clone(),
                model: config.default_model.clone(),
                provider: config.default_provider.clone(),
                selector: Arc::clone(&engine.selector),
                tier_fallbacks: config.tier_fallbacks.clone(),
                forced: None,
                allow: config.approvals.allow.clone(),
                deny: config.approvals.deny.clone(),
            });
            let base_role = base.role_prompt.clone();
            if let Some(system) = spec.system {
                config.system = system;
            }
            // An agent file's body joins the session's own role (pair
            // mode's lead instructions), replacing the last agent's.
            config.role_prompt = match (base_role.trim(), spec.instructions) {
                (_, None) => base_role,
                ("", Some(role)) => role,
                (base, Some(role)) => format!("{base}\n\n{role}"),
            };
            if base.forces(&engine) {
                // The last persona's model goes with it.
                config.default_model = base.model.clone();
                config.default_provider = base.provider.clone();
                config.tier_fallbacks = base.tier_fallbacks.clone();
                engine.selector = Arc::clone(&base.selector);
            } else {
                // A model picked since the last switch is the one to go
                // back to.
                base.model = config.default_model.clone();
                base.provider = config.default_provider.clone();
                base.tier_fallbacks = config.tier_fallbacks.clone();
                base.selector = Arc::clone(&engine.selector);
            }
            base.forced = None;
            if let Some(model) = spec.model {
                let provider = spec
                    .provider
                    .or_else(|| teumi_router::lookup(&model).map(|info| info.provider.clone()))
                    .unwrap_or_else(|| config.default_provider.clone());
                config.default_model = model.clone();
                config.default_provider = provider.clone();
                // Its model answers, not whatever routing would choose.
                config.tier_fallbacks = None;
                engine.selector = Arc::new(teumi_core::subagent::ForcedSelector::new(
                    Arc::clone(&engine.selector),
                    model,
                    provider,
                ));
                base.forced = Some(Arc::clone(&engine.selector));
            }
            persona_base_commit = Some(Some(base));
            config.approvals.allow.extend(spec.allow);
            config.approvals.deny.extend(spec.deny);
        }
        if let Some(name) = &patch.style {
            use teumi_core::output_styles::{resolve_styles, style_name, DEFAULT_STYLE};
            let name = style_name(name);
            config.style = if name.is_empty() || name == DEFAULT_STYLE {
                None
            } else {
                let mut styles = resolve_styles(&config.working_dir, config.skills.home());
                let known = styles.keys().cloned().collect::<Vec<_>>().join(", ");
                Some(styles.remove(&name).ok_or_else(|| {
                    anyhow::anyhow!("no output style `{name}`; there are: default, {known}")
                })?)
            };
        }
        let goal_label = patch.goal.clone();
        let persona_label = patch.persona.clone();

        // The one part that writes a file: last, so a patch rejected above
        // removed nothing, and its own failure rejects the rest.
        if let Some(entry) = &patch.forget_command {
            config
                .remembered
                .forget(&config.working_dir, entry)
                .map_err(anyhow::Error::msg)?;
        }

        // Everything validated: commit the config and the selector in one
        // step.
        if chosen_mode == Some(teumi_core::ApprovalMode::ApproveAll) {
            // Yolo was chosen, so it applies to remote clients too. A choice
            // of ask or deny leaves the hold on: a run that started before
            // it still holds a yolo config, which must keep asking.
            config.approval_hold.set(false);
        }
        if let Some((mode, phase)) = new_mode {
            // A run that is going on, and its sub-agents, see it at their
            // next step.
            config.live.set_mode(mode, phase);
        }
        engine.config = config;
        *slot = engine;
        drop(slot);
        if let Some(pick) = pick {
            if let Err(error) = self.shared_store.save_model_pick(self.id, Some(pick)) {
                tracing::warn!(session = %self.id, %error, "the picked model was not saved with the session");
            }
        }
        if let Some(goal) = goal_label {
            let goal = goal.trim().to_string();
            // Shown first, so that saving it finds nothing new to tell.
            *lock(&self.goal) = goal.clone();
            let kept = Some(goal).filter(|goal| !goal.is_empty());
            if let Err(error) = self.shared_store.save_goal(self.id, kept) {
                tracing::warn!(session = %self.id, %error, "the goal was not saved with the session");
            }
        }
        if let Some(base) = persona_base_commit {
            *lock(&self.persona_base) = base;
        }
        if let Some(persona) = persona_label {
            // The empty name clears the persona (see above).
            *lock(&self.persona) = if persona.is_empty() {
                None
            } else {
                Some(persona)
            };
        }
        // `/trim`: bash output trimming is process-wide, so it lives in
        // teumi-tools rather than the engine config.
        if let Some(on) = patch.trim_output {
            teumi_tools::compress::set_enabled(on);
        }
        if let Some(mode) = chosen_mode {
            self.save_mode(mode);
        }
        self.keep_plan_state();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SessionHub — the map of live sessions
// ---------------------------------------------------------------------------

/// A core approval mode as its wire form.
pub(crate) fn mode_wire(mode: teumi_core::ApprovalMode) -> ApprovalModeWire {
    match mode {
        teumi_core::ApprovalMode::Deny => ApprovalModeWire::Deny,
        teumi_core::ApprovalMode::Ask => ApprovalModeWire::Ask,
        teumi_core::ApprovalMode::ApproveAll => ApprovalModeWire::ApproveAll,
    }
}

/// One core rule as its wire form: the effect word and `tool(pattern)`.
pub(crate) fn rule_wire(rule: &Rule) -> RuleWire {
    RuleWire {
        effect: rule.effect.as_str().to_string(),
        spec: rule.spec(),
    }
}

/// Parse a wire rule list into a rule set. The error names the first rule
/// that does not parse; callers reject the whole list on any error.
pub(crate) fn parse_rule_set(rules: &[RuleWire]) -> Result<RuleSet, String> {
    let parsed = rules
        .iter()
        .map(|wire| {
            let effect = match wire.effect.as_str() {
                "allow" => RuleEffect::Allow,
                "ask" => RuleEffect::Ask,
                "deny" => RuleEffect::Deny,
                other => {
                    return Err(format!(
                        "invalid permission rule `{} {}`: unknown effect `{other}` \
                         (use allow, ask or deny)",
                        wire.effect, wire.spec
                    ))
                }
            };
            Rule::parse(effect, &wire.spec).map_err(|err| {
                format!(
                    "invalid permission rule `{} {}`: {err}",
                    wire.effect, wire.spec
                )
            })
        })
        .collect::<Result<Vec<Rule>, String>>()?;
    Ok(RuleSet::new(parsed))
}

impl PersonaBase {
    /// Whether the engine still runs the model the persona brought.
    fn forces(&self, engine: &Engine) -> bool {
        self.forced
            .as_ref()
            .is_some_and(|forced| Arc::ptr_eq(forced, &engine.selector))
    }
}

/// Put `model` on `provider` in charge of every turn because somebody picked
/// it. The router cannot route elsewhere, and a refused key is an error to
/// show, never a reason to answer with a model nobody picked.
fn pin_pick(
    engine: &mut Engine,
    config: &mut teumi_core::EngineConfig,
    model: &str,
    provider: &str,
) {
    config.default_model = model.to_string();
    config.default_provider = provider.to_string();
    config.tier_fallbacks = None;
    engine.selector = Arc::new(teumi_core::PinnedSelector::new(
        model,
        provider,
        teumi_core::PINNED_BY_MODEL_REASON,
    ));
}

/// Register the rebuilt providers on `engine`. An engine that had none also
/// takes the rebuilt selector, default model and provider, and tier
/// fallbacks (returns true then): its own were derived from nothing.
fn adopt_reload(engine: &mut Engine, fresh: &Engine) -> bool {
    let was_empty = engine.providers.is_empty();
    for (id, provider) in &fresh.providers {
        engine.providers.insert(id.clone(), Arc::clone(provider));
    }
    engine.config.provider_lookup = fresh.config.provider_lookup.clone();
    if was_empty {
        engine.selector = Arc::clone(&fresh.selector);
        engine.config.default_model = fresh.config.default_model.clone();
        engine.config.default_provider = fresh.config.default_provider.clone();
        engine.config.tier_fallbacks = fresh.config.tier_fallbacks.clone();
    }
    was_empty
}

/// See [`SessionHub::apply_workspace`]. `old_rules` are the rules sessions
/// started with: one that set its own keeps them.
fn adopt_workspace(engine: &mut Engine, fresh: &Engine, old_rules: &RuleSet) {
    engine.tools = Arc::clone(&fresh.tools);
    let (config, new) = (&mut engine.config, &fresh.config);
    config.personas = new.personas.clone();
    config.hooks = new.hooks.clone();
    config.skills = new.skills.clone();
    if config.approvals.rules == *old_rules {
        config.approvals.rules = new.approvals.rules.clone();
    }
}

/// Cheap-cloneable map of live sessions plus the engine template every
/// per-session engine clones from.
///
/// Cycle note: `SessionHandle.engine.store` is the shared
/// `BroadcastingStore`, which holds the hub — the hub therefore never
/// drops while a handle exists. For a long-lived server process (and the
/// tests' process lifetime) this is harmless.
pub struct SessionHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    sessions: Mutex<HashMap<SessionId, Arc<SessionHandle>>>,
    template: Mutex<Option<Engine>>,
    run_starter: OnceLock<RunStarter>,
    /// Set while the server has no usable provider (first-run setup).
    provider_setup: Mutex<Option<teumi_protocol::ProviderSetupWire>>,
    /// The user was told which MCP servers do not run.
    mcp_trouble_told: std::sync::atomic::AtomicBool,
    /// Why the last sign-in to an MCP server came to nothing, by its name.
    mcp_not_signed_in: Mutex<std::collections::BTreeMap<String, String>>,
    /// Rebuilds the engine from the saved credentials (set by `teumi serve`).
    reloader: OnceLock<ProviderReloader>,
    /// The sessions this server holds, when it shares its sessions directory
    /// with other servers (see [`SessionHub::share_sessions`]).
    leases: Mutex<Option<Leases>>,
    /// Sessions whose wake this server armed, fired or cancelled: their rows
    /// in the shared wake registry are this server's to rewrite.
    wake_owner: Mutex<std::collections::HashSet<SessionId>>,
    /// `/reload` (set by `teumi serve`).
    workspace_reloader: OnceLock<crate::workspace::WorkspaceReloader>,
    folder_opener: OnceLock<crate::moving::FolderOpener>,
    mcp_control: OnceLock<crate::mcp::McpControl>,
    sync_control: OnceLock<crate::sync::SyncControl>,
    handoff_control: OnceLock<crate::cloud::HandoffControl>,
}

/// This server's claims on sessions in a directory it shares.
struct Leases {
    dir: PathBuf,
    /// How other processes see this server.
    me: ServerRecord,
    held: HashMap<SessionId, SessionLease>,
}

/// Rebuilds an engine from the credentials saved now (the key file, the
/// process environment, saved sign-ins). `teumi serve` installs one so a key
/// saved in the first-run setup is picked up without a restart.
#[derive(Clone)]
pub struct ProviderReloader(pub Arc<dyn Fn() -> anyhow::Result<Engine> + Send + Sync>);

impl std::fmt::Debug for ProviderReloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderReloader")
    }
}

impl Clone for SessionHub {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl SessionHub {
    /// An empty hub; call [`SessionHub::set_engine`](Self::set_engine)
    /// before creating any session.
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(HubInner {
                sessions: Mutex::new(HashMap::new()),
                template: Mutex::new(None),
                run_starter: OnceLock::new(),
                provider_setup: Mutex::new(None),
                mcp_trouble_told: Default::default(),
                mcp_not_signed_in: Default::default(),
                reloader: OnceLock::new(),
                leases: Mutex::new(None),
                wake_owner: Mutex::new(std::collections::HashSet::new()),
                workspace_reloader: OnceLock::new(),
                folder_opener: OnceLock::new(),
                mcp_control: OnceLock::new(),
                sync_control: OnceLock::new(),
                handoff_control: OnceLock::new(),
            }),
        }
    }

    /// Mark the server as having no usable provider (or clear the mark).
    pub fn set_provider_setup(&self, setup: Option<teumi_protocol::ProviderSetupWire>) {
        *lock(&self.inner.provider_setup) = setup;
    }

    /// The no-provider state, `None` once a provider is usable.
    pub fn provider_setup(&self) -> Option<teumi_protocol::ProviderSetupWire> {
        lock(&self.inner.provider_setup).clone()
    }

    /// Install the credential reloader (first one wins).
    pub fn set_provider_reloader(&self, reloader: ProviderReloader) {
        let _ = self.inner.reloader.set(reloader);
    }

    /// Install the `/reload` rebuilder (first one wins).
    pub fn set_workspace_reloader(&self, reloader: crate::workspace::WorkspaceReloader) {
        let _ = self.inner.workspace_reloader.set(reloader);
    }

    /// Install what gives a session another project's folder (first one wins).
    pub fn set_folder_opener(&self, opener: crate::moving::FolderOpener) {
        let _ = self.inner.folder_opener.set(opener);
    }

    /// `base` for a session in `dir`, a folder of another project than the
    /// server's. Without an opener it has no agents or tool servers of that
    /// folder, and none of the server's folder either.
    pub(crate) fn open_folder(
        &self,
        base: &Engine,
        dir: &std::path::Path,
    ) -> anyhow::Result<Engine> {
        if let Some(opener) = self.inner.folder_opener.get() {
            return (opener.0)(base, dir);
        }
        let mut engine = base.clone();
        let mut tools = teumi_core::ToolRegistry::clone(&base.tools);
        let servers = teumi_core::mcp_set::McpSet::elsewhere(Arc::clone(base.tools.mcp()));
        servers.list(Vec::new());
        tools.set_mcp(Arc::new(servers));
        engine.tools = Arc::new(tools);
        engine.config.working_dir = dir.to_path_buf();
        Ok(engine)
    }

    /// Whether nobody was told yet which MCP servers do not run; now they are.
    pub(crate) fn first_mcp_trouble(&self) -> bool {
        let told = &self.inner.mcp_trouble_told;
        !told.swap(true, std::sync::atomic::Ordering::Relaxed)
    }

    /// Why the last sign-in to an MCP server came to nothing, by its name.
    pub(crate) fn mcp_not_signed_in(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<String, String>> {
        let failed = &self.inner.mcp_not_signed_in;
        failed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Install what `/mcp login` and `/browser` do (first one wins).
    pub fn set_mcp_control(&self, control: crate::mcp::McpControl) {
        let _ = self.inner.mcp_control.set(control);
    }

    /// How `/cloud` moves a session (the host's, as above).
    pub fn set_handoff_control(&self, control: crate::cloud::HandoffControl) {
        let _ = self.inner.handoff_control.set(control);
    }

    pub(crate) fn handoff_control(&self) -> Option<crate::cloud::HandoffControl> {
        self.inner.handoff_control.get().cloned()
    }

    pub fn set_sync_control(&self, control: crate::sync::SyncControl) {
        let _ = self.inner.sync_control.set(control);
    }

    pub(crate) fn sync_control(&self) -> Option<crate::sync::SyncControl> {
        self.inner.sync_control.get().cloned()
    }

    pub(crate) fn mcp_control(&self) -> Option<crate::mcp::McpControl> {
        self.inner.mcp_control.get().cloned()
    }

    pub(crate) fn workspace_reloader(&self) -> Option<crate::workspace::WorkspaceReloader> {
        self.inner.workspace_reloader.get().cloned()
    }

    /// Hand a rebuilt engine's tools (MCP servers included), agents, hooks,
    /// skills and permission rules to the template and every live session.
    /// The model, the mode and what a session changed for itself stay. A run
    /// in progress ends with what it started with.
    pub fn apply_workspace(&self, fresh: &Engine) {
        let Some(mut template) = lock(&self.inner.template).clone() else {
            return;
        };
        let old_rules = template.config.approvals.rules.clone();
        let handles: Vec<Arc<SessionHandle>> =
            lock(&self.inner.sessions).values().cloned().collect();
        for handle in handles {
            if lock(&handle.commands).is_some() {
                let rows =
                    crate::workspace::command_rows(&handle.working_dir(), &fresh.config.skills);
                *lock(&handle.commands) = Some(rows);
            }
            if !handle.elsewhere.load(Ordering::Relaxed) {
                adopt_workspace(&mut handle.engine_cell(), fresh, &old_rules);
                continue;
            }
            // It works in another project's folder, which is read again too.
            let dir = handle.working_dir();
            match self.open_folder(fresh, &dir) {
                Ok(there) => adopt_workspace(&mut handle.engine_cell(), &there, &old_rules),
                Err(error) => {
                    tracing::warn!(session = %handle.id, %error, "its folder was not read again");
                }
            }
        }
        adopt_workspace(&mut template, fresh, &old_rules);
        self.set_engine(template);
    }

    /// Rebuild the providers from the credentials saved now and register them
    /// with the template and every live session. Returns whether a provider
    /// is usable afterwards (the no-provider mark is cleared then). With no
    /// reloader installed this is a no-op returning `false`.
    pub fn reload_providers(&self) -> anyhow::Result<bool> {
        let Some(reloader) = self.inner.reloader.get() else {
            return Ok(false);
        };
        let fresh = (reloader.0)()?;
        Ok(self.apply_reload(&fresh))
    }

    /// Fold a rebuilt engine in (see [`SessionHub::reload_providers`]).
    /// Providers are added to the template and to each session; only an
    /// engine that had NO provider also adopts the rebuilt selector, default
    /// model and fallbacks. An engine that already worked keeps its own.
    pub fn apply_reload(&self, fresh: &Engine) -> bool {
        if fresh.providers.is_empty() {
            return false;
        }
        // Clone first: the scrutinee's guard would otherwise live through
        // `set_engine`, which locks the same mutex.
        let template = lock(&self.inner.template).clone();
        if let Some(mut template) = template {
            adopt_reload(&mut template, fresh);
            self.set_engine(template);
        }
        let handles: Vec<Arc<SessionHandle>> =
            lock(&self.inner.sessions).values().cloned().collect();
        for handle in handles {
            handle.adopt_reload(fresh);
        }
        self.set_provider_setup(None);
        true
    }

    /// Install the template engine. Its store must already be the hub's
    /// [`BroadcastingStore`] so every session's appends fan out.
    /// Apply a saved default model and provider (PersistDefaultModel) to the
    /// engine template that FUTURE sessions start from. Existing sessions
    /// keep their model, as with `apply_config`. The template's selector is
    /// pinned to the saved model, the same as a `/model` switch.
    pub fn apply_default_model(&self, model: &str, provider: &str) {
        let Some(mut template) = lock(&self.inner.template).clone() else {
            return;
        };
        template.config.default_model = model.to_string();
        template.config.default_provider = provider.to_string();
        template.config.tier_fallbacks = None;
        template.selector = Arc::new(teumi_core::PinnedSelector::new(
            model,
            provider,
            teumi_core::PINNED_DEFAULT_REASON,
        ));
        self.set_engine(template);
    }

    /// Apply explicit router defaults (onboarding/settings): rebuild the
    /// template selector (heuristic over the chosen tiers) and set the
    /// tier fallbacks. Existing sessions keep their pins.
    pub fn apply_router_defaults(
        &self,
        cheap: &str,
        cheap_provider: &str,
        strong: &str,
        strong_provider: &str,
        cheap_fallback: Option<&str>,
        strong_fallback: Option<&str>,
    ) {
        use teumi_core::TierFallbacks;
        let Some(mut template) = lock(&self.inner.template).clone() else {
            return;
        };
        template.config.default_model = strong.to_string();
        template.config.default_provider = strong_provider.to_string();
        template.selector = Arc::new(teumi_router::HeuristicSelector::new(
            (cheap.to_string(), cheap_provider.to_string()),
            (strong.to_string(), strong_provider.to_string()),
        ));
        let mut cheap_list = vec![(cheap.to_string(), cheap_provider.to_string())];
        let mut strong_list = vec![(strong.to_string(), strong_provider.to_string())];
        if let Some(fb) = cheap_fallback {
            let provider = teumi_router::lookup(fb)
                .map(|i| i.provider.clone())
                .unwrap_or_else(|| cheap_provider.to_string());
            cheap_list.push((fb.to_string(), provider));
        }
        if let Some(fb) = strong_fallback {
            let provider = teumi_router::lookup(fb)
                .map(|i| i.provider.clone())
                .unwrap_or_else(|| strong_provider.to_string());
            strong_list.push((fb.to_string(), provider));
        }
        template.config.tier_fallbacks = Some(Arc::new(TierFallbacks {
            cheap: cheap_list,
            strong: strong_list,
        }));
        self.set_engine(template);
    }

    pub fn set_engine(&self, engine: Engine) {
        *lock(&self.inner.template) = Some(engine);
    }

    /// The engine a new session starts from.
    pub fn template(&self) -> Option<Engine> {
        lock(&self.inner.template).clone()
    }

    /// The approval mode a session started now begins in, for a client at
    /// this machine or for a `guest` (see [`SessionHandle::hold_for_guest`]).
    /// `None` before a template is set.
    pub fn starting_mode(&self, guest: bool) -> Option<ApprovalModeWire> {
        let template = lock(&self.inner.template);
        let approvals = &template.as_ref()?.config.approvals;
        Some(if guest && approvals.mode_defaulted {
            mode_wire(approvals.mode.stricter(teumi_core::ApprovalMode::Ask))
        } else {
            mode_wire(approvals.mode)
        })
    }

    /// The configured personas (`[agents.<name>]`), read from the engine
    /// template every session starts from. Empty before a template is set.
    pub fn personas(&self) -> std::collections::BTreeMap<String, teumi_core::PersonaSpec> {
        lock(&self.inner.template)
            .as_ref()
            .map(|engine| engine.config.personas.clone())
            .unwrap_or_default()
    }

    /// The skill settings every session shares.
    pub fn skills(&self) -> teumi_core::skills::SkillSettings {
        lock(&self.inner.template)
            .as_ref()
            .map(|engine| engine.config.skills.clone())
            .unwrap_or_default()
    }

    /// The handle for a live session, if one exists.
    /// Drop a session's live handle (deleted sessions): subscribers keep
    /// their channels but no new frames flow.
    pub fn remove(&self, id: &SessionId) -> Option<Arc<SessionHandle>> {
        if let Some(leases) = lock(&self.inner.leases).as_mut() {
            leases.held.remove(id);
        }
        lock(&self.inner.sessions).remove(id)
    }

    /// Other servers use the same sessions directory (one per terminal
    /// window): from now on this server claims each session it opens, and
    /// refuses one another server has open.
    pub fn share_sessions(&self, dir: PathBuf, me: ServerRecord) {
        *lock(&self.inner.leases) = Some(Leases {
            dir,
            me,
            held: HashMap::new(),
        });
    }

    /// Claims session `id` for this server until the session is removed or
    /// the process ends. The error says where the session is open and how to
    /// join it there. A directory whose files cannot be locked claims nothing.
    pub fn claim(&self, id: SessionId) -> Result<(), String> {
        let mut guard = lock(&self.inner.leases);
        let Some(leases) = guard.as_mut() else {
            return Ok(());
        };
        if leases.held.contains_key(&id) {
            return Ok(());
        }
        match SessionLease::claim(&leases.dir, id, &leases.me) {
            Ok(lease) => {
                leases.held.insert(id, lease);
                Ok(())
            }
            // Short, and the command early: clients show it on one line.
            Err(ClaimError::Held(_)) => Err(format!(
                "open in another window; join it with teumi --resume={id}"
            )),
            Err(ClaimError::Io(error)) => {
                tracing::debug!(session = %id, %error, "session not claimed");
                Ok(())
            }
        }
    }

    /// Gives every claimed session back (the server is stopping).
    pub fn release_sessions(&self) {
        if let Some(leases) = lock(&self.inner.leases).as_mut() {
            leases.held.clear();
        }
    }

    /// Interrupt every session's run, for a server that is stopping: a run
    /// that waits for an approval blocks its thread, and the process could not
    /// end before the approval times out.
    pub fn interrupt_all(&self) {
        let handles: Vec<_> = lock(&self.inner.sessions).values().cloned().collect();
        for handle in handles {
            // Nobody took back what was sent into the turn: it waits with the
            // queue for the next time.
            let unread = handle.steer.drain();
            let mut queue = lock(&handle.queue);
            unread
                .into_iter()
                .rev()
                .for_each(|text| queue.push_front(text));
            drop(queue);
            handle.interrupt();
        }
    }

    /// `None` while a session works, or waits for a timer; otherwise how far
    /// the sessions' frames have come, which changes when anything happens.
    pub(crate) fn at_work(&self) -> Option<u64> {
        let handles: Vec<_> = lock(&self.inner.sessions).values().cloned().collect();
        let mut frames = 0;
        for handle in &handles {
            let works = handle.is_busy()
                || handle.no_subtasks().is_err()
                || handle.wake_wire().is_some()
                || !teumi_core::jobs::running(handle.id).is_empty();
            if works {
                return None;
            }
            frames += handle.current_seq();
        }
        Some(frames)
    }

    /// The server that has session `id` open, when it is another one.
    pub fn open_elsewhere(&self, id: &SessionId) -> Option<ServerRecord> {
        let guard = lock(&self.inner.leases);
        let leases = guard.as_ref()?;
        if leases.held.contains_key(id) {
            return None;
        }
        instances::lease_holder(&leases.dir, *id).flatten()
    }

    pub fn handle(&self, id: &SessionId) -> Option<Arc<SessionHandle>> {
        lock(&self.inner.sessions).get(id).cloned()
    }

    /// Get or create the handle for `id`. `pinned` pre-reserves the
    /// session for the next `run_task_with_attachments` (the engine's
    /// `create_session` adopts it); `None` for sessions that will only
    /// ever resume. The per-session engine clone gets the hub's sinks and
    /// a `PinnedCreateStore` over the shared broadcasting store.
    pub fn ensure_session(&self, id: SessionId, pinned: Option<SessionId>) -> Arc<SessionHandle> {
        self.ensure_session_in(id, pinned, None)
    }

    /// [`ensure_session`] with a working-dir override: worktree tasks run
    /// their engine inside the task's worktree.
    pub fn ensure_session_in(
        &self,
        id: SessionId,
        pinned: Option<SessionId>,
        working_dir: Option<PathBuf>,
    ) -> Arc<SessionHandle> {
        self.ensure_session_with(id, pinned, working_dir, None)
    }

    /// The handle of a session the user moved to another folder.
    pub(crate) fn ensure_session_moved(
        &self,
        id: SessionId,
        opened: crate::moving::Opened,
    ) -> Arc<SessionHandle> {
        self.ensure_session_with(id, Some(id), None, Some(opened))
    }

    fn ensure_session_with(
        &self,
        id: SessionId,
        pinned: Option<SessionId>,
        working_dir: Option<PathBuf>,
        opened: Option<crate::moving::Opened>,
    ) -> Arc<SessionHandle> {
        // Callers that can refuse ask `claim` first; this covers sessions
        // this server just created.
        let claimed = self.claim(id);
        if let Err(message) = &claimed {
            tracing::warn!(session = %id, "{message}");
        }
        let mut sessions = lock(&self.inner.sessions);
        if let Some(existing) = sessions.get(&id) {
            return existing.clone();
        }
        // Startup-ordering regression guard: without a template (no
        // set_engine yet) a session attach must 500 once with an
        // actionable name, not panic inside the connection task forever.
        let template = lock(&self.inner.template).clone().unwrap_or_else(|| {
            panic!("SessionHub::set_engine must run before sessions are created (attach of {id})")
        });
        let shared_store = Arc::clone(&template.store);
        let mut engine = template;
        if let Some(opened) = &opened {
            opened.furnish(&mut engine, opened.elsewhere);
        }
        engine.store = PinnedCreateStore::new(Arc::clone(&shared_store), pinned);
        let secrets = SessionSecrets::default();
        secrets.guard(&mut engine);

        // Wire this session's sinks onto the config clone: every delta,
        // tool event, and approval routes back here by session id.
        let mut config = engine.config.clone();
        let delta_hub = self.clone();
        config.on_delta = Some(Arc::new(move |delta: StreamDelta| {
            if let Some(handle) = delta_hub.handle(&id) {
                handle.on_stream_delta(delta);
            }
        }));
        let tool_hub = self.clone();
        config.on_tool_event = Some(Arc::new(move |activity: ToolActivity| {
            if let Some(handle) = tool_hub.handle(&id) {
                if let ToolActivity::Job { job } = &activity {
                    tool_hub.on_job(&handle, job);
                } else {
                    handle.on_tool_activity(activity);
                }
            }
        }));
        let output_hub = self.clone();
        config.on_output = Some(Arc::new(move |call_id: &str, text: &str| {
            if let Some(handle) = output_hub.handle(&id) {
                handle.on_tool_output(call_id, text);
            }
        }));
        let approval_hub = self.clone();
        config.approver = Some(Arc::new(move |ask: &ApprovalAsk<'_>| {
            approval_hub
                .handle(&id)
                .map(|handle| handle.approve_gate(ask.call, ask.agent))
                .unwrap_or(false)
        }));
        if let Some(tree) = working_dir {
            config.working_dir = teumi_core::worktree::folder_in(&tree, &config.working_dir);
        }
        // Each session has its own switch (the template's is shared by
        // clone), and a mode saved with the session applies when stricter.
        config.approval_hold = teumi_core::ApprovalHold::default();
        config.live = teumi_core::LiveSettings::default();
        if let Some(saved) = shared_store.saved_approval_mode(id) {
            let mode = config.approvals.mode;
            if saved.stricter(mode) != mode {
                config.approvals.mode = saved;
                config.approvals.mode_defaulted = false;
            }
        }
        // The model picked in this session goes on answering it, unless this
        // server was started with another one or lost its provider.
        if let Some(pick) = shared_store.saved_model_pick(id) {
            if !config.model_flagged && engine.providers.contains_key(&pick.provider) {
                let model = teumi_router::names::renamed(&pick.model, |provider| {
                    provider == pick.provider && teumi_router::serves(provider)
                })
                .map_or(pick.model, |new| new.model);
                pin_pick(&mut engine, &mut config, &model, &pick.provider);
            }
        }
        // It goes on planning.
        let plan_state = shared_store.saved_plan_state(id);
        if plan_state.planning {
            config.phase = Phase::Plan;
        }
        // One steer inbox per session, owned by the handle. The engine
        // drains it between model turns; `SetConfig` clones this config
        // (apply_config), so the inbox survives config patches.
        let steer = Arc::new(SteerInbox::new());
        config.steer = Some(Arc::clone(&steer));
        // A command left in the background goes on between runs; the hub
        // wakes the session when it ends (`on_job`).
        config.jobs_outlive_run = true;
        // The template's switch would hold every session.
        config.pause = Default::default();
        engine.config = config;

        // What waited here when the session was left waits again. One that is
        // open in another window has its messages there.
        let waiting = match claimed {
            Ok(()) => shared_store.saved_waiting(id),
            Err(_) => Vec::new(),
        };

        let goal = shared_store.saved_goal(id).unwrap_or_default();

        let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
        let handle = Arc::new(SessionHandle {
            id,
            tx,
            seq: Mutex::new(0),
            run: Mutex::new(None),
            next_run: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            gate_order: Mutex::new(()),
            aborted: AtomicBool::new(false),
            stuck: AtomicBool::new(false),
            failed: Mutex::new(None),
            limit_ends: Mutex::new(None),
            busy: AtomicBool::new(false),
            deleting: AtomicBool::new(false),
            rewinding: AtomicBool::new(false),
            shared_store,
            secrets,
            approval_timeout: Mutex::new(default_approval_timeout()),
            allow_rest: AtomicBool::new(false),
            allow_tools: Mutex::new(std::collections::HashSet::new()),
            elsewhere: AtomicBool::new(opened.as_ref().is_some_and(|o| o.elsewhere)),
            commands: Mutex::new(opened.and_then(|o| o.commands)),
            tracker: Mutex::new(ActivityTracker::new()),
            text: Mutex::new(String::new()),
            reasoning: Mutex::new(String::new()),
            live_approval: Mutex::new(VecDeque::new()),
            usage: Mutex::new(Usage::default()),
            goal: Mutex::new(goal),
            persona: Mutex::new(None),
            persona_base: Mutex::new(None),
            engine: Mutex::new(engine),
            steer,
            queue: Mutex::new(waiting.iter().cloned().collect()),
            starting: Mutex::new(None),
            waiting_saved: Mutex::new(waiting),
            plan: Mutex::new(Vec::new()),
            plan_pending: AtomicBool::new(plan_state.waits),
            plan_state_saved: Mutex::new(plan_state),
            context: Mutex::new(None),
            workspace_dirty: Mutex::new(None),
            wake: Mutex::new(None),
            subtasks: Mutex::new(Vec::new()),
        });
        sessions.insert(id, Arc::clone(&handle));
        handle
    }

    /// One persisted event reached the shared store: fold it into the
    /// session's live view and fan it out. Unknown sessions (e.g. events
    /// appended outside the server) are ignored.
    pub fn on_persisted(&self, id: SessionId, event: &SessionEvent) {
        if let Some(handle) = self.handle(&id) {
            handle.on_persisted(event);
        }
    }

    /// The goal of a session was set, met or taken off.
    fn on_goal(&self, id: SessionId, goal: String) {
        if let Some(handle) = self.handle(&id) {
            handle.show_goal(goal);
        }
    }

    /// Spawn a run for a session: busy-check + slot store are atomic, the
    /// run task itself publishes the terminal frame on completion.
    pub fn start_run(&self, id: SessionId, run: RunFuture) -> Result<(), String> {
        self.spawn_run(id, Box::pin(async move { RunEnd::Turn(run.await) }))
    }

    /// Spawn a user-issued `!command` run (PARITY-C) in the run slot: busy,
    /// interruptible and approval-gated like a turn, with the same terminal
    /// frame (TurnDone / TurnFailed) but no Notify.
    pub fn start_shell_run(&self, id: SessionId, run: ShellRunFuture) -> Result<(), String> {
        self.spawn_run(id, Box::pin(async move { RunEnd::Shell(run.await) }))
    }

    fn spawn_run(
        &self,
        id: SessionId,
        run: Pin<Box<dyn Future<Output = RunEnd> + Send>>,
    ) -> Result<(), String> {
        let handle = self
            .handle(&id)
            .ok_or_else(|| format!("no such session {id}"))?;
        // The run slot lock orders this against interrupt (which holds it
        // across its `aborted` store) and against begin_delete's fence.
        let mut slot = lock(&handle.run);
        if slot.is_some() {
            return Err("session busy (a run is active)".to_string());
        }
        if handle.deleting.load(Ordering::Relaxed) {
            return Err(format!("session {id} is being deleted"));
        }
        if handle.rewinding.load(Ordering::Relaxed) {
            return Err("the session is being rewound; send it again".to_string());
        }
        {
            let _order = lock(&handle.gate_order);
            handle.aborted.store(false, Ordering::Relaxed);
        }
        // The steer inbox is NOT cleared here. A steer that raced the end of
        // the previous run (pushed while its slot was still held, after the
        // engine's last drain) waits in the inbox and is injected at the
        // start of this run. Only an interrupt discards pending steers.
        // "Allow all" is sticky for the rest of the RUN only (AGENTS.md
        // interaction semantics): a new run starts un-approved.
        handle.allow_rest.store(false, Ordering::Relaxed);
        handle.set_paused(false);
        // Busy before the task can run, so a child ask from its first turn
        // already sees a live run (approve_gate's run-end check).
        handle.busy.store(true, Ordering::Relaxed);
        let owner = Arc::clone(&handle);
        let hub = self.clone();
        let generation = handle.next_run.fetch_add(1, Ordering::Relaxed);
        let task = tokio::spawn(async move {
            let end = run.await;
            // H9b: the context gauge is recomputed for every run outcome
            // (success or failure) before the terminal frame. An abort never
            // reaches this point; interrupt refreshes on its own path.
            owner.refresh_context().await;
            owner.refresh_workspace_detached();
            // The done Notify names the session: the title is read here,
            // with no hub lock held, and only for a successful turn.
            let title = if matches!(end, RunEnd::Turn(Ok(_))) {
                owner.notify_title().await
            } else {
                None
            };
            // `complete` returns only after its run-slot and seq guards are
            // dropped, so the starter may take the slot itself.
            if let Some(next) = owner.complete(generation, end, title) {
                hub.start_queued(owner.id, next);
            }
        });
        *slot = Some(ActiveRun { generation, task });
        Ok(())
    }

    /// Install the starter for queued messages (set once by the dispatch
    /// layer at server start; later calls are ignored).
    pub fn set_run_starter(&self, starter: RunStarter) {
        let _ = self.inner.run_starter.set(starter);
    }

    /// A background shell command of this session started or settled. A
    /// settled one notifies, and wakes the agent when no run is live to pick
    /// the notice up. It does not wake a session whose last run the user
    /// interrupted, one that waits on a plan decision, or one whose command
    /// the user stopped: there the notice waits for the next message.
    fn on_job(&self, handle: &Arc<SessionHandle>, job: &teumi_core::BackgroundJob) {
        use teumi_core::JobState;
        {
            // Listed under the seq lock, so frames arrive in list order.
            let mut seq = lock(&handle.seq);
            let jobs = teumi_core::jobs::list(handle.id);
            handle.publish_locked(&mut seq, Payload::JobsChanged { jobs });
        }
        let ok = match job.state {
            JobState::Running | JobState::Stopped => return,
            JobState::Exited { code } => code == Some(0),
        };
        handle.publish(Payload::Notify {
            kind: if ok {
                NotifyKind::Done
            } else {
                NotifyKind::Failed
            },
            text: notify_job_text(&job.id, ok),
        });
        let idle = {
            let slot = lock(&handle.run);
            slot.is_none()
                && !handle.aborted.load(Ordering::Relaxed)
                && !handle.deleting.load(Ordering::Relaxed)
                && !handle.rewinding.load(Ordering::Relaxed)
                && !handle.plan_pending()
        };
        // The notice itself stays queued until a run takes it, so losing a
        // race against a submit here loses nothing.
        if idle && teumi_core::jobs::has_notices(handle.id) {
            self.start_queued(handle.id, teumi_core::jobs::wake_text());
        }
    }

    /// Whether a run starter has been installed.
    pub fn has_run_starter(&self) -> bool {
        self.inner.run_starter.get().is_some()
    }

    /// Start a popped follow-up. Runs on the completed run's task with no
    /// hub lock held. Without a starter the message is reported, not lost
    /// silently.
    pub(crate) fn start_queued(&self, id: SessionId, text: String) {
        match self.inner.run_starter.get() {
            Some(starter) => starter(id, text),
            None => {
                if let Some(handle) = self.handle(&id) {
                    handle.publish(Payload::Note {
                        text: format!("queued message not started: no run starter ({text})"),
                    });
                }
            }
        }
    }

    /// Every armed scheduled wake in this hub, for the persisted registry
    /// (H5a).
    pub(crate) fn armed_wakes(&self) -> Vec<(SessionId, WakeWire)> {
        let sessions = lock(&self.inner.sessions);
        sessions
            .values()
            .filter_map(|handle| handle.wake_wire().map(|wire| (handle.id, wire)))
            .collect()
    }

    /// This server decides about the session's row in the wake registry.
    pub(crate) fn own_wake_row(&self, id: SessionId) {
        lock(&self.inner.wake_owner).insert(id);
    }

    /// Whether the session's row in the wake registry is this server's.
    pub(crate) fn owns_wake_row(&self, id: &SessionId) -> bool {
        lock(&self.inner.wake_owner).contains(id)
    }

    /// Hold a message for the session's next run (see
    /// [`SessionHandle::enqueue_message`]).
    pub fn enqueue(&self, id: SessionId, text: String) -> Result<(), String> {
        let handle = self
            .handle(&id)
            .ok_or_else(|| format!("no such session {id}"))?;
        handle.enqueue_message(text)
    }

    /// Remove the queued message at `index` (see
    /// [`SessionHandle::dequeue_message`]).
    pub fn dequeue(&self, id: SessionId, index: u32) -> Result<(), String> {
        let handle = self
            .handle(&id)
            .ok_or_else(|| format!("no such session {id}"))?;
        handle.dequeue_message(index as usize)
    }

    /// Steer a session's active run (see [`SessionHandle::steer_message`]).
    /// Errors: no such session, or the session has no active run (submit
    /// instead).
    pub fn steer(&self, id: SessionId, text: String) -> Result<(), String> {
        let handle = self
            .handle(&id)
            .ok_or_else(|| format!("no such session {id}"))?;
        handle.steer_message(text)
    }

    /// Steer a live sub-agent of `id` (see [`SessionHandle::steer_agent`]).
    pub fn steer_agent(&self, id: SessionId, agent: &str, text: String) -> Result<(), String> {
        let handle = self
            .handle(&id)
            .ok_or_else(|| format!("no such session {id}"))?;
        handle.steer_agent(agent, text)
    }

    /// Stop a live sub-agent of `id` (see [`SessionHandle::kill_agent`]).
    pub fn kill_agent(&self, id: SessionId, agent: &str) -> Result<(), String> {
        let handle = self
            .handle(&id)
            .ok_or_else(|| format!("no such session {id}"))?;
        handle.kill_agent(agent)
    }

    /// Start deleting a session. Fails while a run holds its slot. Until
    /// [`finish_delete`](Self::finish_delete) or
    /// [`cancel_delete`](Self::cancel_delete), no run may start: the busy
    /// check and the fence happen under one run-slot lock, so a submit
    /// cannot begin a run between the check and the removal.
    pub fn begin_delete(&self, id: SessionId) -> Result<(), String> {
        self.claim(id)?;
        let handle = self.ensure_session(id, None);
        let slot = lock(&handle.run);
        if slot.is_some() {
            return Err("session is running - interrupt it before deleting".to_string());
        }
        handle.no_subtasks()?;
        if handle.rewinding.load(Ordering::Relaxed) {
            return Err("the session is being rewound; try again".to_string());
        }
        handle.deleting.store(true, Ordering::Relaxed);
        drop(slot);
        Ok(())
    }

    /// The delete failed: lift the fence, keep the session.
    pub fn cancel_delete(&self, id: SessionId) {
        if let Some(handle) = self.handle(&id) {
            let _slot = lock(&handle.run);
            handle.deleting.store(false, Ordering::Relaxed);
        }
    }

    /// The session is gone from the store: drop its live handle and stop
    /// its background commands.
    pub fn finish_delete(&self, id: SessionId) {
        teumi_core::jobs::forget(id);
        self.remove(&id);
    }

    /// The request, in `scope` or in any session, when only the owner of this
    /// computer may say yes to it: the name of its call.
    pub(crate) fn asked_of_owner(
        &self,
        scope: Option<SessionId>,
        request_id: &str,
    ) -> Option<String> {
        let sessions = lock(&self.inner.sessions);
        let mut handles = sessions
            .values()
            .filter(|h| scope.is_none_or(|id| id == h.id));
        handles.find_map(|h| h.asked_of_owner(request_id))
    }

    /// Apply an approval decision wherever the request lives (first
    /// responder wins; the request ids are globally unique). Returns the
    /// session that owned it.
    pub fn resolve_any(&self, request_id: &str, decision: Decision) -> Result<SessionId, String> {
        let sessions = lock(&self.inner.sessions);
        for handle in sessions.values() {
            if handle.resolve(request_id, decision).is_ok() {
                return Ok(handle.id);
            }
        }
        Err(format!(
            "unknown or already-resolved request id {request_id}"
        ))
    }
}

/// How long counting the changed paths may take.
const WORKSPACE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The number of changed paths in `dir`'s git working tree (the lines of
/// `git status --porcelain`), or `None` when `dir` is not a repository or
/// git cannot run.
fn changed_paths(dir: &std::path::Path) -> Option<u32> {
    let output = std::process::Command::new("git")
        .args(["status", "--porcelain", "--"])
        // Not into network drives mounted inside the tree.
        .args(teumi_core::fsguard::git_excludes(dir))
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let lines = output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .count();
    Some(u32::try_from(lines).unwrap_or(u32::MAX))
}

/// The terminal `TurnDone` summary of a user-issued shell run: no answer,
/// no turns, one tool call when the command ran.
fn shell_summary(id: SessionId, outcome: &UserShellOutcome) -> WireRunSummary {
    WireRunSummary {
        session_id: id,
        answer: String::new(),
        turns: 0,
        tool_calls: u32::from(outcome.allowed),
        usage: Usage::default(),
        models_used: Vec::new(),
    }
}

/// Text of the `Notify` a plan proposal sends.
pub(crate) const NOTIFY_PLAN_TEXT: &str = "plan ready for review";

/// Characters of a failed run's first error line kept in its `Notify`.
const NOTIFY_FAILED_CHARS: usize = 120;

/// Characters of a wake's prompt kept in its `Notify`.
const NOTIFY_WAKE_CHARS: usize = 80;

/// Characters of a session title kept in a done `Notify`.
const NOTIFY_TITLE_CHARS: usize = 60;

/// Notify text for a finished run: `done: <title>` cut to 60 chars, or
/// `done: <short session id>` when the session has no title. Every `Notify`
/// text is built here, so the wording lives in one place (H5a).
pub(crate) fn notify_done_text(session: SessionId, title: Option<&str>) -> String {
    format!("done: {}", notify_name(session, title))
}

/// Notify text for a run that stopped for the user because its agent went
/// round in circles, named like a finished one.
pub(crate) fn notify_stuck_text(session: SessionId, title: Option<&str>) -> String {
    format!("stuck, needs you: {}", notify_name(session, title))
}

fn notify_name(session: SessionId, title: Option<&str>) -> String {
    match title.map(str::trim).filter(|title| !title.is_empty()) {
        Some(title) => title.chars().take(NOTIFY_TITLE_CHARS).collect(),
        None => session.to_string()[..8].to_string(),
    }
}

/// Notify text for a pending approval: `approval needed: <tool name>`. The
/// tool's arguments never go here: the text becomes a phone push.
pub(crate) fn notify_approval_text(tool: &str) -> String {
    match tool {
        teumi_core::lessons::ASK => "done, with a question: remember a fix?".into(),
        _ => format!("approval needed: {tool}"),
    }
}

/// Calls that stand for a question of Teumi's own, asked whatever the run may
/// do. Its yes is for one thing, and not for a guest to give.
fn asks_the_owner(call: &str) -> bool {
    matches!(call, teumi_core::screen::ASK | teumi_core::lessons::ASK)
}

/// Notify text for a failed run: its first error line, cut to 120 chars.
pub(crate) fn notify_failed_text(error: &str) -> String {
    let first = error.lines().next().unwrap_or("");
    format!(
        "failed: {}",
        first.chars().take(NOTIFY_FAILED_CHARS).collect::<String>()
    )
}

/// Notify text for a finished background sub-agent (H3d): the shared view
/// wording, `sub-agent <label> finished` or `... failed`.
pub(crate) fn notify_agent_text(label: &str, ok: bool) -> String {
    teumi_view::agent_finished_text(label, ok)
}

/// Notify text for a settled background command. Its command line never goes
/// here: the text becomes a phone push.
pub(crate) fn notify_job_text(id: &str, ok: bool) -> String {
    let verdict = if ok { "finished" } else { "failed" };
    format!("background command {id} {verdict}")
}

/// Notify text for a fired wake: the first 80 chars of its prompt.
pub(crate) fn notify_wake_text(prompt: &str) -> String {
    format!(
        "wake: {}",
        prompt.chars().take(NOTIFY_WAKE_CHARS).collect::<String>()
    )
}

pub use teumi_core::engine::session_title;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use teumi_core::testing::{InMemoryStore, StaticSelector};
    use teumi_core::{EngineConfig, ToolRegistry};

    #[test]
    fn a_goal_is_not_shown_as_what_the_user_typed() {
        let shown = |task: &str| teumi_types::typed_task(task).to_string();
        // As sessions of before have it.
        let note = "\n\n(Goal for this run: all green. When it is met, end your reply with the exact line: GOAL COMPLETE)";
        assert_eq!(shown(&format!("fix it{note}")), "fix it");
        let planned = format!("fix it\n\n{}", teumi_types::PLAN_SUFFIX);
        assert_eq!(shown(&format!("{planned}{note}")), "fix it");
        assert_eq!(shown("(Goal for this run: x"), "(Goal for this run: x");
    }

    #[test]
    fn changed_paths_counts_porcelain_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git(&["init", "-q"]) {
            return; // no git on this machine: nothing to count
        }
        assert_eq!(changed_paths(dir.path()), Some(0));
        std::fs::write(dir.path().join("a.txt"), "a").expect("write");
        std::fs::write(dir.path().join("b.txt"), "b").expect("write");
        assert_eq!(changed_paths(dir.path()), Some(2));
    }

    fn test_hub() -> SessionHub {
        let hub = SessionHub::empty();
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::new()),
            config: EngineConfig {
                default_model: "mock-model".into(),
                default_provider: "mock".into(),
                ..EngineConfig::default()
            },
        });
        hub
    }

    /// A run that parks until the test interrupts it.
    fn parked_run(id: SessionId) -> RunFuture {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(RunSummary {
                session_id: id,
                answer: "unreachable".into(),
                turns: 0,
                tool_calls: 0,
                usage: Default::default(),
                models_used: vec![],
                stop_label: "end_turn",
                goal: None,
            })
        })
    }

    /// The handle's engine config carries the handle's own inbox.
    #[test]
    fn session_engine_config_carries_the_handle_steer_inbox() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let config_inbox = lock(&handle.engine)
            .config
            .steer
            .clone()
            .expect("steer wired");
        assert!(Arc::ptr_eq(&config_inbox, &handle.steer));
    }

    #[test]
    fn steer_on_an_idle_session_is_refused() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        hub.ensure_session(id, None);
        let err = hub.steer(id, "change course".into()).unwrap_err();
        assert_eq!(err, STEER_IDLE);
        assert!(hub.handle(&id).unwrap().steer.is_empty());
        assert!(hub.steer(SessionId::new_v4(), "x".into()).is_err());
    }

    #[tokio::test]
    async fn steer_on_a_busy_session_queues_and_publishes_steered() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut rx = handle.tx.subscribe();
        hub.start_run(id, parked_run(id)).unwrap();
        hub.steer(id, "use the other crate".into()).unwrap();
        assert_eq!(
            handle.steer.drain(),
            vec!["use the other crate".to_string()]
        );
        let frame = rx.recv().await.expect("live frame");
        let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
        assert_eq!(json["type"], "steered");
        assert_eq!(json["text"], "use the other crate");
        handle.interrupt();
    }

    #[tokio::test]
    async fn interrupt_hands_back_the_steers_nobody_read() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut frames = handle.subscribe();
        hub.start_run(id, parked_run(id)).unwrap();
        hub.steer(id, "first".into()).unwrap();
        hub.steer(id, "second".into()).unwrap();
        assert!(handle.interrupt());
        assert!(handle.steer.is_empty());
        let unread = loop {
            let frame = frames.try_recv().expect("the end of the run");
            let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
            if json["type"] == "turn_aborted" {
                break json["unread"].clone();
            }
        };
        assert_eq!(unread, serde_json::json!(["first", "second"]));
    }

    /// A client that attaches after an interrupted turn is told of its
    /// sub-agents as past ones, not as the ones of the next turn.
    #[tokio::test]
    async fn the_subagents_of_an_ended_turn_are_past_ones() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        handle.on_tool_activity(ToolActivity::SubagentStarted {
            id: "a1".into(),
            label: "explore".into(),
            agent: None,
            parent_id: None,
            task: None,
        });
        assert_eq!(handle.live_state().subagents.len(), 1);
        assert!(handle.interrupt());
        let live = handle.live_state();
        assert!(live.subagents.is_empty() && live.turn_tools.is_empty());
        assert_eq!(live.past_subagents[0].id, "a1");
    }

    /// S12: a run that an interrupt ended can still reach `complete`. It
    /// must not take the slot of the run that started after it, nor publish
    /// a terminal frame for it.
    #[tokio::test]
    async fn a_stale_completion_leaves_the_newer_runs_slot_alone() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        let first = lock(&handle.run).as_ref().unwrap().generation;
        assert!(handle.interrupt());
        hub.start_run(id, parked_run(id)).unwrap();
        let second = lock(&handle.run).as_ref().unwrap().generation;
        assert_ne!(first, second);

        let mut rx = handle.tx.subscribe();
        let stale = RunEnd::Turn(Err(teumi_core::Error::Other(anyhow::anyhow!("late"))));
        assert!(handle.complete(first, stale, None).is_none());
        assert!(handle.is_busy(), "the newer run still holds the slot");
        assert!(handle.live_state().running);
        assert!(rx.try_recv().is_err(), "no terminal frame for the old run");

        // The slot's own run still completes normally.
        let end = RunEnd::Turn(Err(teumi_core::Error::Other(anyhow::anyhow!("real"))));
        handle.complete(second, end, None);
        assert!(!handle.is_busy());
        let frame: serde_json::Value =
            serde_json::from_str(&rx.try_recv().expect("turn_failed").json).unwrap();
        assert_eq!(frame["type"], "turn_failed");
    }

    /// H9b: a finished run publishes `ContextChanged` before its `TurnDone`,
    /// and the gauge rides `LiveState` (what an attach snapshot carries).
    #[tokio::test]
    async fn a_finished_run_publishes_and_reports_the_context_gauge() {
        let store = Arc::new(InMemoryStore::new());
        let hub = SessionHub::empty();
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(ToolRegistry::new()),
            store: store.clone(),
            config: EngineConfig {
                default_model: "mock-model".into(),
                default_provider: "mock".into(),
                ..EngineConfig::default()
            },
        });
        let id = store.create_session("gauge").await.unwrap().id;
        let handle = hub.ensure_session(id, None);
        assert!(
            handle.live_state().context.is_none(),
            "no gauge before a run"
        );

        let mut rx = handle.tx.subscribe();
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        done.send(()).unwrap();

        let mut saw_gauge = false;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("a live frame")
                .expect("channel open");
            let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
            match json["type"].as_str() {
                Some("context_changed") => saw_gauge = true,
                Some("turn_done") => break,
                _ => {}
            }
        }
        assert!(saw_gauge, "ContextChanged precedes TurnDone");
        let context = handle.live_state().context.expect("gauge in live state");
        assert!(
            context.used > 0,
            "system prompt and tool specs always count"
        );
        assert!(context.window > 0, "the window is never zero");
    }

    /// Frames up to and including the first `notify` of `kind`.
    async fn until_notify(
        rx: &mut broadcast::Receiver<LiveFrame>,
        kind: &str,
    ) -> Vec<serde_json::Value> {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut seen = Vec::new();
            loop {
                let frame = rx.recv().await.expect("live frame");
                let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
                let hit = json["type"] == "notify" && json["kind"] == kind;
                seen.push(json);
                if hit {
                    return seen;
                }
            }
        })
        .await
        .expect("notify arrives")
    }

    /// The `notify` frames among `frames`, as (kind, text) pairs.
    fn notify_pairs(frames: &[serde_json::Value]) -> Vec<(String, String)> {
        frames
            .iter()
            .filter(|f| f["type"] == "notify")
            .map(|f| {
                (
                    f["kind"].as_str().unwrap().to_string(),
                    f["text"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// H3d: a background child's settlement pushes `AgentFinished` and its
    /// `Notify` (done for success, failed for a failure or a kill), in that
    /// order, and no raw `tool` frame.
    #[tokio::test]
    async fn a_background_child_finish_pushes_agent_finished_and_notify() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut rx = handle.subscribe();
        handle.on_tool_activity(ToolActivity::BackgroundFinished {
            id: "a1".into(),
            label: "delegate".into(),
            ok: true,
            brief: "all good".into(),
        });
        handle.on_tool_activity(ToolActivity::BackgroundFinished {
            id: "a2".into(),
            label: "persona".into(),
            ok: false,
            brief: "stopped by the user".into(),
        });
        let mut frames = Vec::new();
        for _ in 0..4 {
            let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("frame arrives")
                .expect("live frame");
            frames.push(serde_json::from_str::<serde_json::Value>(&frame.json).unwrap());
        }
        assert_eq!(frames[0]["type"], "agent_finished");
        assert_eq!(frames[0]["agent"], "a1");
        assert_eq!(frames[0]["ok"], true);
        assert_eq!(frames[0]["brief"], "all good");
        assert_eq!(frames[1]["type"], "notify");
        assert_eq!(frames[2]["type"], "agent_finished");
        assert_eq!(frames[2]["ok"], false);
        assert_eq!(
            notify_pairs(&frames),
            vec![
                (
                    "done".to_string(),
                    "sub-agent delegate finished".to_string()
                ),
                ("failed".to_string(), "sub-agent persona failed".to_string()),
            ]
        );
        assert!(
            frames.iter().all(|f| f["type"] != "tool"),
            "a settlement is a push, not a tool frame"
        );
    }

    /// H3d: steering or stopping an agent that is not live is refused with the
    /// requester's error, and an unknown session is refused too.
    #[tokio::test]
    async fn steer_and_kill_agent_refuse_unknown_agents_and_sessions() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        hub.ensure_session(id, None);
        assert!(hub
            .steer_agent(id, "nobody", "x".into())
            .unwrap_err()
            .contains("no live sub-agent"));
        assert!(hub
            .kill_agent(id, "nobody")
            .unwrap_err()
            .contains("no live sub-agent"));
        assert!(hub
            .kill_agent(SessionId::new_v4(), "nobody")
            .unwrap_err()
            .contains("no such session"));
    }

    #[tokio::test]
    async fn a_finished_run_notifies_done() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        let mut rx = handle.subscribe();
        done.send(()).unwrap();
        let frames = until_notify(&mut rx, "done").await;
        assert!(frames.iter().any(|f| f["type"] == "turn_done"));
        let expected = notify_done_text(id, None);
        assert_eq!(
            notify_pairs(&frames),
            vec![("done".to_string(), expected.clone())]
        );
        assert!(expected.starts_with("done: ") && expected.len() == "done: ".len() + 8);
    }

    #[tokio::test]
    async fn a_finished_run_names_the_session_by_title() {
        let store: Arc<dyn teumi_core::SessionStore> = Arc::new(InMemoryStore::new());
        let hub = SessionHub::empty();
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(ToolRegistry::new()),
            store: store.clone(),
            config: EngineConfig {
                default_model: "mock-model".into(),
                default_provider: "mock".into(),
                ..EngineConfig::default()
            },
        });
        let title = "x".repeat(80);
        let id = store.create_session(&title).await.unwrap().id;
        let handle = hub.ensure_session(id, None);
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        let mut rx = handle.subscribe();
        done.send(()).unwrap();
        let frames = until_notify(&mut rx, "done").await;
        assert_eq!(
            notify_pairs(&frames),
            vec![("done".to_string(), format!("done: {}", "x".repeat(60)))]
        );
        assert_eq!(handle.notify_title().await.as_deref(), Some(title.as_str()));
    }

    #[test]
    fn done_text_uses_the_title_when_present_and_the_id_otherwise() {
        let id = SessionId::new_v4();
        let short = &id.to_string()[..8];
        assert_eq!(notify_done_text(id, None), format!("done: {short}"));
        assert_eq!(notify_done_text(id, Some("   ")), format!("done: {short}"));
        assert_eq!(
            notify_done_text(id, Some("fix the parser")),
            "done: fix the parser"
        );
    }

    #[tokio::test]
    async fn a_failed_run_notifies_failed_with_the_first_error_line() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, failing_run(gate)).unwrap();
        let mut rx = handle.subscribe();
        done.send(()).unwrap();
        let frames = until_notify(&mut rx, "failed").await;
        assert!(frames.iter().any(|f| f["type"] == "turn_failed"));
        let error = teumi_core::Error::Session("boom".into()).to_string();
        assert_eq!(
            notify_pairs(&frames),
            vec![("failed".to_string(), notify_failed_text(&error))]
        );
    }

    #[test]
    fn notify_texts_are_built_in_one_place_and_cut_short() {
        let long_error = format!("{}\nsecond line", "e".repeat(200));
        let failed = notify_failed_text(&long_error);
        assert_eq!(failed, format!("failed: {}", "e".repeat(120)));
        let wake = notify_wake_text(&"w".repeat(100));
        assert_eq!(wake, format!("wake: {}", "w".repeat(80)));
        assert_eq!(NOTIFY_PLAN_TEXT, "plan ready for review");
    }

    #[tokio::test]
    async fn a_proposed_plan_notifies_plan_ready() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                phase: Some(Phase::Plan),
                ..ConfigPatch::default()
            })
            .unwrap();
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        handle.on_persisted(&teumi_core::SessionEvent::Plan {
            items: vec![teumi_core::PlanItem {
                text: "add the parser".into(),
                done_criteria: "parser tests pass".into(),
                status: "pending".into(),
            }],
        });
        let mut rx = handle.subscribe();
        done.send(()).unwrap();
        let frames = until_notify(&mut rx, "plan").await;
        assert!(frames.iter().any(|f| f["type"] == "plan_proposed"));
        // The plan run ended (done), then waits for a decision (plan).
        assert_eq!(
            notify_pairs(&frames),
            vec![
                ("done".to_string(), notify_done_text(id, None)),
                ("plan".to_string(), NOTIFY_PLAN_TEXT.to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn an_interrupted_run_notifies_nothing() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        let mut rx = handle.subscribe();
        assert!(handle.interrupt());
        let frames = tokio::time::timeout(Duration::from_secs(2), async {
            let mut seen = Vec::new();
            loop {
                let frame = rx.recv().await.expect("live frame");
                let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
                let end = json["type"] == "turn_aborted";
                seen.push(json);
                if end {
                    return seen;
                }
            }
        })
        .await
        .expect("turn_aborted arrives");
        assert!(notify_pairs(&frames).is_empty(), "abort is not a notify");
    }

    /// The engine's task runs on after an interrupt until it next waits. A
    /// start or a text it still sends would make every client show a run.
    #[tokio::test]
    async fn an_interrupted_run_starts_nothing_more() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let start = || ToolActivity::Start {
            name: "read".into(),
            call_id: Some("c2".into()),
            arguments: None,
        };
        let text = || StreamDelta::Text("late".into());
        hub.start_run(id, parked_run(id)).unwrap();
        assert!(handle.interrupt());
        let mut rx = handle.subscribe();
        handle.on_tool_activity(start());
        handle.on_stream_delta(text());
        assert!(rx.try_recv().is_err(), "nothing after turn_aborted");
        assert!(handle.live_state().streaming_text.is_empty());
        // The next run is heard again.
        hub.start_run(id, parked_run(id)).unwrap();
        handle.on_tool_activity(start());
        handle.on_stream_delta(text());
        for kind in ["tool", "delta"] {
            let frame = rx.try_recv().expect("a frame");
            let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
            assert_eq!(json["type"], kind);
        }
        handle.interrupt();
    }

    /// The provider broke off: a client that joins now gets nothing of the
    /// half that the answer started with.
    #[tokio::test]
    async fn an_answer_that_starts_again_leaves_no_half_behind() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        handle.on_stream_delta(StreamDelta::Reasoning("hm".into()));
        handle.on_stream_delta(StreamDelta::Text("half an".into()));
        handle.on_stream_delta(StreamDelta::Retrying {
            retry: 1,
            wait_ms: 500,
            reason: String::new(),
        });
        let live = handle.live_state();
        assert_eq!(
            (live.streaming_text, live.streaming_reasoning),
            Default::default()
        );
        handle.on_stream_delta(StreamDelta::Text("all".into()));
        assert_eq!(handle.live_state().streaming_text, "all");
        handle.interrupt();
    }

    /// A run that finishes successfully when the test sends on `done`.
    fn gated_run(id: SessionId, done: tokio::sync::oneshot::Receiver<()>) -> RunFuture {
        Box::pin(async move {
            let _ = done.await;
            Ok(RunSummary {
                session_id: id,
                answer: "ok".into(),
                turns: 1,
                tool_calls: 0,
                usage: Default::default(),
                models_used: vec![],
                stop_label: "end_turn",
                goal: None,
            })
        })
    }

    /// A run that fails when the test sends on `done`.
    fn failing_run(done: tokio::sync::oneshot::Receiver<()>) -> RunFuture {
        Box::pin(async move {
            let _ = done.await;
            Err(teumi_core::Error::Session("boom".into()))
        })
    }

    /// Starter that forwards every starter call to a channel the test reads.
    fn recording_starter(
        hub: &SessionHub,
    ) -> tokio::sync::mpsc::UnboundedReceiver<(SessionId, String)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        hub.set_run_starter(Arc::new(move |id, text| {
            let _ = tx.send((id, text));
        }));
        rx
    }

    fn queued_of(handle: &SessionHandle) -> Vec<String> {
        handle.live_state().queued
    }

    #[tokio::test]
    async fn enqueue_on_a_busy_session_publishes_and_shows_in_live_state() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut rx = handle.tx.subscribe();
        hub.start_run(id, parked_run(id)).unwrap();
        hub.enqueue(id, "first follow-up".into()).unwrap();
        hub.enqueue(id, "second".into()).unwrap();
        assert_eq!(
            queued_of(&handle),
            vec!["first follow-up".to_string(), "second".to_string()]
        );
        let frame = rx.recv().await.expect("live frame");
        let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
        assert_eq!(json["type"], "queue_changed");
        assert_eq!(json["queued"], serde_json::json!(["first follow-up"]));
        handle.interrupt();
    }

    #[tokio::test]
    async fn enqueue_on_an_idle_session_is_refused() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let err = hub.enqueue(id, "later".into()).unwrap_err();
        assert_eq!(err, STEER_IDLE);
        assert!(queued_of(&handle).is_empty());
    }

    #[tokio::test]
    async fn dequeue_removes_the_indexed_entry_and_rejects_out_of_range() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        for text in ["a", "b", "c"] {
            hub.enqueue(id, text.into()).unwrap();
        }
        hub.dequeue(id, 1).unwrap();
        assert_eq!(queued_of(&handle), vec!["a".to_string(), "c".to_string()]);
        assert!(hub.dequeue(id, 2).is_err());
        assert_eq!(queued_of(&handle).len(), 2);
        assert!(hub.dequeue(SessionId::new_v4(), 0).is_err());
        handle.interrupt();
    }

    #[tokio::test]
    async fn queue_cap_is_enforced() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        for n in 0..QUEUE_CAP {
            hub.enqueue(id, format!("m{n}")).unwrap();
        }
        assert_eq!(hub.enqueue(id, "overflow".into()).unwrap_err(), QUEUE_FULL);
        assert_eq!(queued_of(&handle).len(), QUEUE_CAP);
        handle.interrupt();
    }

    /// The hub of a new process over the same sessions, after the old one died
    /// without another word.
    fn after_a_crash(hub: &SessionHub) -> SessionHub {
        let engine = lock(&hub.inner.template).clone().unwrap();
        let new = SessionHub::empty();
        new.set_engine(engine);
        new
    }

    fn task_event(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn waiting_messages_are_back_in_the_queue_after_a_crash() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        hub.enqueue(id, "then this".into()).unwrap();
        hub.steer(id, "not that file".into()).unwrap();
        hub.enqueue(id, "and that".into()).unwrap();
        hub.dequeue(id, 1).unwrap();

        let new = after_a_crash(&hub);
        let mut starts = recording_starter(&new);
        let back = new.ensure_session(id, None);
        assert_eq!(queued_of(&back), ["not that file", "then this"]);
        assert!(!back.is_busy() && back.steer.is_empty());
        assert!(starts.try_recv().is_err(), "they wait for the user");

        // The run takes the one sent into it, so only the queue waits.
        handle.steer.drain();
        handle.on_persisted(&task_event("not that file"));
        let back = after_a_crash(&hub).ensure_session(id, None);
        assert_eq!(queued_of(&back), ["then this"]);
        handle.interrupt();
    }

    #[tokio::test]
    async fn a_queued_message_waits_until_its_run_has_it() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        hub.enqueue(id, "next".into()).unwrap();
        done.send(()).unwrap();
        starts.recv().await.expect("starter invoked");
        assert!(queued_of(&handle).is_empty());

        let back = after_a_crash(&hub).ensure_session(id, None);
        assert_eq!(queued_of(&back), ["next"], "its run had not begun");
        handle.on_persisted(&task_event("next"));
        let back = after_a_crash(&hub).ensure_session(id, None);
        assert!(queued_of(&back).is_empty());
    }

    /// Esc takes back what was sent into the turn; closing the window doesn't.
    #[tokio::test]
    async fn closing_keeps_what_an_interrupt_takes_back() {
        for (closed, kept) in [(false, vec!["queued"]), (true, vec!["sent", "queued"])] {
            let hub = test_hub();
            let id = SessionId::new_v4();
            let handle = hub.ensure_session(id, None);
            hub.start_run(id, parked_run(id)).unwrap();
            hub.enqueue(id, "queued".into()).unwrap();
            hub.steer(id, "sent".into()).unwrap();
            if closed {
                hub.interrupt_all();
            } else {
                handle.interrupt();
            }
            let back = after_a_crash(&hub).ensure_session(id, None);
            assert_eq!(queued_of(&back), kept);
        }
    }

    #[tokio::test]
    async fn successful_run_starts_the_front_queued_message() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        hub.enqueue(id, "next".into()).unwrap();
        hub.enqueue(id, "after".into()).unwrap();
        done.send(()).unwrap();
        let (started_id, text) = starts.recv().await.expect("starter invoked");
        assert_eq!(started_id, id);
        assert_eq!(text, "next");
        assert_eq!(queued_of(&handle), vec!["after".to_string()]);
    }

    #[tokio::test]
    async fn failed_or_aborted_run_keeps_the_queue_and_skips_the_starter() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);

        // Failure: TurnFailed, no start, queue intact.
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, failing_run(gate)).unwrap();
        hub.enqueue(id, "kept".into()).unwrap();
        done.send(()).unwrap();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!handle.is_busy());
        assert_eq!(queued_of(&handle), vec!["kept".to_string()]);

        // Interrupt: TurnAborted, no start, queue intact.
        hub.start_run(id, parked_run(id)).unwrap();
        assert!(handle.interrupt());
        assert_eq!(queued_of(&handle), vec!["kept".to_string()]);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(starts.try_recv().is_err(), "starter must not run");
    }

    /// A background command of `id`, settled with `code` through the
    /// session's own sink, as the `bash` tool does it.
    fn settle_job(handle: &SessionHandle, code: i32) {
        let (stop, _stopped) = tokio::sync::oneshot::channel();
        let sink = handle.engine_cell().config.on_tool_event.clone();
        let job = teumi_core::jobs::register(
            handle.id,
            "make all",
            "/nonexistent.log".into(),
            None,
            Duration::ZERO,
            stop,
            sink,
        );
        teumi_core::jobs::settle(
            handle.id,
            &job,
            teumi_core::JobState::Exited { code: Some(code) },
        );
    }

    #[tokio::test]
    async fn a_background_command_that_ends_wakes_an_idle_session() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut rx = handle.tx.subscribe();
        settle_job(&handle, 1);
        let (started, text) = starts.try_recv().expect("woken");
        assert_eq!(started, id);
        assert!(text.starts_with(teumi_types::JOB_NOTICE_PREFIX), "{text}");
        assert!(
            teumi_core::jobs::has_notices(id),
            "the details wait for the run to take them"
        );
        for state in ["running", "exited"] {
            let frame = rx.try_recv().expect("a jobs frame");
            let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
            assert_eq!(json["type"], "jobs_changed");
            assert_eq!(json["jobs"][0]["state"]["kind"], state);
        }
        assert_eq!(handle.live_state().jobs.len(), 1, "a late client sees it");
        // The push names no command line: it can hold a secret.
        let frame = rx.try_recv().expect("a notify frame");
        let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
        assert_eq!(json["type"], "notify");
        assert_eq!(json["kind"], "failed");
        assert_eq!(json["text"], "background command bg1 failed");
        teumi_core::jobs::forget(id);
    }

    #[tokio::test]
    async fn a_live_run_keeps_the_notice_and_a_late_one_starts_the_next_run() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        settle_job(&handle, 0);
        assert!(starts.try_recv().is_err(), "the live run will take it");
        // This run never looks: it was past its last look.
        done.send(()).unwrap();
        let (_, text) = starts.recv().await.expect("started after the run");
        assert_eq!(text, teumi_core::jobs::wake_text());
        teumi_core::jobs::forget(id);
    }

    #[tokio::test]
    async fn after_an_interrupt_the_notice_waits_for_the_user() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        hub.start_run(id, parked_run(id)).unwrap();
        handle.interrupt();
        settle_job(&handle, 0);
        assert!(starts.try_recv().is_err(), "the user said stop");
        assert!(teumi_core::jobs::has_notices(id));
        hub.finish_delete(id);
        assert!(
            !teumi_core::jobs::has_notices(id),
            "deleted with the session"
        );
    }

    fn plan_items() -> Vec<PlanItem> {
        vec![PlanItem {
            text: "add the parser".into(),
            done_criteria: "parser tests pass".into(),
            status: "pending".into(),
        }]
    }

    #[tokio::test]
    async fn live_frames_strip_provider_blocks_but_the_stored_line_keeps_them() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut rx = handle.tx.subscribe();
        let mut message = teumi_core::Message::assistant("answer");
        message.provider_blocks = vec![teumi_core::ProviderBlock {
            provider: "anthropic".into(),
            api: "messages".into(),
            kind: "thinking".into(),
            index: 0,
            payload: serde_json::json!({
                "type": "thinking",
                "thinking": "private",
                "signature": "SIG-LIVE-ONLY"
            }),
        }];
        let event = SessionEvent::Message {
            parent_id: None,
            message,
        };
        handle.on_persisted(&event);
        let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("frame in time")
            .expect("live frame");
        assert!(frame.json.contains("\"answer\""), "{}", frame.json);
        assert!(!frame.json.contains("provider_blocks"), "{}", frame.json);
        assert!(!frame.json.contains("SIG-LIVE-ONLY"), "{}", frame.json);
        let stored = serde_json::to_string(&event).unwrap();
        assert!(stored.contains("provider_blocks"), "{stored}");
        assert!(stored.contains("SIG-LIVE-ONLY"), "{stored}");
    }

    /// Read live frames until one of `kind` arrives (2s budget).
    async fn next_frame_of(
        rx: &mut broadcast::Receiver<LiveFrame>,
        kind: &str,
    ) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = rx.recv().await.expect("live frame");
                let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
                if json["type"] == kind {
                    return json;
                }
            }
        })
        .await
        .expect("frame arrives")
    }

    /// A phase patch sets the engine config for future runs and shows in
    /// the live state; a patch without `phase` leaves it alone.
    #[test]
    fn phase_patch_reaches_the_engine_config_and_live_state() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        assert_eq!(handle.live_state().phase, Some(Phase::Build));
        handle
            .apply_config(&ConfigPatch {
                phase: Some(Phase::Plan),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.phase, Phase::Plan);
        assert_eq!(handle.live_state().phase, Some(Phase::Plan));
        handle
            .apply_config(&ConfigPatch {
                model: Some("other-model".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.phase, Phase::Plan);
    }

    /// A rebuilt engine that has one usable provider and its own defaults.
    fn rebuilt_engine() -> Engine {
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert(
            "anthropic".into(),
            Arc::new(teumi_core::testing::rich_demo_provider()),
        );
        Engine {
            selector: Arc::new(StaticSelector::new("claude-opus-5-5", "anthropic")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::new()),
            config: EngineConfig {
                default_model: "claude-opus-5-5".into(),
                default_provider: "anthropic".into(),
                ..EngineConfig::default()
            },
        }
    }

    fn setup_mark() -> teumi_protocol::ProviderSetupWire {
        teumi_protocol::ProviderSetupWire {
            provider: "anthropic".into(),
            reason: "anthropic: no API key - add one below".into(),
            reusable: Vec::new(),
        }
    }

    /// The server with no provider: the mark is set, a reload that finds no
    /// provider keeps it, and one that finds a provider clears it and gives
    /// the template and a live session the providers and the rebuilt
    /// defaults (the session had none, so it takes them).
    #[test]
    fn a_reload_registers_providers_and_clears_the_no_provider_state() {
        let hub = test_hub();
        hub.set_provider_setup(Some(setup_mark()));
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        assert!(lock(&hub.inner.template)
            .as_ref()
            .unwrap()
            .providers
            .is_empty());

        // A reloader that still finds nothing leaves the state alone.
        assert!(!hub.apply_reload(&test_hub_engine()));
        assert!(hub.provider_setup().is_some());

        hub.set_provider_reloader(ProviderReloader(Arc::new(|| Ok(rebuilt_engine()))));
        assert!(hub.reload_providers().unwrap());
        assert_eq!(hub.provider_setup(), None, "usable now: the mark is gone");
        let template = lock(&hub.inner.template).clone().unwrap();
        assert!(template.providers.contains_key("anthropic"));
        assert_eq!(template.config.default_provider, "anthropic");
        let session = handle.engine_cell();
        assert!(session.providers.contains_key("anthropic"));
        assert_eq!(session.config.default_model, "claude-opus-5-5");
        let choice = session.selector.select(&any_select_request());
        assert_eq!(choice.provider, "anthropic");
        drop(session);
        assert_eq!(handle.live_state().provider, "anthropic");
    }

    /// An engine that already had a provider keeps its own selector and
    /// defaults on a reload; it only gains the new providers.
    #[test]
    fn a_reload_keeps_the_defaults_of_an_engine_that_already_worked() {
        let hub = test_hub();
        {
            let mut template = lock(&hub.inner.template).clone().unwrap();
            template.providers.insert(
                "mock".into(),
                Arc::new(teumi_core::testing::rich_demo_provider()),
            );
            hub.set_engine(template);
        }
        let handle = hub.ensure_session(SessionId::new_v4(), None);
        assert!(hub.apply_reload(&rebuilt_engine()));
        let session = handle.engine_cell();
        assert!(session.providers.contains_key("mock"));
        assert!(session.providers.contains_key("anthropic"));
        assert_eq!(session.config.default_provider, "mock", "own default kept");
    }

    fn test_hub_engine() -> Engine {
        lock(&test_hub().inner.template).clone().unwrap()
    }

    fn any_select_request() -> teumi_core::SelectRequest {
        teumi_core::SelectRequest {
            task: "hi".into(),
            action: teumi_core::ActionKind::Chat,
            context_tokens: 0,
            budget_remaining_usd: None,
        }
    }

    /// A `/model` switch pins the model with a plain reason (not a test
    /// stub's), moves the provider with the model through the catalog, and
    /// a saved default pins future sessions the same way.
    #[test]
    fn a_model_switch_pins_with_a_plain_reason_and_follows_the_catalog_provider() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                model: Some("claude-haiku-5-5".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        let choice = handle.engine_cell().selector.select(&any_select_request());
        assert_eq!(choice.model, "claude-haiku-5-5");
        assert_eq!(choice.provider, "anthropic");
        assert_eq!(choice.reason, teumi_core::PINNED_BY_MODEL_REASON);
        assert_eq!(handle.serving().provider, "anthropic");
        assert_eq!(handle.live_state().provider, "anthropic");

        hub.apply_default_model("claude-opus-5-5", "anthropic");
        let template = lock(&hub.inner.template).clone().expect("template");
        let choice = template.selector.select(&any_select_request());
        assert_eq!(choice.reason, teumi_core::PINNED_DEFAULT_REASON);
    }

    /// An agent file's instructions join the session's own role, the next
    /// agent's replace them, and clearing brings the role back.
    #[test]
    fn an_agent_files_instructions_apply_to_the_session() {
        let agent = |text: &str| teumi_core::PersonaSpec {
            instructions: Some(text.into()),
            ..Default::default()
        };
        let hub = SessionHub::empty();
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::new()),
            config: EngineConfig {
                role_prompt: "You lead.".into(),
                personas: [
                    ("a".to_string(), agent("Review.")),
                    ("b".to_string(), agent("Plan.")),
                ]
                .into(),
                ..EngineConfig::default()
            },
        });
        let handle = hub.ensure_session(SessionId::new_v4(), None);
        let role_after = |name: &str| {
            handle
                .apply_config(&ConfigPatch {
                    persona: Some(name.into()),
                    ..ConfigPatch::default()
                })
                .unwrap();
            handle.engine_cell().config.role_prompt.clone()
        };
        assert_eq!(role_after("a"), "You lead.\n\nReview.");
        assert_eq!(role_after("b"), "You lead.\n\nPlan.");
        assert_eq!(role_after(""), "You lead.");
    }

    /// A persona switch is remembered for the live state (the picker's
    /// current marker), an unknown persona is refused and leaves it alone,
    /// and the template lists the configured personas.
    #[test]
    fn persona_patch_reaches_the_live_state() {
        use teumi_core::PersonaSpec;
        let hub = SessionHub::empty();
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "reviewer".to_string(),
            PersonaSpec {
                description: None,
                system: Some("Review.".into()),
                model: None,
                provider: None,
                allow: Vec::new(),
                deny: Vec::new(),
                ..Default::default()
            },
        );
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::new()),
            config: EngineConfig {
                default_model: "mock-model".into(),
                default_provider: "mock".into(),
                personas,
                ..EngineConfig::default()
            },
        });
        assert_eq!(hub.personas().len(), 1);

        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        assert_eq!(handle.live_state().persona, None);
        assert!(handle
            .apply_config(&ConfigPatch {
                persona: Some("ghost".into()),
                ..ConfigPatch::default()
            })
            .is_err());
        assert_eq!(handle.live_state().persona, None);
        handle
            .apply_config(&ConfigPatch {
                persona: Some("reviewer".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.live_state().persona.as_deref(), Some("reviewer"));
    }

    /// `persona: ""` clears the persona: with none set it is a no-op, and
    /// after a switch the system prompt and allow/deny lists are the ones the
    /// session had before (the persona's additions are gone). An unknown
    /// non-empty name is still refused.
    #[test]
    fn clearing_the_persona_restores_the_session_config() {
        use teumi_core::PersonaSpec;
        let hub = SessionHub::empty();
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "reviewer".to_string(),
            PersonaSpec {
                description: None,
                system: Some("Review.".into()),
                model: None,
                provider: None,
                allow: vec!["read".into()],
                deny: vec!["bash".into()],
                ..Default::default()
            },
        );
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::new()),
            config: EngineConfig {
                default_model: "mock-model".into(),
                default_provider: "mock".into(),
                system: "Default prompt.".into(),
                personas,
                ..EngineConfig::default()
            },
        });
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);

        // No persona set: clearing succeeds and changes nothing.
        handle
            .apply_config(&ConfigPatch {
                persona: Some(String::new()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.live_state().persona, None);
        assert_eq!(handle.engine_cell().config.system, "Default prompt.");

        handle
            .apply_config(&ConfigPatch {
                persona: Some("reviewer".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.system, "Review.");
        assert!(handle
            .engine_cell()
            .config
            .approvals
            .allow
            .contains(&"read".to_string()));

        handle
            .apply_config(&ConfigPatch {
                persona: Some(String::new()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.live_state().persona, None);
        let config = handle.engine_cell().config.clone();
        assert_eq!(config.system, "Default prompt.");
        assert!(config.approvals.allow.is_empty());
        assert!(config.approvals.deny.is_empty());

        // Clearing again is a no-op, and an unknown name is still refused.
        handle
            .apply_config(&ConfigPatch {
                persona: Some(String::new()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert!(handle
            .apply_config(&ConfigPatch {
                persona: Some("ghost".into()),
                ..ConfigPatch::default()
            })
            .is_err());
        assert_eq!(handle.live_state().persona, None);
    }

    /// H7c: a roles patch replaces the engine's roles and reaches the live
    /// state; a patch without roles leaves them alone; an empty value clears.
    #[test]
    fn roles_patch_reaches_the_engine_config_and_live_state() {
        use teumi_core::ModelRoles;
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        assert!(handle.live_state().roles.is_empty());
        let roles = ModelRoles {
            plan: Some("plan-model".into()),
            critic: Some("critic-model".into()),
            ..ModelRoles::default()
        };
        handle
            .apply_config(&ConfigPatch {
                roles: Some(Box::new(roles.clone())),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.roles, roles);
        assert_eq!(handle.live_state().roles, roles);
        handle
            .apply_config(&ConfigPatch {
                model: Some("other-model".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.roles, roles);
        handle
            .apply_config(&ConfigPatch {
                roles: Some(Box::new(ModelRoles::default())),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert!(handle.engine_cell().config.roles.is_empty());
        assert!(handle.live_state().roles.is_empty());
    }

    /// H7a: an effort patch reaches the engine config (future turns) and the
    /// live state; `clear_effort` returns it to the provider default; a patch
    /// without effort fields leaves it alone.
    /// H7b: a reasoning-summary patch reaches the engine config (future
    /// turns) and the live state; a patch without the field leaves it alone.
    #[test]
    fn reasoning_summary_patch_reaches_the_engine_config_and_live_state() {
        use teumi_core::Effort;
        let hub = test_hub();
        let handle = hub.ensure_session(SessionId::new_v4(), None);
        assert!(!handle.engine_cell().config.reasoning_summary);
        assert!(!handle.live_state().reasoning_summary);
        handle
            .apply_config(&ConfigPatch {
                reasoning_summary: Some(true),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert!(handle.engine_cell().config.reasoning_summary);
        assert!(handle.live_state().reasoning_summary);
        handle
            .apply_config(&ConfigPatch {
                effort: Some(Effort::Low),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert!(handle.engine_cell().config.reasoning_summary, "untouched");
        handle
            .apply_config(&ConfigPatch {
                reasoning_summary: Some(false),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert!(!handle.engine_cell().config.reasoning_summary);
    }

    #[test]
    fn effort_patch_reaches_the_engine_config_and_live_state() {
        use teumi_core::Effort;
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        assert_eq!(handle.live_state().effort, None);
        handle
            .apply_config(&ConfigPatch {
                effort: Some(Effort::High),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.effort, Some(Effort::High));
        assert_eq!(handle.live_state().effort, Some(Effort::High));
        handle
            .apply_config(&ConfigPatch {
                model: Some("other-model".into()),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.effort, Some(Effort::High));
        handle
            .apply_config(&ConfigPatch {
                clear_effort: true,
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.engine_cell().config.effort, None);
        assert_eq!(handle.live_state().effort, None);
    }

    #[test]
    fn context_limit_and_autocompact_patches_reach_the_engine_and_live_state() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let live = handle.live_state();
        assert_eq!(live.auto_compact, Some(true));
        assert_eq!(live.compact_threshold, Some(0.8));
        handle
            .apply_config(&ConfigPatch {
                max_input_tokens: Some(500_000),
                auto_compact: Some(false),
                compact_threshold: Some(0.9),
                ..ConfigPatch::default()
            })
            .unwrap();
        let config = handle.engine_cell().config.clone();
        assert_eq!(config.max_input_tokens, 500_000);
        assert!(!config.compaction.enabled);
        assert_eq!(config.compaction.threshold_frac, 0.9);
        let live = handle.live_state();
        assert_eq!(live.max_input_tokens, Some(500_000));
        assert_eq!(live.auto_compact, Some(false));
        assert_eq!(live.compact_threshold, Some(0.9));

        // A bad value rejects the whole patch and changes nothing.
        for bad in [
            ConfigPatch {
                max_input_tokens: Some(100),
                auto_compact: Some(true),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                compact_threshold: Some(1.0),
                auto_compact: Some(true),
                ..ConfigPatch::default()
            },
            ConfigPatch {
                compact_threshold: Some(f64::NAN),
                ..ConfigPatch::default()
            },
        ] {
            assert!(handle.apply_config(&bad).is_err(), "{bad:?}");
        }
        let config = handle.engine_cell().config.clone();
        assert_eq!(config.max_input_tokens, 500_000);
        assert!(!config.compaction.enabled);
        assert_eq!(config.compaction.threshold_frac, 0.9);
    }

    #[test]
    fn trim_output_patch_flips_bash_trimming_and_live_state() {
        let hub = test_hub();
        let handle = hub.ensure_session(SessionId::new_v4(), None);
        // A rejected patch changes nothing, trimming included.
        let bad = ConfigPatch {
            compact_threshold: Some(2.0),
            trim_output: Some(false),
            ..ConfigPatch::default()
        };
        assert!(handle.apply_config(&bad).is_err());
        assert_eq!(
            handle.live_state().trim_output,
            Some(teumi_tools::compress::enabled())
        );
        handle
            .apply_config(&ConfigPatch {
                trim_output: Some(false),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.live_state().trim_output, Some(false));
        handle
            .apply_config(&ConfigPatch {
                trim_output: Some(true),
                ..ConfigPatch::default()
            })
            .unwrap();
        assert_eq!(handle.live_state().trim_output, Some(true));
    }

    /// A successful plan-phase run with a recorded plan proposes it, sets
    /// plan_pending, and does NOT start the queued follow-up.
    #[tokio::test]
    async fn plan_run_with_a_recorded_plan_proposes_it_and_holds_the_queue() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                phase: Some(Phase::Plan),
                ..ConfigPatch::default()
            })
            .unwrap();
        let mut rx = handle.tx.subscribe();
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        hub.enqueue(id, "next".into()).unwrap();
        handle.on_persisted(&SessionEvent::Plan {
            items: plan_items(),
        });
        done.send(()).unwrap();

        let proposed = next_frame_of(&mut rx, "plan_proposed").await;
        assert_eq!(proposed["items"][0]["text"], "add the parser");
        assert!(handle.plan_pending());
        assert!(handle.live_state().plan_pending);
        assert_eq!(queued_of(&handle), vec!["next".to_string()]);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(starts.try_recv().is_err(), "queued start must wait");
    }

    /// A build-phase run publishes no proposal even with a recorded plan,
    /// and the queue starts as before.
    #[tokio::test]
    async fn build_phase_run_publishes_no_plan_proposal() {
        let hub = test_hub();
        let mut starts = recording_starter(&hub);
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        let mut rx = handle.tx.subscribe();
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        hub.enqueue(id, "next".into()).unwrap();
        handle.on_persisted(&SessionEvent::Plan {
            items: plan_items(),
        });
        done.send(()).unwrap();

        let (started, text) = starts.recv().await.expect("queued run starts");
        assert_eq!(started, id);
        assert_eq!(text, "next");
        assert!(!handle.plan_pending());
        while let Ok(frame) = rx.try_recv() {
            let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
            assert_ne!(json["type"], "plan_proposed");
        }
    }

    /// A plan-phase run with no recorded plan proposes nothing.
    #[tokio::test]
    async fn plan_run_without_a_plan_proposes_nothing() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                phase: Some(Phase::Plan),
                ..ConfigPatch::default()
            })
            .unwrap();
        let (done, gate) = tokio::sync::oneshot::channel();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        done.send(()).unwrap();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!handle.is_busy());
        assert!(!handle.plan_pending());
    }

    /// A decision with nothing pending is refused and changes nothing.
    #[test]
    fn decide_plan_with_nothing_pending_is_refused() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        assert_eq!(
            handle.decide_plan(PlanDecision::Approve).unwrap_err(),
            NO_PLAN_PENDING
        );
        assert!(!handle.plan_pending());
    }

    /// decide_plan clears the pending flag, echoes PlanDecided, and only
    /// succeeds once.
    #[tokio::test]
    async fn decide_plan_clears_pending_and_publishes_once() {
        let hub = test_hub();
        let id = SessionId::new_v4();
        let handle = hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                phase: Some(Phase::Plan),
                ..ConfigPatch::default()
            })
            .unwrap();
        let (done, gate) = tokio::sync::oneshot::channel();
        let mut rx = handle.tx.subscribe();
        hub.start_run(id, gated_run(id, gate)).unwrap();
        handle.on_persisted(&SessionEvent::Plan {
            items: plan_items(),
        });
        done.send(()).unwrap();
        next_frame_of(&mut rx, "plan_proposed").await;

        handle.decide_plan(PlanDecision::Revise).unwrap();
        assert!(!handle.plan_pending());
        assert!(!handle.live_state().plan_pending);
        let decided = next_frame_of(&mut rx, "plan_decided").await;
        assert_eq!(decided["decision"], "revise");
        assert!(handle.decide_plan(PlanDecision::Approve).is_err());
    }
}
