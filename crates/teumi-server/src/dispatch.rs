//! Frame dispatch — the shared server-side handler for both transports
//! (one JSON [`Frame`] per WebSocket text message or Unix-socket NDJSON
//! line). One connection at a time: a connection holds at most one live
//! subscription (re-`attach` switches, `detach` drops it).
//!
//! Attach ordering (get it right): subscribe to the session broadcast
//! channel FIRST and start buffering live frames, THEN load the persisted
//! log and send the Snapshot, and only then forward the buffered frames.
//! A client therefore never misses a frame between snapshot and live;
//! duplicates (events both in the log and buffered) are dropped client-side
//! by `seq`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use teumi_core::{accounts, leftover, Phase, SessionId};
use teumi_protocol::{
    AccountChange, ConfigPatch, Decision, ForkOriginWire, Frame, ModelWire, Payload, PlanDecision,
    SessionMetaWire, PROTOCOL_VERSION,
};
use teumi_types::APPROVED_PLAN_TASK;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

use crate::hub::{session_title, RunFuture, RunStarter, SessionHub, NO_PLAN_PENDING};
use crate::pairing;

/// Everything a connection's frames need.
pub struct ServerState {
    pub hub: SessionHub,
    /// The shared (broadcasting) store: list/load/fork/create paths.
    pub store: Arc<dyn teumi_core::SessionStore>,
    /// Device-token directory for remote authentication.
    pub devices_dir: PathBuf,
    /// Advertised in `welcome`.
    pub version: String,
    /// The repo the server serves (git worktree tasks run here).
    pub working_dir: PathBuf,
    /// Worktree-task registry: session id -> task record.
    pub tasks: crate::tasks::TaskRegistry,
    /// Configured remote-control bridge base (scheme + host), if any.
    pub bridge_base: Option<String>,
    /// Session -> share key (minted by /remote-control; used to auth
    /// page publishes).
    pub rc_keys: std::sync::Mutex<HashMap<SessionId, String>>,
    /// The page id of each file shared (`/share <file>`), so that sharing it
    /// again updates its page.
    pub shared_pages: std::sync::Mutex<HashMap<(SessionId, std::path::PathBuf), String>>,
    /// Set when `teumi serve` starts its exit (see `BoundServer::begin_exit`).
    /// A registration stopped after this keeps its portal entry, so the
    /// portal lists the session offline instead of racing a DELETE against
    /// the process exit.
    pub portal_exiting: std::sync::atomic::AtomicBool,
    /// Session -> the live tunnel's abort handle: re-registration aborts
    /// the previous tunnel instead of stacking duplicate pumpers
    /// (2026-11-12 cycle-2 audit L7).
    pub rc_tunnels: std::sync::Mutex<HashMap<SessionId, tokio::task::AbortHandle>>,
}

/// The live frames of one subscription: the broadcast->buffer forwarder
/// plus the buffer->socket pump. Aborting the pump detaches.
pub struct Subscription {
    pub session: SessionId,
    forward: JoinHandle<()>,
    pump: JoinHandle<()>,
}

/// What a connection's writer sends: per-connection replies (serialized
/// here) or a session broadcast (JSON already serialized once at publish).
#[derive(Debug)]
pub enum Outbound {
    Reply(Box<Frame>),
    Live(Box<crate::hub::LiveFrame>),
}

/// Queued-but-unwritten frame accounting for one capped connection (the
/// WebSocket transport). The sender side counts up in [`enqueue_on`]; the
/// writer task counts down through [`Backlog::written`] after each write
/// attempt. Past `limit` the connection is closed: the overflow signal fires
/// and the transport ends the connection (LG-f).
pub struct Backlog {
    queued: AtomicUsize,
    limit: usize,
    warned: AtomicBool,
    overflow: Notify,
}

impl Backlog {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            queued: AtomicUsize::new(0),
            limit,
            warned: AtomicBool::new(false),
            overflow: Notify::new(),
        })
    }

    /// A counter with no cap: it never overflows, it only reports how many
    /// frames are queued (the remote-control tunnel reads it to hold a
    /// resync back while its writer is behind).
    pub fn uncapped() -> Arc<Self> {
        Self::new(usize::MAX)
    }

    /// Frames queued and not yet written.
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }

    /// Writer side: one queued frame has been written (or given up on).
    pub fn written(&self) {
        self.queued.fetch_sub(1, Ordering::AcqRel);
    }

    /// Fires (and stays signalled) once the backlog has overflowed.
    pub fn overflow(&self) -> &Notify {
        &self.overflow
    }
}

/// Enqueue one outbound frame on a connection's channel, counting it
/// against `backlog` when the connection is capped. Returns `false` when
/// the frame was not queued (channel closed, or the backlog overflowed and
/// the connection is being closed).
fn enqueue_on(
    out: &mpsc::UnboundedSender<Outbound>,
    backlog: Option<&Backlog>,
    outbound: Outbound,
) -> bool {
    if let Some(backlog) = backlog {
        let queued = backlog.queued.fetch_add(1, Ordering::AcqRel) + 1;
        if queued > backlog.limit {
            backlog.queued.fetch_sub(1, Ordering::AcqRel);
            if !backlog.warned.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    limit = backlog.limit,
                    "client backlog over the cap; closing the connection"
                );
            }
            backlog.overflow.notify_one();
            return false;
        }
    }
    if out.send(outbound).is_ok() {
        true
    } else {
        if let Some(backlog) = backlog {
            backlog.queued.fetch_sub(1, Ordering::AcqRel);
        }
        false
    }
}

/// Per-connection state.
pub struct ConnCtx {
    /// Server->client frames (the transport's writer task drains it).
    pub out: mpsc::UnboundedSender<Outbound>,
    /// Backlog accounting when the transport caps its queue (WebSocket);
    /// `None` for the uncapped transports.
    pub backlog: Option<Arc<Backlog>>,
    /// Set by the `hello` handshake.
    pub authed: bool,
    pub subscription: Option<Subscription>,
    /// `Some(id)` pins the connection to one session (a remote-control
    /// tunnel, decision D5): only the allowlisted frames are served, and
    /// every session-addressed frame must name `id`. `None` is an ordinary
    /// connection, unchanged.
    pub scope: Option<SessionId>,
    /// True only for a remote-control tunnel that authenticated to its
    /// bridge with the host token (`TEUMI_HOST_TOKEN`). Such a tunnel
    /// trusts the `role` each relayed frame carries (see
    /// [`handle_relayed_frame`] and [`relay_gate`]). Every other connection
    /// ignores `Frame::role`.
    pub trusted_relay: bool,
}

impl ConnCtx {
    pub fn new(out: mpsc::UnboundedSender<Outbound>) -> Self {
        Self {
            out,
            backlog: None,
            authed: false,
            subscription: None,
            scope: None,
            trusted_relay: false,
        }
    }

    /// A connection whose queue is capped by `backlog` (the WebSocket
    /// writer must decrement the same counter).
    pub fn with_backlog(out: mpsc::UnboundedSender<Outbound>, backlog: Arc<Backlog>) -> Self {
        Self {
            out,
            backlog: Some(backlog),
            authed: false,
            subscription: None,
            scope: None,
            trusted_relay: false,
        }
    }

    /// A connection already authenticated by construction (the tunnel's
    /// key was minted by this server) and scoped to one session.
    pub fn scoped(out: mpsc::UnboundedSender<Outbound>, session: SessionId) -> Self {
        Self {
            out,
            backlog: None,
            authed: true,
            subscription: None,
            scope: Some(session),
            trusted_relay: false,
        }
    }

    /// A tunnel that authenticated to its bridge with the host token: its
    /// relayed frames carry a trusted `role`, judged by [`relay_gate`].
    pub fn trusted_tunnel(out: mpsc::UnboundedSender<Outbound>, session: SessionId) -> Self {
        let mut ctx = Self::scoped(out, session);
        ctx.trusted_relay = true;
        ctx
    }

    /// Queue one outbound frame on this connection.
    pub fn enqueue(&self, outbound: Outbound) -> bool {
        enqueue_on(&self.out, self.backlog.as_deref(), outbound)
    }
}

/// Scope gate for a pinned connection (D5). Allowed: hello, ping, and
/// attach / interrupt / submit that name the pinned session. Approve is
/// checked per request in its own arm (it names no session). Every other
/// payload is refused by default, so a variant added later is denied
/// until someone decides otherwise here.
fn scoped_gate(scope: SessionId, payload: &Payload) -> Result<(), &'static str> {
    match payload {
        // Detach only drops this connection's own subscription.
        // Remembering a command outlives the shared session: the owner's.
        Payload::Approve {
            decision: Decision::AllowCommand,
            ..
        } => Err("a command can be allowed for good only by the session's owner"),
        Payload::Hello { .. } | Payload::Ping {} | Payload::Approve { .. } | Payload::Detach {} => {
            Ok(())
        }
        Payload::Attach { session_id, .. }
        | Payload::Interrupt { session_id }
        | Payload::Steer { session_id, .. }
        | Payload::SteerAgent { session_id, .. }
        | Payload::KillAgent { session_id, .. }
        | Payload::StopJob { session_id, .. }
        | Payload::GetJobOutput { session_id, .. }
        | Payload::AgentLogReq { session_id, .. }
        | Payload::Compact { session_id, .. }
        | Payload::ExplainRule { session_id, .. }
        | Payload::Enqueue { session_id, .. }
        | Payload::Dequeue { session_id, .. }
        | Payload::DecidePlan { session_id, .. } => {
            if *session_id == scope {
                Ok(())
            } else {
                Err("this connection is scoped to another session")
            }
        }
        Payload::Submit { session_id, .. } => {
            // Submit may only continue the pinned session; a new session
            // (None) or a different id is refused.
            if *session_id == Some(scope) {
                Ok(())
            } else {
                Err("this connection can only submit to its own session")
            }
        }
        // A wake outlives the connection that armed it (it is persisted and
        // re-armed at server start), so a share-link holder could leave a
        // recurring prompt running after the link is revoked. The legacy
        // relay cannot tell the owner from a guest, so it may neither arm
        // nor cancel one; the trusted tunnel keeps both Owner-only
        // (relay_tier) and a local connection is not scoped at all (S7).
        Payload::Wake { .. } | Payload::CancelWake { .. } => {
            Err("a wake cannot be set or cancelled on a share link")
        }
        // Among them `shell`, and `timer`, whose loops run a command.
        _ => Err("this request is not allowed on a share link"),
    }
}

/// The least role a relayed frame needs on a trusted tunnel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayTier {
    /// Connection plumbing and reads of this session: any role.
    Viewer,
    /// Answers to this session's prompts: approver or owner.
    Approver,
    /// Anything that acts on this session: owner only.
    Owner,
}

const OTHER_SESSION: &str = "this connection is scoped to another session";
const SERVER_WIDE: &str = "this request is not available through a remote-control tunnel";

/// The tier of every client-to-server payload on a trusted tunnel pinned to
/// `scope`. Exhaustive on purpose, with no wildcard: a new `Payload` variant
/// does not compile until it has a decision here. Server-to-client payloads
/// are refused (protocol misuse).
///
/// Owner (everything this session's local owner may do, nothing else):
/// interrupt, submit to this session, steer / steer_agent / kill_agent,
/// stop_job, get_job_output,
/// enqueue / dequeue, compact, wake / cancel_wake, set_config (the attached
/// session, which is `scope`), explain_rule, fork of this session,
/// get_task_status of this session, shell, and the read requests models,
/// router_defaults and auth_providers.
///
/// Approver: approve (resolved only inside `scope`; `allow_command` is the
/// owner's) and decide_plan.
///
/// Viewer: hello, ping, detach and attach to `scope`.
///
/// Refused for every role: list / delete / create sessions and tasks,
/// submit that starts a new session or names another one, attach to another
/// session, merge_task (it writes the repository's base branch), automations,
/// remote_control, publish_page, auth_start, auth_set_key, auth_remove,
/// persist_router and
/// persist_default_model (server-wide settings and credentials). Shell is
/// Owner-only: the owner's own `!` command, never a guest's.
pub(crate) fn relay_tier(scope: SessionId, payload: &Payload) -> Result<RelayTier, &'static str> {
    use RelayTier::*;
    let own = |id: &SessionId| *id == scope;
    match payload {
        Payload::Hello { .. } | Payload::Ping {} | Payload::Detach {} => Ok(Viewer),
        Payload::Attach { session_id, .. } => {
            if own(session_id) {
                Ok(Viewer)
            } else {
                Err(OTHER_SESSION)
            }
        }
        // Outlives this session, unlike every other answer.
        Payload::Approve {
            decision: Decision::AllowCommand,
            ..
        } => Ok(Owner),
        Payload::Approve { .. } => Ok(Approver),
        Payload::DecidePlan { session_id, .. } => {
            if own(session_id) {
                Ok(Approver)
            } else {
                Err(OTHER_SESSION)
            }
        }
        Payload::Submit { session_id, .. } => match session_id {
            Some(id) if own(id) => Ok(Owner),
            Some(_) => Err(OTHER_SESSION),
            None => Err("a new session cannot be started through a remote-control tunnel"),
        },
        Payload::Interrupt { session_id }
        | Payload::Shell { session_id, .. }
        | Payload::SteerAgent { session_id, .. }
        | Payload::KillAgent { session_id, .. }
        | Payload::StopJob { session_id, .. }
        | Payload::GetJobOutput { session_id, .. }
        | Payload::Steer { session_id, .. }
        | Payload::Enqueue { session_id, .. }
        | Payload::Dequeue { session_id, .. }
        | Payload::Compact { session_id, .. }
        | Payload::UpdateSession { session_id, .. }
        | Payload::ExportSession { session_id }
        | Payload::SetSecret { session_id, value: None, .. }
        | Payload::Wake { session_id, .. }
        | Payload::Timer { session_id, .. }
        | Payload::CancelWake { session_id }
        | Payload::ExplainRule { session_id, .. }
        | Payload::Fork { session_id, .. }
        | Payload::GetTaskStatus { session_id } => {
            if own(session_id) {
                Ok(Owner)
            } else {
                Err(OTHER_SESSION)
            }
        }
        Payload::SetConfig { .. }
        | Payload::RouterDefaultsReq {}
        | Payload::ModelsReq {}
        // The persona list is the same class as the model catalog: owner
        // only on a relayed tunnel (approvers and viewers do not pick
        // personas).
        | Payload::PersonasReq { session_id: None }
        | Payload::AuthProvidersReq {} => Ok(Owner),
        Payload::PersonasReq {
            session_id: Some(id),
        } => match own(id) {
            true => Ok(Owner),
            false => Err(OTHER_SESSION),
        },
        // Its sub-agents' work is part of what a watcher of the session sees.
        Payload::AgentLogReq { session_id, .. } => {
            if own(session_id) {
                Ok(Viewer)
            } else {
                Err(OTHER_SESSION)
            }
        }
        Payload::RewindPointsReq { session_id }
        | Payload::Rewind { session_id, .. }
        | Payload::MoveSession { session_id, .. }
        | Payload::Btw { session_id, .. }
        | Payload::Recap { session_id }
        | Payload::Subtask { session_id, .. }
        | Payload::Review { session_id, .. }
        | Payload::DiffReq { session_id, .. }
        | Payload::WorkReq { session_id, .. }
        | Payload::WorkFileReq { session_id, .. }
        | Payload::DropOutput { session_id }
        | Payload::Pause { session_id, .. } => {
            if own(session_id) {
                Ok(Owner)
            } else {
                Err(OTHER_SESSION)
            }
        }
        Payload::SkillsReq { session_id }
        | Payload::Workflow { session_id, .. }
        | Payload::ForgetFact { session_id, .. }
        | Payload::RulesReq { session_id }
        | Payload::RuleDraftReq { session_id, .. }
        | Payload::RuleSave { session_id, .. }
        | Payload::RuleRemove { session_id, .. }
        | Payload::Feedback { session_id, .. }
        | Payload::SendFeedback { session_id, .. } => match session_id {
            Some(id) if own(id) => Ok(Owner),
            _ => Err(OTHER_SESSION),
        },
        Payload::NewSession { .. }
        | Payload::Handoff { .. }
        | Payload::ListSessions {}
        | Payload::DeleteSession { .. }
        | Payload::CreateTask { .. }
        | Payload::MergeTask { .. }
        | Payload::AutomationsList {}
        | Payload::AutomationAdd { .. }
        | Payload::AutomationRemove { .. }
        | Payload::RemoteControl { .. }
        | Payload::PublishPage { .. }
        | Payload::ShareFile { .. }
        | Payload::AuthStart { .. }
        | Payload::AuthSetKey { .. }
        | Payload::PageReq {
            page: teumi_protocol::PageKind::Cloud
 | teumi_protocol::PageKind::Report | teumi_protocol::PageKind::ReportAdvice,
            ..
        }
        // Its value would pass the bridge; without one, see below.
        | Payload::SetSecret { value: Some(_), .. }
        | Payload::AuthRemove { .. }
        | Payload::AuthReuse { .. }
        | Payload::AuthAccount { .. }
        | Payload::PersistRouter { .. }
        | Payload::PersistDefaultModel { .. }
        | Payload::SetSkillHidden { .. }
        | Payload::Mcp { .. }
        | Payload::Cloud { .. }
        | Payload::SyncReq {}
        | Payload::SyncSet { .. }
        | Payload::Reload {} => Err(SERVER_WIDE),
        Payload::PageReq { session_id, .. } => match session_id {
            Some(id) if own(id) => Ok(Owner),
            _ => Err(OTHER_SESSION),
        },
        Payload::Welcome { .. }
        | Payload::Snapshot { .. }
        | Payload::Event { .. }
        | Payload::Delta { .. }
        | Payload::Tool { .. }
        | Payload::ToolOutput { .. }
        | Payload::ApprovalRequested { .. }
        | Payload::ApprovalResolved { .. }
        | Payload::Steered { .. }
        | Payload::QueueChanged { .. }
        | Payload::ContextChanged { .. }
        | Payload::WorkspaceChanged { .. }
        | Payload::WakeChanged { .. }
        | Payload::Notify { .. }
        | Payload::AgentFinished { .. }
        | Payload::JobsChanged { .. }
        | Payload::JobOutput { .. }
        | Payload::SessionExport { .. }
        | Payload::ConfigChanged { .. }
        | Payload::PlanProposed { .. }
        | Payload::PlanDecided { .. }
        | Payload::Sessions { .. }
        | Payload::TaskCreated { .. }
        | Payload::TaskStatus { .. }
        | Payload::TaskMerged { .. }
        | Payload::RemoteControlStarted { .. }
        | Payload::Automations { .. }
        | Payload::PagePublished { .. }
        | Payload::AuthProviders { .. }
        | Payload::TurnDone { .. }
        | Payload::TurnFailed { .. }
        | Payload::TurnAborted { .. }
        | Payload::OAuthProgress { .. }
        | Payload::RouterDefaults { .. }
        | Payload::Models { .. }
        | Payload::Personas { .. }
        | Payload::Skills { .. }
        | Payload::RewindPoints { .. }
        | Payload::SessionMoved { .. }
        | Payload::AgentLog { .. }
        | Payload::Sync { .. }
        | Payload::Rewound { .. }
        | Payload::BtwAnswer { .. }
        | Payload::Diff { .. }
        | Payload::Work { .. }
        | Payload::WorkFile { .. }
        | Payload::Page { .. }
        | Payload::FeedbackDraft { .. }
        | Payload::Rules { .. }
        | Payload::HandoffReady { .. }
        | Payload::PauseChanged { .. }
        | Payload::Reloaded { .. }
        | Payload::Note { .. }
        | Payload::Pong {}
        | Payload::Error { .. } => Err("frames of this type are server-to-client"),
    }
}

/// Whether a role on a trusted tunnel may send a frame of `tier`.
pub(crate) fn role_allows(role: teumi_protocol::RelayRole, tier: RelayTier) -> bool {
    use teumi_protocol::RelayRole::*;
    matches!(
        (role, tier),
        (_, RelayTier::Viewer)
            | (Owner | Approver, RelayTier::Approver)
            | (Owner, RelayTier::Owner)
    )
}

/// The per-frame decision for a relayed frame on a TRUSTED tunnel pinned to
/// `scope`. A frame without a role is refused: the portal bridge always
/// sets one. The role is trusted only because the tunnel authenticated with
/// the host token (see [`ConnCtx::trusted_tunnel`]).
pub(crate) fn relay_gate(
    scope: SessionId,
    role: Option<teumi_protocol::RelayRole>,
    payload: &Payload,
) -> Result<(), &'static str> {
    let tier = relay_tier(scope, payload)?;
    let Some(role) = role else {
        return Err("this relayed frame carries no role");
    };
    if role_allows(role, tier) {
        Ok(())
    } else {
        Err(match tier {
            RelayTier::Owner => "this request is only for the owner",
            RelayTier::Approver => "this request needs the approver role or the owner",
            RelayTier::Viewer => "this role may not send this request",
        })
    }
}

/// Whether the person on this connection may be somewhere else: a
/// remote-control tunnel (share link or portal), or a client that had to
/// present a device token. The Unix socket and a trusted loopback listener
/// are the user at this machine.
fn is_guest(ctx: &ConnCtx, trusted: bool) -> bool {
    ctx.scope.is_some() || !trusted
}

/// The existing session a frame puts work or text into. For a guest it stops
/// defaulted yolo there first ([`crate::hub::SessionHandle::hold_for_guest`]).
/// Frames that only read, stop or answer something name none, and frames
/// that start a new session are held where the session is created. A new
/// payload that can make the model or a shell do something belongs here.
fn acts_in(ctx: &ConnCtx, payload: &Payload) -> Option<SessionId> {
    match payload {
        Payload::Submit { session_id, .. } | Payload::Workflow { session_id, .. } => *session_id,
        Payload::Steer { session_id, .. }
        | Payload::SteerAgent { session_id, .. }
        | Payload::Enqueue { session_id, .. }
        | Payload::DecidePlan { session_id, .. }
        | Payload::Shell { session_id, .. }
        | Payload::Subtask { session_id, .. }
        | Payload::Review { session_id, .. }
        | Payload::Timer { session_id, .. }
        | Payload::Wake { session_id, .. } => Some(*session_id),
        // The goal is text the next run gets. A patch that sets a mode is a
        // choice of its own.
        Payload::SetConfig { patch } if patch.goal.is_some() && patch.approval_mode.is_none() => {
            ctx.subscription.as_ref().map(|sub| sub.session)
        }
        _ => None,
    }
}

/// Stop defaulted yolo in `session` for a guest. A session that is only on
/// disk is opened first; an unknown id is left for the handler to refuse.
async fn hold_for_guest(state: &Arc<ServerState>, session: SessionId) {
    let handle = match state.hub.handle(&session) {
        Some(handle) => handle,
        None if state.store.event_count(session).await.is_ok() => {
            ensure_session_for(state, session)
        }
        None => return,
    };
    handle.hold_for_guest();
}

impl Drop for ConnCtx {
    fn drop(&mut self) {
        if let Some(sub) = self.subscription.take() {
            sub.pump.abort();
            sub.forward.abort();
        }
    }
}

/// Whether the connection handler should continue reading frames.
#[derive(PartialEq)]
pub enum Flow {
    Continue,
    Close,
}

fn reply(id: Option<u64>, session: Option<SessionId>, payload: Payload) -> Frame {
    Frame {
        id,
        session,
        seq: 0,
        role: None,
        payload,
    }
}

fn error(frame_id: Option<u64>, message: impl Into<String>) -> Frame {
    error_kind(frame_id, message, teumi_protocol::ErrorKind::Other)
}

/// `error` with a machine-readable kind (2026-11-12 audit: clients should
/// never have to match message strings).
#[allow(dead_code)]
fn error_kind(
    frame_id: Option<u64>,
    message: impl Into<String>,
    kind: teumi_protocol::ErrorKind,
) -> Frame {
    reply(
        frame_id,
        None,
        Payload::Error {
            message: message.into(),
            kind: Some(kind),
        },
    )
}

/// Fire-and-forget send to one connection (a closed transport just drops
/// the frame).
pub(crate) fn send(ctx: &ConnCtx, frame: Frame) {
    let _ = ctx.enqueue(Outbound::Reply(Box::new(frame)));
}

/// Handle one client frame. Returns [`Flow::Close`] on auth failures.
///
/// Server-generated frames (the tunnel's own hello, attach and ping) and
/// local connections come through here. A scoped connection passes the
/// legacy [`scoped_gate`] first; `Frame::role` is never read on this path.
pub async fn handle_frame(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    trusted: bool,
    frame: Frame,
) -> Flow {
    if let Some(scope) = ctx.scope {
        if let Err(message) = scoped_gate(scope, &frame.payload) {
            send(
                ctx,
                error_kind(frame.id, message, teumi_protocol::ErrorKind::Forbidden),
            );
            return Flow::Continue;
        }
    }
    dispatch_frame(state, ctx, trusted, frame).await
}

/// Handle one frame relayed by a remote-control tunnel from its bridge.
///
/// A tunnel without the host token (the legacy share-link relay) is handled
/// exactly as before: `frame.role` is ignored. A trusted tunnel decides per
/// frame with [`relay_gate`] on the relayed role, and the legacy scope gate
/// does not apply to a frame that passes it.
pub async fn handle_relayed_frame(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    frame: Frame,
) -> Flow {
    let Some(scope) = ctx.scope.filter(|_| ctx.trusted_relay) else {
        return handle_frame(state, ctx, true, frame).await;
    };
    if let Err(message) = relay_gate(scope, frame.role, &frame.payload) {
        send(
            ctx,
            error_kind(frame.id, message, teumi_protocol::ErrorKind::Forbidden),
        );
        return Flow::Continue;
    }
    let mut frame = frame;
    if let Err(message) = restrict_plan_decision(frame.role, &mut frame.payload) {
        send(
            ctx,
            error_kind(frame.id, message, teumi_protocol::ErrorKind::Forbidden),
        );
        return Flow::Continue;
    }
    dispatch_frame(state, ctx, true, frame).await
}

