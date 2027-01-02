//! Explore subagents (Phase 4): an RLM-style read-only child agent that
//! answers a question about the codebase under a hard token budget and
//! returns a brief — not raw tool dumps. Context stays small in the parent
//! (the brief); the child burns its own budget on the search.
//!
//! Safety/shape: the child runs ONLY read-only tools (read/glob/grep), on
//! the cheap tier (the parent selector's Search routing), with its own
//! session in the store and `explore` excluded from its registry (no
//! recursive spawning). Deltas/tool events are suppressed — the parent's
//! `● explore …` line is the only UI surface.

use crate::{
    ActionKind, Engine, EngineConfig, Error, ModelChoice, ModelSelector, Result, RunSummary,
    SelectRequest, SessionEvent, SessionId, SessionMeta, SessionStore, ToolRegistry,
};
use async_trait::async_trait;
use std::sync::Arc;

/// Live meter for one child run (H3a): what the child has spent so far,
/// read from the child's own session events. Turns are the highest
/// `TurnTrace.turn` the child wrote (the counter the finish path reports as
/// `turns`); tokens are the sum of the child's `Usage` events, which the
/// engine pairs one-to-one with every `add_usage` into the run total, so the
/// sum equals the finish path's `usage.total()` (input + output, saturating).
#[derive(Default)]
struct ChildMeter {
    state: std::sync::Mutex<MeterState>,
    /// The parent's price lookup, so the child's spend is priced per model
    /// (team mode caps spend across its children with it).
    price: Option<Arc<crate::PriceLookup>>,
}

#[derive(Default)]
struct MeterState {
    session: Option<SessionId>,
    turns: u32,
    /// Every usage event the child wrote, summed (its `total()` is the
    /// token meter the heartbeat reports).
    usage: crate::Usage,
    /// The child's priced spend in USD (0 with no price lookup).
    spend_usd: f64,
    /// Tokens per model the child's own turns used (delegated usage of its
    /// own children is left out).
    model_tokens: std::collections::BTreeMap<String, u64>,
    /// The stop label of the child's last finished run (its terminal
    /// `TurnTrace`): `max_turns` / `budget_exhausted` mean it hit a limit.
    stop_label: Option<String>,
    /// The limit status ask was logged ([`crate::engine::LIMIT_CHECK_IN_ASK`]).
    check_in_asked: bool,
    /// ... and the child answered it: it checked in.
    checked_in: bool,
    /// The tools running right now, oldest first: the call's id, when it has
    /// one, the tool and what it acts on.
    open_tools: Vec<OpenTool>,
    /// What each call of the child's latest message acts on, by call id.
    titles: std::collections::HashMap<String, String>,
}

/// A tool call of a child that has no result yet.
struct OpenTool {
    call_id: Option<String>,
    name: String,
    title: Option<String>,
}

/// What a child's row says between its tools, while it waits for the model.
const THINKING: &str = "thinking";

impl ChildMeter {
    fn snapshot(&self) -> (u32, u64) {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (s.turns, s.usage.total())
    }

    /// Notes that a tool of the child started or ended; what the child is
    /// doing now: the newest tool still running and what it acts on, or
    /// waiting for the model.
    fn doing(&self, tool: &str, call_id: Option<&str>, started: bool) -> (String, Option<String>) {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if started {
            let title = call_id.and_then(|id| s.titles.get(id)).cloned();
            s.open_tools.push(OpenTool {
                call_id: call_id.map(str::to_string),
                name: tool.to_string(),
                title,
            });
        } else {
            // Two calls of one tool run at once: the id says which ended.
            let ended = |open: &OpenTool| open.name == tool && open.call_id.as_deref() == call_id;
            let at = s.open_tools.iter().position(ended);
            if let Some(at) = at.or_else(|| s.open_tools.iter().position(|o| o.name == tool)) {
                s.open_tools.remove(at);
            }
        }
        match s.open_tools.last() {
            Some(open) => (open.name.clone(), open.title.clone()),
            None => (THINKING.to_string(), None),
        }
    }

    /// The child's own session id, once its run created one.
    fn session_id(&self) -> Option<SessionId> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).session
    }

    /// The child's own session id, once its run created one.
    fn session(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .map(|id| id.to_string())
    }

    /// The child's usage so far (a killed child reports what it spent).
    fn usage(&self) -> crate::Usage {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).usage
    }

    /// The model that took most of the child's tokens ("" before any turn).
    fn main_model(&self) -> String {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.model_tokens
            .iter()
            .max_by_key(|(_, tokens)| **tokens)
            .map(|(model, _)| model.clone())
            .unwrap_or_default()
    }

    /// The limit the child's run stopped at, if it stopped at one after the
    /// check-in was asked (only `limit_check_in` children ask). A status turn
    /// that failed still reports the limit, so unfinished work is never
    /// reported as done; the brief then falls back to the last answer.
    fn limit(&self) -> Option<ChildLimit> {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !s.check_in_asked && !s.checked_in {
            return None;
        }
        match s.stop_label.as_deref() {
            Some("max_turns") => Some(ChildLimit::Turns),
            Some("budget_exhausted") => Some(ChildLimit::Budget),
            _ => None,
        }
    }

    /// The child's priced spend so far.
    fn spend_usd(&self) -> f64 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .spend_usd
    }
}

/// Store adapter for one child run: delegates every call to the parent's
/// store and counts the child's own usage events as they are appended. Only
/// the session this adapter's engine creates is counted, so sibling
/// subagents and the parent's own events never leak into the meter.
struct MeteredStore {
    inner: Arc<dyn SessionStore>,
    meter: Arc<ChildMeter>,
    /// The session that started this child, when both work in one directory:
    /// a rewind of that session must know what the child's edits replaced.
    lead: Option<SessionId>,
    /// The session that started this child, wherever either works.
    owner: Option<SessionId>,
}

impl MeteredStore {
    async fn mirror_checkpoints(&self, id: SessionId, events: &[SessionEvent]) {
        let Some(lead) = self.lead.filter(|lead| *lead != id) else {
            return;
        };
        for event in events {
            // The lead's session is the one that goes on after a crash.
            if matches!(event, SessionEvent::CommandStarted { .. }) {
                if let Err(e) = self.inner.append(lead, event).await {
                    tracing::warn!(error = %e, "cannot record a child's command");
                }
            }
            let SessionEvent::Checkpoint {
                path,
                prior_content_b64,
                uncaptured,
                ..
            } = event
            else {
                continue;
            };
            let mirrored = async {
                let event = SessionEvent::Checkpoint {
                    path: path.clone(),
                    prior_content_b64: prior_content_b64.clone(),
                    event_index: self.inner.event_count(lead).await? + 1,
                    uncaptured: *uncaptured,
                };
                self.inner.append(lead, &event).await
            };
            // The child keeps its own checkpoint, so the edit may go on.
            if let Err(e) = mirrored.await {
                tracing::warn!(%path, error = %e, "cannot record a child's edit for /rewind");
            }
        }
    }

    fn observe(&self, id: SessionId, events: &[SessionEvent]) {
        let mut s = self.meter.state.lock().unwrap_or_else(|p| p.into_inner());
        if s.session != Some(id) {
            return;
        }
        for event in events {
            match event {
                SessionEvent::Usage { model, usage } => {
                    s.usage.input_tokens = s.usage.input_tokens.saturating_add(usage.input_tokens);
                    s.usage.output_tokens =
                        s.usage.output_tokens.saturating_add(usage.output_tokens);
                    s.usage.cached_input_tokens = s
                        .usage
                        .cached_input_tokens
                        .saturating_add(usage.cached_input_tokens);
                    // A nested delegate's usage is logged as
                    // `subagent (<tool>: <model>)`: price it at that model.
                    let priced = delegated_model(model).unwrap_or(model);
                    if let Some(lookup) = self.meter.price.as_ref() {
                        if let Some(price) = lookup(priced) {
                            s.spend_usd += crate::usage_cost_usd(price, usage);
                        }
                    }
                    if !model.starts_with("subagent (") {
                        *s.model_tokens.entry(model.clone()).or_default() += usage.total();
                    }
                }
                SessionEvent::Message { message, .. } => match message.role {
                    crate::Role::User => {
                        s.check_in_asked = message
                            .content
                            .starts_with(crate::engine::LIMIT_CHECK_IN_ASK);
                    }
                    crate::Role::Assistant => {
                        s.checked_in |= s.check_in_asked;
                        // The calls start once their message is logged.
                        let title = |call: &crate::ToolCall| {
                            let title = teumi_types::tool_title(&call.name, &call.arguments)?;
                            Some((call.id.clone(), title))
                        };
                        s.titles = message.tool_calls.iter().filter_map(title).collect();
                    }
                    _ => {}
                },
                SessionEvent::TurnTrace {
                    turn,
                    failure_label,
                    ..
                } => {
                    s.turns = s.turns.max(*turn);
                    if let Some(label) = failure_label {
                        s.stop_label = Some(label.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// Books the child's session.
    async fn opened(&self, meta: SessionMeta) -> Result<SessionMeta> {
        if let Some(owner) = self.owner {
            self.inner.set_agent_of(meta.id, owner).await?;
        }
        // The first one is the child's own. The sessions of its children come
        // through here too, since they use this store.
        let mut s = self.meter.state.lock().unwrap_or_else(|p| p.into_inner());
        s.session.get_or_insert(meta.id);
        drop(s);
        Ok(meta)
    }
}

#[async_trait]
impl SessionStore for MeteredStore {
    async fn create_session(&self, title: &str) -> Result<SessionMeta> {
        let meta = self.inner.create_session(title).await?;
        self.opened(meta).await
    }

    async fn create_session_as(&self, id: SessionId, title: &str) -> Result<SessionMeta> {
        let meta = self.inner.create_session_as(id, title).await?;
        self.opened(meta).await
    }

    async fn append(&self, id: SessionId, event: &SessionEvent) -> Result<()> {
        self.inner.append(id, event).await?;
        self.mirror_checkpoints(id, std::slice::from_ref(event))
            .await;
        self.observe(id, std::slice::from_ref(event));
        Ok(())
    }

    async fn update_meta(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> Result<SessionMeta> {
        self.inner.update_meta(id, title, pinned).await
    }

    async fn set_agent_of(&self, id: SessionId, lead: SessionId) -> Result<()> {
        self.inner.set_agent_of(id, lead).await
    }

    /// The runs in here are the sub-agent's.
    async fn take_over(&self, _id: SessionId) -> Result<()> {
        Ok(())
    }

    async fn append_batch(&self, id: SessionId, events: &[SessionEvent]) -> Result<()> {
        self.inner.append_batch(id, events).await?;
        self.mirror_checkpoints(id, events).await;
        self.observe(id, events);
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Vec<SessionEvent>> {
        self.inner.load(id).await
    }

    async fn list(&self) -> Result<Vec<SessionMeta>> {
        self.inner.list().await
    }

    async fn delete(&self, id: SessionId) -> Result<bool> {
        self.inner.delete(id).await
    }

    async fn fork(&self, from: SessionId) -> Result<SessionId> {
        self.inner.fork(from).await
    }

    async fn fork_at(&self, from: SessionId, turn: Option<u32>) -> Result<SessionId> {
        self.inner.fork_at(from, turn).await
    }

    async fn load_snapshot_locked(
        &self,
        id: SessionId,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, Vec<SessionEvent>)> {
        self.inner.load_snapshot_locked(id).await
    }

    async fn event_count(&self, id: SessionId) -> Result<u64> {
        self.inner.event_count(id).await
    }
}

/// Read-only tools the child may use. `explore` is deliberately absent.
pub const EXPLORE_TOOLS: [&str; 3] = ["read", "glob", "grep"];

/// A read-only selector that forces the cheap tier: it asks the parent
/// selector what Search would route to, then pins that choice. Budget and
/// overflow nuances are acceptable to lose here — explore is best-effort.
#[derive(Clone, Debug)]
pub struct ExploreSelector {
    choice: ModelChoice,
}

impl ExploreSelector {
    pub fn from_parent(parent: &Engine, task: &str) -> Self {
        let choice = parent.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Search,
            context_tokens: 1_000,
            budget_remaining_usd: None,
        });
        Self { choice }
    }
}

impl ModelSelector for ExploreSelector {
    fn select(&self, _req: &SelectRequest) -> ModelChoice {
        ModelChoice {
            model: self.choice.model.clone(),
            provider: self.choice.provider.clone(),
            reason: format!(
                "explore: pinned cheap tier (parent: {})",
                self.choice.reason
            ),
            confident: true,
            context_window: self.choice.context_window,
        }
    }
}

/// A selector that pins one (model, provider) pair on top of another
/// selector (persona-forced routing, Phase 5c A2).
#[derive(Clone)]
pub struct ForcedSelector {
    inner: Arc<dyn ModelSelector>,
    model: String,
    provider: String,
    /// Reason-string label: `persona`, `pin` or `role` (audit trail).
    label: &'static str,
}

impl std::fmt::Debug for ForcedSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForcedSelector")
            .field("model", &self.model)
            .field("label", &self.label)
            .finish()
    }
}

impl ForcedSelector {
    /// A persona's forced model (the default label). Pins routing.
    pub fn new(
        inner: Arc<dyn ModelSelector>,
        model: impl Into<String>,
        provider: impl Into<String>,
    ) -> Self {
        Self::labeled(inner, model, provider, "persona")
    }

    /// An explicit pin (`--provider`): pins routing like a persona does.
    pub fn pin(
        inner: Arc<dyn ModelSelector>,
        model: impl Into<String>,
        provider: impl Into<String>,
    ) -> Self {
        Self::labeled(inner, model, provider, "pin")
    }

    /// A pin with its own label, which leads the reason and is what the
    /// user reads (`pinned by --model`, `set in config`, `pair lead`).
    pub fn pin_labeled(
        inner: Arc<dyn ModelSelector>,
        model: impl Into<String>,
        provider: impl Into<String>,
        label: &'static str,
    ) -> Self {
        Self::labeled(inner, model, provider, label)
    }

    /// A configured [`crate::ModelRoles`] model forced onto a child. Does
    /// not pin: the reason string says `role`.
    pub fn role(
        inner: Arc<dyn ModelSelector>,
        model: impl Into<String>,
        provider: impl Into<String>,
    ) -> Self {
        Self::labeled(inner, model, provider, "role")
    }

    fn labeled(
        inner: Arc<dyn ModelSelector>,
        model: impl Into<String>,
        provider: impl Into<String>,
        label: &'static str,
    ) -> Self {
        Self {
            inner,
            model: model.into(),
            provider: provider.into(),
            label,
        }
    }
}

impl ModelSelector for ForcedSelector {
    fn select(&self, req: &SelectRequest) -> ModelChoice {
        let mut choice = self.inner.select(req);
        choice.model = self.model.clone();
        choice.provider = self.provider.clone();
        // A forced model's window is not the inner choice's window.
        if self.label != "persona" {
            choice.context_window = None;
        }
        choice.reason = format!(
            "{}: forced model {} — {}",
            self.label, self.model, choice.reason
        );
        choice.confident = true;
        choice
    }

    fn pinned(&self) -> bool {
        self.label != "role"
    }

    fn fixed(&self) -> Option<(String, String)> {
        Some((self.model.clone(), self.provider.clone()))
    }
}

#[derive(Clone, Debug)]
pub struct ExploreReport {
    pub brief: String,
    pub usage: crate::Usage,
    pub turns: u32,
    /// H3d: a user stopped the child with `kill_agent`. `brief` then says so,
    /// and `usage` / `turns` are what it spent before the stop (the parent
    /// still charges them).
    pub killed: bool,
    /// Priced spend of the child in USD (0 without a price lookup). Team
    /// mode sums it against the spend cap.
    pub spend_usd: f64,
    /// The model that took most of the child's tokens ("" when unknown).
    pub model: String,
    /// The child's own session, when it got that far (a persistent agent's
    /// next hand-off continues it).
    pub session: Option<SessionId>,
    /// The child stopped at its turn or token limit with its work unfinished
    /// (`None` when it ended on its own). `brief` is then its check-in
    /// status, and resuming `session` continues it.
    pub limit: Option<ChildLimit>,
}

/// Which allowance a delegated child used up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildLimit {
    /// Its `max_turns`.
    Turns,
    /// Its token budget (price-weighted, see
    /// [`crate::budget::cost_weighted_tokens`]).
    Budget,
}

impl ChildLimit {
    /// `turn limit` / `token budget`, for messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Turns => "turn limit",
            Self::Budget => "token budget",
        }
    }
}

/// The model inside a delegated usage label (`subagent (delegate:
/// deepseek-flash)` -> `deepseek-flash`); `None` for any other label.
pub fn delegated_model(label: &str) -> Option<&str> {
    // `review (claude-opus-5-5)`: the independent reviewer's own usage row.
    if let Some(model) = label
        .strip_prefix("review (")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let model = model.trim();
        return (!model.is_empty()).then_some(model);
    }
    let inner = label.strip_prefix("subagent (")?.strip_suffix(')')?;
    let (_, model) = inner.split_once(": ")?;
    let model = model.trim();
    (!model.is_empty()).then_some(model)
}