/// An approver decides a plan but does not write tasks: the note of a plan
/// decision becomes (part of) the task of the run it starts, so only the
/// owner may send one. For any other role an approval loses its note and a
/// revision, whose note IS the task, is refused.
pub(crate) fn restrict_plan_decision(
    role: Option<teumi_protocol::RelayRole>,
    payload: &mut Payload,
) -> Result<(), &'static str> {
    if role == Some(teumi_protocol::RelayRole::Owner) {
        return Ok(());
    }
    if let Payload::DecidePlan { decision, note, .. } = payload {
        if matches!(decision, PlanDecision::Revise) {
            return Err("only the owner can ask for a revised plan");
        }
        *note = None;
    }
    Ok(())
}

async fn dispatch_frame(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    trusted: bool,
    frame: Frame,
) -> Flow {
    let request_id = frame.id;
    let guest = is_guest(ctx, trusted);
    if guest && ctx.authed {
        if let Some(session) = acts_in(ctx, &frame.payload) {
            hold_for_guest(state, session).await;
        }
    }
    match frame.payload {
        Payload::Hello {
            protocol, token, ..
        } => {
            if protocol != PROTOCOL_VERSION {
                send(ctx, error(
                    request_id,
                    format!(
                        "protocol mismatch: server speaks v{PROTOCOL_VERSION}, client sent v{protocol}"
                    ),
                ));
                return Flow::Close;
            }
            if let Err(message) =
                pairing::check_token(trusted, token.as_deref(), &state.devices_dir)
            {
                send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::Auth),
                );
                return Flow::Close;
            }
            ctx.authed = true;
            send(
                ctx,
                reply(
                    request_id,
                    None,
                    Payload::Welcome {
                        server_version: state.version.clone(),
                        protocol: PROTOCOL_VERSION,
                        // The project commands of the served directory (the
                        // engine expands the same files on a run).
                        commands: teumi_core::context::project_command_names(
                            &state.working_dir,
                            state.hub.skills().home(),
                        ),
                        approval_mode: state.hub.starting_mode(guest),
                        command_rows: crate::workspace::command_rows(
                            &state.working_dir,
                            &state.hub.skills(),
                        ),
                    },
                ),
            );
            if !guest {
                crate::mcp::tell_trouble(state, say_on(ctx, None));
            }
            return Flow::Continue;
        }
        _ if !ctx.authed => {
            send(
                ctx,
                error_kind(
                    request_id,
                    "send a hello frame first",
                    teumi_protocol::ErrorKind::Auth,
                ),
            );
            return Flow::Close;
        }
        Payload::Ping {} => {
            send(ctx, reply(request_id, None, Payload::Pong {}));
            return Flow::Continue;
        }
        Payload::ListSessions {} => match state.store.list().await {
            Ok(sessions) => {
                let rows = sessions
                    .into_iter()
                    .map(|meta| {
                        let task = state.tasks.get(&meta.id);
                        let task_state = task.as_ref().map(|_| {
                            if state
                                .hub
                                .handle(&meta.id)
                                .is_some_and(|handle| handle.is_busy())
                            {
                                "running".to_string()
                            } else {
                                "ready".to_string()
                            }
                        });
                        // The folder the session runs in: the hub handle
                        // holds the engine's resolved working dir (a
                        // worktree task runs in its worktree); a session
                        // with no live handle is open in another server
                        // (its folder is that server's), or ran in the
                        // served repo or its worktree from an earlier run.
                        let working_dir = match state.hub.handle(&meta.id) {
                            Some(handle) => Some(handle.working_dir().display().to_string()),
                            None if meta.folder.as_ref().is_some_and(|folder| folder.moved) => {
                                meta.folder.as_ref().map(|folder| folder.path.clone())
                            }
                            None => state
                                .hub
                                .open_elsewhere(&meta.id)
                                .map(|other| other.working_dir.display().to_string())
                                .or_else(|| {
                                    task.as_ref()
                                        .map(|record| record.worktree.display().to_string())
                                })
                                .or_else(|| Some(state.working_dir.display().to_string())),
                        };
                        SessionMetaWire {
                            subagent: !meta.is_chat(),
                            id: meta.id,
                            title: meta.title,
                            created_at: meta.created_at.to_rfc3339(),
                            updated_at: meta.updated_at.to_rfc3339(),
                            message_count: meta.message_count,
                            task_branch: task.as_ref().map(|r| r.branch.clone()),
                            task_state,
                            working_dir,
                            pinned: meta.pinned,
                            forked_from: meta.forked_from.map(|origin| ForkOriginWire {
                                session_id: origin.parent,
                                turn: origin.turn,
                            }),
                        }
                    })
                    .collect();
                send(
                    ctx,
                    reply(request_id, None, Payload::Sessions { sessions: rows }),
                );
            }
            Err(e) => send(ctx, error(request_id, e.to_string())),
        },
        Payload::DeleteSession { session_id } => {
            handle_delete_session(state, ctx, request_id, session_id).await;
        }
        Payload::UpdateSession {
            session_id,
            title,
            pinned,
        } => {
            update_session(state, ctx, request_id, session_id, title, pinned).await;
        }
        Payload::ExportSession { session_id } => {
            export_session(state, ctx, request_id, session_id).await;
        }
        Payload::CreateTask {
            title,
            base,
            session_id,
        } => {
            match crate::tasks::create_task(
                state,
                &crate::moving::checkout_of(state, session_id),
                &title,
                base.as_deref(),
            )
            .await
            {
                Ok(record) => {
                    if guest {
                        hold_for_guest(state, record.session_id).await;
                    }
                    send(
                        ctx,
                        reply(
                            request_id,
                            Some(record.session_id),
                            Payload::TaskCreated {
                                session_id: record.session_id,
                                worktree: record.worktree.display().to_string(),
                                branch: record.branch.clone(),
                            },
                        ),
                    );
                }
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Payload::RemoteControl {
            session_id,
            bridge_url,
        } => {
            // Empty bridge_url = use the server's --bridge config.
            let bridge = if bridge_url.is_empty() {
                state.bridge_base.clone()
            } else {
                Some(bridge_url.clone())
            };
            let Some(bridge) = bridge else {
                send(
                    ctx,
                    error(
                        request_id,
                        "no bridge configured - serve with --bridge <url> first",
                    ),
                );
                return Flow::Continue;
            };
            let folder = session_dir(state, Some(session_id));
            match crate::rc::start_remote_control(state, session_id, &folder, &bridge) {
                Ok(url) => send(
                    ctx,
                    reply(
                        request_id,
                        Some(session_id),
                        Payload::RemoteControlStarted { url },
                    ),
                ),
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Payload::AutomationsList { .. } => {
            // 2026-11-11 audit: these three frames (plus publish_page)
            // fell through the catch-all - the desktop's automations UI
            // talked to a wall. CRUD answers with the refreshed list.
            let rows = crate::automations::list(state).await;
            send(ctx, reply(request_id, None, Payload::Automations { rows }));
        }
        Payload::AutomationAdd {
            name,
            prompt,
            interval_minutes,
        } => {
            let result = crate::automations::add(
                state,
                crate::automations::Automation {
                    name: name.clone(),
                    prompt,
                    interval_minutes,
                    last_run: String::new(),
                    next_due_epoch: None,
                    added_here: !guest,
                },
            )
            .await;
            match result {
                Ok(()) => {
                    let rows = crate::automations::list(state).await;
                    send(ctx, reply(request_id, None, Payload::Automations { rows }));
                }
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Payload::AutomationRemove { name } => {
            let _ = crate::automations::remove(state, &name).await;
            let rows = crate::automations::list(state).await;
            send(ctx, reply(request_id, None, Payload::Automations { rows }));
        }
        Payload::PublishPage {
            session_id,
            title,
            content_md,
        } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move {
                    crate::share::transcript(&state, session_id, title, content_md).await
                },
            );
        }
        Payload::ShareFile { session_id, path } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::share::file(&state, session_id, &path).await },
            );
        }
        Payload::AuthStart {
            session_id,
            provider,
        } => {
            handle_auth_start(state, ctx, request_id, session_id, provider, false).await;
        }
        Payload::AuthAccount {
            session_id,
            provider,
            change: AccountChange::AddSignIn,
        } => {
            handle_auth_start(state, ctx, request_id, session_id, provider, true).await;
        }
        Payload::AuthAccount {
            provider, change, ..
        } => {
            handle_auth_account(state, ctx, request_id, &provider, change);
        }
        Payload::AuthSetKey {
            session_id,
            provider,
            key,
        } => {
            handle_auth_set_key(state, ctx, request_id, session_id, provider, key).await;
        }
        Payload::AuthRemove {
            session_id,
            provider,
        } => {
            handle_auth_remove(state, ctx, request_id, session_id, provider);
        }
        Payload::AuthReuse {
            session_id,
            provider,
        } => {
            handle_auth_reuse(state, ctx, request_id, session_id, provider);
        }
        Payload::RouterDefaultsReq {} => {
            handle_router_defaults_req(state, ctx, request_id).await;
        }
        Payload::ModelsReq {} => {
            handle_models_req(state, ctx, request_id);
        }
        Payload::PersonasReq { session_id } => {
            handle_personas_req(state, ctx, request_id, session_id);
        }
        Payload::AgentLogReq {
            session_id,
            agent,
            after,
        } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move {
                    crate::side::agent_log(&state, session_id, agent, after).await
                },
            );
        }
        Payload::RewindPointsReq { session_id } => {
            let answer = match crate::rewind::point_rows(state, session_id).await {
                Ok(points) => reply(
                    request_id,
                    Some(session_id),
                    Payload::RewindPoints { session_id, points },
                ),
                Err(e) => error(request_id, e.to_string()),
            };
            send(ctx, answer);
        }
        Payload::Rewind {
            session_id,
            at,
            conversation,
            files,
        } => {
            let scope = teumi_core::rewind::RewindScope {
                conversation,
                files,
            };
            let answer = match crate::rewind::rewind(state, session_id, at, scope).await {
                Ok(payload) => reply(request_id, Some(session_id), payload),
                Err(text) => error(request_id, text),
            };
            send(ctx, answer);
        }
        Payload::MoveSession { session_id, folder } => answer_later(
            ctx,
            state,
            request_id,
            session_id,
            move |state| async move { crate::moving::move_session(&state, session_id, &folder).await },
        ),
        // These wait for a model, so this connection goes on meanwhile.
        Payload::Btw {
            session_id,
            question,
            earlier,
        } => answer_later(
            ctx,
            state,
            request_id,
            session_id,
            move |state| async move {
                Ok(crate::side::btw(&state, session_id, question, &earlier).await)
            },
        ),
        Payload::Recap { session_id } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::side::recap(&state, session_id).await },
            );
        }
        Payload::Handoff { session_id, focus } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move {
                    crate::side::handoff(&state, session_id, focus.as_deref(), guest).await
                },
            );
        }
        Payload::Subtask { session_id, task } => {
            let answer = match crate::side::subtask(state, session_id, &task).await {
                Ok(text) => reply(request_id, Some(session_id), Payload::Note { text }),
                Err(text) => error(request_id, text),
            };
            send(ctx, answer);
        }
        Payload::Workflow { session_id, text } => {
            match crate::workflow::start(state, session_id, &text, guest).await {
                Ok((id, text)) => {
                    send(ctx, reply(request_id, Some(id), Payload::Note { text }));
                    // Like Submit: who starts it watches it.
                    if ctx.subscription.is_none() {
                        attach(state, ctx, None, id).await;
                    }
                }
                Err(text) => send(ctx, error(request_id, text)),
            }
        }
        Payload::Review { session_id, what } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::side::review(&state, session_id, &what).await },
            );
        }
        Payload::DiffReq { session_id, what } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::side::diff(&state, session_id, &what).await },
            );
        }
        Payload::WorkReq { session_id, turn } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::work::work(&state, session_id, turn).await },
            );
        }
        Payload::WorkFileReq { session_id, path } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::work::work_file(&state, session_id, path).await },
            );
        }
        Payload::PageReq { session_id, page } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::pages::read(&state, session_id, page).await },
            );
        }
        Payload::DropOutput { session_id } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::pages::drop_output(&state, session_id).await },
            );
        }
        Payload::ForgetFact { session_id, title } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::pages::forget(&state, session_id, &title).await },
            );
        }
        Payload::RulesReq { session_id } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::rules::list(&state, session_id).await },
            );
        }
        Payload::RuleDraftReq { session_id, words } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::rules::draft(&state, session_id, &words).await },
            );
        }
        Payload::RuleSave {
            session_id,
            draft,
            personal,
        } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move {
                    crate::rules::save(&state, session_id, draft, personal).await
                },
            );
        }
        Payload::RuleRemove { session_id, source } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move { crate::rules::remove(&state, session_id, &source).await },
            );
        }
        Payload::Feedback { session_id, text } => {
            answer_later(ctx, state, request_id, session_id, move |_| async move {
                crate::github::feedback(&text).await
            });
        }
        Payload::SendFeedback {
            session_id,
            title,
            body,
            issue,
        } => {
            answer_later(ctx, state, request_id, session_id, move |_| async move {
                crate::github::send_feedback(&title, &body, issue).await
            });
        }
        Payload::Pause { session_id, paused } => {
            let done = match state.hub.handle(&session_id) {
                Some(handle) => handle.pause(paused),
                None => Err(crate::hub::NOTHING_RUNS.to_string()),
            };
            // Nothing to pause is no failure.
            if let Err(text) = done {
                send(
                    ctx,
                    reply(request_id, Some(session_id), Payload::Note { text }),
                );
            }
        }
        Payload::SkillsReq { session_id } => {
            send_skills(state, ctx, request_id, session_id);
        }
        Payload::SetSkillHidden {
            session_id,
            name,
            hidden,
        } => {
            let skills = state.hub.skills();
            let dir = session_dir(state, session_id);
            // A name left over from a skill that is gone can still be shown
            // again, never hidden.
            if hidden && !skills.list(&dir).iter().any(|s| s.name == name) {
                send(ctx, error(request_id, format!("no skill named `{name}`")));
                return Flow::Continue;
            }
            let was = skills.hidden().contains(&name);
            skills.set_hidden(&name, hidden);
            match crate::tasks::persist_hidden_skills(&skills.hidden()) {
                Ok(()) => send_skills(state, ctx, request_id, session_id),
                Err(e) => {
                    skills.set_hidden(&name, was);
                    send(ctx, error(request_id, format!("could not save it: {e:#}")));
                }
            }
        }
        Payload::Cloud { session_id, text } => {
            let say = say_on(ctx, request_id);
            answer_later(ctx, state, request_id, session_id, move |state| {
                crate::cloud::act(state, session_id, text, say)
            });
        }
        Payload::Mcp { action, name } => {
            // Seconds to minutes: a sign-in waits for the browser.
            let say = say_on(ctx, request_id);
            answer_later(ctx, state, request_id, None, move |state| async move {
                crate::mcp::act(&state, action, name, say).await
            });
        }
        Payload::SyncReq {} => {
            let say = say_on(ctx, request_id);
            answer_later(ctx, state, request_id, None, move |state| async move {
                crate::sync::act(&state, None, say).await
            });
        }
        Payload::SyncSet { ids, on } => {
            let say = say_on(ctx, request_id);
            answer_later(ctx, state, request_id, None, move |state| async move {
                crate::sync::act(&state, Some((ids, on)), say).await
            });
        }
        Payload::Reload {} => {
            // MCP servers can take seconds to start: this connection goes on
            // meanwhile.
            let (state, out, backlog) = (Arc::clone(state), ctx.out.clone(), ctx.backlog.clone());
            tokio::spawn(async move {
                let dir = state.working_dir.clone();
                let payload = match crate::workspace::reload(&state.hub, &dir).await {
                    Ok(text) => Payload::Reloaded {
                        text,
                        command_rows: crate::workspace::command_rows(&dir, &state.hub.skills()),
                    },
                    Err(e) => Payload::Error {
                        message: format!("nothing reloaded: {e:#}"),
                        kind: None,
                    },
                };
                let frame = Outbound::Reply(Box::new(reply(request_id, None, payload)));
                let _ = enqueue_on(&out, backlog.as_deref(), frame);
            });
        }
        Payload::AuthProvidersReq {} | Payload::AuthProviders { .. } => {
            // AuthProvidersReq is the documented request shape; the
            // reply-shaped frame still works for older clients.
            let rows = auth_provider_rows();
            let setup = state.hub.provider_setup();
            send(
                ctx,
                reply(request_id, None, Payload::AuthProviders { rows, setup }),
            );
        }
        Payload::PersistDefaultModel { model, provider } => {
            handle_persist_default_model(state, ctx, request_id, model, provider);
        }
        Payload::PersistRouter {
            cheap,
            strong,
            cheap_fallback,
            strong_fallback,
        } => {
            handle_persist_router(
                state,
                ctx,
                request_id,
                cheap,
                strong,
                cheap_fallback,
                strong_fallback,
            )
            .await;
        }
        Payload::GetTaskStatus { session_id } => {
            match crate::tasks::task_status(state, &session_id).await {
                Ok((record, ahead, files)) => {
                    let running = state
                        .hub
                        .handle(&session_id)
                        .is_some_and(|handle| handle.is_busy());
                    send(
                        ctx,
                        reply(
                            request_id,
                            Some(session_id),
                            Payload::TaskStatus {
                                session_id,
                                worktree: record.worktree.display().to_string(),
                                branch: record.branch.clone(),
                                running,
                                ahead,
                                files,
                            },
                        ),
                    );
                }
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Payload::MergeTask {
            session_id,
            message,
        } => {
            match crate::tasks::merge_task(
                state,
                &crate::moving::task_checkout(state, session_id),
                &session_id,
                message.as_deref(),
            )
            .await
            {
                Ok((record, ok, summary)) => {
                    send(
                        ctx,
                        reply(
                            request_id,
                            Some(session_id),
                            Payload::TaskMerged {
                                session_id,
                                ok,
                                summary,
                            },
                        ),
                    );
                    // The base checkout changed on success: refresh task
                    // state for attached clients.
                    let _ = record;
                }
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Payload::NewSession { title } => match state
            .store
            .create_session(title.as_deref().unwrap_or(NEW_SESSION_TITLE))
            .await
        {
            Ok(meta) => {
                let handle = state.hub.ensure_session(meta.id, Some(meta.id));
                if guest {
                    handle.hold_for_guest();
                }
                // Direct, correlated reply: the requester cannot be
                // subscribed to a session it just created.
                send(
                    ctx,
                    reply(
                        request_id,
                        Some(meta.id),
                        Payload::Note {
                            text: format!("session created: {}", meta.id),
                        },
                    ),
                );
            }
            Err(e) => send(ctx, error(request_id, e.to_string())),
        },
        Payload::Submit {
            session_id,
            task,
            attachments,
        } => {
            // No usable provider (first-run setup): the turn cannot run.
            // Say why in the setup line instead of a provider-lookup error.
            if let Some(setup) = state.hub.provider_setup() {
                send(ctx, error(request_id, setup.reason));
                return Flow::Continue;
            }
            submit(state, ctx, guest, request_id, session_id, task, attachments).await;
        }
        Payload::Interrupt { session_id } => {
            match state.hub.handle(&session_id) {
                Some(handle) => {
                    if handle.interrupt() {
                        // Success announces itself as TurnAborted. The aborted
                        // run never reached its own gauge refresh (H9b).
                        handle.refresh_context_detached();
                    } else {
                        // The run ended just before the key: no failure.
                        let text = crate::hub::NOTHING_RUNS.to_string();
                        send(
                            ctx,
                            reply(request_id, Some(session_id), Payload::Note { text }),
                        );
                    }
                }
                None => send(
                    ctx,
                    error_kind(
                        request_id,
                        format!("no such session {session_id}"),
                        teumi_protocol::ErrorKind::NotFound,
                    ),
                ),
            }
        }
        // `!command` passthrough (PARITY-C): one bash call through the same
        // admission and execution as a model call (Engine::run_user_shell),
        // run in the session's run slot so it is busy, interruptible and
        // approval-gated like a turn. Ends with TurnDone or TurnFailed.
        Payload::Shell {
            session_id,
            command,
            private,
        } => {
            if command.trim().is_empty() {
                send(ctx, error(request_id, "usage: !<shell command>"));
            } else {
                match state.hub.handle(&session_id) {
                    None => send(
                        ctx,
                        error_kind(
                            request_id,
                            format!("no such session {session_id}"),
                            teumi_protocol::ErrorKind::NotFound,
                        ),
                    ),
                    Some(handle) if handle.is_busy() => send(
                        ctx,
                        error_kind(
                            request_id,
                            "a run is active in this session; shell passthrough waits for it",
                            teumi_protocol::ErrorKind::Conflict,
                        ),
                    ),
                    Some(handle) => {
                        let engine = handle.engine_cell().clone();
                        let run: crate::hub::ShellRunFuture = Box::pin(async move {
                            engine.run_user_shell(session_id, &command, private).await
                        });
                        match state.hub.start_shell_run(session_id, run) {
                            Err(message) => send(ctx, error(request_id, message)),
                            Ok(()) => {
                                // Like Submit: a connection with no
                                // subscription watches the session it ran in.
                                if ctx.subscription.is_none() {
                                    attach(state, ctx, None, session_id).await;
                                }
                            }
                        }
                    }
                }
            }
        }
        Payload::Steer { session_id, text } => {
            if text.trim().is_empty() {
                send(ctx, error(request_id, "steer text is empty"));
            } else if let Err(message) = state.hub.steer(session_id, text) {
                // An unknown session is NotFound; a known idle one is a
                // conflict with live state (submit instead).
                let kind = if state.hub.handle(&session_id).is_none() {
                    teumi_protocol::ErrorKind::NotFound
                } else {
                    teumi_protocol::ErrorKind::Conflict
                };
                send(ctx, error_kind(request_id, message, kind));
            }
        }
        // H3d: a sub-agent steer or stop. Errors go to the requester only;
        // success needs no reply (the row or the child's transcript shows it).
        Payload::SteerAgent {
            session_id,
            agent,
            text,
        } => {
            if text.trim().is_empty() {
                send(ctx, error(request_id, "steer text is empty"));
            } else if let Err(message) = state.hub.steer_agent(session_id, &agent, text) {
                send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::NotFound),
                );
            }
        }
        Payload::KillAgent { session_id, agent } => {
            if let Err(message) = state.hub.kill_agent(session_id, &agent) {
                send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::NotFound),
                );
            }
        }
        Payload::StopJob { session_id, job } => {
            if let Err(message) = teumi_core::jobs::stop(session_id, &job) {
                send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::NotFound),
                );
            }
        }
        Payload::SetSecret {
            session_id,
            name,
            value,
        } => {
            let answer = match set_secret(state, session_id, &name, value).await {
                Ok(text) => reply(request_id, Some(session_id), Payload::Note { text }),
                Err(message) => error(request_id, message),
            };
            send(ctx, answer);
        }
        Payload::GetJobOutput { session_id, job } => {
            let secrets = state.hub.handle(&session_id).map(|h| h.secrets().clone());
            let answer = tokio::task::spawn_blocking(move || {
                let payload = job_output(session_id, job)?;
                Ok::<_, String>(match secrets {
                    Some(secrets) => secrets.clean(&payload).unwrap_or(payload),
                    None => payload,
                })
            })
            .await;
            match answer {
                Ok(Ok(payload)) => send(ctx, reply(request_id, Some(session_id), payload)),
                Ok(Err(message)) => send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::NotFound),
                ),
                Err(join) => send(ctx, error(request_id, join.to_string())),
            }
        }
        Payload::Compact { session_id, focus } => {
            compact(state, ctx, request_id, session_id, focus).await;
        }
        Payload::Wake {
            session_id,
            after_minutes,
            every_minutes,
            prompt,
        } => match crate::wake::validate(after_minutes, every_minutes, &prompt) {
            // Arguments are checked before anything is armed; the reply is
            // the WakeChanged frame the arm publishes.
            Err(message) => send(ctx, error(request_id, message)),
            Ok(schedule) => {
                let armed = crate::wake::set(
                    state,
                    session_id,
                    schedule,
                    prompt,
                    crate::wake::system_clock(),
                )
                .await;
                if let Err(message) = armed {
                    send(ctx, error(request_id, message));
                }
            }
        },
        Payload::Timer {
            session_id,
            rounds,
            text,
        } => {
            answer_later(
                ctx,
                state,
                request_id,
                session_id,
                move |state| async move {
                    let clock = crate::wake::system_clock();
                    crate::wake::timer_command(&state, session_id, rounds, &text, clock)
                        .await
                        .map(|text| Payload::Note { text })
                },
            );
        }
        Payload::CancelWake { session_id } => {
            if let Err(message) = crate::wake::cancel(state, session_id) {
                send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::NotFound),
                );
            }
        }
        Payload::Enqueue { session_id, text } => {
            if text.trim().is_empty() {
                send(ctx, error(request_id, "queue text is empty"));
            } else if state
                .hub
                .handle(&session_id)
                .is_some_and(|handle| handle.is_busy())
            {
                if let Err(message) = state.hub.enqueue(session_id, text) {
                    let kind = if state.hub.handle(&session_id).is_none() {
                        teumi_protocol::ErrorKind::NotFound
                    } else {
                        teumi_protocol::ErrorKind::Conflict
                    };
                    send(ctx, error_kind(request_id, message, kind));
                }
            } else {
                // Idle (or unknown) session: exactly the Submit path.
                submit(
                    state,
                    ctx,
                    guest,
                    request_id,
                    Some(session_id),
                    text,
                    Vec::new(),
                )
                .await;
            }
        }
        Payload::Dequeue { session_id, index } => {
            if let Err(message) = state.hub.dequeue(session_id, index) {
                let kind = if state.hub.handle(&session_id).is_none() {
                    teumi_protocol::ErrorKind::NotFound
                } else {
                    teumi_protocol::ErrorKind::Conflict
                };
                send(ctx, error_kind(request_id, message, kind));
            }
        }
        Payload::Approve {
            request_id: req,
            decision,
        } => {
            // The screen is in front of whoever sits there. A yes from
            // elsewhere would move the pointer under their hand.
            if guest && decision != Decision::Deny && state.hub.asks_for_screen(ctx.scope, &req) {
                let message = "only someone at that computer can let Teumi use its screen: \
                               answer there, or say no here";
                send(ctx, error(request_id, message));
                return Flow::Continue;
            }
            // A pinned connection resolves only inside its own session;
            // another session's request reads as unknown (never resolved).
            let outcome = match ctx.scope {
                Some(scope) => match state.hub.handle(&scope) {
                    Some(handle) => handle.resolve(&req, decision).map(|_| ()),
                    None => Err(format!("unknown or already-resolved request id {req}")),
                },
                None => state.hub.resolve_any(&req, decision).map(|_| ()),
            };
            match (outcome, ctx.scope) {
                (Ok(()), _) => {}
                // A pinned connection sees a foreign request as not found.
                (Err(message), Some(_)) => send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::NotFound),
                ),
                (Err(message), None) => send(ctx, error(request_id, message)),
            }
        }
        Payload::DecidePlan {
            session_id,
            decision,
            note,
        } => {
            decide_plan(state, ctx, request_id, session_id, decision, note).await;
        }
        Payload::SetConfig { patch } => {
            let Some(sub) = &ctx.subscription else {
                send(
                    ctx,
                    error(request_id, "attach to a session before changing its config"),
                );
                return Flow::Continue;
            };
            let Some(handle) = state.hub.handle(&sub.session) else {
                send(ctx, error(request_id, "session is no longer live"));
                return Flow::Continue;
            };
            if guest && handle.gives_the_screen(&patch) {
                let message = "a rule that lets Teumi use the screen unasked is set at that \
                               computer";
                send(ctx, error(request_id, message));
                return Flow::Continue;
            }
            match handle.apply_config(&patch) {
                Ok(()) => {
                    let new_limit = patch.max_input_tokens.is_some();
                    // Several settings move the model the next turn starts
                    // on, and the provider follows it; clients only learn
                    // that from the patch, so name what the server resolved.
                    let mut patch = patch;
                    patch.serving = handle.moved_serving(&patch);
                    if let (None, Some(serving)) = (&patch.provider, &patch.serving) {
                        if patch.model.is_some() || patch.persona.is_some() {
                            patch.provider = Some(serving.provider.clone());
                        }
                    }
                    // The list is the server's to say, never the client's.
                    patch.secrets = None;
                    patch.remembered = match patch.forget_command {
                        Some(_) => handle.remembered(),
                        None => None,
                    };
                    let builds = patch.phase == Some(Phase::Build);
                    handle.publish(Payload::ConfigChanged { patch });
                    if let Some(waited) = builds.then(|| handle.drop_plan()).flatten() {
                        state.hub.start_queued(handle.id, waited);
                    }
                    // A new cap moves the meter's window now, not after the
                    // next run.
                    if new_limit {
                        handle.refresh_context().await;
                    }
                }
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Payload::ExplainRule {
            session_id,
            tool,
            args,
        } => match state.hub.handle(&session_id) {
            // Correlated reply: the rule lines against the rules the
            // session holds now (read-only, nothing is published).
            Some(handle) => {
                let text = handle.explain_rule(&tool, &args);
                send(
                    ctx,
                    reply(request_id, Some(session_id), Payload::Note { text }),
                );
            }
            None => send(
                ctx,
                error_kind(
                    request_id,
                    format!("no such session {session_id}"),
                    teumi_protocol::ErrorKind::NotFound,
                ),
            ),
        },
        Payload::Fork { session_id, turn } => {
            handle_fork(state, ctx, guest, request_id, session_id, turn).await;
        }
        Payload::Attach { session_id, .. } => {
            attach(state, ctx, request_id, session_id).await;
        }
        Payload::Detach {} => {
            if let Some(sub) = ctx.subscription.take() {
                sub.pump.abort();
                sub.forward.abort();
            }
        }
        // Server->client payloads arriving at the server are protocol misuse.
        other => {
            send(
                ctx,
                error(
                    request_id,
                    format!(
                        "frames of type `{}` are server-to-client",
                        variant_name(&other)
                    ),
                ),
            );
        }
    }
    Flow::Continue
}

/// `Compact` (H9b): the engine's compaction routine on an idle session. A
/// busy session is refused outright (the run owns the transcript). The
/// reply is the correlated Note; the gauge refresh (which publishes
/// `ContextChanged`) follows it, on success and failure alike.
async fn compact(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
    focus: Option<String>,
) {
    let Some(handle) = state.hub.handle(&session_id) else {
        send(
            ctx,
            error_kind(
                request_id,
                format!("no such session {session_id}"),
                teumi_protocol::ErrorKind::NotFound,
            ),
        );
        return;
    };
    if handle.is_busy() {
        send(
            ctx,
            error_kind(
                request_id,
                "session busy - compact when idle",
                teumi_protocol::ErrorKind::Conflict,
            ),
        );
        return;
    }
    let engine = handle.engine_cell().clone();
    match engine.compact_session(session_id, focus.as_deref()).await {
        Ok(outcome) => send(
            ctx,
            reply(
                request_id,
                Some(session_id),
                Payload::Note { text: outcome.note },
            ),
        ),
        Err(e) => send(ctx, error(request_id, e.to_string())),
    }
    handle.refresh_context().await;
}

/// The signed-in providers: the registry entries whose key or sign-in is
/// present. Shared by the router defaults and the model catalog.
fn signed_in_providers() -> Vec<String> {
    teumi_core::auth::provider_registry()
        .iter()
        .filter(|p| teumi_core::auth::catalog_provider_authenticated(p.provider_id))
        .map(|p| p.provider_id.to_string())
        .collect()
}

/// The model catalog rows for `models_req`: the catalog the CLI routes with,
/// and what the signed-in providers list beyond it (`teumi_router::all`).
fn handle_models_req(_state: &Arc<ServerState>, ctx: &mut ConnCtx, request_id: Option<u64>) {
    let models = models_for(&teumi_router::all(), |provider| {
        teumi_core::auth::catalog_provider_authenticated(provider)
    });
    send(ctx, reply(request_id, None, Payload::Models { models }));
}

/// The persona rows for `personas_req`: the configured personas sorted by
/// name, each with its forced model and a one-line summary. The full system
/// prompt never leaves the server.
fn handle_personas_req(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: Option<SessionId>,
) {
    let personas = match session_id.and_then(|id| state.hub.handle(&id)) {
        Some(handle) => persona_rows(&handle.engine_cell().config.personas),
        None => persona_rows(&state.hub.personas()),
    };
    let dir = session_dir(state, session_id);
    let styles = crate::workspace::style_rows(&dir, &state.hub.skills());
    send(
        ctx,
        reply(request_id, None, Payload::Personas { personas, styles }),
    );
}

/// Where a session works; the server's own directory for an unknown one.
pub(crate) fn session_dir(
    state: &ServerState,
    session_id: Option<SessionId>,
) -> std::path::PathBuf {
    session_id
        .and_then(|id| state.hub.handle(&id))
        .map(|handle| handle.engine_cell().config.working_dir.clone())
        .unwrap_or_else(|| state.working_dir.clone())
}

fn send_skills(
    state: &ServerState,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: Option<SessionId>,
) {
    let dir = session_dir(state, session_id);
    let settings = state.hub.skills();
    let payload = Payload::Skills {
        skills: crate::workspace::skill_rows(&dir, &settings),
        command_rows: crate::workspace::command_rows(&dir, &settings),
    };
    send(ctx, reply(request_id, session_id, payload));
}

/// The wire rows for a persona map (the map is already sorted by name).
pub(crate) fn persona_rows(
    personas: &std::collections::BTreeMap<String, teumi_core::PersonaSpec>,
) -> Vec<teumi_protocol::PersonaWire> {
    personas
        .iter()
        .map(|(name, spec)| teumi_protocol::PersonaWire {
            name: name.clone(),
            model: spec.model.clone(),
            summary: persona_summary(agent_blurb(spec)),
            source: spec.source.clone(),
        })
        .collect()
}

/// The text an agent row summarizes: its `description`, else its role
/// instructions (an agent file's body), else its system prompt. Blank text
/// falls through to the next.
fn agent_blurb(spec: &teumi_core::PersonaSpec) -> Option<&str> {
    [
        spec.description.as_deref(),
        spec.instructions.as_deref(),
        spec.system.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|text| !text.trim().is_empty())
}

/// The first non-blank line of a system prompt, trimmed, display-sanitized and capped
/// at 80 characters. Empty when the persona has no prompt.
pub(crate) fn persona_summary(system: Option<&str>) -> String {
    let first = system
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    teumi_view::sanitize_display(first)
        .chars()
        .take(PERSONA_SUMMARY_MAX)
        .collect()
}

/// Character cap for a persona summary on the wire.
pub(crate) const PERSONA_SUMMARY_MAX: usize = 80;