/// Sessions of persistent agents: (lead session, agent) -> (the agent's
/// session, lead messages already sent to it). Process-wide like the live
/// child registry; lead session ids are unique, so entries never collide.
type PersistentSessions = std::collections::BTreeMap<(SessionId, String), (SessionId, usize)>;

/// Entries kept before the map is cleared (a bound, not a cache policy:
/// a cleared entry only means the next hand-off starts fresh).
const MAX_PERSISTENT_SESSIONS: usize = 1_024;

fn persistent_sessions() -> std::sync::MutexGuard<'static, PersistentSessions> {
    static SESSIONS: std::sync::OnceLock<std::sync::Mutex<PersistentSessions>> =
        std::sync::OnceLock::new();
    SESSIONS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// A persistent agent's session under `lead`, with the number of the lead's
/// messages it has already seen.
pub fn persistent_session(lead: SessionId, agent: &str) -> Option<(SessionId, usize)> {
    persistent_sessions()
        .get(&(lead, agent.to_string()))
        .copied()
}

/// Records (or, with `child` = `None`, forgets) a persistent agent's
/// session under `lead`.
pub fn remember_persistent_session(
    lead: SessionId,
    agent: &str,
    child: Option<(SessionId, usize)>,
) {
    let mut map = persistent_sessions();
    let key = (lead, agent.to_string());
    match child {
        Some(entry) => {
            if map.len() >= MAX_PERSISTENT_SESSIONS && !map.contains_key(&key) {
                map.clear();
            }
            map.insert(key, entry);
        }
        None => {
            map.remove(&key);
        }
    }
}

/// Most characters of the lead's conversation a full-context hand-off
/// carries (about 60k tokens); the newest part is kept.
pub const MAX_HANDOFF_CHARS: usize = 240_000;
/// A tool result in a hand-off transcript is cut to this many characters.
const HANDOFF_RESULT_CHARS: usize = 2_000;
/// Tool-call arguments in a hand-off transcript are cut to this many.
const HANDOFF_ARGS_CHARS: usize = 300;

/// The lead's conversation in `session` as plain text, for a child whose
/// agent sets `full_context` (pair mode's partner): a cheap model does
/// better with the whole conversation than with a short brief. `seen`
/// messages the child already has are skipped (a persistent agent); when
/// compaction has since shortened the conversation, all of it is sent.
/// Returns the text and the conversation's message count, or `None` when
/// the session cannot be read or nothing new is there.
pub async fn handoff_transcript(
    engine: &Engine,
    session: crate::SessionId,
    max_chars: usize,
    seen: usize,
) -> Option<(String, usize)> {
    let events = engine.store.load(session).await.ok()?;
    let messages =
        crate::engine::reconstruct_transcript(&events, engine.config.compaction.tail_messages);
    let seen = if seen > messages.len() { 0 } else { seen };
    let text = render_handoff(&messages[seen..], max_chars)?;
    let text = if seen > 0 {
        text.replacen(
            "## The lead's conversation so far",
            "## The lead's conversation since your last task",
            1,
        )
    } else {
        text
    };
    Some((text, messages.len()))
}

/// Renders `messages` for a hand-off, keeping the newest within `max_chars`.
pub fn render_handoff(messages: &[crate::Message], max_chars: usize) -> Option<String> {
    let parts: Vec<String> = messages
        .iter()
        .map(render_handoff_message)
        .filter(|p| !p.trim().is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut kept: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut used = 0usize;
    for part in parts.iter().rev() {
        let len = part.chars().count();
        if used + len > max_chars {
            if kept.is_empty() {
                // One huge message: keep its end.
                let skip = len.saturating_sub(max_chars);
                kept.push_front(part.chars().skip(skip).collect());
            }
            break;
        }
        used += len + 2;
        kept.push_front(part.clone());
    }
    let omitted = parts.len() - kept.len();
    let body = Vec::from(kept).join("\n\n");
    let note = if omitted > 0 {
        format!("({omitted} earlier messages left out.)\n\n")
    } else {
        String::new()
    };
    Some(format!(
        "## The lead's conversation so far\n\
         The lead had this conversation before handing you the task below. \
         Use it for context; the task is yours.\n\n{note}{body}"
    ))
}

fn render_handoff_message(message: &crate::Message) -> String {
    let cut = |text: &str, max: usize| -> String {
        let mut out: String = text.chars().take(max).collect();
        if text.chars().count() > max {
            out.push_str(" [...]");
        }
        out
    };
    match message.role {
        crate::Role::User => format!("User: {}", message.content.trim()),
        crate::Role::Assistant => {
            let mut out = String::new();
            if !message.content.trim().is_empty() {
                out.push_str(&format!("Lead: {}", message.content.trim()));
            }
            for call in &message.tool_calls {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!(
                    "Lead called {} {}",
                    call.name,
                    cut(&call.arguments.to_string(), HANDOFF_ARGS_CHARS)
                ));
            }
            out
        }
        crate::Role::Tool => format!(
            "Result: {}",
            cut(message.content.trim(), HANDOFF_RESULT_CHARS)
        ),
    }
}

/// The `ToolOutcome::meta` a subagent tool returns so the parent charges
/// the child's spend at the child's own model, not the parent's.
pub fn spend_meta(report: &ExploreReport) -> serde_json::Value {
    serde_json::json!({
        "delegated_spend_usd": report.spend_usd,
        "delegated_model": report.model,
    })
}

/// What a child run spent, for a parent that has no [`ExploreReport`] to
/// read it from: a child whose run failed ([`failed_spend`]) or a background
/// child that settled later ([`crate::BackgroundDelegate::uncharged`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChildSpend {
    pub usage: crate::Usage,
    pub turns: u32,
    /// Priced spend in USD (0 without a price lookup).
    pub spend_usd: f64,
    /// The model that took most of the child's tokens ("" when unknown).
    pub model: String,
}

impl ChildSpend {
    /// The spend of a child that reported.
    pub fn of(report: &ExploreReport) -> Self {
        Self {
            usage: report.usage,
            turns: report.turns,
            spend_usd: report.spend_usd,
            model: report.model.clone(),
        }
    }

    /// The same `ToolOutcome::meta` [`spend_meta`] builds for a report.
    pub fn meta(&self) -> serde_json::Value {
        serde_json::json!({
            "delegated_spend_usd": self.spend_usd,
            "delegated_model": self.model,
        })
    }

    /// Add another child's spend (the model of the larger share stays).
    pub fn add(&mut self, other: &ChildSpend) {
        if other.usage.total() > self.usage.total() {
            self.model = other.model.clone();
        }
        self.usage.input_tokens = self
            .usage
            .input_tokens
            .saturating_add(other.usage.input_tokens);
        self.usage.output_tokens = self
            .usage
            .output_tokens
            .saturating_add(other.usage.output_tokens);
        self.usage.cached_input_tokens = self
            .usage
            .cached_input_tokens
            .saturating_add(other.usage.cached_input_tokens);
        self.turns = self.turns.saturating_add(other.turns);
        self.spend_usd += other.spend_usd;
    }
}

/// A child run that failed after it had already used tokens. It reads as
/// the error that stopped the run and carries what the run spent, so the
/// parent can still charge it (see [`failed_spend`]).
#[derive(Debug)]
struct ChildRunFailed {
    message: String,
    spend: ChildSpend,
}

impl std::fmt::Display for ChildRunFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChildRunFailed {}

/// What a failed child run had spent before it failed. `None` for an error
/// that is not a child run's, or a child that failed before its first
/// billed turn.
pub fn failed_spend(error: &Error) -> Option<ChildSpend> {
    match error {
        Error::Other(inner) => inner
            .downcast_ref::<ChildRunFailed>()
            .map(|failed| failed.spend.clone()),
        _ => None,
    }
}

/// Run one explore subagent (read-only, cheap tier, no persona).
pub async fn explore(
    owner: ChildOwner,
    parent: &Engine,
    task: &str,
    budget_tokens: u64,
) -> Result<ExploreReport> {
    // `explore` opts out of the `subagent` role (H7c): it stays on the router.
    let label = child_label("explore", None, task);
    delegate_owned_inner(
        owner,
        Some(&label),
        parent,
        task,
        None,
        Some(&EXPLORE_TOOLS.map(str::to_string)),
        budget_tokens,
        None,
        false,
    )
    .await
}

/// An independent reviewer run: a fresh child with `read`, `grep`, `glob` and
/// a guarded `bash`, on `persona` (its system prompt, model and turn cap),
/// and a token budget. It does not take the `subagent` model role: the
/// reviewer model is the persona's, or the parent's routing.
pub async fn review_child(
    owner: ChildOwner,
    parent: &Engine,
    prompt: &str,
    persona: &crate::PersonaSpec,
    budget_tokens: u64,
) -> Result<ExploreReport> {
    let tools = &crate::review::INDEPENDENT_REVIEWER_TOOLS;
    reader_child(
        owner,
        parent,
        "independent review",
        prompt,
        persona,
        tools,
        budget_tokens,
    )
    .await
}

/// A reader in a fresh context: a child on `persona` with `tools`, of which
/// `bash` is the guarded one. `about` is what its row says it does.
pub(crate) async fn reader_child(
    owner: ChildOwner,
    parent: &Engine,
    about: &str,
    prompt: &str,
    persona: &crate::PersonaSpec,
    tools: &[&str],
    budget_tokens: u64,
) -> Result<ExploreReport> {
    let label = child_label("reviewer", None, about);
    let tools: Vec<String> = tools.iter().map(|tool| tool.to_string()).collect();
    delegate_owned_inner(
        owner.review_only(),
        Some(&label),
        parent,
        prompt,
        Some(persona),
        Some(&tools),
        budget_tokens,
        None,
        false,
    )
    .await
}

/// Token and turn ceilings of a `/review`.
const TARGET_REVIEW_MAX_TOKENS: u64 = 400_000;
const TARGET_REVIEW_MAX_TURNS: u32 = 40;

/// `/review`: a reviewer in a fresh context on a change the user pointed at,
/// beside whatever `lead` does. It works in `dir`; without `runs_code` it has
/// no `bash`, so nothing of a change from elsewhere is ever run. The report's
/// brief is the reviewer's reply (see [`crate::review::parse_review`]).
pub async fn target_review(
    parent: &Engine,
    lead: SessionId,
    label: &str,
    prompt: &str,
    focus: crate::review::Focus,
    dir: &std::path::Path,
    runs_code: bool,
) -> Result<ExploreReport> {
    let mut persona = crate::PersonaSpec {
        system: Some(crate::review::target_reviewer_system(focus)),
        max_turns: Some(TARGET_REVIEW_MAX_TURNS),
        ..crate::PersonaSpec::default()
    };
    // The configured review model, or the session's own.
    if let Some(reviewer) = parent
        .config
        .reviewer
        .as_ref()
        .filter(|r| !r.model.is_empty())
    {
        let base = parent.selector.select(&SelectRequest {
            task: prompt.to_string(),
            action: ActionKind::Chat,
            context_tokens: crate::estimate_tokens(prompt),
            budget_remaining_usd: None,
        });
        if let Some((provider, model)) = parent.resolve_model_ref(&reviewer.model, &base.provider) {
            persona.model = Some(model);
            persona.provider = Some(provider);
        }
    }
    let tools: Vec<String> = crate::review::INDEPENDENT_REVIEWER_TOOLS
        .iter()
        .filter(|tool| runs_code || **tool != "bash")
        .map(|tool| tool.to_string())
        .collect();
    delegate_owned_inner(
        ChildOwner::for_session(Some(lead)).detached().review_only(),
        Some(label),
        parent,
        prompt,
        Some(&persona),
        Some(&tools),
        TARGET_REVIEW_MAX_TOKENS,
        Some(dir),
        false,
    )
    .await
}

/// `bash` for an independent reviewer: runs the inner tool only for commands
/// [`crate::review::reviewer_bash_allowed`] accepts.
struct ReviewerBash(Arc<dyn crate::Tool>);

#[async_trait]
impl crate::Tool for ReviewerBash {
    fn spec(&self) -> crate::ToolSpec {
        let mut spec = self.0.spec();
        spec.description = format!(
            "{} In this review only test, build and read-only commands run; \
             writes and redirects are refused.",
            spec.description
        );
        spec
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &crate::ToolCtx,
    ) -> Result<crate::ToolOutcome> {
        let command = args.get("command").and_then(|c| c.as_str()).unwrap_or("");
        match crate::review::reviewer_bash_allowed(command) {
            Ok(()) => self.0.execute(args, ctx).await,
            Err(reason) => Ok(crate::ToolOutcome::err(format!(
                "refused in review: {reason}"
            ))),
        }
    }
}

/// Characters of a task kept when it stands in for a missing description.
const LABEL_TASK_CHARS: usize = 40;

/// The label a sub-agent's row shows: `<agent> · <description>`. Without a
/// description the task's first line stands in, cut to a short phrase, so
/// two children of the same agent never read the same.
pub fn child_label(agent: &str, description: Option<&str>, task: &str) -> String {
    let agent = agent.trim();
    let agent = if agent.is_empty() { "delegate" } else { agent };
    let phrase = match description.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => one_line(d, LABEL_TASK_CHARS * 2),
        None => one_line(task, LABEL_TASK_CHARS),
    };
    if phrase.is_empty() {
        agent.to_string()
    } else {
        format!("{agent} · {phrase}")
    }
}

/// The first non-empty line of `text`, whitespace collapsed, cut at `max`
/// characters with an ellipsis.
fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let line: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        line
    } else {
        let cut: String = line.chars().take(max.saturating_sub(1)).collect();
        // Prefer a word boundary when one is not too far back.
        let cut = match cut.rfind(' ') {
            Some(at) if cut[..at].chars().count() * 2 >= max => cut[..at].to_string(),
            _ => cut,
        };
        format!("{}…", cut.trim_end())
    }
}

/// Run a delegated subagent (Phase 5c A2): isolated context, its own budget
/// and session, optionally shaped by a named persona (system prompt, forced
/// model, approval lists) and a tool filter. Without a persona it inherits
/// the parent's selector and full registry — the orchestrator pattern's
/// "subtask in an isolated context". `delegate` itself is always excluded
/// from the child registry: no recursive spawning. `working_dir` overrides
/// the parent's working dir (worktree isolation passes the worktree here —
/// without it the "isolated" child would mutate the main tree).
pub async fn delegate(
    parent: &Engine,
    task: &str,
    persona: Option<&crate::PersonaSpec>,
    tool_filter: Option<&[String]>,
    budget_tokens: u64,
    working_dir: Option<&std::path::Path>,
) -> Result<ExploreReport> {
    delegate_owned(
        ChildOwner::default(),
        parent,
        task,
        persona,
        tool_filter,
        budget_tokens,
        working_dir,
    )
    .await
}

/// Who a child belongs to (H3c, H3d). `session` is the session the child is
/// addressed under by [`steer_agent`] and [`kill_agent`]. `token` is the run
/// of that session that is live when the child is spawned: the child's asks
/// reach the parent approver only while that run lasts (`None` refuses every
/// ask). `background` marks a detached child, which pushes
/// `ToolActivity::BackgroundFinished` when it settles.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChildOwner {
    pub session: Option<SessionId>,
    pub token: Option<crate::RunToken>,
    pub background: bool,
    /// Continue this earlier child session instead of starting a new one
    /// (a persistent agent's next hand-off).
    pub resume: Option<SessionId>,
    /// An independent reviewer child: its `bash` runs only test, build and
    /// read-only commands ([`crate::review::reviewer_bash_allowed`]) and is
    /// pre-approved, so a review never prompts.
    pub review_only: bool,
    /// The user's workflow that started it (`/workflow`). Such a child works
    /// beside the session's runs: it may ask the user at any time, and ends
    /// with its workflow ([`stop_workflow`]).
    pub workflow: Option<uuid::Uuid>,
}

impl ChildOwner {
    /// A foreground child of `session`, approval-scoped to that session's
    /// live run (if any). Call it during the spawning tool call: a background
    /// child must capture the run before it is spawned.
    pub fn for_session(session: Option<SessionId>) -> Self {
        Self {
            session,
            token: session.and_then(|s| crate::run_scope().token(s)),
            background: false,
            resume: None,
            review_only: false,
            workflow: None,
        }
    }

    /// An agent of the workflow `run` in `session`.
    pub fn for_workflow(session: SessionId, run: uuid::Uuid) -> Self {
        Self {
            session: Some(session),
            workflow: Some(run),
            ..Self::default()
        }
    }

    /// The same child, continuing the child session `resume`.
    pub fn resuming(self, resume: Option<SessionId>) -> Self {
        Self { resume, ..self }
    }

    /// The same child as an independent reviewer (see
    /// [`ChildOwner::review_only`]).
    pub fn review_only(self) -> Self {
        Self {
            review_only: true,
            ..self
        }
    }

    /// The same child, detached (see [`ChildOwner::background`]).
    pub fn detached(self) -> Self {
        Self {
            background: true,
            ..self
        }
    }
}

/// Characters of a settled child's brief kept in `BackgroundFinished`.
const FINISHED_BRIEF_CHARS: usize = 200;

/// How a child's run ended: its own result, or a user kill (H3d).
enum Ended {
    Finished(Result<crate::RunSummary>),
    Killed,
}

/// Live children, keyed by swarm-row id (the child's `subagent_id`). The
/// registry is process-wide, like the run scope: the server clones one
/// template config into every session, so an engine-held map would be
/// shared, and a process-wide map keyed by session keeps lookups free of
/// engine locks. An entry lives exactly as long as its child run.
struct LiveChild {
    session: SessionId,
    /// Knows the child's own session, under which its children stand.
    meter: Arc<ChildMeter>,
    label: String,
    workflow: Option<uuid::Uuid>,
    /// Detached (see [`ChildOwner::background`]).
    background: bool,
    steer: Arc<crate::SteerInbox>,
    /// Taken by the first kill; sending it ends the child's run.
    kill: Option<tokio::sync::oneshot::Sender<()>>,
}