/// Catalog rows with `available` from `signed_in(provider)`, sorted
/// available first, then provider, then id. A model that two providers serve
/// is one row, for the one `teumi_router::lookup` runs it on. Takes the catalog and the
/// sign-in check as arguments so tests can inject both.
///
/// `available` asks the same per-provider check the router defaults use
/// (`catalog_provider_authenticated`) rather than the registry-derived
/// `authed` list: the catalog names providers that are not registry
/// entries (`chatgpt`, `ollama`), which that list can never contain.
fn models_for(
    catalog: &[&teumi_router::ModelInfo],
    signed_in: impl Fn(&str) -> bool,
) -> Vec<ModelWire> {
    let mut one_each: Vec<&teumi_router::ModelInfo> = Vec::new();
    let mut seen: std::collections::HashMap<&str, usize> = Default::default();
    for &info in catalog {
        match seen.get(info.name.as_str()) {
            None => {
                seen.insert(&info.name, one_each.len());
                one_each.push(info);
            }
            Some(&at) if !signed_in(&one_each[at].provider) && signed_in(&info.provider) => {
                one_each[at] = info;
            }
            Some(_) => {}
        }
    }
    let mut rows: Vec<ModelWire> = one_each
        .iter()
        .map(|info| ModelWire {
            id: info.name.clone(),
            provider: info.provider.clone(),
            label: info.name.clone(),
            context_window: Some(info.context_window),
            available: signed_in(&info.provider),
            tier: Some(info.tier.as_str().to_string()),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.available
            .cmp(&a.available)
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

async fn handle_router_defaults_req(
    _state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
) {
    // What the settings page's defaults card prefills: the authed
    // catalog providers, the derived recommendation (the same
    // auto-routing the serve startup notes), and the fallback
    // chains that follow.
    let authed: Vec<String> = signed_in_providers();
    let names = |models: &[&teumi_router::ModelInfo]| -> Vec<String> {
        models.iter().map(|m| m.name.clone()).collect()
    };
    let (recommended_cheap, recommended_strong, cheap_fallback, strong_fallback) =
        match teumi_router::derive_tier_candidates(&authed) {
            Some(candidates) => (
                names(&candidates.cheap[..1]).pop(),
                names(&candidates.strong[..1]).pop(),
                names(&candidates.cheap[1..]),
                names(&candidates.strong[1..]),
            ),
            None => match teumi_router::derive_tiers(&authed) {
                Some((cheap, strong)) => (Some(cheap), Some(strong), Vec::new(), Vec::new()),
                None => (None, None, Vec::new(), Vec::new()),
            },
        };
    send(
        ctx,
        reply(
            request_id,
            None,
            Payload::RouterDefaults {
                authed,
                recommended_cheap,
                recommended_strong,
                cheap_fallback,
                strong_fallback,
            },
        ),
    );
}

/// Notes on the way to the answer of `request_id`.
fn say_on(ctx: &ConnCtx, request_id: Option<u64>) -> crate::mcp::Say {
    let (out, backlog) = (ctx.out.clone(), ctx.backlog.clone());
    Arc::new(move |text| {
        let frame = reply(request_id, None, Payload::Note { text });
        enqueue_on(&out, backlog.as_deref(), Outbound::Reply(Box::new(frame)));
    })
}

/// Send `work`'s answer when it is there, without holding the connection.
fn answer_later<F, W>(
    ctx: &ConnCtx,
    state: &Arc<ServerState>,
    request_id: Option<u64>,
    session_id: impl Into<Option<SessionId>>,
    work: W,
) where
    W: FnOnce(Arc<ServerState>) -> F,
    F: std::future::Future<Output = Result<Payload, String>> + Send + 'static,
{
    let (out, backlog) = (ctx.out.clone(), ctx.backlog.clone());
    let (work, session_id) = (work(Arc::clone(state)), session_id.into());
    tokio::spawn(async move {
        let frame = match work.await {
            Ok(payload) => reply(request_id, session_id, payload),
            Err(text) => error(request_id, text),
        };
        enqueue_on(&out, backlog.as_deref(), Outbound::Reply(Box::new(frame)));
    });
}

async fn handle_fork(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    guest: bool,
    request_id: Option<u64>,
    session_id: SessionId,
    turn: Option<u32>,
) {
    // Validate the source first: an unknown id must be an error,
    // not a silently empty fork.
    match state.store.load(session_id).await {
        Ok(events) if events.is_empty() => {
            send(
                ctx,
                error(
                    request_id,
                    format!("session {session_id} has no events to fork"),
                ),
            );
        }
        Ok(events) => {
            // An out-of-range turn is refused before any copy, with the
            // plain core message (the turn list is the caller's own input).
            let live = teumi_core::branch::live_events(&events);
            if let Err(e) = teumi_core::rewind::fork_cut(&live, turn) {
                let message = match e {
                    teumi_core::Error::Session(text) => text,
                    other => other.to_string(),
                };
                send(ctx, error(request_id, message));
                return;
            }
            match state.store.fork_at(session_id, turn).await {
                Ok(new_id) => {
                    let forked = ensure_session_for(state, new_id);
                    if guest {
                        forked.hold_for_guest();
                    }
                    let note = Payload::Note {
                        text: format!("forked {session_id} -> {new_id}"),
                    };
                    // Both channels: the source session's clients see
                    // the fork happen, and the requester gets the new
                    // id even when not attached.
                    if let Some(handle) = state.hub.handle(&session_id) {
                        handle.publish(note.clone());
                    }
                    send(ctx, reply(request_id, Some(session_id), note));
                }
                Err(e) => send(ctx, error(request_id, e.to_string())),
            }
        }
        Err(e) => send(ctx, error(request_id, e.to_string())),
    }
}

/// The hub handle for a session that already exists in the store, created
/// on demand. A worktree task's session runs its engine INSIDE the task's
/// worktree: after a server restart the handle is gone, and re-creating it
/// without the recorded worktree would run the task in the base checkout.
pub(crate) fn ensure_session_for(
    state: &Arc<ServerState>,
    id: SessionId,
) -> Arc<crate::hub::SessionHandle> {
    // Every run (Submit, or a queued follow-up) reaches the
    // hub through here, so the queue starter is installed before any run
    // can complete. Weak: the hub must not keep the server state alive.
    if !state.hub.has_run_starter() {
        state
            .hub
            .set_run_starter(queued_run_starter(Arc::downgrade(state)));
    }
    if let Some(handle) = state.hub.handle(&id) {
        return handle;
    }
    if let Some(opened) = crate::moving::moved_to(state, id) {
        return state.hub.ensure_session_moved(id, opened);
    }
    match state.tasks.get(&id) {
        Some(record) => crate::moving::task_session(state, id, record.worktree),
        None => state.hub.ensure_session_in(id, Some(id), None),
    }
}

/// Set or take away a secret of the session (`set_secret`); returns what to
/// tell the user.
async fn set_secret(
    state: &Arc<ServerState>,
    session_id: SessionId,
    name: &str,
    value: Option<String>,
) -> Result<String, String> {
    let handle = state
        .hub
        .handle(&session_id)
        .ok_or("open the session before you give it a secret")?;
    let secrets = handle.secrets();
    let announce = || {
        handle.publish(Payload::ConfigChanged {
            patch: ConfigPatch {
                secrets: Some(secrets.names()),
                ..ConfigPatch::default()
            },
        });
    };
    let Some(value) = value else {
        if !secrets.remove(name) {
            return Err(format!("this session has no secret {name}"));
        }
        announce();
        return Ok(format!("{name} is forgotten"));
    };
    secrets.set(name, &value)?;
    announce();
    let ready = format!(
        "commands in this session now get ${name}; the agent and the transcript see `{}`",
        teumi_core::secrets::marker(name)
    );
    // It may have been pasted into the conversation before. From here on it
    // is hidden there too, but the log keeps what it has.
    let (_guard, events) = state
        .store
        .load_snapshot_locked(session_id)
        .await
        .map_err(|e| e.to_string())?;
    if !events.iter().any(|event| secrets.clean(event).is_some()) {
        return Ok(ready);
    }
    handle.publish_hidden(crate::rewind::wire_events(&events));
    Ok(format!(
        "{ready}. The value was already in this conversation: it is hidden from now on, but \
         earlier model calls had it and this session's saved transcript still does, so replace \
         it if that matters"
    ))
}

/// Bytes of a background command's output one `get_job_output` returns.
const JOB_OUTPUT_BYTES: u64 = 16 * 1024;

/// The end of a background command's log, fit for a screen.
fn job_output(session: SessionId, id: String) -> Result<Payload, String> {
    let job = teumi_core::jobs::list(session)
        .into_iter()
        .find(|job| job.id == id)
        .ok_or_else(|| format!("no background command `{id}` in this session"))?;
    let (text, cut) = teumi_core::jobs::log_tail(std::path::Path::new(&job.log), JOB_OUTPUT_BYTES);
    Ok(Payload::JobOutput {
        job: id,
        text: teumi_tools::reduce_output(text, usize::MAX),
        cut,
    })
}

/// Answer a proposed plan (H2b). `Approve` flips the session to `build`
/// (echoed as ConfigChanged), records PlanDecided, and starts a run that
/// executes the plan. `Revise` keeps `plan` phase, records PlanDecided, and
/// starts another plan run with the note as the task. Both use the resume
/// path a Submit to a known session uses.
async fn decide_plan(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
    decision: PlanDecision,
    note: Option<String>,
) {
    let task = match plan_decision_task(decision, note) {
        Ok(task) => task,
        Err(message) => {
            send(ctx, error(request_id, message));
            return;
        }
    };
    let Some(handle) = state.hub.handle(&session_id) else {
        send(
            ctx,
            error_kind(
                request_id,
                format!("no such session {session_id}"),
                teumi_protocol::ErrorKind::NotFound,
            ),
        );
        return;
    };
    if !handle.plan_pending() {
        send(ctx, error(request_id, NO_PLAN_PENDING));
        return;
    }
    if handle.is_busy() {
        send(
            ctx,
            error_kind(
                request_id,
                "session busy (a run is active)",
                teumi_protocol::ErrorKind::Conflict,
            ),
        );
        return;
    }
    if decision == PlanDecision::Approve {
        let patch = ConfigPatch {
            phase: Some(Phase::Build),
            ..ConfigPatch::default()
        };
        if let Err(e) = handle.apply_config(&patch) {
            send(ctx, error(request_id, e.to_string()));
            return;
        }
        let patch = ConfigPatch {
            serving: handle.moved_serving(&patch),
            ..patch
        };
        handle.publish(Payload::ConfigChanged { patch });
    }
    if let Err(message) = handle.decide_plan(decision) {
        send(ctx, error(request_id, message));
        return;
    }
    let run = resume_run(&handle, task, Vec::new(), true);
    if let Err(message) = state.hub.start_run(session_id, run) {
        send(ctx, error(request_id, message));
    }
}

/// The task a plan decision runs (H2b). Approve executes the approved plan,
/// with the note on its own line when present. Revise plans again with the
/// note as the task, so a note is required.
fn plan_decision_task(
    decision: PlanDecision,
    note: Option<String>,
) -> Result<String, &'static str> {
    let note = note.filter(|text| !text.trim().is_empty());
    match (decision, note) {
        (PlanDecision::Approve, Some(note)) => Ok(format!("{APPROVED_PLAN_TASK}\n{note}")),
        (PlanDecision::Approve, None) => Ok(APPROVED_PLAN_TASK.to_string()),
        (PlanDecision::Revise, Some(note)) => Ok(note),
        (PlanDecision::Revise, None) => Err("revising a plan needs a note"),
    }
}

/// The starter the hub calls when a queued follow-up must run: the same
/// run construction as a Submit to a known session. A failed start is
/// reported as a Note; the remaining queue stays as it is.
fn queued_run_starter(state: std::sync::Weak<ServerState>) -> RunStarter {
    Arc::new(move |id: SessionId, text: String| {
        let Some(state) = state.upgrade() else {
            return;
        };
        let Some(handle) = state.hub.handle(&id) else {
            return;
        };
        // A queued message exists only after a run completed, and that run
        // persisted its task, so the session has events to resume.
        let run = resume_run(&handle, text, Vec::new(), true);
        if let Err(message) = state.hub.start_run(id, run) {
            handle.publish(Payload::Note {
                text: format!("queued message not started: {message}"),
            });
        }
    })
}

/// Start `task` in the session, which may still be empty (a cloud run's first).
pub(crate) async fn start_task(
    state: &Arc<ServerState>,
    id: SessionId,
    task: &str,
) -> Result<(), String> {
    let events = state.store.event_count(id).await;
    let has_events = events.map_err(|e| e.to_string())? > 0;
    name_new_session(state, id, task).await;
    let handle = ensure_session_for(state, id);
    let run = resume_run(&handle, task.to_string(), Vec::new(), has_events);
    state.hub.start_run(id, run)
}

/// Build the run that continues a known session with `task`, and set the
/// adoption pin. The session's goal is the engine's to read. `has_events` picks resume (the
/// log has events) over a fresh run in an empty `new_session` shell.
fn resume_run(
    handle: &crate::hub::SessionHandle,
    task: String,
    attachments: Vec<teumi_core::Attachment>,
    has_events: bool,
) -> RunFuture {
    // An empty session is adopted by the run, even when an earlier one already
    // consumed the pin without writing an event (LG-e). One with events is
    // resumed by its id: a pin left there would hand the session to the first
    // sub-agent of the run.
    handle.set_adoption(!has_events);
    let id = handle.id;
    let engine = handle.engine_cell().clone();
    if has_events {
        Box::pin(async move {
            engine
                .run_task_resuming_with_attachments(id, &task, attachments)
                .await
        })
    } else {
        Box::pin(async move { engine.run_task_with_attachments(&task, attachments).await })
    }
}

/// The longest session title a rename keeps.
const MAX_SESSION_TITLE: usize = 120;

/// The title `new_session` gives a session until its first task names it.
const NEW_SESSION_TITLE: &str = "remote session";

/// Rename and/or pin a session (`update_session`).
async fn update_session(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
    title: Option<String>,
    pinned: Option<bool>,
) {
    let title = title.map(|text| {
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        line.chars().take(MAX_SESSION_TITLE).collect::<String>()
    });
    if title.as_deref() == Some("") || (title.is_none() && pinned.is_none()) {
        send(ctx, error(request_id, "a session needs a name"));
        return;
    }
    match state
        .store
        .update_meta(session_id, title.clone(), pinned)
        .await
    {
        Ok(meta) => {
            let text = match (title, pinned) {
                (Some(title), _) => format!("session renamed: {title}"),
                (None, Some(true)) => format!("session pinned: {}", meta.title),
                (None, _) => format!("session unpinned: {}", meta.title),
            };
            send(
                ctx,
                reply(request_id, Some(session_id), Payload::Note { text }),
            );
        }
        Err(e) => send(ctx, error(request_id, e.to_string())),
    }
}

/// Answer `export_session`: the whole log as Markdown, through the shared
/// formatter.
async fn export_session(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
) {
    let events = match state.store.load(session_id).await {
        Ok(events) => events,
        Err(e) => {
            send(ctx, error(request_id, e.to_string()));
            return;
        }
    };
    let title = session_meta(state, session_id)
        .await
        .map(|meta| meta.title)
        .unwrap_or_default();
    let id = session_id.to_string();
    let secrets = state.hub.handle(&session_id);
    let events = secrets
        .and_then(|handle| handle.secrets().clean(&events))
        .unwrap_or(events);
    let entries = teumi_view::replay_idle(&events);
    let payload = Payload::SessionExport {
        name: teumi_view::export::export_file_name(&title, &id),
        markdown: teumi_view::export::export_markdown(&title, &id, &entries),
    };
    send(ctx, reply(request_id, Some(session_id), payload));
}

/// The stored meta of one session.
async fn session_meta(state: &Arc<ServerState>, id: SessionId) -> Option<teumi_core::SessionMeta> {
    let rows = state.store.list().await.ok()?;
    rows.into_iter().find(|meta| meta.id == id)
}

async fn handle_delete_session(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
) {
    // A running session keeps its history until it settles. The busy check
    // and the fence against new runs are one step (LG-b): no run can start
    // between them and the removal below.
    if let Err(message) = state.hub.begin_delete(session_id) {
        send(ctx, error(request_id, message));
        return;
    }
    match state.store.delete(session_id).await {
        Ok(removed) => {
            state.hub.finish_delete(session_id);
            forget_session_state(state, session_id);
            if removed {
                send(
                    ctx,
                    reply(
                        request_id,
                        Some(session_id),
                        Payload::Note {
                            text: format!("session deleted: {session_id}"),
                        },
                    ),
                );
            } else {
                send(
                    ctx,
                    error_kind(
                        request_id,
                        format!("no such session {session_id}"),
                        teumi_protocol::ErrorKind::NotFound,
                    ),
                );
            }
        }
        Err(e) => {
            state.hub.cancel_delete(session_id);
            send(ctx, error(request_id, format!("delete failed: {e}")));
        }
    }
}

/// Drop the server-side state a deleted session leaves behind (LG-b): its
/// share key, its live remote-control tunnel (aborted, not just forgotten)
/// and its worktree-task record. The worktree directory itself is left on
/// disk.
fn forget_session_state(state: &Arc<ServerState>, session_id: SessionId) {
    fn guard<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    guard(&state.rc_keys).remove(&session_id);
    if let Some(tunnel) = guard(&state.rc_tunnels).remove(&session_id) {
        tunnel.abort();
    }
    state.tasks.remove(&session_id);
    crate::wake::forget(state, session_id);
}

async fn handle_auth_start(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
    provider: String,
    backup: bool,
) {
    if backup && provider != CHATGPT_ROW {
        let text = format!("{}: one sign-in only", provider_display_name(&provider));
        send(ctx, error(request_id, text));
        return;
    }
    // The provider's sign-in flow runs HERE (the browser opens on
    // the server machine); progress streams to the session as
    // oauth_progress frames and the outcome lands as a note.
    if !teumi_core::auth::oauth_capable(&provider) {
        send(
            ctx,
            error(
                request_id,
                format!("{provider} uses an api key - set it below"),
            ),
        );
        return;
    }
    let Some(handle) = state.hub.handle(&session_id) else {
        send(ctx, error(request_id, "attach a session first"));
        return;
    };
    // The verification URL and the user code go only to this connection
    // (see deliver_oauth_progress).
    let starter = AuthStarter {
        out: ctx.out.clone(),
        backlog: ctx.backlog.clone(),
    };
    let hub = state.hub.clone();
    let provider_kind = provider.clone();
    // One name per provider: the registry's (the settings row's label).
    let provider_name = provider_display_name(&provider);
    tokio::spawn(async move {
        let publish = |payload: Payload| handle.publish(payload);
        let progress =
            |stage: &str, message: &str, url: Option<String>, user_code: Option<String>| {
                deliver_oauth_progress(
                    &handle,
                    &starter,
                    &provider_kind,
                    stage,
                    message,
                    url,
                    user_code,
                );
            };
        let result: anyhow::Result<String> = async {
            match provider_kind.as_str() {
                "anthropic" => {
                    let session = teumi_core::auth::oauth::prepare_login()?;
                    progress(
                        "waiting",
                        "approve in the browser window",
                        Some(session.url.clone()),
                        None,
                    );
                    let code = teumi_core::auth::oauth::wait_for_callback(
                        session.port,
                        &session.state,
                        Some(&session.url),
                    )
                    .await?;
                    let tokens = teumi_core::auth::oauth::exchange_code(&session, &code).await?;
                    teumi_core::auth::oauth::save_tokens(&tokens)?;
                    Ok("signed in with your subscription".to_string())
                }
                "zai" => {
                    let session = teumi_core::auth::oauth::zai::prepare_login()?;
                    progress(
                        "waiting",
                        "approve in the browser window",
                        Some(session.url.clone()),
                        None,
                    );
                    let code = teumi_core::auth::oauth::wait_for_callback(
                        session.port,
                        &session.state,
                        Some(&session.url),
                    )
                    .await?;
                    let (key, email) =
                        teumi_core::auth::oauth::zai::finish(&code, &session.state, session.port)
                            .await?;
                    let path = teumi_core::auth::env_file()
                        .map_err(|e| anyhow::anyhow!("cannot resolve env file: {e}"))?;
                    teumi_core::auth::set_key_in_env_file(&path, "ZAI_API_KEY", &key)
                        .map_err(|e| anyhow::anyhow!("cannot save key: {e}"))?;
                    std::env::set_var("ZAI_API_KEY", &key);
                    Ok(format!(
                        "signed in{} - GLM coding plan key saved",
                        email.map(|e| format!(" as {e}")).unwrap_or_default()
                    ))
                }
                _ => {
                    // The ChatGPT device flow (openai-compat).
                    let device = teumi_core::auth::oauth::chatgpt::start().await?;
                    teumi_core::auth::open_browser(&device.verification_uri);
                    progress(
                        "waiting",
                        "enter the code in the browser window",
                        Some(device.verification_uri.clone()),
                        Some(device.user_code.clone()),
                    );
                    let (tokens, account) =
                        teumi_core::auth::oauth::chatgpt::finish(&device).await?;
                    let auth = teumi_core::auth::oauth::chatgpt::ChatGptAuth {
                        access_token: tokens.access_token.clone(),
                        refresh_token: tokens.refresh_token.clone(),
                        account_id: account,
                    };
                    let store = accounts::Store::open()?;
                    let id_token = tokens.id_token.as_deref();
                    let saved = match backup {
                        true => store.add(&auth, id_token)?,
                        false => store.sign_in(&auth, id_token)?,
                    };
                    Ok(signed_in_text(saved))
                }
            }
        }
        .await;
        match result {
            Ok(text) => {
                // The new sign-in or key is usable now: register it with the
                // engine (no restart), then tell the clients below.
                reload_after_credential(&hub);
                progress("done", &text, None, None);
                publish(Payload::Note {
                    text: format!("{provider_name}: {text}"),
                });
            }
            Err(e) => {
                progress("failed", &e.to_string(), None, None);
                publish(Payload::Note {
                    text: format!("{provider_name}: sign-in failed: {e}"),
                });
            }
        }
        // The provider rows changed: push them so the settings page shows
        // the new state without another round trip.
        publish(Payload::AuthProviders {
            rows: auth_provider_rows(),
            setup: hub.provider_setup(),
        });
    });
    send(
        ctx,
        reply(
            request_id,
            Some(session_id),
            Payload::Note {
                text: format!(
                    "{}: sign-in started - finish it in the browser window",
                    provider_display_name(&provider)
                ),
            },
        ),
    );
}

/// The credentials row that the ChatGPT sign-ins are on.
const CHATGPT_ROW: &str = "openai-compat";

/// What a finished ChatGPT sign-in says.
fn signed_in_text(saved: accounts::Saved) -> String {
    match saved {
        accounts::Saved { total: 1, .. } => "signed in with your subscription".into(),
        accounts::Saved {
            number,
            total,
            renewed: true,
        } => format!("sign-in {number} of {total} is renewed"),
        accounts::Saved { number, total, .. } => {
            format!("sign-in {number} of {total} is saved, for when the ones before it are used up")
        }
    }
}

/// `auth_account`, but for the sign-in, which takes a while: one more key,
/// another order, or one account less.
fn handle_auth_account(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    provider: &str,
    change: AccountChange,
) {
    let Some(info) = teumi_core::auth::provider_info(provider) else {
        let text = format!("unknown provider {provider}");
        let kind = teumi_protocol::ErrorKind::NotFound;
        send(ctx, error_kind(request_id, text, kind));
        return;
    };
    match change_account(&info, change) {
        Ok(text) => {
            reload_after_credential(&state.hub);
            let text = format!("{}: {text}", info.name);
            send(ctx, reply(request_id, None, Payload::Note { text }));
            let rows = Payload::AuthProviders {
                rows: auth_provider_rows(),
                setup: state.hub.provider_setup(),
            };
            send(ctx, reply(None, None, rows));
        }
        Err(e) => send(ctx, error(request_id, format!("{}: {e}", info.name))),
    }
}

fn change_account(
    info: &teumi_core::auth::ProviderInfo,
    change: AccountChange,
) -> std::io::Result<String> {
    use teumi_protocol::AccountKind::{Key, SignIn};
    let sign_ins = |kind, number: u32, label: &str| {
        if kind == SignIn && info.provider_id != CHATGPT_ROW {
            let why = "its sign-in is the only one it can have";
            return Err(std::io::Error::other(why));
        }
        let rows = accounts::rows(match kind {
            SignIn => accounts::CHATGPT,
            Key => info.provider_id,
        });
        // Another window can have changed the order since the client's list.
        let row = rows.iter().find(|row| row.number == number as usize);
        if row.is_some_and(|row| row.label != label) {
            let why = "the accounts have changed since; look at the list again";
            return Err(std::io::Error::other(why));
        }
        match kind {
            SignIn => accounts::Store::open().map(Some),
            Key => Ok(None),
        }
    };
    let env = teumi_core::auth::env_file;
    Ok(match change {
        // Taken before this is called.
        AccountChange::AddSignIn => return Err(std::io::Error::other("no sign-in to add")),
        AccountChange::AddKey { key } => {
            let saved = accounts::add_key(&env()?, info.env_var, key.trim())?;
            match saved.renewed {
                true => format!("key {} is there already", saved.number),
                false => format!("key {} of {} saved", saved.number, saved.total),
            }
        }
        AccountChange::First {
            kind,
            number,
            label,
        } => match sign_ins(kind, number, &label)? {
            Some(store) => format!("{} goes first", store.make_first(number as usize)?.label),
            None => {
                let number = number as usize;
                accounts::make_key_first(&env()?, info.env_var, number, info.name)?;
                format!("key {number} goes first")
            }
        },
        AccountChange::Remove {
            kind,
            number,
            label,
        } => match sign_ins(kind, number, &label)? {
            Some(store) => format!("signed out of {}", store.remove(number as usize)?.label),
            None => {
                let number = number as usize;
                accounts::remove_key(&env()?, info.env_var, number, info.name)?;
                format!("key {number} removed")
            }
        },
    })
}

/// The connection that asked for a sign-in: where its private progress
/// frames go.
struct AuthStarter {
    out: mpsc::UnboundedSender<Outbound>,
    backlog: Option<Arc<Backlog>>,
}

/// Deliver one sign-in progress frame. A frame that carries the
/// verification URL or the user code goes only to the connection that
/// started the sign-in (whoever holds them can finish it); a frame with
/// neither is published to every subscriber of the session (S11). The
/// private frame is not also published without the two fields: the starter
/// is a subscriber too, and whichever frame arrived second would replace
/// the first on its screen.
fn deliver_oauth_progress(
    handle: &crate::hub::SessionHandle,
    starter: &AuthStarter,
    provider: &str,
    stage: &str,
    message: &str,
    url: Option<String>,
    user_code: Option<String>,
) {
    let private = url.is_some() || user_code.is_some();
    let payload = Payload::OAuthProgress {
        provider: provider.to_string(),
        stage: stage.to_string(),
        message: message.to_string(),
        url,
        user_code,
    };
    if private {
        let frame = reply(None, Some(handle.id), payload);
        enqueue_on(
            &starter.out,
            starter.backlog.as_deref(),
            Outbound::Reply(Box::new(frame)),
        );
    } else {
        handle.publish(payload);
    }
}

/// Rebuild the providers after a credential was saved (a key or a finished
/// sign-in): the engine picks it up without a restart. A failure is logged;
/// the credential itself is saved either way.
fn reload_after_credential(hub: &SessionHub) {
    match hub.reload_providers() {
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "provider reload after saving a credential failed"),
    }
}

async fn handle_auth_set_key(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
    provider: String,
    key: String,
) {
    let info = teumi_core::auth::provider_registry()
        .into_iter()
        .find(|p| p.provider_id == provider);
    let Some(info) = info else {
        send(
            ctx,
            error_kind(
                request_id,
                format!("unknown provider {provider}"),
                teumi_protocol::ErrorKind::NotFound,
            ),
        );
        return;
    };
    let path = match teumi_core::auth::env_file() {
        Ok(path) => path,
        Err(e) => {
            send(
                ctx,
                error(request_id, format!("cannot resolve env file: {e}")),
            );
            return;
        }
    };
    match teumi_core::auth::set_key_in_env_file(&path, info.env_var, &key) {
        Ok(()) => {
            std::env::set_var(info.env_var, &key);
            accounts::forget_key(info.env_var, &key);
            let _ = session_id;
            reload_after_credential(&state.hub);
            send(
                ctx,
                reply(
                    request_id,
                    None,
                    Payload::Note {
                        text: format!("{}: api key saved", info.name),
                    },
                ),
            );
            // The row now reads "api key"; leaving setup follows `setup`
            // going absent (uncorrelated, like auth_remove's refresh).
            send(
                ctx,
                reply(
                    None,
                    None,
                    Payload::AuthProviders {
                        rows: auth_provider_rows(),
                        setup: state.hub.provider_setup(),
                    },
                ),
            );
        }
        Err(e) => send(ctx, error(request_id, format!("cannot save key: {e}"))),
    }
}

/// AuthReuse (local connections only, like auth_set_key): copy a sign-in
/// another tool on this machine holds (Claude Code, Codex CLI) into
/// Teumi's own store, reload the providers, then answer with a correlated
/// `note` and a fresh `auth_providers` frame. The other tool keeps its copy.
fn handle_auth_reuse(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    _session_id: SessionId,
    provider: String,
) {
    let found = teumi_core::auth::discovery::find_existing_signins()
        .into_iter()
        .find(|signin| signin.provider_id == provider);
    let Some(signin) = found else {
        send(
            ctx,
            error_kind(
                request_id,
                format!(
                    "{}: no sign-in from another tool was found on this machine",
                    provider_display_name(&provider)
                ),
                teumi_protocol::ErrorKind::NotFound,
            ),
        );
        return;
    };
    if let Err(e) = teumi_core::auth::discovery::import_signin(&signin) {
        send(
            ctx,
            error(
                request_id,
                format!("cannot reuse the sign-in from {}: {e}", signin.source),
            ),
        );
        return;
    }
    reload_after_credential(&state.hub);
    send(
        ctx,
        reply(
            request_id,
            None,
            Payload::Note {
                text: format!(
                    "{}: reusing the sign-in from {} ({})",
                    signin.provider_label(),
                    reuse_source(&signin.source),
                    signin.token_mask()
                ),
            },
        ),
    );
    send(
        ctx,
        reply(
            None,
            None,
            Payload::AuthProviders {
                rows: auth_provider_rows(),
                setup: state.hub.provider_setup(),
            },
        ),
    );
}

/// The tool's name from a detected sign-in's source (`Claude Code
/// (~/.claude/.credentials.json)` reads `Claude Code`).
pub fn reuse_source(source: &str) -> String {
    source
        .split(" (")
        .next()
        .unwrap_or(source)
        .trim()
        .to_string()
}

/// The sign-ins other tools on this machine hold that the setup screen can
/// offer to reuse (see `ProviderSetupWire::reusable`).
pub fn reusable_signins() -> Vec<teumi_protocol::ReusableSigninWire> {
    teumi_core::auth::discovery::find_existing_signins()
        .into_iter()
        .map(|signin| teumi_protocol::ReusableSigninWire {
            provider: signin.provider_id.to_string(),
            source: reuse_source(&signin.source),
        })
        .collect()
}

/// AuthRemove (local connections only, like auth_set_key): delete what
/// Teumi stored for a provider (the env-file key line and Teumi's own
/// OAuth tokens), then answer with a correlated `note` and a fresh
/// `auth_providers` frame so the rows update.
///
/// A running session is not touched: its engine holds the provider object
/// it was built with, which carries the key or tokens read at that time.
/// The env file is read again only when a provider is built, and the
/// Anthropic subscription provider re-reads its token file only on refresh.
fn handle_auth_remove(
    _state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    _session_id: SessionId,
    provider: String,
) {
    let Some(info) = teumi_core::auth::provider_info(&provider) else {
        send(
            ctx,
            error_kind(
                request_id,
                format!("unknown provider {provider}"),
                teumi_protocol::ErrorKind::NotFound,
            ),
        );
        return;
    };
    match teumi_core::auth::remove_credential(info.provider_id) {
        Ok(removed) => {
            if removed.key_removed {
                std::env::remove_var(info.env_var);
            }
            let mut text = format!("{}: {}", info.name, removed.describe());
            if std::env::var(info.env_var).is_ok() {
                text.push_str(
                    "; a key is still set in this server's environment (unset it where teumi serve starts)",
                );
            }
            if !removed.nothing_stored() {
                text.push_str("; sessions already running keep the provider they were built with");
            }
            send(ctx, reply(request_id, None, Payload::Note { text }));
            // Uncorrelated on purpose: the request id was answered by the
            // note above. Clients fold this frame by its payload.
            send(
                ctx,
                reply(
                    None,
                    None,
                    Payload::AuthProviders {
                        rows: auth_provider_rows(),
                        setup: _state.hub.provider_setup(),
                    },
                ),
            );
        }
        Err(message) => send(ctx, error(request_id, message)),
    }
}

/// Why a default model/provider pair cannot be saved, or `None` when it can.
/// Both strings must be non-empty and free of control characters, and the
/// provider must be one the server knows: a provider in the auth registry
/// or a provider a catalog model names (the same sources `models_req` and
/// `auth_set_key` read).
pub(crate) fn default_model_problem(model: &str, provider: &str) -> Option<String> {
    for (label, value) in [("model", model), ("provider", provider)] {
        if value.trim().is_empty() {
            return Some(format!("default {label} is empty"));
        }
        if value.chars().any(char::is_control) {
            return Some(format!("default {label} contains a control character"));
        }
    }
    let registered = teumi_core::auth::provider_registry()
        .iter()
        .any(|info| info.provider_id == provider);
    let catalogued = teumi_router::catalog()
        .iter()
        .any(|info| info.provider == provider);
    if registered || catalogued {
        None
    } else {
        Some(format!("unknown provider {provider}"))
    }
}

/// PersistDefaultModel (decision 3, PLAN.md 10.2a): write the server's
/// default model and provider to config.toml, then apply them to the engine
/// template future sessions start from. The current session is untouched.
fn handle_persist_default_model(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    model: String,
    provider: String,
) {
    if let Some(problem) = default_model_problem(&model, &provider) {
        send(ctx, error(request_id, problem));
        return;
    }
    match crate::tasks::persist_default_model_toml(&model, &provider) {
        Ok(()) => {
            state.hub.apply_default_model(&model, &provider);
            // The file may hold something that outranks a default.
            let overruled = crate::tasks::default_model_overruled_by(&model)
                .map(|what| {
                    format!("; {what} in config.toml chooses the model again after a restart")
                })
                .unwrap_or_default();
            send(
                ctx,
                reply(
                    request_id,
                    None,
                    Payload::Note {
                        text: format!(
                            "default model saved: {model} ({provider}) for new sessions{overruled}"
                        ),
                    },
                ),
            );
        }
        Err(e) => send(ctx, error(request_id, e.to_string())),
    }
}

async fn handle_persist_router(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    cheap: String,
    strong: String,
    cheap_fallback: Option<String>,
    strong_fallback: Option<String>,
) {
    let cheap_provider = teumi_router::lookup(&cheap)
        .map(|i| i.provider.clone())
        .unwrap_or_default();
    let strong_provider = teumi_router::lookup(&strong)
        .map(|i| i.provider.clone())
        .unwrap_or_default();
    let result = (|| -> anyhow::Result<()> {
        crate::tasks::persist_router_toml(
            &state.working_dir,
            &cheap,
            &strong,
            cheap_fallback.as_deref(),
            strong_fallback.as_deref(),
        )?;
        state.hub.apply_router_defaults(
            &cheap,
            &cheap_provider,
            &strong,
            &strong_provider,
            cheap_fallback.as_deref(),
            strong_fallback.as_deref(),
        );
        Ok(())
    })();
    match result {
        Ok(()) => send(
            ctx,
            reply(
                request_id,
                None,
                Payload::Note {
                    text: format!(
                        "router defaults saved: cheap {cheap} ({}), strong {strong} ({})",
                        if cheap_provider.is_empty() {
                            "?"
                        } else {
                            &cheap_provider
                        },
                        if strong_provider.is_empty() {
                            "?"
                        } else {
                            &strong_provider
                        }
                    ),
                },
            ),
        ),
        Err(e) => send(ctx, error(request_id, e.to_string())),
    }
}

/// Submit a task. `session_id: None` reserves a fresh session (the id
/// reaches the client on the first seq'd frame); `Some(id)` resumes (or
/// adopts an empty session created via `new_session`).
async fn submit(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    guest: bool,
    request_id: Option<u64>,
    session_id: Option<SessionId>,
    task: String,
    attachments: Vec<teumi_core::Attachment>,
) {
    if task.trim().is_empty() {
        send(ctx, error(request_id, "task text is empty"));
        return;
    }
    let (handle, run): (_, RunFuture) = match session_id {
        None => {
            // Reserve the session now so the hub handle exists before any
            // frame flows; the run's create call adopts it (pinned store).
            let meta = match state.store.create_session(&session_title(&task)).await {
                Ok(meta) => meta,
                Err(e) => {
                    send(ctx, error(request_id, e.to_string()));
                    return;
                }
            };
            let handle = ensure_session_for(state, meta.id);
            if guest {
                handle.hold_for_guest();
            }
            let engine = handle.engine_cell().clone();
            let id = meta.id;
            let run = Box::pin(async move {
                let _writes = engine.instruction_writes(id, &task);
                engine.run_task_with_attachments(&task, attachments).await
            });
            (handle, run)
        }
        Some(id) => {
            // Known session: resume when the log has events; adopt (pinned
            // run) when it is an empty shell from `new_session`. An unknown
            // id is an error, never a silent new session. event_count, not
            // load: this runs per submit, and the engine re-loads the log
            // itself for the resume - parsing it here too was O(log) twice
            // (cycle-2 audit H6).
            let event_count = match state.store.event_count(id).await {
                Ok(count) => count,
                Err(e) => {
                    send(
                        ctx,
                        error_kind(
                            request_id,
                            format!("no such session {id}: {e}"),
                            teumi_protocol::ErrorKind::NotFound,
                        ),
                    );
                    return;
                }
            };
            if let Err(message) = state.hub.claim(id) {
                send(
                    ctx,
                    error_kind(request_id, message, teumi_protocol::ErrorKind::Conflict),
                );
                return;
            }
            let handle = ensure_session_for(state, id);
            if event_count == 0 {
                name_new_session(state, id, &task).await;
            }
            let (engine, typed) = (handle.engine_cell().clone(), task.clone());
            let run = resume_run(&handle, task, attachments, event_count > 0);
            // What the user typed, not what a wake or an automation starts.
            let run = Box::pin(async move {
                let _writes = engine.instruction_writes(id, &typed);
                run.await
            });
            (handle, run)
        }
    };
    if let Err(message) = state.hub.start_run(handle.id, run) {
        send(ctx, error(request_id, message));
        return;
    }
    // Submitting implies watching: a connection with no subscription is
    // attached to the session it just started (otherwise the assigned id
    // would never reach the submitter — there is no submit-ack frame).
    if ctx.subscription.is_none() {
        attach(state, ctx, None, handle.id).await;
    }
}

/// A session made empty by `new_session` takes its first task as its title,
/// as a session made by `submit` does. A title the client chose stays.
pub(crate) async fn name_new_session(state: &Arc<ServerState>, id: SessionId, task: &str) {
    let unnamed = session_meta(state, id)
        .await
        .is_some_and(|meta| meta.title == NEW_SESSION_TITLE);
    if unnamed {
        let title = session_title(task);
        if let Err(e) = state.store.update_meta(id, Some(title), None).await {
            tracing::warn!(session = %id, error = %e, "could not name the session");
        }
    }
}

/// Attach: subscribe first (buffering live frames), then snapshot, then
/// forward the buffer. Clients dedupe by seq.
async fn attach(
    state: &Arc<ServerState>,
    ctx: &mut ConnCtx,
    request_id: Option<u64>,
    session_id: SessionId,
) {
    // Open in another window's server: refused before anything changes, so
    // the client keeps the session it is on. An unknown id claims nothing
    // (it is reported below).
    let known = state.hub.handle(&session_id).is_some()
        || state.store.event_count(session_id).await.is_ok();
    if let Err(message) = if known {
        state.hub.claim(session_id)
    } else {
        Ok(())
    } {
        send(
            ctx,
            error_kind(request_id, message, teumi_protocol::ErrorKind::Conflict),
        );
        return;
    }
    // Detach any previous subscription (one live subscription per
    // connection; re-attach switches).
    if let Some(old) = ctx.subscription.take() {
        old.pump.abort();
        old.forward.abort();
    }
    // The session must exist somewhere: live in the hub or on disk.
    let mut opened = false;
    let handle = match state.hub.handle(&session_id) {
        Some(handle) => handle,
        None => {
            // Known on disk? Unknown ids stay an error even though ensure
            // would happily fabricate a handle. event_count: cheap probe,
            // no full parse (cycle-2 audit H6).
            match state.store.event_count(session_id).await {
                Ok(_) => {}
                Err(e) => {
                    send(
                        ctx,
                        error(request_id, format!("no such session {session_id}: {e}")),
                    );
                    return;
                }
            }
            let handle = ensure_session_for(state, session_id);
            handle.recall_agents(crate::side::earlier_agents(state, session_id).await);
            opened = true;
            handle
        }
    };

    // 1. Subscribe BEFORE loading anything, buffering live frames.
    let rx = handle.subscribe();
    let (buf_tx, mut buf_rx) = mpsc::unbounded_channel::<Outbound>();
    let forward = tokio::spawn(async move {
        let mut rx = rx;
        loop {
            match rx.recv().await {
                Ok(live) => {
                    if buf_tx.send(Outbound::Live(Box::new(live))).is_err() {
                        break;
                    }
                }
                // A lagged receiver silently skipped frames forever -
                // deltas would garble and events left holes with no
                // client-visible signal (cycle-2 audit M8). End the
                // subscription and tell the client to re-attach (its
                // re-attach replays from the authoritative store).
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(skipped = n, "client lagged the session stream - detaching");
                    let _ = buf_tx.send(Outbound::Reply(Box::new(Frame::event(
                        None,
                        0,
                        Payload::Error {
                            message: "live stream lagged - re-attach to resync".into(),
                            kind: Some(teumi_protocol::ErrorKind::Conflict),
                        },
                    ))));
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 2. Load the persisted log + live state; send the snapshot first.
    // The load holds the per-session APPEND lock: no append can write to
    // disk or publish while it is held, so the watermark read afterwards
    // is EXACT - frames at or below it are already inside the snapshot,
    // frames above it are not (the cycle-2 M1 fix's watermark-after-load
    // had a loss window: an append completing between load and the read
    // was in NEITHER; cycle-3 F1 closed it by holding the append lock
    // across both).
    let (append_guard, events) = match state.store.load_snapshot_locked(session_id).await {
        Ok(loaded) => loaded,
        Err(e) => {
            forward.abort();
            send(ctx, error(request_id, e.to_string()));
            return;
        }
    };
    // The watermark and the live state come from ONE read under the seq
    // lock (LG-d). Every sink mutates its buffers and publishes under that
    // lock, so the live state holds exactly the frames at or below the
    // watermark; the append lock still held makes the persisted log match it.
    handle.recall_plan(&events);
    let (watermark, live) = handle.snapshot_point();
    drop(append_guard);
    let left = match opened {
        true => leftover::note_for_user(&leftover::leftovers(&events)),
        false => None,
    };
    let events = crate::rewind::wire_events(&events);
    let events = handle.secrets().clean(&events).unwrap_or(events);
    let snapshot = Frame {
        id: request_id,
        session: Some(session_id),
        seq: watermark,
        role: None,
        payload: Payload::Snapshot {
            session_id,
            last_seq: watermark,
            events,
            live,
        },
    };
    if !ctx.enqueue(Outbound::Reply(Box::new(snapshot))) {
        forward.abort();
        return;
    }

    // 3. Forward the buffered live frames strictly after the watermark:
    // frames at or below it are already inside the snapshot (cycle-2 audit
    // M1 - the doc claimed clients deduped by seq; none ever did).
    let out = ctx.out.clone();
    let backlog = ctx.backlog.clone();
    let pump = tokio::spawn(async move {
        while let Some(outbound) = buf_rx.recv().await {
            if let Outbound::Live(live) = &outbound {
                if live.seq <= watermark {
                    continue;
                }
            }
            if !enqueue_on(&out, backlog.as_deref(), outbound) {
                break;
            }
        }
    });
    ctx.subscription = Some(Subscription {
        session: session_id,
        forward,
        pump,
    });
    if let Some(text) = left {
        handle.publish(Payload::Note { text });
    }
}

/// Provider auth status rows (the AuthProvidersReq answer).
/// The provider's one name (the registry's, as the settings rows show
/// it); the id when the registry does not know it.
fn provider_display_name(provider_id: &str) -> String {
    teumi_core::auth::provider_registry()
        .iter()
        .find(|info| info.provider_id == provider_id)
        .map(|info| info.name.to_string())
        .unwrap_or_else(|| provider_id.to_string())
}

fn auth_provider_rows() -> Vec<teumi_protocol::AuthProviderWire> {
    use teumi_core::auth::{oauth_capable, oauth_signed_in, provider_registry};
    use teumi_protocol::{AccountKind, AccountWire};
    let account_rows = |provider: &str| -> Vec<AccountWire> {
        let sign_ins = match provider {
            CHATGPT_ROW => accounts::rows(accounts::CHATGPT),
            _ => Vec::new(),
        };
        let mut keys = accounts::rows(provider);
        // A subscription is never followed by a key that costs money.
        if oauth_signed_in(provider) {
            for key in &mut keys {
                key.in_use = false;
                key.state = "not used while signed in".into();
            }
        }
        let all = sign_ins.into_iter().chain(keys);
        all.map(|row| AccountWire {
            kind: match row.kind {
                accounts::Kind::SignIn => AccountKind::SignIn,
                accounts::Kind::Key => AccountKind::Key,
            },
            number: row.number as u32,
            label: row.label,
            state: row.state,
            in_use: row.in_use,
            expired: row.out == Some(accounts::Why::SignIn),
        })
        .collect()
    };
    provider_registry()
        .iter()
        .map(|info| {
            let status = if oauth_signed_in(info.provider_id) {
                "subscription (oauth)".to_string()
            } else if std::env::var(info.env_var).is_ok() {
                "api key".to_string()
            } else {
                "not configured".to_string()
            };
            teumi_protocol::AuthProviderWire {
                id: info.provider_id.to_string(),
                label: info.name.to_string(),
                status,
                oauth_capable: oauth_capable(info.provider_id),
                accounts: account_rows(info.provider_id),
            }
        })
        .collect()
}

/// The variant name for misuse diagnostics (no Debug on Payload, so read
/// the serde tag shape instead).
fn variant_name(payload: &Payload) -> &'static str {
    match payload {
        Payload::Welcome { .. } => "welcome",
        Payload::Snapshot { .. } => "snapshot",
        Payload::Event { .. } => "event",
        Payload::Delta { .. } => "delta",
        Payload::Tool { .. } => "tool",
        Payload::ApprovalRequested { .. } => "approval_requested",
        Payload::ApprovalResolved { .. } => "approval_resolved",
        Payload::ConfigChanged { .. } => "config_changed",
        Payload::Sessions { .. } => "sessions",
        Payload::TurnDone { .. } => "turn_done",
        Payload::TurnFailed { .. } => "turn_failed",
        Payload::TurnAborted { .. } => "turn_aborted",
        Payload::OAuthProgress { .. } => "oauth_progress",
        Payload::Note { .. } => "note",
        Payload::Pong {} => "pong",
        Payload::Error { .. } => "error",
        Payload::Hello { .. } => "hello",
        Payload::Attach { .. } => "attach",
        Payload::Detach {} => "detach",
        Payload::Submit { .. } => "submit",
        Payload::Interrupt { .. } => "interrupt",
        Payload::Shell { .. } => "shell",
        Payload::Steer { .. } => "steer",
        Payload::SteerAgent { .. } => "steer_agent",
        Payload::KillAgent { .. } => "kill_agent",
        Payload::AgentFinished { .. } => "agent_finished",
        Payload::StopJob { .. } => "stop_job",
        Payload::GetJobOutput { .. } => "get_job_output",
        Payload::JobsChanged { .. } => "jobs_changed",
        Payload::JobOutput { .. } => "job_output",
        Payload::ToolOutput { .. } => "tool_output",
        Payload::Steered { .. } => "steered",
        Payload::Enqueue { .. } => "enqueue",
        Payload::Dequeue { .. } => "dequeue",
        Payload::Compact { .. } => "compact",
        Payload::QueueChanged { .. } => "queue_changed",
        Payload::ContextChanged { .. } => "context_changed",
        Payload::WorkspaceChanged { .. } => "workspace_changed",
        Payload::Wake { .. } => "wake",
        Payload::Timer { .. } => "timer",
        Payload::CancelWake { .. } => "cancel_wake",
        Payload::WakeChanged { .. } => "wake_changed",
        Payload::Notify { .. } => "notify",
        Payload::Approve { .. } => "approve",
        Payload::DecidePlan { .. } => "decide_plan",
        Payload::PlanProposed { .. } => "plan_proposed",
        Payload::PlanDecided { .. } => "plan_decided",
        Payload::SetConfig { .. } => "set_config",
        Payload::ExplainRule { .. } => "explain_rule",
        Payload::Fork { .. } => "fork",
        Payload::NewSession { .. } => "new_session",
        Payload::ListSessions {} => "list_sessions",
        Payload::DeleteSession { .. } => "delete_session",
        Payload::UpdateSession { .. } => "update_session",
        Payload::ExportSession { .. } => "export_session",
        Payload::SessionExport { .. } => "session_export",
        Payload::AuthStart { .. } => "auth_start",
        Payload::RouterDefaultsReq { .. } => "router_defaults_req",
        Payload::RouterDefaults { .. } => "router_defaults",
        Payload::ModelsReq {} => "models_req",
        Payload::Models { .. } => "models",
        Payload::PersonasReq { .. } => "personas_req",
        Payload::Personas { .. } => "personas",
        Payload::AgentLogReq { .. } => "agent_log_req",
        Payload::AgentLog { .. } => "agent_log",
        Payload::RewindPointsReq { .. } => "rewind_points_req",
        Payload::RewindPoints { .. } => "rewind_points",
        Payload::Rewind { .. } => "rewind",
        Payload::Rewound { .. } => "rewound",
        Payload::MoveSession { .. } => "move_session",
        Payload::SessionMoved { .. } => "session_moved",
        Payload::Btw { .. } => "btw",
        Payload::BtwAnswer { .. } => "btw_answer",
        Payload::Recap { .. } => "recap",
        Payload::Handoff { .. } => "handoff",
        Payload::HandoffReady { .. } => "handoff_ready",
        Payload::Subtask { .. } => "subtask",
        Payload::Workflow { .. } => "workflow",
        Payload::Review { .. } => "review",
        Payload::DiffReq { .. } => "diff_req",
        Payload::Diff { .. } => "diff",
        Payload::WorkReq { .. } => "work_req",
        Payload::Work { .. } => "work",
        Payload::WorkFileReq { .. } => "work_file_req",
        Payload::WorkFile { .. } => "work_file",
        Payload::PageReq { .. } => "page_req",
        Payload::Page { .. } => "page",
        Payload::DropOutput { .. } => "drop_output",
        Payload::ForgetFact { .. } => "forget_fact",
        Payload::RulesReq { .. } => "rules_req",
        Payload::RuleDraftReq { .. } => "rule_draft_req",
        Payload::RuleSave { .. } => "rule_save",
        Payload::RuleRemove { .. } => "rule_remove",
        Payload::Rules { .. } => "rules",
        Payload::Feedback { .. } => "feedback",
        Payload::FeedbackDraft { .. } => "feedback_draft",
        Payload::SendFeedback { .. } => "send_feedback",
        Payload::Pause { .. } => "pause",
        Payload::PauseChanged { .. } => "pause_changed",
        Payload::SkillsReq { .. } => "skills_req",
        Payload::Skills { .. } => "skills",
        Payload::SetSkillHidden { .. } => "set_skill_hidden",
        Payload::Mcp { .. } => "mcp",
        Payload::Cloud { .. } => "cloud",
        Payload::SyncReq {} => "sync_req",
        Payload::SyncSet { .. } => "sync_set",
        Payload::Sync { .. } => "sync",
        Payload::Reload {} => "reload",
        Payload::Reloaded { .. } => "reloaded",
        Payload::AuthSetKey { .. } => "auth_set_key",
        Payload::SetSecret { .. } => "set_secret",
        Payload::AuthRemove { .. } => "auth_remove",
        Payload::AuthReuse { .. } => "auth_reuse",
        Payload::AuthAccount { .. } => "auth_account",
        Payload::AuthProviders { .. } | Payload::AuthProvidersReq {} => "auth_providers",
        Payload::PersistRouter { .. } => "persist_router",
        Payload::PersistDefaultModel { .. } => "persist_default_model",
        Payload::CreateTask { .. } => "create_task",
        Payload::GetTaskStatus { .. } => "get_task_status",
        Payload::RemoteControl { .. } => "remote_control",
        Payload::RemoteControlStarted { .. } => "remote_control_started",
        Payload::AutomationsList { .. } => "automations_list",
        Payload::AutomationAdd { .. } => "automation_add",
        Payload::AutomationRemove { .. } => "automation_remove",
        Payload::Automations { .. } => "automations",
        Payload::PublishPage { .. } => "publish_page",
        Payload::ShareFile { .. } => "share_file",
        Payload::PagePublished { .. } => "page_published",
        Payload::MergeTask { .. } => "merge_task",
        Payload::TaskCreated { .. } => "task_created",
        Payload::TaskStatus { .. } => "task_status",
        Payload::TaskMerged { .. } => "task_merged",
        Payload::Ping {} => "ping",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{BroadcastingStore, LiveFrame};
    use crate::tasks::TaskRecord;
    use std::time::Duration;
    use teumi_core::testing::StaticSelector;
    use teumi_core::{Engine, EngineConfig, RunSummary, SessionStore, ToolRegistry};

    /// A served state over an on-disk store (delete needs a real store),
    /// wired like the real server: the engine's store is the hub's
    /// broadcasting store. The TempDir must outlive the state.
    fn test_state() -> (Arc<ServerState>, tempfile::TempDir) {
        test_state_with(Vec::new(), Default::default())
    }

    /// [`test_state`] with the given tools and approval policy on the
    /// template engine every session is built from.
    fn test_state_with(
        tools: Vec<Arc<dyn teumi_core::Tool>>,
        approvals: teumi_core::ApprovalPolicy,
    ) -> (Arc<ServerState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let hub = SessionHub::empty();
        let inner: Arc<dyn SessionStore> = Arc::new(teumi_store::JsonlSessionStore::new(
            dir.path().join("sessions"),
        ));
        let store: Arc<dyn SessionStore> = Arc::new(BroadcastingStore::new(inner, hub.clone()));
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        hub.set_engine(Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: Default::default(),
            tools: Arc::new(registry),
            store: Arc::clone(&store),
            config: EngineConfig {
                default_model: "mock-model".into(),
                default_provider: "mock".into(),
                approvals,
                ..EngineConfig::default()
            },
        });
        let state = Arc::new(ServerState {
            hub,
            store,
            devices_dir: dir.path().to_path_buf(),
            version: "test".into(),
            working_dir: dir.path().to_path_buf(),
            tasks: crate::tasks::TaskRegistry::new(),
            bridge_base: None,
            rc_keys: std::sync::Mutex::new(HashMap::new()),
            shared_pages: Default::default(),
            portal_exiting: Default::default(),
            rc_tunnels: std::sync::Mutex::new(HashMap::new()),
        });
        (state, dir)
    }

    /// An authenticated connection and its outbound receiver.
    fn authed_ctx() -> (ConnCtx, mpsc::UnboundedReceiver<Outbound>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut ctx = ConnCtx::new(tx);
        ctx.authed = true;
        (ctx, rx)
    }

    async fn next_outbound(rx: &mut mpsc::UnboundedReceiver<Outbound>) -> Outbound {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("an outbound frame")
            .expect("channel open")
    }

    /// Subscribe `ctx` to the session before a run starts, so no live frame
    /// (the approval prompt, the terminal frame) can race the subscription.
    /// Consumes the attach snapshot.
    async fn subscribe_first(
        state: &Arc<ServerState>,
        ctx: &mut ConnCtx,
        rx: &mut mpsc::UnboundedReceiver<Outbound>,
        id: SessionId,
    ) {
        attach(state, ctx, None, id).await;
        let snapshot = next_outbound(rx).await;
        assert!(
            matches!(snapshot, Outbound::Reply(_)),
            "attach snapshot first"
        );
    }

    /// Collect the `type` of each live frame until `terminal` arrives (or a
    /// timeout), returning every type seen in order.
    async fn collect_live_types_until(
        rx: &mut mpsc::UnboundedReceiver<Outbound>,
        terminal: &str,
    ) -> Vec<String> {
        let mut types = Vec::new();
        loop {
            let outbound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("a live frame before the timeout")
                .expect("channel open");
            if let Outbound::Live(live) = outbound {
                let json: serde_json::Value = serde_json::from_str(&live.json).unwrap();
                let kind = json["type"].as_str().unwrap_or_default().to_string();
                types.push(kind.clone());
                if kind == terminal {
                    return types;
                }
            }
        }
    }

    /// A stand-in `bash` tool for shell-passthrough tests: returns a fixed
    /// output after an optional delay, counting its runs.
    struct ShellStub {
        output: String,
        delay: Duration,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl teumi_core::Tool for ShellStub {
        fn spec(&self) -> teumi_core::ToolSpec {
            teumi_core::ToolSpec {
                name: "bash".into(),
                description: "stub".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &teumi_core::ToolCtx,
        ) -> teumi_core::Result<teumi_core::ToolOutcome> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            Ok(teumi_core::ToolOutcome {
                content: self.output.clone(),
                is_error: false,
                usage: None,
                meta: None,
                pictures: Vec::new(),
            })
        }
    }

    fn stub_bash(
        output: &str,
        delay: Duration,
    ) -> (
        Arc<dyn teumi_core::Tool>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool = Arc::new(ShellStub {
            output: output.into(),
            delay,
            runs: Arc::clone(&runs),
        });
        (tool, runs)
    }

    fn allow_all() -> teumi_core::ApprovalPolicy {
        teumi_core::ApprovalPolicy {
            mode: teumi_core::ApprovalMode::ApproveAll,
            ..Default::default()
        }
    }

    /// PARITY-C: `Shell` on an idle session runs the command in the run
    /// slot, persists its output as a shared UserShell event, and ends with the
    /// normal TurnDone frame and no Notify.
    #[tokio::test]
    async fn shell_on_an_idle_session_runs_and_ends_with_turn_done() {
        let (tool, runs) = stub_bash("hi\nexit code: 0", Duration::ZERO);
        let (state, _dir) = test_state_with(vec![tool], allow_all());
        let id = state.store.create_session("shell").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        subscribe_first(&state, &mut ctx, &mut rx, id).await;

        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                1,
                Payload::Shell {
                    session_id: id,
                    command: "echo hi".into(),
                    private: false,
                },
            ),
        )
        .await;
        let types = collect_live_types_until(&mut rx, "turn_done").await;
        assert!(!types.contains(&"notify".to_string()), "{types:?}");
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!state.hub.handle(&id).unwrap().is_busy(), "slot released");

        let shell: Vec<teumi_core::SessionEvent> = state
            .store
            .load(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| matches!(event, teumi_core::SessionEvent::UserShell { .. }))
            .collect();
        assert!(matches!(
            &shell[..],
            [teumi_core::SessionEvent::UserShell {
                command,
                output,
                private: false,
                ..
            }] if command == "echo hi" && output == "hi\nexit code: 0"
        ));
    }

    /// A `!command` the approval policy denies ends its run with a Note
    /// carrying the reason, not a Notify or a failure.
    #[tokio::test]
    async fn shell_refused_by_policy_ends_with_a_note_and_turn_done() {
        let (tool, runs) = stub_bash("never", Duration::ZERO);
        let policy = teumi_core::ApprovalPolicy {
            deny: vec!["bash".into()],
            ..allow_all()
        };
        let (state, _dir) = test_state_with(vec![tool], policy);
        let id = state.store.create_session("shell").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        subscribe_first(&state, &mut ctx, &mut rx, id).await;
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                1,
                Payload::Shell {
                    session_id: id,
                    command: "ls".into(),
                    private: false,
                },
            ),
        )
        .await;
        let types = collect_live_types_until(&mut rx, "turn_done").await;
        assert!(types.contains(&"note".to_string()), "{types:?}");
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Interrupt aborts a running shell command and publishes TurnAborted,
    /// and the slot is free afterwards.
    #[tokio::test]
    async fn interrupt_aborts_a_running_shell_command() {
        let (tool, _runs) = stub_bash("late", Duration::from_secs(5));
        let (state, _dir) = test_state_with(vec![tool], allow_all());
        let id = state.store.create_session("shell").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        subscribe_first(&state, &mut ctx, &mut rx, id).await;
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                1,
                Payload::Shell {
                    session_id: id,
                    command: "sleep 5".into(),
                    private: false,
                },
            ),
        )
        .await;
        // Wait until the run is live, then interrupt.
        for _ in 0..200 {
            if state.hub.handle(&id).unwrap().is_busy() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(2, Payload::Interrupt { session_id: id }),
        )
        .await;
        let types = collect_live_types_until(&mut rx, "turn_aborted").await;
        assert!(!types.contains(&"turn_done".to_string()), "{types:?}");
        assert!(!state.hub.handle(&id).unwrap().is_busy());
    }

    /// PLAN.md 10.2a decision 2: the owner's own `!` command is never
    /// approval-prompted, even under Ask with no standing allow. It runs,
    /// and no approval_requested frame is published.
    #[tokio::test(flavor = "multi_thread")]
    async fn shell_runs_without_an_approval_prompt_under_ask() {
        let (tool, runs) = stub_bash("listed", Duration::ZERO);
        let policy = teumi_core::ApprovalPolicy {
            mode: teumi_core::ApprovalMode::Ask,
            ..Default::default()
        };
        let (state, _dir) = test_state_with(vec![tool], policy);
        let id = state.store.create_session("shell").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        subscribe_first(&state, &mut ctx, &mut rx, id).await;
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                1,
                Payload::Shell {
                    session_id: id,
                    command: "ls".into(),
                    private: false,
                },
            ),
        )
        .await;
        let types = collect_live_types_until(&mut rx, "turn_done").await;
        assert!(
            !types.contains(&"approval_requested".to_string()),
            "{types:?}"
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The default-model problem check: empty, control characters and an
    /// unknown provider are refused; a registered provider and a catalog
    /// provider pass.
    #[test]
    fn default_model_validation_refuses_bad_values() {
        assert!(default_model_problem("", "anthropic")
            .unwrap()
            .contains("model is empty"));
        assert!(default_model_problem("m", "  ")
            .unwrap()
            .contains("provider is empty"));
        assert!(default_model_problem("m\n", "anthropic")
            .unwrap()
            .contains("control character"));
        assert!(default_model_problem("m", "no-such-provider")
            .unwrap()
            .contains("unknown provider"));
        assert_eq!(default_model_problem("m", "anthropic"), None);
        let catalog = teumi_router::catalog();
        let catalogued = catalog.first().expect("catalog is not empty");
        assert_eq!(
            default_model_problem(&catalogued.name, &catalogued.provider),
            None
        );
    }

    /// A scoped (share or tunnel guest) connection may not run `!`, even in
    /// its own session: the scope does not tell a host from a guest, and
    /// guests never get a shell. Submit keeps its own-session rule.
    #[test]
    fn scoped_connection_refuses_shell() {
        let own = SessionId::new_v4();
        let shell = Payload::Shell {
            session_id: own,
            command: "ls".into(),
            private: false,
        };
        assert!(scoped_gate(own, &shell).is_err());
        // A loop's `until` is a shell command too.
        let timer = Payload::Timer {
            session_id: own,
            rounds: true,
            text: "x1 go until `ls`".into(),
        };
        assert!(scoped_gate(own, &timer).is_err());
    }

    /// S7: a wake outlives the connection that armed it, so the legacy
    /// share-link relay (which cannot tell owner from guest) may neither arm
    /// nor cancel one, even for its own session. Nothing is armed.
    #[tokio::test]
    async fn scoped_connection_cannot_arm_or_cancel_a_wake() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("wake").await.unwrap().id;
        state.hub.ensure_session(id, Some(id));
        let (out, mut rx) = mpsc::unbounded_channel();
        let mut ctx = ConnCtx::scoped(out, id);
        let wake = Payload::Wake {
            session_id: id,
            after_minutes: None,
            every_minutes: Some(5),
            prompt: "again".into(),
        };
        for payload in [wake, Payload::CancelWake { session_id: id }] {
            handle_frame(&state, &mut ctx, true, Frame::request(1, payload)).await;
            match next_outbound(&mut rx).await {
                Outbound::Reply(frame) => match frame.payload {
                    Payload::Error { kind, message } => {
                        assert_eq!(kind, Some(teumi_protocol::ErrorKind::Forbidden));
                        assert!(message.contains("share link"), "{message}");
                    }
                    other => panic!("expected a refusal, got {other:?}"),
                },
                other => panic!("expected a reply, got {other:?}"),
            }
        }
        let handle = state.hub.handle(&id).expect("live handle");
        assert!(handle.live_state().wake.is_none(), "no wake was armed");
    }

    /// S11: the verification URL and the user code reach only the
    /// connection that started the sign-in; a frame without them goes to
    /// every subscriber.
    #[tokio::test]
    async fn oauth_url_and_code_go_only_to_the_starting_connection() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("auth").await.unwrap().id;
        let handle = state.hub.ensure_session(id, Some(id));
        let mut other = handle.subscribe();
        let (out, mut starter_rx) = mpsc::unbounded_channel();
        let starter = AuthStarter { out, backlog: None };

        deliver_oauth_progress(
            &handle,
            &starter,
            "openai-compat",
            "waiting",
            "enter the code in the browser window",
            Some("https://example.test/device".into()),
            Some("ABCD-1234".into()),
        );
        assert!(
            other.try_recv().is_err(),
            "the URL and code are not broadcast"
        );
        match starter_rx.try_recv().expect("the starter's own frame") {
            Outbound::Reply(frame) => {
                assert_eq!(frame.session, Some(id));
                match frame.payload {
                    Payload::OAuthProgress { url, user_code, .. } => {
                        assert_eq!(url.as_deref(), Some("https://example.test/device"));
                        assert_eq!(user_code.as_deref(), Some("ABCD-1234"));
                    }
                    other => panic!("expected oauth_progress, got {other:?}"),
                }
            }
            other => panic!("expected a reply, got {other:?}"),
        }

        deliver_oauth_progress(&handle, &starter, "openai-compat", "done", "ok", None, None);
        let live = other.try_recv().expect("the outcome is broadcast");
        assert!(live.json.contains("\"stage\":\"done\"") && !live.json.contains("ABCD-1234"));
        assert!(starter_rx.try_recv().is_err(), "no second direct frame");
    }

    /// One sample per client-to-server payload shape, with the decision the
    /// tunnel gives it: `[legacy scope gate, trusted owner, trusted approver,
    /// trusted viewer]`. Adding a client variant without a row fails
    /// `relay_table_covers_every_client_variant`, and the exhaustive match in
    /// `relay_tier` fails to compile first.
    fn relay_rows(own: SessionId, other: SessionId) -> Vec<(&'static str, Payload, [bool; 4])> {
        use teumi_protocol::PlanDecision;
        let text = || "text".to_string();
        vec![
            (
                "hello",
                Payload::Hello {
                    client: "c".into(),
                    protocol: PROTOCOL_VERSION,
                    token: None,
                },
                [true, true, true, true],
            ),
            ("ping", Payload::Ping {}, [true, true, true, true]),
            ("detach", Payload::Detach {}, [true, true, true, true]),
            (
                "attach own",
                Payload::Attach {
                    session_id: own,
                    last_seq: 0,
                },
                [true, true, true, true],
            ),
            (
                "attach other",
                Payload::Attach {
                    session_id: other,
                    last_seq: 0,
                },
                [false, false, false, false],
            ),
            (
                "approve",
                Payload::Approve {
                    request_id: "r".into(),
                    decision: Decision::AllowOnce,
                },
                [true, true, true, false],
            ),
            (
                "approve for good",
                Payload::Approve {
                    request_id: "r".into(),
                    decision: Decision::AllowCommand,
                },
                [false, true, false, false],
            ),
            (
                "decide_plan own",
                Payload::DecidePlan {
                    session_id: own,
                    decision: PlanDecision::Approve,
                    note: None,
                },
                [true, true, true, false],
            ),
            (
                "decide_plan other",
                Payload::DecidePlan {
                    session_id: other,
                    decision: PlanDecision::Approve,
                    note: None,
                },
                [false, false, false, false],
            ),
            (
                "submit own",
                Payload::Submit {
                    session_id: Some(own),
                    task: text(),
                    attachments: vec![],
                },
                [true, true, false, false],
            ),
            (
                "submit other",
                Payload::Submit {
                    session_id: Some(other),
                    task: text(),
                    attachments: vec![],
                },
                [false, false, false, false],
            ),
            (
                "submit new session",
                Payload::Submit {
                    session_id: None,
                    task: text(),
                    attachments: vec![],
                },
                [false, false, false, false],
            ),
            (
                "interrupt own",
                Payload::Interrupt { session_id: own },
                [true, true, false, false],
            ),
            (
                "shell own",
                Payload::Shell {
                    session_id: own,
                    command: "ls".into(),
                    private: false,
                },
                [false, true, false, false],
            ),
            (
                "steer_agent own",
                Payload::SteerAgent {
                    session_id: own,
                    agent: "a".into(),
                    text: text(),
                },
                [true, true, false, false],
            ),
            (
                "kill_agent own",
                Payload::KillAgent {
                    session_id: own,
                    agent: "a".into(),
                },
                [true, true, false, false],
            ),
            (
                "stop_job own",
                Payload::StopJob {
                    session_id: own,
                    job: "bg1".into(),
                },
                [true, true, false, false],
            ),
            (
                "get_job_output own",
                Payload::GetJobOutput {
                    session_id: own,
                    job: "bg1".into(),
                },
                [true, true, false, false],
            ),
            (
                "steer own",
                Payload::Steer {
                    session_id: own,
                    text: text(),
                },
                [true, true, false, false],
            ),
            (
                "enqueue own",
                Payload::Enqueue {
                    session_id: own,
                    text: text(),
                },
                [true, true, false, false],
            ),
            (
                "dequeue own",
                Payload::Dequeue {
                    session_id: own,
                    index: 0,
                },
                [true, true, false, false],
            ),
            (
                "compact own",
                Payload::Compact {
                    session_id: own,
                    focus: None,
                },
                [true, true, false, false],
            ),
            (
                "wake own",
                Payload::Wake {
                    session_id: own,
                    after_minutes: Some(5),
                    every_minutes: None,
                    prompt: text(),
                },
                [false, true, false, false],
            ),
            (
                "cancel_wake own",
                Payload::CancelWake { session_id: own },
                [false, true, false, false],
            ),
            (
                "set_config",
                Payload::SetConfig {
                    patch: Default::default(),
                },
                [false, true, false, false],
            ),
            (
                "explain_rule own",
                Payload::ExplainRule {
                    session_id: own,
                    tool: "bash".into(),
                    args: serde_json::Value::Null,
                },
                [true, true, false, false],
            ),
            (
                "fork own",
                Payload::Fork {
                    session_id: own,
                    turn: None,
                },
                [false, true, false, false],
            ),
            (
                "fork other",
                Payload::Fork {
                    session_id: other,
                    turn: None,
                },
                [false, false, false, false],
            ),
            (
                "new_session",
                Payload::NewSession { title: None },
                [false, false, false, false],
            ),
            (
                "list_sessions",
                Payload::ListSessions {},
                [false, false, false, false],
            ),
            (
                "delete_session own",
                Payload::DeleteSession { session_id: own },
                [false, false, false, false],
            ),
            (
                "agent_log_req own",
                Payload::AgentLogReq {
                    session_id: own,
                    agent: other,
                    after: 0,
                },
                [true, true, true, true],
            ),
            (
                "agent_log_req other",
                Payload::AgentLogReq {
                    session_id: other,
                    agent: own,
                    after: 0,
                },
                [false, false, false, false],
            ),
            (
                "export_session own",
                Payload::ExportSession { session_id: own },
                [false, true, false, false],
            ),
            (
                "update_session own",
                Payload::UpdateSession {
                    session_id: own,
                    title: Some(text()),
                    pinned: None,
                },
                [false, true, false, false],
            ),
            (
                "create_task",
                Payload::CreateTask {
                    title: text(),
                    base: None,
                    session_id: None,
                },
                [false, false, false, false],
            ),
            (
                "get_task_status own",
                Payload::GetTaskStatus { session_id: own },
                [false, true, false, false],
            ),
            (
                "merge_task own",
                Payload::MergeTask {
                    session_id: own,
                    message: None,
                },
                [false, false, false, false],
            ),
            (
                "automations_list",
                Payload::AutomationsList {},
                [false, false, false, false],
            ),
            (
                "automation_add",
                Payload::AutomationAdd {
                    name: "n".into(),
                    prompt: text(),
                    interval_minutes: 5,
                },
                [false, false, false, false],
            ),
            (
                "automation_remove",
                Payload::AutomationRemove { name: "n".into() },
                [false, false, false, false],
            ),
            (
                "remote_control",
                Payload::RemoteControl {
                    session_id: own,
                    bridge_url: "https://b".into(),
                },
                [false, false, false, false],
            ),
            (
                "share_file",
                Payload::ShareFile {
                    session_id: own,
                    path: text(),
                },
                [false, false, false, false],
            ),
            (
                "publish_page",
                Payload::PublishPage {
                    session_id: own,
                    title: text(),
                    content_md: text(),
                },
                [false, false, false, false],
            ),
            (
                "auth_providers_req",
                Payload::AuthProvidersReq {},
                [false, true, false, false],
            ),
            (
                "auth_start",
                Payload::AuthStart {
                    session_id: own,
                    provider: "p".into(),
                },
                [false, false, false, false],
            ),
            (
                "auth_set_key",
                Payload::AuthSetKey {
                    session_id: own,
                    provider: "p".into(),
                    key: "k".into(),
                },
                [false, false, false, false],
            ),
            (
                "set_secret",
                Payload::SetSecret {
                    session_id: own,
                    name: "N".into(),
                    value: Some("v".into()),
                },
                [false, false, false, false],
            ),
            (
                "set_secret, taken away",
                Payload::SetSecret {
                    session_id: own,
                    name: "N".into(),
                    value: None,
                },
                [false, true, false, false],
            ),
            (
                "auth_remove",
                Payload::AuthRemove {
                    session_id: own,
                    provider: "p".into(),
                },
                [false, false, false, false],
            ),
            (
                "auth_account",
                Payload::AuthAccount {
                    session_id: own,
                    provider: "p".into(),
                    change: AccountChange::AddSignIn,
                },
                [false, false, false, false],
            ),
            (
                "auth_reuse",
                Payload::AuthReuse {
                    session_id: own,
                    provider: "p".into(),
                },
                [false, false, false, false],
            ),
            (
                "persist_router",
                Payload::PersistRouter {
                    cheap: "a".into(),
                    strong: "b".into(),
                    cheap_fallback: None,
                    strong_fallback: None,
                },
                [false, false, false, false],
            ),
            (
                "persist_default_model",
                Payload::PersistDefaultModel {
                    model: "m".into(),
                    provider: "anthropic".into(),
                },
                [false, false, false, false],
            ),
            (
                "router_defaults_req",
                Payload::RouterDefaultsReq {},
                [false, true, false, false],
            ),
            (
                "models_req",
                Payload::ModelsReq {},
                [false, true, false, false],
            ),
            (
                "personas_req",
                Payload::PersonasReq { session_id: None },
                [false, true, false, false],
            ),
            (
                "rewind_points_req",
                Payload::RewindPointsReq { session_id: own },
                [false, true, false, false],
            ),
            (
                "move_session",
                Payload::MoveSession {
                    session_id: own,
                    folder: "..".into(),
                },
                [false, true, false, false],
            ),
            (
                "rewind",
                Payload::Rewind {
                    session_id: own,
                    at: 0,
                    conversation: true,
                    files: true,
                },
                [false, true, false, false],
            ),
            (
                "btw",
                Payload::Btw {
                    session_id: own,
                    question: text(),
                    earlier: Vec::new(),
                },
                [false, true, false, false],
            ),
            (
                "recap",
                Payload::Recap { session_id: own },
                [false, true, false, false],
            ),
            (
                "timer",
                Payload::Timer {
                    session_id: own,
                    rounds: false,
                    text: text(),
                },
                [false, true, false, false],
            ),
            (
                "handoff",
                Payload::Handoff {
                    session_id: own,
                    focus: None,
                },
                [false, false, false, false],
            ),
            (
                "subtask",
                Payload::Subtask {
                    session_id: own,
                    task: text(),
                },
                [false, true, false, false],
            ),
            (
                "cloud",
                Payload::Cloud {
                    session_id: Some(own),
                    text: text(),
                },
                [false, false, false, false],
            ),
            (
                "workflow",
                Payload::Workflow {
                    session_id: Some(own),
                    text: text(),
                },
                [false, true, false, false],
            ),
            (
                "review",
                Payload::Review {
                    session_id: own,
                    what: text(),
                },
                [false, true, false, false],
            ),
            (
                "diff_req",
                Payload::DiffReq {
                    session_id: own,
                    what: text(),
                },
                [false, true, false, false],
            ),
            (
                "work_req",
                Payload::WorkReq {
                    session_id: own,
                    turn: None,
                },
                [false, true, false, false],
            ),
            (
                "work_file_req",
                Payload::WorkFileReq {
                    session_id: own,
                    path: text(),
                },
                [false, true, false, false],
            ),
            (
                "page_req",
                Payload::PageReq {
                    session_id: Some(own),
                    page: teumi_protocol::PageKind::ReleaseNotes,
                },
                [false, true, false, false],
            ),
            (
                "drop_output",
                Payload::DropOutput { session_id: own },
                [false, true, false, false],
            ),
            (
                "forget_fact",
                Payload::ForgetFact {
                    session_id: Some(own),
                    title: text(),
                },
                [false, true, false, false],
            ),
            (
                "rules_req",
                Payload::RulesReq {
                    session_id: Some(own),
                },
                [false, true, false, false],
            ),
            (
                "rule_draft_req",
                Payload::RuleDraftReq {
                    session_id: Some(own),
                    words: text(),
                },
                [false, true, false, false],
            ),
            (
                "rule_save",
                Payload::RuleSave {
                    session_id: Some(own),
                    draft: Default::default(),
                    personal: true,
                },
                [false, true, false, false],
            ),
            (
                "rule_remove",
                Payload::RuleRemove {
                    session_id: Some(own),
                    source: text(),
                },
                [false, true, false, false],
            ),
            (
                "feedback",
                Payload::Feedback {
                    session_id: Some(own),
                    text: text(),
                },
                [false, true, false, false],
            ),
            (
                "send_feedback",
                Payload::SendFeedback {
                    session_id: Some(own),
                    title: text(),
                    body: text(),
                    issue: None,
                },
                [false, true, false, false],
            ),
            (
                "pause",
                Payload::Pause {
                    session_id: own,
                    paused: true,
                },
                [false, true, false, false],
            ),
            (
                "skills_req",
                Payload::SkillsReq {
                    session_id: Some(own),
                },
                [false, true, false, false],
            ),
            (
                "set_skill_hidden",
                Payload::SetSkillHidden {
                    session_id: None,
                    name: "s".into(),
                    hidden: true,
                },
                [false, false, false, false],
            ),
            ("reload", Payload::Reload {}, [false, false, false, false]),
            (
                "sync_req",
                Payload::SyncReq {},
                [false, false, false, false],
            ),
            (
                "sync_set",
                Payload::SyncSet {
                    ids: vec!["all".into()],
                    on: true,
                },
                [false, false, false, false],
            ),
        ]
    }

    /// Every client-to-server frame name the protocol has, and therefore every
    /// name the table above must cover.
    const CLIENT_FRAME_NAMES: &[&str] = &[
        "rules_req",
        "rule_draft_req",
        "rule_save",
        "rule_remove",
        "agent_log_req",
        "work_req",
        "work_file_req",
        "set_secret",
        "hello",
        "attach",
        "auth_account",
        "detach",
        "submit",
        "interrupt",
        "shell",
        "steer_agent",
        "kill_agent",
        "stop_job",
        "get_job_output",
        "steer",
        "enqueue",
        "dequeue",
        "compact",
        "wake",
        "timer",
        "cancel_wake",
        "approve",
        "decide_plan",
        "set_config",
        "explain_rule",
        "fork",
        "new_session",
        "list_sessions",
        "delete_session",
        "update_session",
        "export_session",
        "create_task",
        "get_task_status",
        "merge_task",
        "automations_list",
        "automation_add",
        "automation_remove",
        "remote_control",
        "publish_page",
        "share_file",
        "auth_providers",
        "auth_start",
        "auth_set_key",
        "auth_remove",
        "auth_reuse",
        "persist_router",
        "ping",
        "router_defaults_req",
        "models_req",
        "move_session",
        "personas_req",
        "rewind_points_req",
        "rewind",
        "btw",
        "recap",
        "handoff",
        "subtask",
        "cloud",
        "workflow",
        "review",
        "diff_req",
        "page_req",
        "drop_output",
        "forget_fact",
        "feedback",
        "send_feedback",
        "pause",
        "skills_req",
        "set_skill_hidden",
        "reload",
        "sync_req",
        "sync_set",
        "persist_default_model",
    ];

    /// The persona summary is the first line of the prompt, display-safe
    /// (no bidi or control characters) and capped at 80 characters.
    #[test]
    fn persona_summary_is_the_first_line_sanitized_and_capped() {
        assert_eq!(
            persona_summary(Some("  You review diffs.\nSecond line.")),
            "You review diffs."
        );
        assert_eq!(persona_summary(Some("a\u{202E}b")), "a?b");
        assert_eq!(persona_summary(None), "");
        assert_eq!(persona_summary(Some("")), "");
        let long = "x".repeat(200);
        assert_eq!(persona_summary(Some(&long)).chars().count(), 80);
        assert_eq!(
            persona_summary(Some("\n\n  Find callers.\n")),
            "Find callers."
        );
    }

    /// An agent row reads its description first, then its role
    /// instructions, then its system prompt, and names its source.
    #[test]
    fn agent_rows_prefer_the_description_and_name_their_source() {
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "explore".to_string(),
            teumi_core::PersonaSpec {
                description: Some("Read-only search.".into()),
                instructions: Some("You search.".into()),
                source: Some("built-in".into()),
                ..Default::default()
            },
        );
        personas.insert(
            "fixer".to_string(),
            teumi_core::PersonaSpec {
                description: Some("  ".into()),
                instructions: Some("\nFix one bug.\nThen stop.".into()),
                system: Some("ignored".into()),
                source: Some(".claude/agents".into()),
                ..Default::default()
            },
        );
        let rows = persona_rows(&personas);
        assert_eq!(rows[0].summary, "Read-only search.");
        assert_eq!(rows[0].source.as_deref(), Some("built-in"));
        assert_eq!(rows[1].summary, "Fix one bug.");
        assert_eq!(rows[1].source.as_deref(), Some(".claude/agents"));
    }

    /// Rows come out sorted by name with their model and summary, and the
    /// full system prompt never reaches the wire.
    #[test]
    fn persona_rows_are_sorted_and_never_carry_the_prompt() {
        use teumi_core::PersonaSpec;
        let mut personas = std::collections::BTreeMap::new();
        let spec = |system: &str, model: Option<&str>| PersonaSpec {
            description: None,
            system: Some(system.to_string()),
            model: model.map(String::from),
            provider: None,
            allow: Vec::new(),
            deny: Vec::new(),
            ..Default::default()
        };
        personas.insert(
            "writer".to_string(),
            spec("Write prose.\nSECRET-BODY", None),
        );
        personas.insert(
            "reviewer".to_string(),
            spec("Review code.\nSECRET-BODY", Some("claude-haiku-4-5")),
        );
        let rows = persona_rows(&personas);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "reviewer");
        assert_eq!(rows[0].model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(rows[0].summary, "Review code.");
        assert_eq!(rows[1].name, "writer");
        assert_eq!(rows[1].model, None);
        let wire = serde_json::to_string(&rows).unwrap();
        assert!(!wire.contains("SECRET-BODY"), "the prompt leaked: {wire}");
    }

    #[test]
    fn relay_table_covers_every_client_variant() {
        let own = SessionId::new_v4();
        let other = SessionId::new_v4();
        let rows = relay_rows(own, other);
        let mut seen: Vec<&str> = rows.iter().map(|(_, p, _)| variant_name(p)).collect();
        seen.sort();
        seen.dedup();
        let mut expected: Vec<&str> = CLIENT_FRAME_NAMES.to_vec();
        expected.sort();
        assert_eq!(seen, expected, "every client frame needs a row");
    }

    #[test]
    fn relay_gate_decides_every_row_for_every_role() {
        use teumi_protocol::RelayRole::*;
        let own = SessionId::new_v4();
        let other = SessionId::new_v4();
        for (label, payload, [legacy, owner, approver, viewer]) in relay_rows(own, other) {
            assert_eq!(
                scoped_gate(own, &payload).is_ok(),
                legacy,
                "legacy scope gate: {label}"
            );
            assert!(
                relay_gate(own, None, &payload).is_err(),
                "a relayed frame without a role is refused: {label}"
            );
            for (role, want) in [(Owner, owner), (Approver, approver), (Viewer, viewer)] {
                assert_eq!(
                    relay_gate(own, Some(role), &payload).is_ok(),
                    want,
                    "trusted {role:?}: {label}"
                );
            }
        }
    }

    /// An approver's plan decision never carries text into the run: the note
    /// is dropped from an approval and a revision is refused. The owner's
    /// decision is untouched.
    #[test]
    fn approver_plan_decision_carries_no_task_text() {
        use teumi_protocol::RelayRole::*;
        let decide = |decision| Payload::DecidePlan {
            session_id: SessionId::new_v4(),
            decision,
            note: Some("also delete the repo".into()),
        };
        let mut approve = decide(PlanDecision::Approve);
        restrict_plan_decision(Some(Approver), &mut approve).unwrap();
        assert!(matches!(approve, Payload::DecidePlan { note: None, .. }));
        let mut revise = decide(PlanDecision::Revise);
        assert!(restrict_plan_decision(Some(Approver), &mut revise).is_err());
        let mut owner = decide(PlanDecision::Revise);
        restrict_plan_decision(Some(Owner), &mut owner).unwrap();
        assert!(matches!(owner, Payload::DecidePlan { note: Some(_), .. }));
    }

    /// A local connection ignores `role`: a viewer-tagged frame from a local
    /// socket still runs the server-wide request it names.
    #[tokio::test]
    async fn local_connection_ignores_relayed_role() {
        let (state, _dir) = test_state();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut local = ConnCtx::new(tx);
        local.authed = true;
        let mut frame = Frame::request(3, Payload::ListSessions {});
        frame.role = Some(teumi_protocol::RelayRole::Viewer);
        handle_frame(&state, &mut local, false, frame).await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => assert!(
                matches!(frame.payload, Payload::Sessions { .. }),
                "{:?}",
                frame.payload
            ),
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    /// A tunnel without the host token is the legacy share-link relay: a
    /// frame claiming `role: owner` gains nothing, and shell stays refused.
    #[tokio::test]
    async fn untrusted_tunnel_frame_claiming_owner_gains_nothing() {
        let (state, _dir) = test_state();
        let id = SessionId::new_v4();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut link = ConnCtx::scoped(tx, id);
        for payload in [
            Payload::SetConfig {
                patch: Default::default(),
            },
            Payload::Shell {
                session_id: id,
                command: "ls".into(),
                private: false,
            },
        ] {
            let mut frame = Frame::request(4, payload);
            frame.role = Some(teumi_protocol::RelayRole::Owner);
            handle_relayed_frame(&state, &mut link, frame).await;
            match next_outbound(&mut rx).await {
                Outbound::Reply(frame) => match frame.payload {
                    Payload::Error { kind, .. } => {
                        assert_eq!(kind, Some(teumi_protocol::ErrorKind::Forbidden))
                    }
                    other => panic!("expected an error, got {other:?}"),
                },
                other => panic!("expected a reply, got {other:?}"),
            }
        }
    }

    /// AuthRemove is local-only: a trusted tunnel refuses it for every
    /// relayed role, and the env file is left as it was.
    #[tokio::test]
    async fn auth_remove_is_refused_over_a_tunnel_for_every_role() {
        let (state, dir) = test_state();
        let env = dir.path().join("env");
        std::fs::write(&env, "export GROQ_API_KEY=\"gsk_tunnel_fixture\"\n").unwrap();
        let id = SessionId::new_v4();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tunnel = ConnCtx::trusted_tunnel(tx, id);
        tunnel.authed = true;
        for role in [
            teumi_protocol::RelayRole::Owner,
            teumi_protocol::RelayRole::Approver,
            teumi_protocol::RelayRole::Viewer,
        ] {
            let mut frame = Frame::request(
                20,
                Payload::AuthRemove {
                    session_id: id,
                    provider: "groq".into(),
                },
            );
            frame.role = Some(role);
            handle_relayed_frame(&state, &mut tunnel, frame).await;
            match next_outbound(&mut rx).await {
                Outbound::Reply(frame) => match frame.payload {
                    Payload::Error { kind, .. } => assert_eq!(
                        kind,
                        Some(teumi_protocol::ErrorKind::Forbidden),
                        "{role:?} is refused"
                    ),
                    _ => panic!("{role:?}: expected a forbidden error"),
                },
                other => panic!("{role:?}: expected a reply, got {other:?}"),
            }
        }
        assert!(
            std::fs::read_to_string(&env)
                .unwrap()
                .contains("GROQ_API_KEY"),
            "a refused tunnel frame changes nothing"
        );
    }

    /// Serialises the tests that point HOME and TEUMI_CONFIG at a temp dir.
    static CREDENTIAL_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Local AuthRemove: the key line goes, the note carries no secret, and
    /// the refreshed `auth_providers` rows show "not configured". Unknown
    /// A server with no usable provider says so in the provider rows, with
    /// the one-line reason; a submit is refused with the same line; once a
    /// reload finds a provider the mark is gone.
    #[tokio::test]
    async fn a_server_with_no_provider_reports_its_setup_and_refuses_a_submit() {
        let (state, _dir) = test_state();
        let reason = teumi_core::auth::no_provider_reason("anthropic");
        assert_eq!(reason, "anthropic: no API key \u{2014} add one below");
        state
            .hub
            .set_provider_setup(Some(teumi_protocol::ProviderSetupWire {
                provider: "anthropic".into(),
                reason: reason.clone(),
                reusable: Vec::new(),
            }));
        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(1, Payload::AuthProvidersReq {}),
        )
        .await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::AuthProviders { rows, setup } => {
                    assert!(!rows.is_empty(), "the provider list is still sent");
                    let setup = setup.expect("the no-provider state is reported");
                    assert_eq!(setup.provider, "anthropic");
                    assert_eq!(setup.reason, reason);
                }
                other => panic!("expected auth_providers, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }

        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                2,
                Payload::Submit {
                    session_id: Some(SessionId::new_v4()),
                    task: "hello".into(),
                    attachments: Vec::new(),
                },
            ),
        )
        .await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { message, .. } => assert_eq!(message, reason),
                other => panic!("expected the reason as an error, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }

        state.hub.set_provider_setup(None);
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(3, Payload::AuthProvidersReq {}),
        )
        .await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::AuthProviders { setup, .. } => assert_eq!(setup, None),
                other => panic!("expected auth_providers, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    /// The accounts of a provider over the socket: a backup key, the order, and
    /// one signed out of. No answer holds a key or a token.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // serialises env mutation; single-threaded runtime
    async fn auth_account_adds_orders_and_removes() {
        use teumi_protocol::{AccountKind, AccountWire};
        let _guard = CREDENTIAL_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _dir) = test_state();
        let home = tempfile::tempdir().unwrap();
        let saved: Vec<_> = ["HOME", "TEUMI_CONFIG", "GROQ_API_KEY", "GROQ_2_API_KEY"]
            .map(|name| (name, std::env::var_os(name)))
            .into();
        std::env::set_var("HOME", home.path());
        std::env::set_var("TEUMI_CONFIG", home.path().join("config"));
        std::env::remove_var("GROQ_API_KEY");
        let sign_in = |user: &str| teumi_core::auth::oauth::chatgpt::ChatGptAuth {
            access_token: format!("tok_{user}_fixture"),
            refresh_token: Some(format!("r_{user}_fixture")),
            account_id: format!("acct_0123456789_{user}"),
        };
        let store = accounts::Store::open().unwrap();
        store.sign_in(&sign_in("one"), None).unwrap();
        store.add(&sign_in("two"), None).unwrap();

        let sign_ins = store.sign_ins();
        let (first, second) = (sign_ins[0].label.clone(), sign_ins[1].label.clone());
        let label = teumi_core::auth::mask_key;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut local = ConnCtx::new(tx);
        local.authed = true;
        let mut said = Vec::new();
        let mut last: Vec<AccountWire> = Vec::new();
        let sign_in_kind = AccountKind::SignIn;
        for (provider, change) in [
            (
                "groq",
                AccountChange::AddKey {
                    key: "gsk_first_fixture".into(),
                },
            ),
            (
                "groq",
                AccountChange::AddKey {
                    key: "gsk_second_fixture".into(),
                },
            ),
            (
                "groq",
                AccountChange::First {
                    kind: AccountKind::Key,
                    number: 2,
                    label: label("gsk_second_fixture"),
                },
            ),
            (
                "openai-compat",
                AccountChange::First {
                    kind: sign_in_kind,
                    number: 2,
                    label: second.clone(),
                },
            ),
            (
                "openai-compat",
                AccountChange::Remove {
                    kind: sign_in_kind,
                    number: 2,
                    label: first.clone(),
                },
            ),
            (
                "openai-compat",
                AccountChange::Remove {
                    kind: sign_in_kind,
                    number: 7,
                    label: first.clone(),
                },
            ),
            (
                "openai-compat",
                // What a window shows that missed the change of order.
                AccountChange::Remove {
                    kind: sign_in_kind,
                    number: 1,
                    label: first.clone(),
                },
            ),
            ("groq", AccountChange::AddSignIn),
        ] {
            let payload = Payload::AuthAccount {
                session_id: SessionId::new_v4(),
                provider: provider.into(),
                change,
            };
            assert!(!format!("{payload:?}").contains("fixture"));
            handle_frame(&state, &mut local, true, Frame::request(1, payload)).await;
            while let Ok(out) = rx.try_recv() {
                let Outbound::Reply(frame) = out else {
                    panic!("expected a reply")
                };
                let text = serde_json::to_string(&frame).unwrap();
                assert!(!text.contains("_fixture"), "{text}");
                match frame.payload {
                    Payload::Note { text } => said.push(text),
                    Payload::Error { message, .. } => said.push(format!("error: {message}")),
                    Payload::AuthProviders { rows, .. } => {
                        last = rows.into_iter().flat_map(|row| row.accounts).collect();
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        let keys = accounts::keys_now("GROQ_API_KEY");
        let old_place = home.path().join(".teumi/auth/openai.json").exists();
        for (name, value) in saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }

        assert_eq!(keys, ["gsk_second_fixture", "gsk_first_fixture"]);
        assert!(!old_place, "the first sign-in went, the second stayed");
        let states: Vec<(AccountKind, u32, &str)> = last
            .iter()
            .map(|a| (a.kind, a.number, a.state.as_str()))
            .collect();
        let expected = [
            (AccountKind::SignIn, 1, "in use"),
            (AccountKind::Key, 1, "in use"),
            (AccountKind::Key, 2, "ready"),
        ];
        assert_eq!(states, expected, "{last:?}");
        assert_eq!(
            said[..3],
            [
                "Groq: key 1 of 1 saved",
                "Groq: key 2 of 2 saved",
                "Groq: key 2 goes first"
            ]
        );
        assert!(
            said[3].ends_with("goes first") && said[4].contains("signed out of"),
            "{said:?}"
        );
        assert!(
            said[5].contains("there is no ChatGPT sign-in 7"),
            "{said:?}"
        );
        assert!(said[6].contains("look at the list again"), "{said:?}");
        assert!(
            said[7].starts_with("error: ") && said[7].contains("one sign-in only"),
            "{said:?}"
        );
    }

    /// providers get a NotFound error.
    /// AuthReuse copies a sign-in another tool holds (here a Codex CLI file
    /// in a fake home) into Teumi's own store; the note names the tool and
    /// never the token. A provider with nothing to reuse is refused.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // serialises env mutation; single-threaded runtime
    async fn auth_reuse_imports_another_tool_s_sign_in() {
        let _guard = CREDENTIAL_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _dir) = test_state();
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let token = "tok_reuse_fixture_0123456789";
        std::fs::write(
            codex.join("auth.json"),
            format!(
                r#"{{"tokens":{{"access_token":"{token}","refresh_token":"r_fixture","account_id":"acct_fixture"}}}}"#
            ),
        )
        .unwrap();
        let saved_home = std::env::var_os("HOME");
        let saved_config = std::env::var_os("TEUMI_CONFIG");
        std::env::set_var("HOME", home.path());
        std::env::set_var("TEUMI_CONFIG", &config);

        let reusable = reusable_signins();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut local = ConnCtx::new(tx);
        local.authed = true;
        handle_frame(
            &state,
            &mut local,
            true,
            Frame::request(
                1,
                Payload::AuthReuse {
                    session_id: SessionId::new_v4(),
                    provider: "chatgpt".into(),
                },
            ),
        )
        .await;
        let note = next_outbound(&mut rx).await;
        handle_frame(
            &state,
            &mut local,
            true,
            Frame::request(
                2,
                Payload::AuthReuse {
                    session_id: SessionId::new_v4(),
                    provider: "groq".into(),
                },
            ),
        )
        .await;
        let _rows = next_outbound(&mut rx).await;
        let refused = next_outbound(&mut rx).await;
        let stored = home
            .path()
            .join(".teumi")
            .join("auth")
            .join("openai.json")
            .exists();

        match saved_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match saved_config {
            Some(v) => std::env::set_var("TEUMI_CONFIG", v),
            None => std::env::remove_var("TEUMI_CONFIG"),
        }

        // (A Mac's keychain may add a Claude Code entry; the Codex file is
        // what this test placed.)
        assert!(
            reusable.contains(&teumi_protocol::ReusableSigninWire {
                provider: "chatgpt".into(),
                source: "Codex CLI".into(),
            }),
            "{reusable:?}"
        );
        match note {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Note { text } => {
                    assert!(
                        text.contains("reusing the sign-in from Codex CLI"),
                        "{text}"
                    );
                    assert!(!text.contains(token), "the token leaked: {text}");
                }
                other => panic!("expected a note, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }
        assert!(stored, "the sign-in is in Teumi's own store");
        match refused {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { kind, .. } => {
                    assert_eq!(kind, Some(teumi_protocol::ErrorKind::NotFound))
                }
                other => panic!("expected an error, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // serialises env mutation; single-threaded runtime
    async fn auth_remove_local_updates_the_rows() {
        let _guard = CREDENTIAL_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _dir) = test_state();
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let env = config.join("env");
        let fixture = "gsk_local_fixture_value";
        std::fs::write(
            &env,
            format!("export GROQ_API_KEY=\"{fixture}\"\nexport ZAI_API_KEY=\"zai_keep\"\n"),
        )
        .unwrap();
        let saved_home = std::env::var_os("HOME");
        let saved_config = std::env::var_os("TEUMI_CONFIG");
        let saved_key = std::env::var_os("GROQ_API_KEY");
        std::env::set_var("HOME", home.path());
        std::env::set_var("TEUMI_CONFIG", &config);
        std::env::set_var("GROQ_API_KEY", fixture);

        let id = SessionId::new_v4();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut local = ConnCtx::new(tx);
        local.authed = true;
        let groq_row = |frame: &Frame| match &frame.payload {
            Payload::AuthProviders { rows, .. } => rows
                .iter()
                .find(|r| r.id == "groq")
                .map(|r| r.status.clone()),
            _ => None,
        };
        let frame = Frame::request(
            30,
            Payload::AuthRemove {
                session_id: id,
                provider: "groq".into(),
            },
        );
        handle_frame(&state, &mut local, true, frame).await;
        let note = match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => frame,
            other => panic!("expected the note reply, got {other:?}"),
        };
        assert_eq!(note.id, Some(30), "the note answers the request");
        let text = match &note.payload {
            Payload::Note { text } => text.clone(),
            Payload::Error { message, .. } => panic!("expected a note, got error: {message}"),
            _ => panic!("expected a note"),
        };
        assert!(text.contains("API key removed"), "note names the removal");
        assert!(!text.contains(fixture), "note carries no key");
        let rows = match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => frame,
            other => panic!("expected the rows, got {other:?}"),
        };
        assert_eq!(
            groq_row(&rows).as_deref(),
            Some("not configured"),
            "the groq row returns to not configured"
        );
        let after = std::fs::read_to_string(&env).unwrap();
        assert!(!after.contains("GROQ_API_KEY"), "groq line removed");
        assert!(after.contains("zai_keep"), "other provider line kept");

        let bad = Frame::request(
            31,
            Payload::AuthRemove {
                session_id: id,
                provider: "no-such-provider".into(),
            },
        );
        handle_frame(&state, &mut local, true, bad).await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { kind, .. } => {
                    assert_eq!(kind, Some(teumi_protocol::ErrorKind::NotFound))
                }
                _ => panic!("expected an error for an unknown provider"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }

        let restore = |name: &str, value: Option<std::ffi::OsString>| match value {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        };
        restore("HOME", saved_home);
        restore("TEUMI_CONFIG", saved_config);
        restore("GROQ_API_KEY", saved_key);
    }

    /// A template whose yolo is only the default.
    fn defaulted_yolo() -> teumi_core::ApprovalPolicy {
        teumi_core::ApprovalPolicy {
            mode_defaulted: true,
            ..allow_all()
        }
    }

    fn mode_in(state: &ServerState, id: SessionId) -> Option<teumi_protocol::ApprovalModeWire> {
        state.hub.handle(&id).unwrap().live_state().approval_mode
    }

    /// Every request a tunnel's owner may send either stops defaulted yolo
    /// (`acts_in`) or is on this list of requests that start no work with a
    /// guest's text. A new payload fails here until it is put on one side.
    #[test]
    fn every_guest_request_is_known_to_act_or_not() {
        let (own, other) = (SessionId::new_v4(), SessionId::new_v4());
        let (ctx, _rx) = authed_ctx();
        let idle: Vec<&str> = relay_rows(own, other)
            .into_iter()
            .filter(|(_, payload, allowed)| allowed[1] && acts_in(&ctx, payload).is_none())
            .map(|(label, ..)| label)
            .collect();
        assert_eq!(
            idle,
            [
                "hello",
                "ping",
                "detach",
                "attach own",
                "approve",
                "approve for good",
                "interrupt own",
                "kill_agent own",
                "stop_job own",
                "get_job_output own",
                "dequeue own",
                "compact own",
                "cancel_wake own",
                "set_config",
                "explain_rule own",
                // Held on the new session, in its own arm.
                "fork own",
                "agent_log_req own",
                "export_session own",
                "update_session own",
                "get_task_status own",
                "auth_providers_req",
                "set_secret, taken away",
                "router_defaults_req",
                "models_req",
                "personas_req",
                "rewind_points_req",
                "move_session",
                "rewind",
                // Side questions and recaps run no tools.
                "btw",
                "recap",
                "diff_req",
                "work_req",
                "work_file_req",
                "page_req",
                "drop_output",
                "forget_fact",
                // A model writes the rule, without tools.
                "rules_req",
                "rule_draft_req",
                "rule_save",
                "rule_remove",
                "feedback",
                "send_feedback",
                "pause",
                "skills_req",
            ]
        );
    }

    /// Remote control: a share link and a portal owner both stop defaulted
    /// yolo when they act, a viewer's refused request does not, and the local
    /// client that opened the session is not a guest.
    #[tokio::test]
    async fn a_tunnel_that_acts_stops_defaulted_yolo() {
        use teumi_protocol::{ApprovalModeWire::*, RelayRole};
        let steer = |session_id| Payload::Steer {
            session_id,
            text: "also".into(),
        };
        for (trusted, role, want) in [
            (false, None, Ask),
            (true, Some(RelayRole::Owner), Ask),
            (true, Some(RelayRole::Viewer), ApproveAll),
        ] {
            let (state, _dir) = test_state_with(vec![], defaulted_yolo());
            let id = state.store.create_session("s").await.unwrap().id;
            let (mut local, _local_rx) = authed_ctx();
            handle_frame(&state, &mut local, true, Frame::request(1, attach_to(id))).await;
            handle_frame(&state, &mut local, true, Frame::request(2, steer(id))).await;
            assert_eq!(mode_in(&state, id), Some(ApproveAll), "the local client");

            let (tx, _rx) = mpsc::unbounded_channel();
            let mut tunnel = if trusted {
                ConnCtx::trusted_tunnel(tx, id)
            } else {
                ConnCtx::scoped(tx, id)
            };
            let mut attach = Frame::request(3, attach_to(id));
            attach.role = role;
            handle_relayed_frame(&state, &mut tunnel, attach).await;
            assert_eq!(mode_in(&state, id), Some(ApproveAll), "only watching");
            let mut frame = Frame::request(4, steer(id));
            frame.role = role;
            handle_relayed_frame(&state, &mut tunnel, frame).await;
            assert_eq!(mode_in(&state, id), Some(want), "{role:?}");
            // Kept with the session, so a restarted server asks there too.
            let saved = (want == Ask).then_some(teumi_core::ApprovalMode::Ask);
            assert_eq!(state.store.saved_approval_mode(id), saved);
            state.hub.remove(&id);
            assert_eq!(
                ensure_session_for(&state, id).live_state().approval_mode,
                Some(want),
                "reopened"
            );
        }
    }

    struct Desk;
    #[async_trait::async_trait]
    impl teumi_core::screen::ScreenServer for Desk {
        fn name(&self) -> &str {
            "desk"
        }
        async fn start(&self) -> Result<(), String> {
            Ok(())
        }
        async fn taken_over(&self) -> bool {
            false
        }
        async fn stop(&self) {}
    }
    #[async_trait::async_trait]
    impl teumi_core::Tool for Desk {
        fn spec(&self) -> teumi_core::ToolSpec {
            teumi_core::ToolSpec {
                name: "mcp__desk__act".into(),
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }
        fn screen(&self) -> Option<Arc<dyn teumi_core::screen::ScreenServer>> {
            Some(Arc::new(Desk))
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &teumi_core::ToolCtx,
        ) -> teumi_core::Result<teumi_core::ToolOutcome> {
            Ok(teumi_core::ToolOutcome::ok(""))
        }
    }

    /// The yes to the screen is given where the screen is: a phone, a share
    /// link or the portal can say no, and can set no rule instead.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_guest_cannot_give_the_screen_away() {
        let (state, _dir) = test_state_with(vec![Arc::new(Desk)], defaulted_yolo());
        let id = state.store.create_session("s").await.unwrap().id;
        let (mut ctx, mut rx) = authed_ctx();
        // As the one at the machine, then as a paired device.
        handle_frame(&state, &mut ctx, true, Frame::request(1, attach_to(id))).await;
        let handle = state.hub.handle(&id).unwrap();
        let ask = |handle: &Arc<crate::hub::SessionHandle>| {
            let handle = Arc::clone(handle);
            tokio::task::spawn(async move {
                let call = teumi_core::ToolCall {
                    id: "c".into(),
                    name: teumi_core::screen::ASK.into(),
                    arguments: serde_json::json!({"with": "desk"}),
                };
                handle.approve_gate(&call, None)
            })
        };
        let pending = || async {
            loop {
                if let Some(asked) = handle.live_state().pending_approval {
                    return asked.request_id;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let approve = |request_id, decision| Payload::Approve {
            request_id,
            decision,
        };
        let asked = ask(&handle);
        let request = pending().await;
        while rx.try_recv().is_ok() {}
        let yes = Frame::request(2, approve(request.clone(), Decision::AllowOnce));
        handle_frame(&state, &mut ctx, false, yes).await;
        let Outbound::Reply(frame) = next_outbound(&mut rx).await else {
            panic!("expected a reply");
        };
        assert!(
            matches!(&frame.payload, Payload::Error { message, .. }
                if message.contains("only someone at that computer")),
            "{frame:?}"
        );
        assert!(!asked.is_finished());
        let no = Frame::request(3, approve(request, Decision::Deny));
        handle_frame(&state, &mut ctx, false, no).await;
        assert!(!asked.await.unwrap(), "a no counts from anywhere");

        // At the machine `allow all` covers this one question.
        for _ in 0..2 {
            let asked = ask(&handle);
            let request = pending().await;
            let yes = Frame::request(4, approve(request, Decision::AllowAll));
            handle_frame(&state, &mut ctx, true, yes).await;
            assert!(asked.await.unwrap());
        }

        let rule = |spec: &str| Payload::SetConfig {
            patch: ConfigPatch {
                rules: Some(vec![teumi_protocol::RuleWire {
                    effect: "allow".into(),
                    spec: spec.into(),
                }]),
                ..ConfigPatch::default()
            },
        };
        let named = Payload::SetConfig {
            patch: ConfigPatch {
                allow: Some(vec!["mcp__desk__act".into()]),
                ..ConfigPatch::default()
            },
        };
        let rules = || handle.live_state().rules.len();
        handle_frame(&state, &mut ctx, false, Frame::request(5, named)).await;
        let lifts = Frame::request(6, rule("mcp__desk__act"));
        handle_frame(&state, &mut ctx, false, lifts.clone()).await;
        assert!(handle.live_state().allow.is_empty());
        assert_eq!(rules(), 0);
        handle_frame(&state, &mut ctx, true, lifts.clone()).await;
        assert_eq!(rules(), 1);
        // One that is there already may come along with others.
        handle_frame(&state, &mut ctx, false, lifts).await;
        handle_frame(&state, &mut ctx, false, Frame::request(7, rule("read"))).await;
        assert_eq!(handle.live_state().rules[0].spec, "read");
    }

    fn attach_to(session_id: SessionId) -> Payload {
        Payload::Attach {
            session_id,
            last_seq: 0,
        }
    }

    /// Sessions a remote client starts, forks or schedules ask; the same
    /// requests from this machine keep the default.
    #[tokio::test]
    async fn what_a_remote_client_creates_asks() {
        use teumi_protocol::ApprovalModeWire::*;
        for (trusted, want) in [(true, ApproveAll), (false, Ask)] {
            let (state, _dir) = test_state_with(vec![], defaulted_yolo());
            let source = state.store.create_session("s").await.unwrap().id;
            let task = teumi_core::SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            };
            state.store.append(source, &task).await.unwrap();
            let (mut ctx, _rx) = authed_ctx();
            for payload in [
                Payload::NewSession { title: None },
                Payload::Fork {
                    session_id: source,
                    turn: None,
                },
                Payload::AutomationAdd {
                    name: "a".into(),
                    prompt: "p".into(),
                    interval_minutes: 5,
                },
            ] {
                handle_frame(&state, &mut ctx, trusted, Frame::request(1, payload)).await;
            }
            let ids: Vec<SessionId> = state
                .store
                .list()
                .await
                .unwrap()
                .into_iter()
                .map(|meta| meta.id)
                .filter(|id| *id != source)
                .collect();
            assert_eq!(ids.len(), 2, "the new session and the fork");
            for id in ids {
                assert_eq!(mode_in(&state, id), Some(want), "local: {trusted}");
            }
            assert_eq!(crate::automations::load(&state)[0].added_here, trusted);
        }
    }

    /// `/mode ask` survives a reopened session and is copied to a fork, and
    /// `/mode yolo` clears it. A saved mode never loosens a stricter start.
    #[tokio::test]
    async fn a_chosen_mode_stays_with_the_session() {
        use teumi_protocol::ApprovalModeWire::*;
        let (state, _dir) = test_state_with(vec![], defaulted_yolo());
        let id = state.store.create_session("s").await.unwrap().id;
        let choose = |mode| ConfigPatch {
            approval_mode: Some(mode),
            ..ConfigPatch::default()
        };
        let reopen = || {
            state.hub.remove(&id);
            ensure_session_for(&state, id)
        };
        let handle = ensure_session_for(&state, id);
        for (chosen, reopened) in [(Ask, Ask), (Deny, Deny), (ApproveAll, ApproveAll)] {
            handle.apply_config(&choose(chosen)).unwrap();
            assert_eq!(reopen().live_state().approval_mode, Some(reopened));
        }
        handle.apply_config(&choose(Ask)).unwrap();
        let fork = state.store.fork_at(id, None).await.unwrap();
        assert_eq!(
            ensure_session_for(&state, fork).live_state().approval_mode,
            Some(Ask)
        );

        let deny = teumi_core::ApprovalPolicy {
            mode: teumi_core::ApprovalMode::Deny,
            ..Default::default()
        };
        let (state, _dir) = test_state_with(vec![], deny);
        let id = state.store.create_session("s").await.unwrap().id;
        state
            .store
            .save_approval_mode(id, teumi_core::ApprovalMode::Ask)
            .unwrap();
        assert_eq!(
            ensure_session_for(&state, id).live_state().approval_mode,
            Some(Deny)
        );
    }

    /// The run that is going on has the engine as it was; what it may do is
    /// what the user says now. Another session keeps its own mode.
    #[tokio::test]
    async fn a_new_mode_counts_in_the_run_that_is_going_on() {
        use teumi_core::ApprovalMode;
        let (state, _dir) = test_state_with(vec![], defaulted_yolo());
        let mut sessions = Vec::new();
        for title in ["one", "two"] {
            let id = state.store.create_session(title).await.unwrap().id;
            sessions.push(ensure_session_for(&state, id));
        }
        let running = sessions[0].engine_cell().clone();
        let says = |patch: ConfigPatch| {
            sessions[0].apply_config(&patch).unwrap();
            running.config.mode_and_phase()
        };
        let ask = ConfigPatch {
            approval_mode: Some(teumi_protocol::ApprovalModeWire::Ask),
            ..ConfigPatch::default()
        };
        assert_eq!(says(ask), (ApprovalMode::Ask, Phase::Build));
        let plan = ConfigPatch {
            phase: Some(Phase::Plan),
            ..ConfigPatch::default()
        };
        assert_eq!(says(plan), (ApprovalMode::Ask, Phase::Plan));
        let other = sessions[1].engine_cell().config.mode_and_phase();
        assert_eq!(other, (ApprovalMode::ApproveAll, Phase::Build));
    }

    /// `/build` in place of an answer: the plan waits no more, and nothing
    /// starts but what was already sent.
    #[tokio::test]
    async fn leaving_the_plan_phase_drops_the_plan_that_waits() {
        let (state, _dir) = test_state();
        let (id, handle) = session_with_pending_plan(&state).await;
        let (mut ctx, mut rx) = authed_ctx();
        subscribe_first(&state, &mut ctx, &mut rx, id).await;
        let patch = ConfigPatch {
            phase: Some(Phase::Build),
            ..ConfigPatch::default()
        };
        let build = Frame::request(2, Payload::SetConfig { patch });
        handle_frame(&state, &mut ctx, true, build).await;
        assert!(!handle.plan_pending() && !handle.is_busy());
        assert_eq!(state.store.saved_plan_state(id), Default::default());
        while let Ok(outbound) = rx.try_recv() {
            assert!(!matches!(outbound, Outbound::Reply(_)), "no error");
        }
    }

    /// The plan phase and a plan that waits are there again when a session is
    /// opened again; a yes ends them.
    #[tokio::test]
    async fn a_session_goes_on_planning_until_a_yes() {
        let (state, _dir) = test_state();
        let (id, handle) = session_with_pending_plan(&state).await;
        drop(handle);
        let reopen = || {
            state.hub.remove(&id);
            ensure_session_for(&state, id)
        };
        let is = |live: teumi_protocol::LiveState| (live.phase, live.plan_pending);
        let handle = reopen();
        let waits = (Some(Phase::Plan), true);
        assert_eq!(is(handle.live_state()), waits);
        let build = ConfigPatch {
            phase: Some(Phase::Build),
            ..ConfigPatch::default()
        };
        handle.apply_config(&build).unwrap();
        handle.decide_plan(PlanDecision::Approve).unwrap();
        let builds = (Some(Phase::Build), false);
        assert_eq!(is(reopen().live_state()), builds);
    }

    /// On a trusted tunnel the relayed role decides: a viewer may ping but
    /// not configure, an approver may not run a shell, the owner passes the
    /// gate and reaches the session (NotFound: the session does not exist).
    #[tokio::test]
    async fn trusted_tunnel_applies_the_relayed_role() {
        let (state, _dir) = test_state();
        let id = SessionId::new_v4();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tunnel = ConnCtx::trusted_tunnel(tx, id);
        tunnel.authed = true;

        let mut ping = Frame::request(10, Payload::Ping {});
        ping.role = Some(teumi_protocol::RelayRole::Viewer);
        handle_relayed_frame(&state, &mut tunnel, ping).await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => assert!(matches!(frame.payload, Payload::Pong {})),
            other => panic!("expected a reply, got {other:?}"),
        }

        let kind_of = |outbound: Outbound| match outbound {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { kind, .. } => kind,
                _ => None,
            },
            _ => None,
        };
        for role in [
            teumi_protocol::RelayRole::Approver,
            teumi_protocol::RelayRole::Viewer,
        ] {
            let mut shell = Frame::request(
                11,
                Payload::Shell {
                    session_id: id,
                    command: "ls".into(),
                    private: false,
                },
            );
            shell.role = Some(role);
            handle_relayed_frame(&state, &mut tunnel, shell).await;
            assert_eq!(
                kind_of(next_outbound(&mut rx).await),
                Some(teumi_protocol::ErrorKind::Forbidden),
                "{role:?} shell"
            );
        }
        let mut owner_shell = Frame::request(
            12,
            Payload::Shell {
                session_id: id,
                command: "ls".into(),
                private: false,
            },
        );
        owner_shell.role = Some(teumi_protocol::RelayRole::Owner);
        handle_relayed_frame(&state, &mut tunnel, owner_shell).await;
        assert_eq!(
            kind_of(next_outbound(&mut rx).await),
            Some(teumi_protocol::ErrorKind::NotFound),
            "owner shell passes the gate"
        );
        // A relayed frame with no role on a trusted tunnel is refused.
        handle_relayed_frame(&state, &mut tunnel, Frame::request(13, Payload::Ping {})).await;
        assert_eq!(
            kind_of(next_outbound(&mut rx).await),
            Some(teumi_protocol::ErrorKind::Forbidden)
        );
    }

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

    /// H5a: a `Wake` with bad arguments or a blank prompt is refused with an
    /// error and arms nothing; a good one arms, and `CancelWake` clears it.
    #[tokio::test]
    async fn wake_frames_validate_arguments_then_arm_and_cancel() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("wake").await.unwrap().id;
        state
            .store
            .append(
                id,
                &teumi_core::SessionEvent::Task {
                    text: "earlier".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        let (mut ctx, mut rx) = authed_ctx();
        let bad = [
            (Some(5), Some(5), "x"),
            (None, None, "x"),
            (None, Some(4), "x"),
            (Some(0), None, "x"),
            (Some(5), None, "   "),
        ];
        for (after, every, prompt) in bad {
            handle_frame(
                &state,
                &mut ctx,
                true,
                Frame::request(
                    1,
                    Payload::Wake {
                        session_id: id,
                        after_minutes: after,
                        every_minutes: every,
                        prompt: prompt.into(),
                    },
                ),
            )
            .await;
            assert!(!error_message(next_outbound(&mut rx).await).is_empty());
        }
        assert!(state
            .hub
            .handle(&id)
            .is_none_or(|handle| handle.live_state().wake.is_none()));

        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                2,
                Payload::Wake {
                    session_id: id,
                    after_minutes: Some(30),
                    every_minutes: None,
                    prompt: "check later".into(),
                },
            ),
        )
        .await;
        let handle = state.hub.handle(&id).expect("armed session is live");
        assert_eq!(
            handle.live_state().wake.map(|wake| wake.prompt),
            Some("check later".to_string())
        );

        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(3, Payload::CancelWake { session_id: id }),
        )
        .await;
        assert!(handle.live_state().wake.is_none());
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(4, Payload::CancelWake { session_id: id }),
        )
        .await;
        assert!(error_message(next_outbound(&mut rx).await).contains("no wake"));
    }

    /// H9b: `Compact` on a busy session is refused with a conflict error; the
    /// active run keeps the transcript.
    #[tokio::test]
    async fn compact_on_a_busy_session_errors() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("busy").await.unwrap().id;
        state.hub.ensure_session(id, None);
        state.hub.start_run(id, parked_run(id)).unwrap();

        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                1,
                Payload::Compact {
                    session_id: id,
                    focus: None,
                },
            ),
        )
        .await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { message, .. } => {
                    assert!(message.contains("compact when idle"), "{message}");
                }
                other => panic!("expected an error, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }
        state.hub.handle(&id).unwrap().interrupt();
    }

    /// PARITY item 5: `Shell` is refused for a missing session, an empty
    /// command, a busy session, and (until the engine entry exists) an idle
    /// one. A share-link connection cannot send it at all.
    #[tokio::test]
    async fn shell_passthrough_refusal_paths() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("shell").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        subscribe_first(&state, &mut ctx, &mut rx, id).await;

        let run = |command: &str| Payload::Shell {
            session_id: id,
            command: command.into(),
            private: false,
        };
        handle_frame(&state, &mut ctx, true, Frame::request(1, run("   "))).await;
        assert!(error_message(next_outbound(&mut rx).await).contains("usage: !"));

        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                2,
                Payload::Shell {
                    session_id: SessionId::new_v4(),
                    command: "ls".into(),
                    private: false,
                },
            ),
        )
        .await;
        assert!(error_message(next_outbound(&mut rx).await).contains("no such session"));

        // Idle and no bash tool registered: the run starts and refuses the
        // command with a reason, ending with TurnDone (no Notify).
        handle_frame(&state, &mut ctx, true, Frame::request(3, run("ls"))).await;
        let types = collect_live_types_until(&mut rx, "turn_done").await;
        assert!(types.contains(&"note".to_string()), "{types:?}");
        assert!(!types.contains(&"notify".to_string()), "{types:?}");
        assert!(!state.hub.handle(&id).unwrap().is_busy());

        state.hub.start_run(id, parked_run(id)).unwrap();
        handle_frame(&state, &mut ctx, true, Frame::request(4, run("ls"))).await;
        // Skip any attach snapshot still queued on this subscription.
        let busy = loop {
            match next_outbound(&mut rx).await {
                Outbound::Reply(frame) if matches!(frame.payload, Payload::Error { .. }) => {
                    break error_message(Outbound::Reply(frame));
                }
                _ => {}
            }
        };
        assert!(busy.contains("run is active"), "{busy}");
        state.hub.handle(&id).unwrap().interrupt();

        // A share link is scoped to its session and may not run commands.
        let (tx, mut link_rx) = mpsc::unbounded_channel();
        let mut link = ConnCtx::scoped(tx, id);
        handle_frame(&state, &mut link, false, Frame::request(5, run("ls"))).await;
        match next_outbound(&mut link_rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { kind, .. } => {
                    assert_eq!(kind, Some(teumi_protocol::ErrorKind::Forbidden))
                }
                other => panic!("expected an error, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    /// H3d: a sub-agent steer or stop that cannot land is refused to the
    /// requester: an unknown agent, or an empty steer.
    #[tokio::test]
    async fn steer_and_kill_agent_refuse_unknown_agents_and_empty_steers() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("agents").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        let requests = [
            Payload::KillAgent {
                session_id: id,
                agent: "nobody".into(),
            },
            Payload::SteerAgent {
                session_id: id,
                agent: "nobody".into(),
                text: "x".into(),
            },
            Payload::SteerAgent {
                session_id: id,
                agent: "nobody".into(),
                text: "   ".into(),
            },
        ];
        let expected = [
            "no live sub-agent",
            "no live sub-agent",
            "steer text is empty",
        ];
        for (n, payload) in requests.into_iter().enumerate() {
            handle_frame(
                &state,
                &mut ctx,
                true,
                Frame::request(n as u64 + 1, payload),
            )
            .await;
            match next_outbound(&mut rx).await {
                Outbound::Reply(frame) => match frame.payload {
                    Payload::Error { message, .. } => {
                        assert!(message.contains(expected[n]), "{message}");
                    }
                    other => panic!("expected an error, got {other:?}"),
                },
                other => panic!("expected a reply, got {other:?}"),
            }
        }
    }

    /// H9b: `Compact` on an idle session replies with a correlated Note, then
    /// publishes the refreshed gauge; LiveState carries it from then on.
    #[tokio::test]
    async fn compact_on_an_idle_session_replies_with_a_note_and_publishes_context() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("idle").await.unwrap().id;
        let handle = state.hub.ensure_session(id, None);
        let mut live = handle.subscribe();

        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                2,
                Payload::Compact {
                    session_id: id,
                    focus: None,
                },
            ),
        )
        .await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Note { text } => {
                    assert!(text.contains("nothing to compact"), "{text}");
                }
                other => panic!("expected a note, got {other:?}"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }

        let frame = tokio::time::timeout(Duration::from_secs(2), live.recv())
            .await
            .expect("a live frame")
            .expect("channel open");
        let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
        assert_eq!(json["type"], "context_changed");
        assert!(json["used"].as_u64().unwrap() > 0, "system prompt counts");
        let context = handle.live_state().context.expect("gauge in live state");
        assert_eq!(context.used, json["used"].as_u64().unwrap());
        assert_eq!(context.window, json["window"].as_u64().unwrap());
    }

    /// LG-b: deleting a session removes its share key, its live tunnel and
    /// its task record, not just the transcript and the live handle.
    #[tokio::test]
    async fn delete_session_forgets_its_rc_key_tunnel_and_task_record() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("doomed").await.unwrap().id;
        state.hub.ensure_session(id, None);
        state.rc_keys.lock().unwrap().insert(id, "key".into());
        let tunnel = tokio::spawn(std::future::pending::<()>());
        state
            .rc_tunnels
            .lock()
            .unwrap()
            .insert(id, tunnel.abort_handle());
        state.tasks.insert(TaskRecord {
            session_id: id,
            worktree: std::env::temp_dir(),
            branch: "task-branch".into(),
            base: "main".into(),
            title: "doomed".into(),
        });

        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(1, Payload::DeleteSession { session_id: id }),
        )
        .await;
        let reply = next_outbound(&mut rx).await;
        assert!(
            matches!(reply, Outbound::Reply(ref f) if matches!(f.payload, Payload::Note { .. })),
            "delete succeeds: {reply:?}"
        );

        assert!(state.rc_keys.lock().unwrap().get(&id).is_none());
        assert!(state.rc_tunnels.lock().unwrap().get(&id).is_none());
        assert!(
            tunnel.await.unwrap_err().is_cancelled(),
            "the live tunnel task is aborted"
        );
        assert!(state.tasks.get(&id).is_none());
        assert!(state.hub.handle(&id).is_none());
        assert!(state
            .store
            .list()
            .await
            .unwrap()
            .iter()
            .all(|meta| meta.id != id));
    }

    /// LG-b: a running session is refused, and nothing is removed.
    /// After a restart the hub has no handle for a task session; the one
    /// re-created on attach/submit must run in the task's worktree, not in
    /// the served repo.
    #[tokio::test]
    async fn a_recreated_task_session_runs_in_its_worktree() {
        let (state, _dir) = test_state();
        let worktree = tempfile::tempdir().unwrap();
        let task = state.store.create_session("task").await.unwrap().id;
        let plain = state.store.create_session("plain").await.unwrap().id;
        state.tasks.insert(TaskRecord {
            session_id: task,
            worktree: worktree.path().to_path_buf(),
            branch: "task-branch".into(),
            base: "main".into(),
            title: "task".into(),
        });
        assert!(state.hub.handle(&task).is_none(), "no live handle yet");
        let handle = ensure_session_for(&state, task);
        assert_eq!(handle.working_dir(), worktree.path());
        let handle = ensure_session_for(&state, plain);
        assert_ne!(
            handle.working_dir(),
            worktree.path(),
            "a non-task session keeps the engine's own working dir"
        );
    }

    #[tokio::test]
    async fn delete_session_refuses_a_running_session_and_keeps_its_state() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("busy").await.unwrap().id;
        state.hub.ensure_session(id, None);
        state.hub.start_run(id, parked_run(id)).unwrap();
        state.rc_keys.lock().unwrap().insert(id, "key".into());

        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(1, Payload::DeleteSession { session_id: id }),
        )
        .await;
        let reply = next_outbound(&mut rx).await;
        assert!(
            matches!(reply, Outbound::Reply(ref f) if matches!(f.payload, Payload::Error { .. })),
            "a running session is refused: {reply:?}"
        );
        assert!(state.hub.handle(&id).is_some());
        assert!(state.rc_keys.lock().unwrap().get(&id).is_some());
        assert!(state
            .store
            .list()
            .await
            .unwrap()
            .iter()
            .any(|meta| meta.id == id));
        state.hub.handle(&id).unwrap().interrupt();
    }

    /// LG-d: the snapshot's watermark is the last seq published before it,
    /// and the pump forwards only frames strictly after it.
    #[tokio::test]
    async fn attach_snapshot_watermark_is_the_seq_the_pump_starts_after() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("attach").await.unwrap().id;
        let handle = state.hub.ensure_session(id, None);
        for n in 0..3 {
            handle.publish(Payload::Note {
                text: format!("n{n}"),
            });
        }

        let (mut ctx, mut rx) = authed_ctx();
        attach(&state, &mut ctx, Some(9), id).await;
        let snapshot = match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => *frame,
            other => panic!("expected the snapshot first, got {other:?}"),
        };
        let last_seq = match snapshot.payload {
            Payload::Snapshot { last_seq, .. } => last_seq,
            other => panic!("expected a snapshot, got {other:?}"),
        };
        assert_eq!(last_seq, 3);
        assert_eq!(snapshot.seq, 3);

        handle.publish(Payload::Note {
            text: "live".into(),
        });
        match next_outbound(&mut rx).await {
            Outbound::Live(live) => assert_eq!(live.seq, 4, "first live frame after the watermark"),
            other => panic!("expected a live frame, got {other:?}"),
        }
    }

    /// ExplainRule is answered by a correlated Note whose text is the
    /// explain lines against the session's current rules, ending in result.
    #[tokio::test]
    async fn explain_rule_answers_a_correlated_note_with_the_verdict() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("rules").await.unwrap().id;
        let handle = state.hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                rules: Some(vec![teumi_protocol::RuleWire {
                    effect: "deny".into(),
                    spec: "bash(rm -rf*)".into(),
                }]),
                ..ConfigPatch::default()
            })
            .unwrap();

        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                7,
                Payload::ExplainRule {
                    session_id: id,
                    tool: "bash".into(),
                    args: serde_json::json!({"command": "rm -rf x"}),
                },
            ),
        )
        .await;
        match next_outbound(&mut rx).await {
            Outbound::Reply(frame) => {
                assert_eq!(frame.id, Some(7), "correlated to the request");
                match frame.payload {
                    Payload::Note { text } => assert_eq!(
                        text.lines().collect::<Vec<_>>(),
                        vec!["deny bash(rm -rf*): matched", "result: deny"]
                    ),
                    other => panic!("expected a note, got {other:?}"),
                }
            }
            other => panic!("expected a reply, got {other:?}"),
        }

        // An unknown session is NotFound, not a note.
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                8,
                Payload::ExplainRule {
                    session_id: uuid::Uuid::new_v4(),
                    tool: "bash".into(),
                    args: serde_json::Value::Null,
                },
            ),
        )
        .await;
        assert!(matches!(
            next_outbound(&mut rx).await,
            Outbound::Reply(ref f) if matches!(f.payload, Payload::Error { .. })
        ));
    }

    /// A run that finishes successfully when the test sends on `done`.
    fn finishing_run(id: SessionId, done: tokio::sync::oneshot::Receiver<()>) -> RunFuture {
        Box::pin(async move {
            let _ = done.await;
            Ok(RunSummary {
                session_id: id,
                answer: "planned".into(),
                turns: 1,
                tool_calls: 0,
                usage: Default::default(),
                models_used: vec![],
                stop_label: "end_turn",
                goal: None,
            })
        })
    }

    fn error_message(outbound: Outbound) -> String {
        match outbound {
            Outbound::Reply(frame) => match frame.payload {
                Payload::Error { message, .. } => message,
                _ => panic!("expected an error reply"),
            },
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    /// A session in plan phase whose plan run finished with one recorded
    /// plan item, so a decision is pending.
    async fn session_with_pending_plan(
        state: &Arc<ServerState>,
    ) -> (SessionId, Arc<crate::hub::SessionHandle>) {
        let id = state.store.create_session("plan").await.unwrap().id;
        let handle = state.hub.ensure_session(id, None);
        handle
            .apply_config(&ConfigPatch {
                phase: Some(Phase::Plan),
                ..ConfigPatch::default()
            })
            .unwrap();
        let (done, gate) = tokio::sync::oneshot::channel();
        state.hub.start_run(id, finishing_run(id, gate)).unwrap();
        handle.on_persisted(&teumi_core::SessionEvent::Plan {
            items: vec![teumi_core::PlanItem {
                text: "add the parser".into(),
                done_criteria: "parser tests pass".into(),
                status: "pending".into(),
            }],
        });
        done.send(()).unwrap();
        for _ in 0..200 {
            if handle.plan_pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(handle.plan_pending(), "the plan run proposed its plan");
        (id, handle)
    }

    /// Read live frames until a run's terminal frame, proving the decision
    /// started a run that ended (2s budget).
    async fn await_terminal_frame(rx: &mut tokio::sync::broadcast::Receiver<LiveFrame>) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = rx.recv().await.expect("live frame");
                let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
                if matches!(
                    json["type"].as_str(),
                    Some("turn_done" | "turn_failed" | "turn_aborted")
                ) {
                    return;
                }
            }
        })
        .await
        .expect("the decision started a run that ended");
    }

    #[test]
    fn plan_decision_task_text_and_note_rules() {
        assert_eq!(
            plan_decision_task(PlanDecision::Approve, None).unwrap(),
            "Execute the approved plan."
        );
        assert_eq!(
            plan_decision_task(PlanDecision::Approve, Some("keep it small".into())).unwrap(),
            "Execute the approved plan.\nkeep it small"
        );
        assert_eq!(
            plan_decision_task(PlanDecision::Approve, Some("  ".into())).unwrap(),
            "Execute the approved plan."
        );
        assert_eq!(
            plan_decision_task(PlanDecision::Revise, Some("split step two".into())).unwrap(),
            "split step two"
        );
        assert_eq!(
            plan_decision_task(PlanDecision::Revise, None).unwrap_err(),
            "revising a plan needs a note"
        );
    }

    #[tokio::test]
    async fn decide_plan_with_nothing_pending_errors() {
        let (state, _dir) = test_state();
        let id = state.store.create_session("idle").await.unwrap().id;
        state.hub.ensure_session(id, None);
        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                1,
                Payload::DecidePlan {
                    session_id: id,
                    decision: PlanDecision::Approve,
                    note: None,
                },
            ),
        )
        .await;
        assert_eq!(error_message(next_outbound(&mut rx).await), NO_PLAN_PENDING);
        assert_eq!(
            state.hub.handle(&id).unwrap().engine_cell().config.phase,
            Phase::Build
        );
    }

    #[tokio::test]
    async fn revise_without_a_note_is_refused_and_keeps_the_plan_pending() {
        let (state, _dir) = test_state();
        let (id, handle) = session_with_pending_plan(&state).await;
        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                2,
                Payload::DecidePlan {
                    session_id: id,
                    decision: PlanDecision::Revise,
                    note: Some("   ".into()),
                },
            ),
        )
        .await;
        assert!(error_message(next_outbound(&mut rx).await).contains("needs a note"));
        assert!(handle.plan_pending());
        assert_eq!(handle.engine_cell().config.phase, Phase::Plan);
    }

    /// Approve flips the phase to build (ConfigChanged before PlanDecided),
    /// clears the pending plan, and starts a run whose task is the approved
    /// plan line followed by the note.
    #[tokio::test]
    async fn approve_flips_to_build_clears_pending_and_runs_the_plan() {
        let (state, _dir) = test_state();
        let (id, handle) = session_with_pending_plan(&state).await;
        let mut live = handle.subscribe();
        let (mut ctx, mut rx) = authed_ctx();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                3,
                Payload::DecidePlan {
                    session_id: id,
                    decision: PlanDecision::Approve,
                    note: Some("keep it small".into()),
                },
            ),
        )
        .await;
        assert!(rx.try_recv().is_err(), "approve replies with no error");
        assert_eq!(handle.engine_cell().config.phase, Phase::Build);
        assert!(!handle.plan_pending());
        assert!(!handle.live_state().plan_pending);

        let mut kinds = Vec::new();
        while let Ok(frame) = live.try_recv() {
            let json: serde_json::Value = serde_json::from_str(&frame.json).unwrap();
            kinds.push(json["type"].as_str().unwrap_or_default().to_string());
        }
        let changed = kinds.iter().position(|k| k == "config_changed");
        let decided = kinds.iter().position(|k| k == "plan_decided");
        assert!(changed.is_some() && decided.is_some(), "{kinds:?}");
        assert!(changed < decided, "ConfigChanged precedes PlanDecided");
        // The run may already have ended before the drain above.
        if !kinds.iter().any(|k| k.starts_with("turn_")) {
            await_terminal_frame(&mut live).await;
        }
    }

    /// Revise keeps the plan phase, clears the pending plan, and starts
    /// another plan run with the note as its task.
    #[tokio::test]
    async fn revise_keeps_the_plan_phase_and_replans_with_the_note() {
        let (state, _dir) = test_state();
        let (id, handle) = session_with_pending_plan(&state).await;
        let (mut ctx, mut rx) = authed_ctx();
        let mut live = handle.subscribe();
        handle_frame(
            &state,
            &mut ctx,
            true,
            Frame::request(
                4,
                Payload::DecidePlan {
                    session_id: id,
                    decision: PlanDecision::Revise,
                    note: Some("split step two".into()),
                },
            ),
        )
        .await;
        assert!(rx.try_recv().is_err(), "revise replies with no error");
        assert_eq!(handle.engine_cell().config.phase, Phase::Plan);
        assert!(!handle.plan_pending());
        await_terminal_frame(&mut live).await;
    }

    fn catalog_entry(
        name: &str,
        provider: &str,
        tier: teumi_router::Tier,
    ) -> teumi_router::ModelInfo {
        teumi_router::ModelInfo {
            name: name.into(),
            provider: provider.into(),
            context_window: 128_000,
            input_per_m: 0.0,
            output_per_m: 0.0,
            tier,
            max_output_tokens: None,
            input_cap: None,
            auto: true,
            until: None,
            priced: true,
        }
    }

    #[test]
    fn models_sort_available_first_then_provider_then_id() {
        use teumi_router::Tier::{Cheap, Strong};
        let catalog = [
            catalog_entry("zeta-strong", "beta", Strong),
            catalog_entry("gamma-x", "gamma", Cheap),
            catalog_entry("beta-cheap", "beta", Cheap),
            catalog_entry("alpha-cheap", "alpha", Cheap),
        ];
        let catalog: Vec<&teumi_router::ModelInfo> = catalog.iter().collect();
        let rows = models_for(&catalog, |p| p == "alpha" || p == "beta");
        let order: Vec<(&str, bool)> = rows.iter().map(|r| (r.id.as_str(), r.available)).collect();
        assert_eq!(
            order,
            vec![
                ("alpha-cheap", true),
                ("beta-cheap", true),
                ("zeta-strong", true),
                ("gamma-x", false),
            ]
        );
        // Label falls back to the id; tier and window come from the catalog.
        assert_eq!(rows[0].label, "alpha-cheap");
        assert_eq!(rows[0].provider, "alpha");
        assert_eq!(rows[0].context_window, Some(128_000));
        assert_eq!(rows[0].tier.as_deref(), Some("cheap"));
        assert_eq!(rows[2].tier.as_deref(), Some("strong"));
    }

    #[test]
    fn models_over_the_real_catalog_cover_every_name_once() {
        let catalog = teumi_router::all();
        let mut names: Vec<&str> = catalog.iter().map(|m| m.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let rows = models_for(&catalog, |_| false);
        assert!(rows.iter().all(|r| !r.available));
        let mut ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, names);
        // With every provider signed in, nothing sorts after an unavailable row.
        let all = models_for(&catalog, |_| true);
        assert!(all.iter().all(|r| r.available));
    }

    /// OpenAI's models come with a ChatGPT sign-in and with an API key.
    #[test]
    fn a_model_with_two_providers_shows_the_one_that_can_run_it() {
        let provider = |signed_in: &[&str]| {
            models_for(&teumi_router::all(), |p| signed_in.contains(&p))
                .into_iter()
                .find(|row| row.id == "gpt-6.2-sol")
                .map(|row| (row.provider, row.available))
                .unwrap()
        };
        assert_eq!(provider(&["openai-compat"]), ("openai-compat".into(), true));
        assert_eq!(provider(&["chatgpt"]), ("chatgpt".into(), true));
        assert_eq!(
            provider(&["openai-compat", "chatgpt"]),
            ("chatgpt".into(), true),
            "the plan before the paid key"
        );
        assert_eq!(provider(&[]), ("chatgpt".into(), false));
    }
}