static LIVE_CHILDREN: std::sync::Mutex<std::collections::BTreeMap<String, LiveChild>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn live_children() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, LiveChild>>
{
    LIVE_CHILDREN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Removes its child from the registry when dropped, so every exit path
/// (normal end, error, kill, task abort) leaves no stale entry behind.
struct ChildGuard(String);

impl ChildGuard {
    fn register(
        id: String,
        label: String,
        session: SessionId,
        meter: Arc<ChildMeter>,
        owner: &ChildOwner,
        steer: Arc<crate::SteerInbox>,
        kill: tokio::sync::oneshot::Sender<()>,
    ) -> Self {
        live_children().insert(
            id.clone(),
            LiveChild {
                session,
                meter,
                label,
                workflow: owner.workflow,
                background: owner.background,
                steer,
                kill: Some(kill),
            },
        );
        Self(id)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        live_children().remove(&self.0);
    }
}

/// Whether `agent` is a live child of `session`, or a child of one: a client
/// lists them all, so the user can tell and stop them all.
fn in_family(
    children: &std::collections::BTreeMap<String, LiveChild>,
    session: SessionId,
    agent: &str,
) -> bool {
    let mut next = children.get(agent);
    // A session that somehow stands under itself ends the search too.
    for _ in 0..=children.len() {
        let Some(child) = next else {
            return false;
        };
        if child.session == session {
            return true;
        }
        next = children
            .values()
            .find(|parent| parent.meter.session_id() == Some(child.session));
    }
    false
}

fn no_live_agent(agent: &str) -> String {
    format!("no live sub-agent `{agent}` in this session")
}

/// H3d: queue a steer message into a live child's inbox. The child's run
/// loop drains it at its next safe boundary, so its next model turn carries
/// it. Errors when `agent` is not a live child of `session`, or of one of its
/// children.
pub fn steer_agent(
    session: SessionId,
    agent: &str,
    text: String,
) -> std::result::Result<(), String> {
    let children = live_children();
    let known = in_family(&children, session, agent);
    match children.get(agent).filter(|_| known) {
        Some(child) => {
            child.steer.push(text);
            Ok(())
        }
        None => Err(no_live_agent(agent)),
    }
}

/// H3d: stop one live child. Only that child's run ends (its parent run and
/// siblings continue); its tool call or `delegate_status` entry reports it as
/// stopped. A child that waits for an approval ends once that is answered, so
/// the caller withdraws what the returned label asked. Errors when `agent` is not a live child of `session`, or when a
/// stop is already under way.
pub fn kill_agent(session: SessionId, agent: &str) -> std::result::Result<String, String> {
    let mut children = live_children();
    let known = in_family(&children, session, agent);
    let child = children
        .get_mut(agent)
        .filter(|_| known)
        .ok_or_else(|| no_live_agent(agent))?;
    match child.kill.take() {
        Some(kill) => {
            // The receiver lives in the child's own task; a send only fails
            // when that task already ended, which the guard prevents.
            let _ = kill.send(());
            Ok(child.label.clone())
        }
        None => Err(format!("sub-agent `{agent}` is already being stopped")),
    }
}

/// Stop every live detached child in this process, for a process that is about
/// to end: a stopped child still reports what it spent.
pub fn stop_background() {
    for child in live_children().values_mut().filter(|c| c.background) {
        if let Some(kill) = child.kill.take() {
            let _ = kill.send(());
        }
    }
}

/// Stop every live agent of the workflow `run`; returns their labels (see
/// [`kill_agent`]).
pub fn stop_workflow(run: uuid::Uuid) -> Vec<String> {
    let mut children = live_children();
    children
        .values_mut()
        .filter(|child| child.workflow == Some(run))
        .map(|child| {
            if let Some(kill) = child.kill.take() {
                let _ = kill.send(());
            }
            child.label.clone()
        })
        .collect()
}

/// H3d: the ids of `session`'s live children (swarm-row ids).
pub fn live_agents(session: SessionId) -> Vec<String> {
    live_children()
        .iter()
        .filter(|(_, child)| child.session == session)
        .map(|(id, _)| id.clone())
        .collect()
}

/// H3c: [`delegate`] for a child that belongs to a known parent run. `owner`
/// carries the run whose asks it may make (see [`ChildOwner`]); with no run
/// every ask the child makes is refused. A detached owner reports the child
/// through `BackgroundFinished` when it settles.
pub async fn delegate_owned(
    owner: ChildOwner,
    parent: &Engine,
    task: &str,
    persona: Option<&crate::PersonaSpec>,
    tool_filter: Option<&[String]>,
    budget_tokens: u64,
    working_dir: Option<&std::path::Path>,
) -> Result<ExploreReport> {
    delegate_owned_inner(
        owner,
        None,
        parent,
        task,
        persona,
        tool_filter,
        budget_tokens,
        working_dir,
        true,
    )
    .await
}

/// [`delegate_owned`] with the row label the user sees (see
/// [`child_label`]). The `delegate` tool and team workers name their children
/// this way; `delegate_owned` keeps the generic `delegate` / `persona` label.
#[allow(clippy::too_many_arguments)]
pub async fn delegate_labeled(
    owner: ChildOwner,
    label: &str,
    parent: &Engine,
    task: &str,
    persona: Option<&crate::PersonaSpec>,
    tool_filter: Option<&[String]>,
    budget_tokens: u64,
    working_dir: Option<&std::path::Path>,
) -> Result<ExploreReport> {
    delegate_owned_inner(
        owner,
        Some(label),
        parent,
        task,
        persona,
        tool_filter,
        budget_tokens,
        working_dir,
        true,
    )
    .await
}

/// [`delegate_owned`] with the `subagent` model role switchable off
/// (`subagent_role = false` for `explore`, H7c).
#[allow(clippy::too_many_arguments)]
async fn delegate_owned_inner(
    owner: ChildOwner,
    label: Option<&str>,
    parent: &Engine,
    task: &str,
    persona: Option<&crate::PersonaSpec>,
    tool_filter: Option<&[String]>,
    budget_tokens: u64,
    working_dir: Option<&std::path::Path>,
    subagent_role: bool,
) -> Result<ExploreReport> {
    let subagent_id = uuid::Uuid::new_v4().to_string();
    let label = match label.map(str::trim).filter(|l| !l.is_empty()) {
        Some(label) => label.to_string(),
        None if persona.is_some() => "persona".to_string(),
        None => "delegate".to_string(),
    };
    let outcome: Result<ExploreReport> = async {
        if task.trim().is_empty() {
            return Err(Error::Config(
                "empty delegate task".into(),
                "pass a task".into(),
            ));
        }
        run_child(
            &owner,
            &subagent_id,
            &label,
            parent,
            task,
            persona,
            tool_filter,
            budget_tokens,
            working_dir,
            subagent_role,
        )
        .await
    }
    .await;
    if owner.background {
        report_settled(parent, &subagent_id, &label, &outcome);
    }
    outcome
}

/// A detached child is over: tell the user's clients how it went.
fn report_settled(parent: &Engine, id: &str, label: &str, outcome: &Result<ExploreReport>) {
    let Some(sink) = parent.config.on_tool_event.as_ref() else {
        return;
    };
    let (ok, brief) = match outcome {
        Ok(report) => (!report.killed, report.brief.clone()),
        Err(e) => (false, e.to_string()),
    };
    sink(crate::ToolActivity::BackgroundFinished {
        id: id.to_string(),
        label: label.to_string(),
        ok,
        brief: brief.chars().take(FINISHED_BRIEF_CHARS).collect(),
    });
}

/// The child run behind [`delegate_owned`] (its id and label already fixed).
#[allow(clippy::too_many_arguments)]
async fn run_child(
    owner: &ChildOwner,
    subagent_id: &str,
    label: &str,
    parent: &Engine,
    task: &str,
    persona: Option<&crate::PersonaSpec>,
    tool_filter: Option<&[String]>,
    budget_tokens: u64,
    working_dir: Option<&std::path::Path>,
    subagent_role: bool,
) -> Result<ExploreReport> {
    let subagent_id = subagent_id.to_string();
    let label = label.to_string();
    let mut registry = ToolRegistry::new();
    // Nesting is opt-in: the child keeps `delegate` only when its agent
    // lists `spawns` and its own children stay within the depth cap.
    let nests = may_nest(parent.config.subagent_depth, persona);
    registry.share_mcp(&parent.tools, tool_filter);
    for spec in parent.tools.specs() {
        // The parent's MCP tools come with the set, those of later too.
        if (spec.name == "delegate" && !nests) || parent.tools.is_mcp(&spec.name) {
            continue;
        }
        let allowed = match tool_filter {
            Some(filter) => {
                crate::other_agents::lists_tool(filter, &spec.name)
                    // It reads the description of a tool the prompt only
                    // names, as all of an MCP server's are.
                    || (spec.name == "tool_search" && filter.iter().any(|f| f.starts_with("mcp__")))
            }
            None => true,
        };
        if allowed {
            if let Some(tool) = parent.tools.get(&spec.name) {
                if owner.review_only && spec.name == "bash" {
                    registry.register(Arc::new(ReviewerBash(tool)));
                } else {
                    registry.register(tool);
                }
                // Carry the parent's essential/discoverable tiering: a
                // tool the parent stubs stays a stub in the child, so the
                // child's prompt prefix keeps the same small-schema shape
                // (tool_search remains available for the full schema).
                if parent.tools.is_on_demand(&spec.name) {
                    registry.mark_on_demand(&spec.name);
                }
            }
        }
    }

    // Precedence (H7c): a persona's forced model > the `subagent` role >
    // the parent's routing. The role is resolved like the escalation turn:
    // the parent's selector provider, the role's model id, and a warning
    // plus the parent's routing when it does not resolve.
    let selector: Arc<dyn ModelSelector> = match persona {
        Some(p) if p.model.is_some() => Arc::new(ForcedSelector::new(
            Arc::clone(&parent.selector),
            p.model.clone().unwrap_or_default(),
            p.provider.clone().unwrap_or_default(),
        )),
        _ => match parent
            .config
            .roles
            .subagent
            .as_deref()
            .filter(|_| subagent_role && !parent.selector.pinned())
        {
            Some(model) => {
                let base = parent.selector.select(&SelectRequest {
                    task: task.to_string(),
                    action: ActionKind::Chat,
                    context_tokens: crate::estimate_tokens(task),
                    budget_remaining_usd: None,
                });
                // The child carries the role's resolved provider and wire
                // model (a `provider::model` prefix is stripped), exactly as
                // a persona's forced provider is passed.
                match parent.role_choice(base, model, "subagent") {
                    Some(choice) => Arc::new(ForcedSelector::role(
                        Arc::clone(&parent.selector),
                        choice.model,
                        choice.provider,
                    )),
                    None => Arc::clone(&parent.selector),
                }
            }
            None => Arc::clone(&parent.selector),
        },
    };

    let row = ChildRow::begin(parent, owner, &subagent_id, &label, task);
    let parent_sink = row.sink.clone();
    let progress_sink = row.progress_sink();
    let mut config = child_config(
        &parent.config,
        persona,
        working_dir,
        budget_tokens,
        progress_sink,
    );
    // G8: a delegated child takes a seat on the run board; its claims end
    // with it (the guard drops on every exit path, a kill included).
    let seat = parent
        .config
        .intercom
        .as_ref()
        .filter(|i| {
            i.mode() != crate::board::IntercomMode::Off && subagent_role && !owner.review_only
        })
        .map(|intercom| {
            let board = intercom.board(owner.session, &parent.config.working_dir);
            let author = board.register_partner(&label);
            (
                Arc::clone(&intercom.hub),
                crate::board::Seat { board, author },
            )
        });
    let _seat_guard = seat.as_ref().map(|(_, seat)| seat.guard());
    if let Some((hub, seat)) = seat {
        config.intercom = Some(crate::board::IntercomCtx {
            hub,
            seat: Some(seat),
        });
    }
    // H3b/H3c: the child asks through the parent's approver, tagged with the
    // child's label, and only while the owning run is live. H3d: each ask is
    // bracketed by `WaitingApproval` / `Running` state events.
    config.approver = with_approval_state(
        match owner.workflow {
            Some(_) => user_approver(parent.config.approver.as_ref(), &label),
            None => child_approver(parent.config.approver.as_ref(), owner.token, &label),
        },
        parent_sink.clone(),
        subagent_id.clone(),
        label.clone(),
    );
    // A `delegate` child that runs out of turns or budget checks in with a
    // short status instead of stopping silently (explore and reviewers
    // just stop).
    config.limit_check_in = subagent_role && !owner.review_only;
    config.stuck_check = false;
    config.asked_in = parent.config.asked_in.or(owner.session);
    if owner.review_only {
        // Pre-approved: the guard on `bash` is the restriction, and a review
        // must not stop to ask the user.
        config.approvals.allow.push("bash".to_string());
    }
    // H3d: the child's own steer inbox (the parent's is never inherited).
    // `steer_agent` pushes into it; the run loop drains it between turns.
    let steer = Arc::new(crate::SteerInbox::new());
    config.steer = Some(Arc::clone(&steer));
    let lead = owner
        .session
        .filter(|_| config.working_dir == parent.config.working_dir);
    let lessons = parent.config.lessons.as_ref();
    config.lessons = lessons.map(|lessons| lessons.of_child(owner.session));
    if let Some(lessons) = lessons {
        let told = crate::lessons::for_child(lessons, &config.working_dir);
        config.role_prompt.push_str(&told);
    }
    // The agent's file may be written for another coding agent.
    let note = crate::other_agents::note(&config.role_prompt, &registry);
    config.role_prompt.push_str(&note);
    let child = Engine {
        selector,
        providers: parent.providers.clone(),
        tools: Arc::new(registry),
        store: Arc::new(MeteredStore {
            inner: Arc::clone(&parent.store),
            meter: Arc::clone(&row.meter),
            lead,
            owner: owner.session,
        }),
        config,
    };
    row.run(child, owner, steer, task).await
}

/// One child's row in the parent's swarm: its identity, the sink its events
/// go to and the meter of its spend.
struct ChildRow {
    id: String,
    label: String,
    sink: Option<Arc<crate::ToolActivitySink>>,
    meter: Arc<ChildMeter>,
    end: RowEnd,
}

/// Ends the row of a child that is cut off: when the user interrupts the run
/// that started it, the child's future is dropped and nothing after it runs.
/// Without this its row would say for good that it works.
struct RowEnd {
    id: String,
    label: String,
    sink: Option<Arc<crate::ToolActivitySink>>,
    meter: Arc<ChildMeter>,
    /// Its run began, so a drop is a stop and not a failed start.
    running: bool,
}

impl RowEnd {
    /// The row has its own end: nothing is left to report.
    fn settled(mut self) {
        self.sink = None;
    }
}

impl Drop for RowEnd {
    fn drop(&mut self) {
        let Some(sink) = self.sink.take() else {
            return;
        };
        if self.running {
            sink(crate::ToolActivity::SubagentState {
                id: self.id.clone(),
                label: self.label.clone(),
                state: crate::AgentState::Killed,
            });
        }
        let (turns, tokens) = self.meter.snapshot();
        sink(crate::ToolActivity::SubagentFinished {
            id: self.id.clone(),
            label: self.label.clone(),
            tokens,
            turns,
            is_error: true,
            session_id: self.meter.session(),
        });
    }
}

impl ChildRow {
    /// Announce the child (Phase 5h): start and finish events bracket its
    /// run, and its tool activity shows as tagged heartbeats in between.
    fn begin(parent: &Engine, owner: &ChildOwner, id: &str, label: &str, task: &str) -> Self {
        let sink = parent.config.on_tool_event.clone();
        if let Some(sink) = &sink {
            sink(crate::ToolActivity::SubagentStarted {
                id: id.to_string(),
                label: label.to_string(),
                agent: label_agent(label),
                parent_id: None,
                // The row shows the task itself, not the context ahead of it.
                task: Some(one_line(teumi_types::agent_task(task), TASK_PREVIEW_CHARS))
                    .filter(|t| !t.is_empty()),
            });
        }
        let meter = Arc::new(ChildMeter {
            price: parent.config.price_lookup.clone(),
            ..ChildMeter::default()
        });
        if let Some(earlier) = owner.resume {
            meter
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session = Some(earlier);
        }
        Self {
            end: RowEnd {
                id: id.to_string(),
                label: label.to_string(),
                sink: sink.clone(),
                meter: Arc::clone(&meter),
                running: false,
            },
            id: id.to_string(),
            label: label.to_string(),
            sink,
            meter,
        }
    }

    /// Where the child's own engine reports its tool activity.
    fn progress_sink(&self) -> Option<Arc<crate::ToolActivitySink>> {
        let parent = self.sink.clone()?;
        let (id, label, meter) = (self.id.clone(), self.label.clone(), Arc::clone(&self.meter));
        Some(Arc::new(move |activity: crate::ToolActivity| {
            parent(forward_child_activity(&id, &label, &meter, activity));
        }))
    }

    /// Run `child` on `task` until it ends or the user stops it (H3d: an
    /// owned child is addressable under its session until then; the kill
    /// sender lives in the registry entry, so the receiver only fires on a
    /// real kill, and an unowned child has no kill arm).
    async fn run(
        self,
        child: Engine,
        owner: &ChildOwner,
        steer: Arc<crate::SteerInbox>,
        task: &str,
    ) -> Result<ExploreReport> {
        let Self {
            id,
            label,
            sink,
            meter,
            mut end,
        } = self;
        end.running = true;
        let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();
        let guard = owner.session.map(|session| {
            let meter = Arc::clone(&meter);
            ChildGuard::register(
                id.clone(),
                label.clone(),
                session,
                meter,
                owner,
                steer,
                kill_tx,
            )
        });
        let ended = tokio::select! {
            result = async {
                match owner.resume {
                    Some(earlier) => child.run_task_resuming(earlier, task).await,
                    None => child.run_task(task).await,
                }
            } => Ended::Finished(result),
            _ = &mut kill_rx, if guard.is_some() => Ended::Killed,
        };
        end.settled();
        let run = match ended {
            Ended::Finished(run) => run,
            Ended::Killed => {
                // A stop: the child's spend so far still counts for the parent.
                let (turns, _) = meter.snapshot();
                let usage = meter.usage();
                if let Some(sink) = &sink {
                    sink(crate::ToolActivity::SubagentState {
                        id: id.clone(),
                        label: label.clone(),
                        state: crate::AgentState::Killed,
                    });
                    sink(crate::ToolActivity::SubagentFinished {
                        id: id.clone(),
                        label: label.clone(),
                        tokens: usage.total(),
                        turns,
                        is_error: true,
                        session_id: meter.session(),
                    });
                }
                drop(guard);
                return Ok(ExploreReport {
                    brief: format!("sub-agent {label} was stopped by the user"),
                    usage,
                    turns,
                    killed: true,
                    spend_usd: meter.spend_usd(),
                    model: meter.main_model(),
                    session: owner.resume.or_else(|| meter.session_id()),
                    limit: None,
                });
            }
        };
        if let Some(sink) = &sink {
            let (tokens, turns, is_error) = match &run {
                Ok(summary) => (summary.usage.total(), summary.turns, false),
                // A failed run still spent what its meter counted.
                Err(_) => {
                    let (turns, tokens) = meter.snapshot();
                    (tokens, turns, true)
                }
            };
            sink(crate::ToolActivity::SubagentFinished {
                id: id.clone(),
                label: label.clone(),
                tokens,
                turns,
                is_error,
                session_id: meter.session(),
            });
        }
        let RunSummary {
            session_id,
            answer,
            usage,
            turns,
            ..
        } = match run {
            Ok(summary) => summary,
            Err(error) => {
                // The turns billed before the failure are real spend: hand
                // them to the caller with the error. An error before any
                // billed turn passes through unchanged.
                let usage = meter.usage();
                if usage.total() == 0 {
                    return Err(error);
                }
                let (turns, _) = meter.snapshot();
                return Err(Error::Other(anyhow::Error::new(ChildRunFailed {
                    message: error.to_string(),
                    spend: ChildSpend {
                        usage,
                        turns,
                        spend_usd: meter.spend_usd(),
                        model: meter.main_model(),
                    },
                })));
            }
        };
        Ok(ExploreReport {
            brief: answer,
            usage,
            turns,
            killed: false,
            spend_usd: meter.spend_usd(),
            model: meter.main_model(),
            session: Some(session_id),
            limit: meter.limit(),
        })
    }
}

/// The row label of a `/subtask`; its approvals carry it too.
pub fn subtask_label(task: &str) -> String {
    child_label(teumi_types::SUBTASK_AGENT, None, task)
}

/// `/subtask`: a copy of the session's agent that knows the conversation so
/// far, on a task of its own, beside whatever the session does. `copy` is a
/// fork of `lead`'s log, which the run goes on from. The engine is the
/// session's own (prompt, tools, model), so the provider's cache serves the
/// shared conversation. It may ask the user at any time.
pub async fn subtask(
    parent: &Engine,
    lead: SessionId,
    copy: SessionId,
    label: &str,
    task: &str,
) -> Result<ExploreReport> {
    let owner = ChildOwner::for_session(Some(lead))
        .resuming(Some(copy))
        .detached();
    let id = uuid::Uuid::new_v4().to_string();
    let row = ChildRow::begin(parent, &owner, &id, label, task);
    let mut child = parent.clone();
    let steer = Arc::new(crate::SteerInbox::new());
    child.config.on_tool_event = row.progress_sink();
    // Its words are its own; only the brief comes back.
    child.config.on_delta = None;
    child.config.on_output = None;
    child.config.steer = Some(Arc::clone(&steer));
    child.config.jobs_outlive_run = false;
    child.config.intercom = None;
    let lessons = child.config.lessons.take();
    child.config.lessons = lessons.map(|lessons| lessons.of_child(Some(lead)));
    child.config.approver = with_approval_state(
        user_approver(parent.config.approver.as_ref(), label),
        row.sink.clone(),
        id.clone(),
        label.to_string(),
    );
    child.store = Arc::new(MeteredStore {
        inner: Arc::clone(&parent.store),
        meter: Arc::clone(&row.meter),
        lead: Some(lead),
        owner: Some(lead),
    });
    let told = format!(
        "{}You are a copy of the agent above. The original goes on with the conversation \
         in the same folder; you do only this, then report the result in a few lines:\n\n{task}",
        teumi_types::SUBTASK_TASK_PREFIX
    );
    let outcome = row.run(child, &owner, steer, &told).await;
    report_settled(parent, &id, label, &outcome);
    outcome
}

/// Room for the task preview on a `SubagentStarted` event.
const TASK_PREVIEW_CHARS: usize = 160;

/// The agent name at the front of a row label (`explore · Find callers` ->
/// `explore`).
fn label_agent(label: &str) -> Option<String> {
    let agent = label.split(" · ").next().unwrap_or("").trim();
    (!agent.is_empty()).then(|| agent.to_string())
}

/// What the parent sees of one event from a child's run. The child's own
/// tool starts and finishes become heartbeats on its row (naming the tool
/// that runs and what it acts on, or [`THINKING`] when none does), so they
/// never show as the
/// parent's tools. A subagent the child started
/// keeps its own events, tagged with this child as its parent.
fn forward_child_activity(
    id: &str,
    label: &str,
    meter: &ChildMeter,
    activity: crate::ToolActivity,
) -> crate::ToolActivity {
    let started = matches!(activity, crate::ToolActivity::Start { .. });
    match activity {
        crate::ToolActivity::Start { name, call_id, .. }
        | crate::ToolActivity::Done { name, call_id, .. } => {
            let (turns, tokens) = meter.snapshot();
            let (doing, title) = meter.doing(&name, call_id.as_deref(), started);
            crate::ToolActivity::SubagentProgress {
                id: id.to_string(),
                label: label.to_string(),
                turns,
                tokens,
                last_tool: Some(doing),
                last_title: title,
                session_id: meter.session(),
            }
        }
        crate::ToolActivity::SubagentStarted {
            id: child,
            label: child_label,
            agent,
            parent_id,
            task,
        } => crate::ToolActivity::SubagentStarted {
            id: child,
            label: child_label,
            agent,
            parent_id: parent_id.or_else(|| Some(id.to_string())),
            task,
        },
        other => other,
    }
}

/// H3d: wrap a child's approver so each ask is bracketed by a
/// `WaitingApproval` state (before) and `Running` (after) event through the
/// parent's sink. A child with no approver keeps `None`.
fn with_approval_state(
    inner: Option<Arc<crate::Approver>>,
    sink: Option<Arc<crate::ToolActivitySink>>,
    id: String,
    label: String,
) -> Option<Arc<crate::Approver>> {
    let inner = inner?;
    let Some(sink) = sink else {
        return Some(inner);
    };
    Some(Arc::new(move |ask: &crate::ApprovalAsk<'_>| {
        sink(crate::ToolActivity::SubagentState {
            id: id.clone(),
            label: label.clone(),
            state: crate::AgentState::WaitingApproval,
        });
        let allowed = inner(ask);
        sink(crate::ToolActivity::SubagentState {
            id: id.clone(),
            label: label.clone(),
            state: crate::AgentState::Running,
        });
        allowed
    }))
}

/// The approver of an agent the user started beside the session's runs: it may
/// ask at any time.
fn user_approver(
    parent: Option<&Arc<crate::Approver>>,
    label: &str,
) -> Option<Arc<crate::Approver>> {
    let parent = Arc::clone(parent?);
    let agent = label.to_string();
    Some(Arc::new(move |ask: &crate::ApprovalAsk<'_>| {
        parent(&crate::ApprovalAsk {
            call: ask.call,
            agent: Some(agent.as_str()),
            instructions: ask.instructions,
        })
    }))
}

/// H3c: the approver a child asks through. An ask is forwarded to the
/// parent's approver only while the parent run in `token` is still live;
/// otherwise it is refused without prompting anyone. Enforced here, in core,
/// so every transport (TTY, TUI, server) gets the same rule.
pub(crate) fn child_approver(
    parent: Option<&Arc<crate::Approver>>,
    token: Option<crate::RunToken>,
    label: &str,
) -> Option<Arc<crate::Approver>> {
    let parent = Arc::clone(parent?);
    let agent = label.to_string();
    Some(Arc::new(move |ask: &crate::ApprovalAsk<'_>| {
        let live = token.is_some_and(|t| crate::run_scope().is_live(t));
        if !live {
            tracing::info!(
                agent = agent.as_str(),
                tool = ask.call.name.as_str(),
                "subagent approval refused: parent run ended; approval unavailable"
            );
            return false;
        }
        parent(&crate::ApprovalAsk {
            call: ask.call,
            agent: Some(agent.as_str()),
            instructions: ask.instructions,
        })
    }))
}

/// Build the child `EngineConfig` for a subagent (D2: inherit, never widen).
/// The child copies the parent's sandbox, hooks and price lookup, gets what
/// is left of the parent's cost cap,
/// and its deny list is the UNION of the parent's and the persona's. The
/// allow list is the persona's only (never inherited from the parent).
pub(crate) fn child_config(
    parent: &EngineConfig,
    persona: Option<&crate::PersonaSpec>,
    working_dir: Option<&std::path::Path>,
    budget_tokens: u64,
    on_tool_event: Option<Arc<crate::ToolActivitySink>>,
) -> EngineConfig {
    let mut deny = parent.approvals.deny.clone();
    if let Some(p) = persona {
        for entry in &p.deny {
            if !deny.contains(entry) {
                deny.push(entry.clone());
            }
        }
    }
    EngineConfig {
        working_dir: match working_dir {
            Some(tree) => crate::worktree::folder_in(tree, &parent.working_dir),
            None => parent.working_dir.clone(),
        },
        system: persona.and_then(|p| p.system.clone()).unwrap_or_default(),
        role_prompt: persona
            .and_then(|p| p.instructions.clone())
            .unwrap_or_default(),
        // The same skills, hidden ones included.
        skills: parent.skills.clone(),
        remembered: parent.remembered.clone(),
        other_agents: parent.other_agents,
        secrets: parent.secrets.clone(),
        pause: parent.pause.clone(),
        default_model: String::new(),
        default_provider: String::new(),
        model_flagged: false,
        max_turns: crate::agents::subagent_max_turns(persona),
        max_input_tokens: parent.max_input_tokens,
        input_cap_lookup: parent.input_cap_lookup.clone(),
        max_total_tokens: budget_tokens,
        // A child's budget is counted by price weight: a long run re-sending
        // a cached context is cheap and must not trip it early.
        weighted_budget: true,
        approvals: crate::ApprovalPolicy {
            mode: parent.approvals.mode,
            mode_defaulted: parent.approvals.mode_defaulted,
            non_interactive: parent.approvals.non_interactive,
            allow: persona.map(|p| p.allow.clone()).unwrap_or_default(),
            deny,
            // Rules are inherited unchanged: a child can never escape a
            // parent `ask` or `deny` rule by running as a subagent.
            rules: parent.approvals.rules.clone(),
        },
        approval_hold: parent.approval_hold.clone(),
        live: parent.live.clone(),
        ask_for_instructions: parent.ask_for_instructions,
        guard_instructions: parent.guard_instructions,
        sandbox: parent.sandbox,
        hooks: parent.hooks.clone(),
        // What is left of the parent's cap when the child is spawned, not
        // the whole cap again: `spent_usd` is the parent run's spend so far
        // (set on the engine handle the spawning tool call received).
        max_cost_usd: parent
            .max_cost_usd
            .map(|cap| (cap - parent.spent_usd).max(0.0)),
        price_lookup: parent.price_lookup.clone(),
        max_output_tokens: parent.max_output_tokens,
        output_limit_lookup: parent.output_limit_lookup.clone(),
        provider_lookup: parent.provider_lookup.clone(),
        on_tool_event,
        // Sub-agents inherit the parent's reasoning effort (H7a); no
        // delegate or persona argument overrides it yet.
        effort: parent.effort,
        // Sub-agents inherit the reasoning-summary opt-in too.
        reasoning_summary: parent.reasoning_summary,
        subagent_depth: parent.subagent_depth.saturating_add(1),
        // A nesting child sees only the agents its own agent may spawn, so
        // `delegate` and the agent list in its prompt offer nothing else.
        personas: match persona {
            Some(p) if may_nest(parent.subagent_depth, Some(p)) => parent
                .personas
                .iter()
                .filter(|(name, _)| p.spawns.iter().any(|s| s == *name))
                .map(|(name, spec)| (name.clone(), spec.clone()))
                .collect(),
            _ => Default::default(),
        },
        ..EngineConfig::default()
    }
}

/// The deepest a subagent can run: the session's children are level 1,
/// their children level 2, and a level-2 child never gets `delegate`.
pub const MAX_SUBAGENT_DEPTH: u8 = 2;

/// Whether a child started at `parent_depth + 1` keeps `delegate`: its
/// agent lists `spawns`, and its own children would still be within
/// [`MAX_SUBAGENT_DEPTH`].
pub fn may_nest(parent_depth: u8, persona: Option<&crate::PersonaSpec>) -> bool {
    persona.is_some_and(|p| !p.spawns.is_empty())
        && parent_depth.saturating_add(2) <= MAX_SUBAGENT_DEPTH
}

/// Short unique id for worktrees and background subagents.
pub fn new_worktree_id() -> String {
    uuid::Uuid::new_v4().to_string()[..8].to_string()
}

#[cfg(test)]
mod label_tests {
    use super::child_label;

    #[test]
    fn handoff_keeps_the_newest_messages_and_cuts_tool_results() {
        use crate::{Message, Role};
        let call = crate::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "cargo test"}),
        };
        let messages = vec![
            Message::user("first ask that will be dropped"),
            Message {
                role: Role::Assistant,
                content: "Running the tests.".into(),
                tool_calls: vec![call],
                ..Message::user("")
            },
            Message {
                role: Role::Tool,
                content: "x".repeat(5_000),
                tool_call_id: Some("c1".into()),
                ..Message::user("")
            },
            Message::user("now fix the failing test"),
        ];
        let full = super::render_handoff(&messages, 100_000).unwrap();
        assert!(full.contains("User: first ask"));
        assert!(full.contains("Lead called bash"));
        assert!(full.contains("[...]"), "long results are cut");
        let short = super::render_handoff(&messages, 2_100).unwrap();
        assert!(!short.contains("first ask"));
        assert!(short.contains("earlier messages left out"));
        assert!(short.contains("now fix the failing test"));
        assert!(super::render_handoff(&[], 1_000).is_none());
    }

    #[test]
    fn delegated_model_reads_the_usage_label() {
        use super::delegated_model;
        assert_eq!(
            delegated_model("subagent (delegate: deepseek-flash)"),
            Some("deepseek-flash")
        );
        assert_eq!(delegated_model("subagent (delegate)"), None);
        assert_eq!(
            delegated_model("review (claude-opus-5-5)"),
            Some("claude-opus-5-5")
        );
        assert_eq!(delegated_model("review ()"), None);
        assert_eq!(delegated_model("claude-opus-5-5"), None);
        assert_eq!(delegated_model("subagent (delegate: )"), None);
    }

    #[test]
    fn label_joins_agent_and_description() {
        assert_eq!(
            child_label("reviewer", Some("Review the auth diff"), "long task"),
            "reviewer · Review the auth diff"
        );
    }

    #[test]
    fn label_falls_back_to_the_first_line_of_the_task() {
        let label = child_label(
            "delegate",
            None,
            "\n  Find   every caller of refresh_token in the server crate and list them\nmore",
        );
        assert_eq!(label, "delegate · Find every caller of refresh_token in…");
        assert!(label.chars().count() <= "delegate · ".chars().count() + 40);
    }

    #[test]
    fn label_survives_blank_inputs() {
        assert_eq!(child_label("", Some("  "), ""), "delegate");
        assert_eq!(child_label("explore", None, "   "), "explore");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::Usage;
    use std::collections::HashMap;

    fn parent_engine(script: crate::testing::MockProvider) -> Engine {
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), Arc::new(script));
        Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                working_dir: std::env::temp_dir(),
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                ..EngineConfig::default()
            },
        }
    }

    #[tokio::test]
    async fn explore_runs_a_child_and_returns_the_brief() {
        use crate::{StopReason, TurnResponse};
        // First turn of the child: the final answer (no tools scripted).
        let answer = TurnResponse {
            text: "the token counter lives in lib.rs".into(),
            tool_calls: Vec::new(),
            usage: Usage {
                input_tokens: 900,
                output_tokens: 40,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        };
        let parent = parent_engine(MockProvider::new().then_response(answer));
        let report = explore(
            ChildOwner::default(),
            &parent,
            "where is the token counter?",
            10_000,
        )
        .await
        .unwrap();
        assert!(report.brief.contains("token counter"));
        assert_eq!(report.usage.total(), 940);
    }

    /// A tool named `name` that answers "ok" and reports `usage` as spent
    /// behind its interface (as `delegate` does), when set.
    struct UsageTool {
        name: &'static str,
        usage: Option<Usage>,
    }

    #[async_trait]
    impl crate::Tool for UsageTool {
        fn spec(&self) -> crate::ToolSpec {
            crate::ToolSpec {
                name: self.name.into(),
                description: "stub".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &crate::ToolCtx,
        ) -> Result<crate::ToolOutcome> {
            Ok(crate::ToolOutcome {
                usage: self.usage,
                ..crate::ToolOutcome::ok("ok")
            })
        }
    }

    /// A parent engine on `mock` with a `read` tool (no spend).
    fn engine_on(mock: &Arc<MockProvider>) -> Engine {
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert(
            "anthropic".into(),
            Arc::clone(mock) as Arc<dyn crate::ModelProvider>,
        );
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(UsageTool {
            name: "read",
            usage: None,
        }));
        Engine {
            providers,
            tools: Arc::new(tools),
            ..parent_engine(MockProvider::new())
        }
    }

    /// The text of every message of every request `mock` received.
    fn all_texts(mock: &MockProvider) -> Vec<String> {
        mock.requests()
            .iter()
            .flat_map(|r| r.messages.iter().map(|m| m.content.clone()))
            .collect()
    }

    /// A tool-call turn that re-sends a mostly cached 50k-token context.
    fn cached_tool_turn() -> crate::TurnResponse {
        crate::TurnResponse {
            text: String::new(),
            tool_calls: vec![crate::ToolCall {
                id: "c".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "x"}),
            }],
            usage: Usage {
                input_tokens: 50_000,
                output_tokens: 100,
                cached_input_tokens: 49_000,
            },
            stop_reason: crate::StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_child_counts_cached_input_at_a_tenth_and_checks_in_at_its_budget() {
        // Each turn: 1000 uncached + 49000 cached x0.1 + 100 output x5 =
        // 6400 weighted (50100 raw). A 10k raw budget would stop after one
        // turn; weighted, the child takes two before its budget is spent,
        // then makes its tool-less status turn.
        let mock = Arc::new(
            MockProvider::new()
                .then_response(cached_tool_turn())
                .then_response(cached_tool_turn())
                .then_text("Done: read x. Left: write y."),
        );
        let parent = engine_on(&mock);
        let report = delegate_labeled(
            ChildOwner::default(),
            "partner · work",
            &parent,
            "do the work",
            None,
            None,
            10_000,
            None,
        )
        .await
        .unwrap();
        assert_eq!(report.limit, Some(ChildLimit::Budget));
        assert_eq!(report.brief, "Done: read x. Left: write y.");
        let requests = mock.requests();
        assert_eq!(requests.len(), 3, "two work turns, then the status turn");
        let status = requests.last().unwrap();
        let names = |r: &crate::TurnRequest| -> Vec<String> {
            r.tools.iter().map(|t| t.name.clone()).collect()
        };
        assert_eq!(names(&requests[0]), vec!["read".to_string()]);
        assert_eq!(
            names(status),
            names(&requests[0]),
            "the status turn sends the same tool specs as the child's turns"
        );
        let ask = &status.messages.last().unwrap().content;
        assert!(ask.starts_with(crate::engine::LIMIT_CHECK_IN_ASK), "{ask}");
        assert!(
            ask.contains("token budget (10000 weighted tokens)"),
            "{ask}"
        );
    }

    /// C4: a child that fails after a billed turn hands its spend back with
    /// the error, and the error still reads as the one that stopped it.
    #[tokio::test]
    async fn a_child_that_fails_mid_run_reports_what_it_spent() {
        // One billed tool turn, then the script is dry: turn two errors.
        let mock = Arc::new(MockProvider::new().then_response(cached_tool_turn()));
        let mut parent = engine_on(&mock);
        parent.config.price_lookup = Some(Arc::new(|_: &str| Some((1.0, 0.0))));
        let events: Arc<std::sync::Mutex<Vec<crate::ToolActivity>>> = Default::default();
        let sink = Arc::clone(&events);
        parent.config.on_tool_event = Some(Arc::new(move |activity| {
            sink.lock().unwrap().push(activity);
        }));
        let err = delegate_labeled(
            ChildOwner::default(),
            "partner · work",
            &parent,
            "do the work",
            None,
            None,
            1_000_000,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("mock script exhausted"), "{err}");
        let spent = failed_spend(&err).expect("the failed child's spend");
        assert_eq!(spent.usage.total(), 50_100);
        assert_eq!(spent.turns, 1);
        assert!(spent.spend_usd > 0.0, "priced: {spent:?}");
        assert_eq!(spent.model, "claude-haiku-4-5");
        // The finished event no longer says a failed child used nothing.
        let finished = events.lock().unwrap().iter().find_map(|a| match a {
            crate::ToolActivity::SubagentFinished {
                tokens,
                turns,
                is_error,
                ..
            } => Some((*tokens, *turns, *is_error)),
            _ => None,
        });
        assert_eq!(finished, Some((50_100, 1, true)));

        // A child that fails before any billed turn passes its error through.
        let parent = engine_on(&Arc::new(MockProvider::new()));
        let err = delegate_labeled(
            ChildOwner::default(),
            "partner · work",
            &parent,
            "do the work",
            None,
            None,
            1_000_000,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        assert!(failed_spend(&err).is_none());
    }

    fn one_turn_partner() -> crate::PersonaSpec {
        crate::PersonaSpec {
            max_turns: Some(1),
            ..Default::default()
        }
    }

    async fn run_partner(parent: &Engine) -> ExploreReport {
        delegate_labeled(
            ChildOwner::default(),
            "partner · work",
            parent,
            "do the work",
            Some(&one_turn_partner()),
            None,
            1_000_000,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_failed_status_turn_still_reports_the_limit() {
        // The script runs dry at the status turn: the provider errors and the
        // last answer stays, but the child is still reported as paused at its
        // limit, never as finished (a branches item must not merge).
        let mock = Arc::new(MockProvider::new().then_response(crate::TurnResponse {
            text: "working on it".into(),
            ..cached_tool_turn()
        }));
        let report = run_partner(&engine_on(&mock)).await;
        assert_eq!(mock.requests().len(), 2, "the status turn was tried");
        assert_eq!(report.limit, Some(ChildLimit::Turns));
        assert_eq!(report.brief, "working on it");
    }

    #[tokio::test]
    async fn a_status_reply_calling_tools_runs_none_and_keeps_its_text() {
        let mock = Arc::new(
            MockProvider::new()
                .then_response(cached_tool_turn())
                .then_response(crate::TurnResponse {
                    text: "Done: x. Left: y.".into(),
                    ..cached_tool_turn()
                }),
        );
        let report = run_partner(&engine_on(&mock)).await;
        assert_eq!(report.limit, Some(ChildLimit::Turns));
        assert_eq!(report.brief, "Done: x. Left: y.");
        assert_eq!(mock.requests().len(), 2, "no tool ran, no turn followed");
    }

    #[tokio::test]
    async fn a_spend_cap_stop_gets_no_status_turn() {
        // $1 per 1M tokens and a $0.01 cap: the first 50k-token turn is over
        // the cap, so the run stops at `spend_cap`, never at a limit.
        let mock = Arc::new(
            MockProvider::new()
                .then_response(crate::TurnResponse {
                    usage: Usage {
                        input_tokens: 50_000,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                    },
                    ..cached_tool_turn()
                })
                .then_text("must not be asked"),
        );
        let mut parent = engine_on(&mock);
        parent.config.max_cost_usd = Some(0.01);
        parent.config.price_lookup = Some(Arc::new(|_: &str| Some((1.0, 1.0))));
        let report = run_partner(&parent).await;
        assert_eq!(report.limit, None);
        assert_eq!(
            mock.requests().len(),
            1,
            "no status turn after a spend-cap stop"
        );
    }

    #[tokio::test]
    async fn a_status_turn_past_the_spend_cap_stops_at_the_cap() {
        // The work turn is free; the status turn (100k uncached tokens at
        // $1/M = $0.10) passes the $0.05 cap: the child stopped at the cap,
        // so it is not offered for a continue.
        let expensive = crate::TurnResponse {
            text: "Done: x. Left: y.".into(),
            tool_calls: Vec::new(),
            usage: Usage {
                input_tokens: 100_000,
                output_tokens: 0,
                cached_input_tokens: 0,
            },
            stop_reason: crate::StopReason::EndTurn,
            provider_blocks: Vec::new(),
        };
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({}))
                .then_response(expensive),
        );
        let mut parent = engine_on(&mock);
        parent.config.max_cost_usd = Some(0.05);
        parent.config.price_lookup = Some(Arc::new(|_: &str| Some((1.0, 1.0))));
        let report = run_partner(&parent).await;
        assert_eq!(report.limit, None);
        assert!(
            report.brief.contains("USD spend cap exceeded"),
            "{}",
            report.brief
        );
    }

    #[tokio::test]
    async fn explore_and_reviewers_at_their_limit_get_no_status_turn() {
        let mock = Arc::new(
            MockProvider::new()
                .then_repeat_last()
                .then_response(cached_tool_turn()),
        );
        let parent = engine_on(&mock);
        let report = explore(ChildOwner::default(), &parent, "keep reading", 8_000)
            .await
            .unwrap();
        assert_eq!(report.limit, None);
        let review = review_child(
            ChildOwner::default(),
            &parent,
            "review it",
            &one_turn_partner(),
            1_000_000,
        )
        .await
        .unwrap();
        assert_eq!(review.limit, None);
        assert!(
            !all_texts(&mock)
                .iter()
                .any(|t| t.starts_with(crate::engine::LIMIT_CHECK_IN_ASK)),
            "neither child was asked for a status"
        );
    }

    #[tokio::test]
    async fn a_childs_spend_never_stops_the_lead_before_it_reads_the_result() {
        // The lead's own cap is 10k tokens; a delegated tool reports 5M
        // tokens spent behind it. The lead still takes its next turn and
        // reads the result; the spend still shows in the run totals.
        let child_usage = Usage {
            input_tokens: 5_000_000,
            output_tokens: 10_000,
            cached_input_tokens: 4_000_000,
        };
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("d1", "explore", serde_json::json!({}))
                .then_text("read the partner's check-in"),
        );
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), mock.clone());
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(UsageTool {
            name: "explore",
            usage: Some(child_usage),
        }));
        let mut lead = Engine {
            providers,
            tools: Arc::new(tools),
            ..parent_engine(MockProvider::new())
        };
        lead.config.max_total_tokens = 10_000;
        let summary = lead.run_task("hand it off").await.unwrap();
        assert_eq!(summary.turns, 2);
        assert_eq!(summary.answer, "read the partner's check-in");
        assert_eq!(summary.usage.input_tokens, 5_000_000);
    }

    #[tokio::test]
    async fn a_child_at_its_turn_limit_checks_in_and_a_resume_continues_it() {
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({"path": "x"}))
                .then_text("Done: read x. Left: the rest.")
                .then_text("all finished"),
        );
        let parent = engine_on(&mock);
        let persona = crate::PersonaSpec {
            max_turns: Some(1),
            ..Default::default()
        };
        let first = delegate_labeled(
            ChildOwner::default(),
            "partner · work",
            &parent,
            "do the work",
            Some(&persona),
            None,
            100_000,
            None,
        )
        .await
        .unwrap();
        assert_eq!(first.limit, Some(ChildLimit::Turns));
        assert_eq!(first.brief, "Done: read x. Left: the rest.");
        // Resuming the same session gives a fresh allowance and the child
        // sees its own earlier work, status included.
        let second = delegate_labeled(
            ChildOwner::default().resuming(first.session),
            "partner · work",
            &parent,
            "keep going",
            Some(&persona),
            None,
            100_000,
            None,
        )
        .await
        .unwrap();
        assert_eq!(second.limit, None);
        assert_eq!(second.brief, "all finished");
        assert_eq!(second.session, first.session);
        let last = mock.requests().last().unwrap().clone();
        let texts: Vec<&str> = last.messages.iter().map(|m| m.content.as_str()).collect();
        assert!(
            texts.contains(&"Done: read x. Left: the rest."),
            "{texts:?}"
        );
        assert_eq!(texts.last(), Some(&"keep going"));
    }

    #[tokio::test]
    async fn the_lead_keeps_raw_accounting_and_no_status_turn() {
        // The same cached turns on a lead engine: its budget counts every
        // raw token, so it stops after the first turn, with no check-in.
        let mock = Arc::new(
            MockProvider::new()
                .then_response(cached_tool_turn())
                .then_response(cached_tool_turn())
                .then_text("unused"),
        );
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), mock.clone());
        let mut lead = Engine {
            providers,
            ..parent_engine(MockProvider::new())
        };
        lead.config.max_total_tokens = 10_000;
        assert!(!lead.config.weighted_budget && !lead.config.limit_check_in);
        let summary = lead.run_task("do the work").await.unwrap();
        assert_eq!(summary.turns, 1);
        assert_eq!(mock.requests().len(), 1);
        let child = child_config(&lead.config, None, None, 10_000, None);
        assert!(child.weighted_budget, "children count by price weight");
    }

    #[tokio::test]
    async fn child_budget_is_enforced() {
        use crate::{StopReason, ToolCall, TurnResponse};
        // Script that would run forever if unbudgeted: always another tool
        // call. The child must stop on its token budget (max_total_tokens).
        let tool_call = TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "x"}),
            }],
            usage: Usage {
                input_tokens: 5_000,
                output_tokens: 100,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        let parent = parent_engine(
            MockProvider::new()
                .then_repeat_last()
                .then_response(tool_call),
        );
        let report = explore(ChildOwner::default(), &parent, "keep reading", 8_000)
            .await
            .unwrap();
        assert!(
            report.usage.total() <= 8_000 + 6_000,
            "budget respected: {}",
            report.usage.total()
        );
    }

    #[test]
    fn explore_selector_pins_the_cheap_tier() {
        let parent = parent_engine(MockProvider::new());
        let selector = ExploreSelector::from_parent(&parent, "list files");
        let choice = selector.select(&SelectRequest {
            task: "ignored".into(),
            action: ActionKind::Plan,
            context_tokens: 1,
            budget_remaining_usd: None,
        });
        assert_eq!(
            choice.model, "claude-haiku-4-5",
            "pinned to the Search-tier model"
        );
    }

    /// H7a: a sub-agent inherits the parent's reasoning effort.
    #[test]
    fn child_inherits_the_parent_effort() {
        let mut parent = strict_parent_config();
        parent.effort = Some(crate::Effort::Low);
        let child = child_config(&parent, None, None, 1_000, None);
        assert_eq!(child.effort, Some(crate::Effort::Low));
        parent.effort = None;
        assert_eq!(child_config(&parent, None, None, 1_000, None).effort, None);
    }

    /// What is changed while a run goes on reaches its sub-agents too, and
    /// with nothing changed the config is all there is.
    #[test]
    fn child_follows_what_is_changed_in_the_session() {
        use crate::{ApprovalMode, Effort, Phase};
        let mut parent = strict_parent_config();
        parent.approvals.mode = ApprovalMode::ApproveAll;
        parent.effort = Some(Effort::Low);
        let child = child_config(&parent, None, None, 1_000, None);
        let now = |config: &EngineConfig| (config.approval_mode(), config.phase(), config.effort());
        let built = (ApprovalMode::ApproveAll, Phase::Build, Some(Effort::Low));
        assert_eq!((now(&parent), now(&child)), (built, built));

        parent.live.set_mode(ApprovalMode::Ask, Phase::Plan);
        parent.live.set_effort(None);
        let changed = (ApprovalMode::Ask, Phase::Plan, None);
        assert_eq!((now(&parent), now(&child)), (changed, changed));

        // The hold still turns a yolo into questions.
        parent.live.set_mode(ApprovalMode::ApproveAll, Phase::Build);
        parent.approval_hold.set(true);
        assert_eq!(child.approval_mode(), ApprovalMode::Ask);
    }

    /// H7b: a sub-agent inherits the parent's reasoning-summary opt-in.
    #[test]
    fn child_inherits_the_parent_reasoning_summary() {
        let mut parent = strict_parent_config();
        parent.reasoning_summary = true;
        assert!(child_config(&parent, None, None, 1_000, None).reasoning_summary);
        parent.reasoning_summary = false;
        assert!(!child_config(&parent, None, None, 1_000, None).reasoning_summary);
    }

    fn strict_parent_config() -> EngineConfig {
        use crate::hooks::HookConfig;
        use crate::{ApprovalMode, ApprovalPolicy, SandboxPolicy};
        EngineConfig {
            working_dir: std::path::PathBuf::from("/parent/worktree"),
            sandbox: SandboxPolicy::Bubblewrap,
            approvals: ApprovalPolicy {
                mode: ApprovalMode::default(),
                mode_defaulted: false,
                non_interactive: false,
                allow: vec!["diagnostics".into()],
                deny: vec!["bash".into()],
                rules: Default::default(),
            },
            hooks: HookConfig {
                pre_tool: Some("true".into()),
                post_tool: None,
                ..Default::default()
            },
            max_cost_usd: Some(1.0),
            price_lookup: Some(Arc::new(|_: &str| Some((1.0, 1.0)))),
            ..EngineConfig::default()
        }
    }

    #[test]
    fn nesting_is_opt_in_and_stops_at_two_levels() {
        let lead = crate::PersonaSpec {
            spawns: vec!["explore".into()],
            ..Default::default()
        };
        let plain = crate::PersonaSpec::default();
        assert!(may_nest(0, Some(&lead)));
        assert!(!may_nest(0, Some(&plain)));
        assert!(!may_nest(0, None));
        // A level-1 child's own children would be level 3.
        assert!(!may_nest(1, Some(&lead)));

        let mut parent = strict_parent_config();
        parent.personas.insert("lead".into(), lead.clone());
        parent.personas.insert("explore".into(), plain.clone());
        parent.personas.insert("general".into(), plain.clone());
        let child = child_config(&parent, Some(&lead), None, 1_000, None);
        assert_eq!(child.subagent_depth, 1);
        assert_eq!(child.personas.keys().collect::<Vec<_>>(), vec!["explore"]);
        // A child of a non-nesting agent sees no agents at all.
        assert!(child_config(&parent, Some(&plain), None, 1_000, None)
            .personas
            .is_empty());
        // Level 2 never nests, whatever its agent says.
        let grandchild = child_config(&child, Some(&lead), None, 1_000, None);
        assert_eq!(grandchild.subagent_depth, 2);
        assert!(grandchild.personas.is_empty());
    }

    #[test]
    fn child_turn_cap_comes_from_the_agent() {
        let parent = strict_parent_config();
        assert_eq!(child_config(&parent, None, None, 1_000, None).max_turns, 24);
        let long = crate::PersonaSpec {
            max_turns: Some(80),
            ..Default::default()
        };
        assert_eq!(
            child_config(&parent, Some(&long), None, 1_000, None).max_turns,
            80
        );
        let huge = crate::PersonaSpec {
            max_turns: Some(10_000),
            ..Default::default()
        };
        assert_eq!(
            child_config(&parent, Some(&huge), None, 1_000, None).max_turns,
            crate::agents::MAX_SUBAGENT_MAX_TURNS
        );
    }

    #[test]
    fn child_config_inherits_sandbox_hooks_and_cost_cap() {
        let parent = strict_parent_config();
        let child = child_config(&parent, None, None, 5_000, None);
        assert_eq!(child.sandbox, crate::SandboxPolicy::Bubblewrap);
        assert_eq!(child.hooks, parent.hooks);
        assert_eq!(child.max_cost_usd, Some(1.0));
        // The parent run had spent some of its cap when it spawned the
        // child: the child gets the rest, never below zero.
        let mut spent = strict_parent_config();
        spent.spent_usd = 0.75;
        let later = child_config(&spent, None, None, 5_000, None);
        assert_eq!(later.max_cost_usd, Some(0.25));
        spent.spent_usd = 3.0;
        let broke = child_config(&spent, None, None, 5_000, None);
        assert_eq!(broke.max_cost_usd, Some(0.0));
        let parent_lookup = parent.price_lookup.as_ref().expect("parent lookup");
        let child_lookup = child.price_lookup.as_ref().expect("child lookup inherited");
        assert!(Arc::ptr_eq(parent_lookup, child_lookup));
        assert_eq!(child.max_total_tokens, 5_000);
        assert_eq!(child.working_dir, parent.working_dir);
    }

    #[test]
    fn child_config_unions_parent_and_persona_deny_lists() {
        let parent = strict_parent_config();
        let persona = crate::PersonaSpec {
            description: None,
            system: Some("be terse".into()),
            model: None,
            provider: None,
            allow: vec!["read".into()],
            deny: vec!["write".into(), "bash".into()],
            ..Default::default()
        };
        let child = child_config(&parent, Some(&persona), None, 1_000, None);
        assert!(child.approvals.deny.contains(&"bash".to_string()));
        assert!(child.approvals.deny.contains(&"write".to_string()));
        assert_eq!(
            child.approvals.deny.iter().filter(|d| *d == "bash").count(),
            1,
            "shared deny entries are not duplicated"
        );
        assert_eq!(child.approvals.allow, vec!["read".to_string()]);
        assert_eq!(child.system, "be terse");
    }

    #[tokio::test]
    async fn progress_heartbeat_carries_live_turns_and_tokens() {
        use crate::{
            StopReason, ToolActivity, ToolCall, ToolCtx, ToolOutcome, ToolSpec, TurnResponse,
        };
        use std::sync::Mutex;

        // A read-only tool the child can call; the parent registers it and
        // the explore-style filter hands it to the child.
        struct ReadStub;
        #[async_trait]
        impl crate::Tool for ReadStub {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "read".into(),
                    description: "stub".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _ctx: &ToolCtx,
            ) -> Result<ToolOutcome> {
                Ok(ToolOutcome::ok("file body"))
            }
        }

        // Turn 1 calls the tool (1000 in + 50 out); turn 2 answers (600 + 30).
        let tool_turn = TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "x"}),
            }],
            usage: Usage {
                input_tokens: 1_000,
                output_tokens: 50,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        let answer_turn = TurnResponse {
            text: "found it".into(),
            tool_calls: Vec::new(),
            usage: Usage {
                input_tokens: 600,
                output_tokens: 30,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        };
        let mut parent = parent_engine(
            MockProvider::new()
                .then_response(tool_turn)
                .then_response(answer_turn),
        );
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadStub));
        parent.tools = Arc::new(registry);

        let seen: Arc<Mutex<Vec<ToolActivity>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let sink: Arc<crate::ToolActivitySink> = Arc::new(move |activity: ToolActivity| {
            sink_seen.lock().unwrap().push(activity);
        });
        parent.config.on_tool_event = Some(sink);

        let filter = ["read".to_string()];
        let report = delegate(&parent, "find it", None, Some(&filter), 100_000, None)
            .await
            .unwrap();
        assert_eq!(report.turns, 2);
        assert_eq!(report.usage.total(), 1_680);

        let events = seen.lock().unwrap().clone();
        let heartbeats: Vec<(u32, u64)> = events
            .iter()
            .filter_map(|e| match e {
                ToolActivity::SubagentProgress { turns, tokens, .. } => Some((*turns, *tokens)),
                _ => None,
            })
            .collect();
        assert!(
            !heartbeats.is_empty(),
            "a tool completion emits a heartbeat"
        );
        let (live_turns, live_tokens) = heartbeats[0];
        assert!(live_turns >= 1, "heartbeat reports the turn so far");
        assert!(live_tokens > 0, "heartbeat reports tokens so far");
        assert_eq!((live_turns, live_tokens), (1, 1_050));

        let (last_turns, last_tokens) = *heartbeats.last().unwrap();
        let (finished_turns, finished_tokens) = events
            .iter()
            .find_map(|e| match e {
                ToolActivity::SubagentFinished { tokens, turns, .. } => Some((*turns, *tokens)),
                _ => None,
            })
            .expect("finished event");
        assert!(finished_turns >= last_turns);
        assert!(finished_tokens >= last_tokens);
    }

    #[test]
    fn child_config_without_persona_keeps_parent_deny_and_clears_allow() {
        let parent = strict_parent_config();
        let child = child_config(&parent, None, None, 1_000, None);
        assert_eq!(child.approvals.deny, vec!["bash".to_string()]);
        assert!(child.approvals.allow.is_empty());
    }
}

/// H3b: a child's gated calls ask the parent's approver, tagged with the
/// child's label; a child is never more permissive than its parent.
#[cfg(test)]
mod approval_tests {
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{ApprovalAsk, ApprovalMode, ApprovalPolicy, StopReason, Tool, ToolCall, ToolCtx};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// A gated `write` the child may use; counts the calls that really ran.
    struct WriteStub {
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for WriteStub {
        fn spec(&self) -> crate::ToolSpec {
            crate::ToolSpec {
                name: "write".into(),
                description: "stub".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<crate::ToolOutcome> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(crate::ToolOutcome::ok("wrote"))
        }
    }

    /// (tool name, asking agent) for every ask the parent's approver saw.
    type Asks = Arc<Mutex<Vec<(String, Option<String>)>>>;

    fn recording_approver(allow: bool) -> (Arc<crate::Approver>, Asks) {
        let asks: Asks = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&asks);
        let approver: Arc<crate::Approver> = Arc::new(move |ask: &ApprovalAsk<'_>| {
            log.lock()
                .unwrap()
                .push((ask.call.name.clone(), ask.agent.map(str::to_string)));
            allow
        });
        (approver, asks)
    }

    /// Child script: one `write` call, then a final answer.
    fn child_script() -> MockProvider {
        let write = crate::TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path": "x"}),
            }],
            usage: crate::Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        MockProvider::new()
            .then_response(write)
            .then_text("child done")
    }

    fn parent(
        mode: ApprovalMode,
        approver: Option<Arc<crate::Approver>>,
        runs: Arc<AtomicUsize>,
    ) -> Engine {
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), Arc::new(child_script()));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(WriteStub { runs }));
        Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                working_dir: std::env::temp_dir(),
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                approvals: ApprovalPolicy {
                    mode,
                    ..ApprovalPolicy::default()
                },
                approver,
                ..EngineConfig::default()
            },
        }
    }

    /// Run one child inside a live parent run (the child's asks are honoured
    /// only while that run is live, so the run must span the call).
    async fn run_child(engine: &Engine) -> ExploreReport {
        let session = uuid::Uuid::new_v4();
        let _run = crate::run_scope().begin(session);
        let owner = ChildOwner::for_session(Some(session));
        let filter = ["write".to_string()];
        delegate_owned(
            owner,
            engine,
            "write the file",
            None,
            Some(&filter),
            100_000,
            None,
        )
        .await
        .unwrap()
    }

    fn write_call() -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: "write".into(),
            arguments: serde_json::json!({}),
        }
    }

    #[test]
    fn child_asks_follow_only_the_run_that_spawned_it() {
        let session = uuid::Uuid::new_v4();
        let (approver, asks) = recording_approver(true);
        let call = write_call();
        let ask = ApprovalAsk {
            call: &call,
            agent: None,
            instructions: None,
        };
        // Run 1 spawns the child.
        let run1 = crate::run_scope().begin(session);
        let child = child_approver(
            Some(&approver),
            crate::run_scope().token(session),
            "delegate",
        )
        .unwrap();
        assert!(child(&ask), "allowed during its own run");
        assert_eq!(asks.lock().unwrap().len(), 1);
        drop(run1);
        assert!(!child(&ask), "refused once run 1 has ended");
        // Run 2: its approver would say yes (allow-all), but the child is
        // still bound to run 1.
        let run2 = crate::run_scope().begin(session);
        assert!(
            !child(&ask),
            "refused during run 2 though the approver says yes"
        );
        drop(run2);
        assert_eq!(
            asks.lock().unwrap().len(),
            1,
            "the parent approver was consulted only during run 1"
        );
    }

    #[test]
    fn a_child_without_a_run_is_refused_and_other_sessions_never_match() {
        let (approver, asks) = recording_approver(true);
        let call = write_call();
        let ask = ApprovalAsk {
            call: &call,
            agent: None,
            instructions: None,
        };
        let session = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let _run = crate::run_scope().begin(session);
        let no_run = child_approver(Some(&approver), None, "delegate").unwrap();
        assert!(!no_run(&ask), "no run token, no prompt");
        let foreign = crate::run_scope().token(session);
        let other_run = crate::run_scope().begin(other);
        let child = child_approver(Some(&approver), foreign, "delegate").unwrap();
        assert!(child(&ask), "its own session's run is still live");
        drop(other_run);
        let token_other = crate::run_scope().token(other);
        assert!(token_other.is_none(), "a finished run leaves no token");
        assert!(asks.lock().unwrap().len() == 1);
    }

    /// Records the session id the probe tool was called in.
    struct Probe {
        seen: Arc<Mutex<Option<uuid::Uuid>>>,
    }

    #[async_trait]
    impl Tool for Probe {
        fn spec(&self) -> crate::ToolSpec {
            crate::ToolSpec {
                name: "probe".into(),
                description: "probe".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            ctx: &ToolCtx,
        ) -> Result<crate::ToolOutcome> {
            *self.seen.lock().unwrap() = ctx.session_id;
            Ok(crate::ToolOutcome::ok("seen"))
        }
    }

    /// One probe tool call, then whatever the script does next.
    fn probe_engine(
        provider: Arc<dyn crate::ModelProvider>,
        seen: Arc<Mutex<Option<uuid::Uuid>>>,
    ) -> Engine {
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), provider);
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Probe { seen }));
        Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                working_dir: std::env::temp_dir(),
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                ..EngineConfig::default()
            },
        }
    }

    /// Calls the probe once, then stalls forever (for the abort test).
    struct StallAfterFirst {
        first: MockProvider,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl crate::ModelProvider for StallAfterFirst {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(&self, req: Arc<crate::TurnRequest>) -> Result<crate::TurnResponse> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.first.turn(req).await
            } else {
                std::future::pending().await
            }
        }
    }

    #[tokio::test]
    async fn the_run_scope_ends_on_an_error_exit() {
        let seen = Arc::new(Mutex::new(None));
        // The script runs out after the probe turn, so the run errors.
        let provider = MockProvider::new().then_tool_call("p1", "probe", serde_json::json!({}));
        let engine = probe_engine(Arc::new(provider), Arc::clone(&seen));
        assert!(engine.run_task("go").await.is_err());
        let session = seen.lock().unwrap().expect("the probe ran in the session");
        assert!(
            crate::run_scope().token(session).is_none(),
            "an error exit ends the run"
        );
    }

    #[tokio::test]
    async fn the_run_scope_ends_when_the_run_is_aborted() {
        let seen = Arc::new(Mutex::new(None));
        let provider = StallAfterFirst {
            first: MockProvider::new().then_tool_call("p1", "probe", serde_json::json!({})),
            calls: AtomicUsize::new(0),
        };
        let engine = Arc::new(probe_engine(Arc::new(provider), Arc::clone(&seen)));
        let task = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move { engine.run_task("go").await })
        };
        let mut session = None;
        for _ in 0..500 {
            session = *seen.lock().unwrap();
            if session.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let session = session.expect("the probe ran in the session");
        assert!(
            crate::run_scope().token(session).is_some(),
            "the run is live while it stalls"
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            crate::run_scope().token(session).is_none(),
            "an aborted run ends its scope"
        );
    }

    #[tokio::test]
    async fn child_ask_carries_its_label_and_a_grant_runs_the_tool() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (approver, asks) = recording_approver(true);
        let engine = parent(ApprovalMode::Ask, Some(approver), Arc::clone(&runs));
        let report = run_child(&engine).await;
        assert_eq!(report.brief, "child done");
        assert_eq!(
            *asks.lock().unwrap(),
            vec![("write".to_string(), Some("delegate".to_string()))],
            "the child's ask reaches the parent approver with its label"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1, "approved call ran");
    }

    #[tokio::test]
    async fn child_denial_refuses_the_gated_tool() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (approver, asks) = recording_approver(false);
        let engine = parent(ApprovalMode::Ask, Some(approver), Arc::clone(&runs));
        run_child(&engine).await;
        assert_eq!(asks.lock().unwrap().len(), 1, "the child did ask");
        assert_eq!(runs.load(Ordering::SeqCst), 0, "denied call never ran");
    }

    #[tokio::test]
    async fn deny_mode_refuses_the_child_without_asking() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (approver, asks) = recording_approver(true);
        let engine = parent(ApprovalMode::Deny, Some(approver), Arc::clone(&runs));
        run_child(&engine).await;
        assert!(
            asks.lock().unwrap().is_empty(),
            "deny never reaches the approver"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn without_an_approver_the_child_stays_refused() {
        let runs = Arc::new(AtomicUsize::new(0));
        let engine = parent(ApprovalMode::Ask, None, Arc::clone(&runs));
        run_child(&engine).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "no approver, no prompt, no run"
        );
    }
}

/// H3d: live addressing (steer / kill), the child registry, the waiting-approval
/// state, and the background finish event.
#[cfg(test)]
mod h3d_tests {
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        AgentState, ApprovalAsk, ApprovalMode, Role, StopReason, Tool, ToolActivity, ToolCtx,
        ToolOutcome, ToolSpec, TurnResponse, Usage,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    /// A `read` tool that announces it started and blocks until `release`.
    struct PauseTool {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl Tool for PauseTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read".into(),
                description: "pauses until released".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(ToolOutcome::ok("released"))
        }
    }

    fn pause_engine(
        provider: Arc<dyn crate::ModelProvider>,
        started: &Arc<Notify>,
        release: &Arc<Notify>,
    ) -> Engine {
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), provider);
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(PauseTool {
            started: Arc::clone(started),
            release: Arc::clone(release),
        }));
        Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                working_dir: std::env::temp_dir(),
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                ..EngineConfig::default()
            },
        }
    }

    /// Captures every tool-activity event the parent's sink receives.
    fn capture(engine: &mut Engine) -> Arc<Mutex<Vec<ToolActivity>>> {
        let events: Arc<Mutex<Vec<ToolActivity>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let sink: Arc<crate::ToolActivitySink> = Arc::new(move |activity: ToolActivity| {
            sink_events.lock().unwrap().push(activity);
        });
        engine.config.on_tool_event = Some(sink);
        events
    }

    fn started_id(events: &Mutex<Vec<ToolActivity>>) -> Option<String> {
        events.lock().unwrap().iter().find_map(|e| match e {
            ToolActivity::SubagentStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
    }

    fn state_events(events: &Mutex<Vec<ToolActivity>>) -> Vec<AgentState> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ToolActivity::SubagentState { state, .. } => Some(*state),
                _ => None,
            })
            .collect()
    }

    fn read_filter() -> Vec<String> {
        vec!["read".to_string()]
    }

    /// A `read` call that spent 1000 in + 50 out before it blocks.
    fn spending_read_call() -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![crate::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            }],
            usage: Usage {
                input_tokens: 1_000,
                output_tokens: 50,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn steering_a_running_child_reaches_its_next_turn() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({}))
                .then_text("answer"),
        );
        let engine = Arc::new(pause_engine(mock.clone(), &started, &release));
        let session = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let owner = ChildOwner::for_session(Some(session));
        let task = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move {
                let filter = read_filter();
                delegate_owned(
                    owner,
                    &engine,
                    "find it",
                    None,
                    Some(&filter),
                    100_000,
                    None,
                )
                .await
            })
        };
        started.notified().await;
        let ids = live_agents(session);
        assert_eq!(ids.len(), 1, "the running child is addressable");
        assert!(
            steer_agent(other, &ids[0], "wrong session".into()).is_err(),
            "a steer names the child's own session"
        );
        steer_agent(session, &ids[0], "use the other crate".into()).unwrap();
        release.notify_one();
        task.await.unwrap().unwrap();

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2, "the steer did not add a turn of its own");
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|m| m.content == "use the other crate" && matches!(m.role, Role::User)),
            "the next turn carries the steer"
        );
    }

    #[tokio::test]
    async fn killing_a_foreground_child_returns_the_stop_and_counts_its_tokens() {
        let started = Arc::new(Notify::new());
        // Never released: the child stays parked until it is killed.
        let release = Arc::new(Notify::new());
        let mock = Arc::new(MockProvider::new().then_response(spending_read_call()));
        let mut engine = pause_engine(mock, &started, &release);
        let events = capture(&mut engine);
        let engine = Arc::new(engine);
        let session = uuid::Uuid::new_v4();
        let owner = ChildOwner::for_session(Some(session));
        let task = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move {
                let filter = read_filter();
                delegate_owned(
                    owner,
                    &engine,
                    "find it",
                    None,
                    Some(&filter),
                    100_000,
                    None,
                )
                .await
            })
        };
        started.notified().await;
        let ids = live_agents(session);
        assert_eq!(ids.len(), 1);
        kill_agent(session, &ids[0]).unwrap();
        let report = task.await.unwrap().unwrap();

        assert!(report.killed);
        assert!(
            report.brief.contains("was stopped by the user"),
            "{}",
            report.brief
        );
        assert_eq!(
            report.usage.total(),
            1_050,
            "tokens spent before the stop still count"
        );
        assert!(
            live_agents(session).is_empty(),
            "the registry entry is gone"
        );
        assert!(
            kill_agent(session, &ids[0]).is_err(),
            "a stopped child is gone"
        );
        assert_eq!(state_events(&events), vec![AgentState::Killed]);
    }

    /// The user interrupts the run: its children's futures are dropped, and
    /// their rows still come to an end.
    #[tokio::test]
    async fn a_child_that_is_cut_off_ends_its_row() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mock = Arc::new(MockProvider::new().then_response(spending_read_call()));
        let mut engine = pause_engine(mock, &started, &release);
        let events = capture(&mut engine);
        let run = tokio::spawn(async move {
            let filter = read_filter();
            let owner = ChildOwner::default();
            delegate_owned(owner, &engine, "x", None, Some(&filter), 100_000, None).await
        });
        started.notified().await;
        run.abort();
        assert!(run.await.is_err());
        assert_eq!(state_events(&events), vec![AgentState::Killed]);
        let ends: Vec<(u64, bool)> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ToolActivity::SubagentFinished {
                    tokens, is_error, ..
                } => Some((*tokens, *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(ends, vec![(1_050, true)], "once, with what it spent");
    }

    /// The overview lists the children of children: they can be told and
    /// stopped from the session on screen, and from no other.
    #[test]
    fn a_child_of_a_child_is_reached_from_the_lead() {
        let [lead, middle, other] = [(); 3].map(|()| uuid::Uuid::new_v4());
        let meter = |session| {
            let meter = Arc::new(ChildMeter::default());
            meter.state.lock().unwrap().session = Some(session);
            meter
        };
        let register = |id: &str, under, own| {
            let (kill, stopped) = tokio::sync::oneshot::channel();
            let owner = ChildOwner::for_session(Some(under));
            let guard = ChildGuard::register(
                id.into(),
                id.into(),
                under,
                meter(own),
                &owner,
                Arc::new(crate::SteerInbox::new()),
                kill,
            );
            (guard, stopped)
        };
        let _parent = register("family-parent", lead, middle);
        let (_child, mut stopped) = register("family-child", middle, uuid::Uuid::new_v4());
        assert!(steer_agent(other, "family-child", "x".into()).is_err());
        assert!(kill_agent(other, "family-child").is_err());
        steer_agent(lead, "family-child", "x".into()).unwrap();
        assert_eq!(
            kill_agent(lead, "family-child").as_deref(),
            Ok("family-child")
        );
        assert!(stopped.try_recv().is_ok());
    }

    /// A gated `write` the child calls; counts the calls that really ran.
    struct GatedWrite {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Tool for GatedWrite {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "gated write".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutcome::ok("wrote"))
        }
    }

    #[tokio::test]
    async fn a_child_ask_is_waiting_approval_until_answered() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let runs = Arc::new(AtomicUsize::new(0));
        let events: Arc<Mutex<Vec<ToolActivity>>> = Arc::new(Mutex::new(Vec::new()));
        // The state the parent approver sees at the moment it is asked.
        let seen_at_ask: Arc<Mutex<Option<AgentState>>> = Arc::new(Mutex::new(None));
        let ask_events = Arc::clone(&events);
        let ask_seen = Arc::clone(&seen_at_ask);
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &ApprovalAsk<'_>| {
            let state = state_events(&ask_events).last().copied();
            *ask_seen.lock().unwrap() = state;
            true
        });
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert(
            "anthropic".into(),
            Arc::new(
                MockProvider::new()
                    .then_tool_call("w1", "write", serde_json::json!({"path": "x"}))
                    .then_text("wrote it"),
            ),
        );
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(GatedWrite {
            runs: Arc::clone(&runs),
        }));
        let sink_events = Arc::clone(&events);
        let sink: Arc<crate::ToolActivitySink> = Arc::new(move |activity: ToolActivity| {
            sink_events.lock().unwrap().push(activity);
        });
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                working_dir: std::env::temp_dir(),
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::Ask,
                    ..crate::ApprovalPolicy::default()
                },
                approver: Some(approver),
                on_tool_event: Some(sink),
                ..EngineConfig::default()
            },
        };
        // The child's asks reach the parent approver only inside a live run.
        let session = uuid::Uuid::new_v4();
        let _run = crate::run_scope().begin(session);
        let filter = ["write".to_string()];
        delegate_owned(
            ChildOwner::for_session(Some(session)),
            &engine,
            "write the file",
            None,
            Some(&filter),
            100_000,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            *seen_at_ask.lock().unwrap(),
            Some(AgentState::WaitingApproval)
        );
        assert_eq!(
            state_events(&events),
            vec![AgentState::WaitingApproval, AgentState::Running],
            "the ask is bracketed by waiting and running"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1, "approved call ran");
    }

    #[tokio::test]
    async fn the_registry_is_empty_after_children_end_and_unknown_agents_error() {
        let session = uuid::Uuid::new_v4();
        assert!(steer_agent(session, "missing", "x".into())
            .unwrap_err()
            .contains("no live sub-agent"));
        assert!(kill_agent(session, "missing").is_err());

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mock = Arc::new(MockProvider::new().then_text("done"));
        let mut engine = pause_engine(mock, &started, &release);
        let events = capture(&mut engine);
        let owner = ChildOwner::for_session(Some(session));
        delegate_owned(owner, &engine, "task", None, None, 100_000, None)
            .await
            .unwrap();
        let id = started_id(&events).expect("the child announced itself");
        assert!(
            live_agents(session).is_empty(),
            "no live child after the run"
        );
        assert!(steer_agent(session, &id, "late".into()).is_err());
        assert!(kill_agent(session, &id).is_err());
    }

    #[tokio::test]
    async fn a_background_child_reports_its_settlement_once() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mock = Arc::new(MockProvider::new().then_text("the brief"));
        let mut engine = pause_engine(mock, &started, &release);
        let events = capture(&mut engine);
        let session = uuid::Uuid::new_v4();
        let owner = ChildOwner::for_session(Some(session)).detached();
        let report = delegate_owned(owner, &engine, "task", None, None, 100_000, None)
            .await
            .unwrap();
        assert_eq!(report.brief, "the brief");
        let finished: Vec<(bool, String)> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ToolActivity::BackgroundFinished { ok, brief, .. } => Some((*ok, brief.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec![(true, "the brief".to_string())]);
        assert!(live_agents(session).is_empty());
    }
}

#[cfg(test)]
mod forward_tests {
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{EngineConfig, ToolActivity};
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn meter_with_session() -> (ChildMeter, SessionId) {
        let meter = ChildMeter::default();
        let session = uuid::Uuid::new_v4();
        meter.state.lock().unwrap().session = Some(session);
        (meter, session)
    }

    /// A child's own tool calls become heartbeats on its row, never tools
    /// of the parent.
    #[test]
    fn child_tool_starts_become_heartbeats() {
        let (meter, session) = meter_with_session();
        let start = ToolActivity::Start {
            name: "grep".into(),
            call_id: Some("c1".into()),
            arguments: None,
        };
        match forward_child_activity("a1", "explore · Find callers", &meter, start) {
            ToolActivity::SubagentProgress {
                id,
                last_tool,
                session_id,
                ..
            } => {
                assert_eq!(id, "a1");
                assert_eq!(last_tool.as_deref(), Some("grep"));
                assert_eq!(session_id, Some(session.to_string()));
            }
            other => panic!("expected a heartbeat, got {other:?}"),
        }
    }

    /// A row that still named a finished tool looked like a tool that hangs.
    #[test]
    fn a_heartbeat_names_the_running_tool_or_says_thinking() {
        let (meter, _) = meter_with_session();
        let doing = |activity: ToolActivity| match forward_child_activity(
            "a1", "explore", &meter, activity,
        ) {
            ToolActivity::SubagentProgress { last_tool, .. } => last_tool.unwrap(),
            other => panic!("expected a heartbeat, got {other:?}"),
        };
        let start = |name: &str| ToolActivity::Start {
            name: name.into(),
            call_id: None,
            arguments: None,
        };
        let done = |name: &str| ToolActivity::Done {
            name: name.into(),
            is_error: false,
            bytes: 1,
            call_id: None,
            output: None,
        };
        assert_eq!(doing(start("glob")), "glob");
        assert_eq!(doing(start("read")), "read");
        assert_eq!(doing(done("read")), "glob");
        assert_eq!(doing(done("glob")), "thinking");
    }

    /// What a tool acts on comes from the child's own message, by call id:
    /// two calls of one tool at once keep theirs.
    #[tokio::test]
    async fn a_heartbeat_names_the_file_or_the_command() {
        let store = MeteredStore {
            inner: Arc::new(InMemoryStore::default()),
            meter: Arc::default(),
            lead: None,
            owner: None,
        };
        let id = store.create_session("child").await.unwrap().id;
        let call = |id: &str, name: &str, args| crate::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        };
        let mut message = crate::Message::assistant("");
        message.tool_calls = vec![
            call("c1", "read", serde_json::json!({"path": "a.rs"})),
            call("c2", "read", serde_json::json!({"path": "b.rs"})),
        ];
        let said = SessionEvent::Message {
            message,
            parent_id: None,
        };
        store.append(id, &said).await.unwrap();
        let doing = |activity| match forward_child_activity("a1", "x", &store.meter, activity) {
            ToolActivity::SubagentProgress { last_title, .. } => last_title,
            other => panic!("expected a heartbeat, got {other:?}"),
        };
        let start = |id: &str| ToolActivity::Start {
            name: "read".into(),
            call_id: Some(id.into()),
            arguments: None,
        };
        assert_eq!(doing(start("c1")).as_deref(), Some("a.rs"));
        assert_eq!(doing(start("c2")).as_deref(), Some("b.rs"));
        let done = |id: &str| ToolActivity::Done {
            name: "read".into(),
            is_error: false,
            bytes: 1,
            call_id: Some(id.into()),
            output: None,
        };
        assert_eq!(doing(done("c2")).as_deref(), Some("a.rs"));
        assert_eq!(doing(done("c1")), None);
    }

    /// The sessions of a child's children pass through its store. Its own
    /// stays its own, or its page would show the work of another.
    #[tokio::test]
    async fn a_childs_session_stays_its_own_when_it_starts_children() {
        let child = Arc::new(MeteredStore {
            inner: Arc::new(InMemoryStore::default()),
            meter: Arc::default(),
            lead: None,
            owner: None,
        });
        let own = child.create_session("child").await.unwrap().id;
        let nested = MeteredStore {
            inner: child.clone(),
            meter: Arc::default(),
            lead: None,
            owner: Some(own),
        };
        let other = nested.create_session("nested").await.unwrap().id;
        assert_eq!(child.meter.session_id(), Some(own));
        assert_eq!(nested.meter.session_id(), Some(other));
        let metas = child.list().await.unwrap();
        let of = |id| metas.iter().find(|m| m.id == id).unwrap().agent_of;
        assert_eq!(of(other), Some(own));
    }

    /// A subagent the child starts is tagged with the child as its parent;
    /// one already tagged keeps its parent.
    #[test]
    fn grandchildren_name_their_parent() {
        let meter = ChildMeter::default();
        let started = |parent_id: Option<&str>| ToolActivity::SubagentStarted {
            id: "g1".into(),
            label: "explore".into(),
            agent: Some("explore".into()),
            parent_id: parent_id.map(str::to_string),
            task: None,
        };
        for (given, expect) in [(None, "a1"), (Some("b2"), "b2")] {
            match forward_child_activity("a1", "general", &meter, started(given)) {
                ToolActivity::SubagentStarted { parent_id, .. } => {
                    assert_eq!(parent_id.as_deref(), Some(expect));
                }
                other => panic!("expected a start, got {other:?}"),
            }
        }
        assert_eq!(
            label_agent("reviewer · Check the diff").as_deref(),
            Some("reviewer")
        );
        assert_eq!(label_agent("").as_deref(), None);
    }

    /// A child that edits the lead's own files leaves the lead's session
    /// what a rewind of it needs.
    #[tokio::test]
    async fn a_childs_checkpoints_reach_the_session_that_started_it() {
        let store = Arc::new(InMemoryStore::default());
        let lead = store.create_session("lead").await.unwrap().id;
        let child = MeteredStore {
            inner: store.clone(),
            meter: Arc::default(),
            lead: Some(lead),
            owner: Some(lead),
        };
        let id = child.create_session("child").await.unwrap().id;
        let task = SessionEvent::Task {
            text: "t".into(),
            attachments: Vec::new(),
        };
        let edit = SessionEvent::Checkpoint {
            path: "a.txt".into(),
            prior_content_b64: Some("b25l".into()),
            event_index: 7,
            uncaptured: false,
        };
        child.append(id, &task).await.unwrap();
        child.append(id, &edit).await.unwrap();
        assert_eq!(store.load(id).await.unwrap().len(), 2);
        let seen = store.load(lead).await.unwrap();
        assert!(
            matches!(&seen[..], [SessionEvent::Checkpoint { path, event_index: 1, .. }] if path == "a.txt"),
            "{seen:?}"
        );
    }

    /// A child's start names its agent and task, and its finish names the
    /// child's own session.
    #[tokio::test]
    async fn the_row_carries_agent_task_and_session() {
        let mut providers: HashMap<String, Arc<dyn crate::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::new(MockProvider::new().then_text("ok")));
        let events: Arc<Mutex<Vec<ToolActivity>>> = Arc::default();
        let seen = Arc::clone(&events);
        let sink: Arc<crate::ToolActivitySink> = Arc::new(move |a: ToolActivity| {
            seen.lock().unwrap().push(a);
        });
        let store = Arc::new(InMemoryStore::default());
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: store.clone(),
            config: EngineConfig {
                on_tool_event: Some(sink),
                ..EngineConfig::default()
            },
        };
        delegate_labeled(
            ChildOwner::for_session(None),
            "explore · Find callers",
            &engine,
            "Find every caller of refresh_token\nand list them",
            None,
            None,
            10_000,
            None,
        )
        .await
        .unwrap();
        let listed = store.list().await.unwrap();
        let events = events.lock().unwrap().clone();
        let ToolActivity::SubagentStarted { agent, task, .. } = &events[0] else {
            panic!("first event is the start: {events:?}");
        };
        assert_eq!(agent.as_deref(), Some("explore"));
        assert_eq!(task.as_deref(), Some("Find every caller of refresh_token"));
        let session = events.iter().find_map(|e| match e {
            ToolActivity::SubagentFinished { session_id, .. } => session_id.clone(),
            _ => None,
        });
        assert_eq!(session, Some(listed[0].id.to_string()));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ToolActivity::Start { .. })),
            "no child tool leaks to the parent"
        );
    }
}
