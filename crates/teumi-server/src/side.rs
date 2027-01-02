//! Work beside a session's conversation, for the user: side questions,
//! recaps, handoffs and subtasks (the engine's half is `teumi_core::side`).

use crate::hub::{SessionHandle, SubtaskSlot};
use crate::ServerState;
use std::sync::Arc;
use teumi_core::changes::{self, Checkout};
use teumi_core::review::{self, Focus};
use teumi_core::subagent::{self, ExploreReport};
use teumi_core::{
    Engine, Message, Role, SessionEvent, SessionId, SessionMeta, NOTHING_TO_HAND_OVER,
};
use teumi_protocol::{ConfigPatch, Payload};
use teumi_types::SideTurn;
use teumi_view::SwarmRow;

/// Characters of a title or a task quoted in a note.
const QUOTED_CHARS: usize = 60;

/// Answer a side question. A failure is an answer too: the client shows it
/// where the question waits.
pub async fn btw(
    state: &Arc<ServerState>,
    id: SessionId,
    question: String,
    earlier: &[SideTurn],
) -> Payload {
    let answered = async {
        if question.trim().is_empty() {
            return Err("the question is empty".to_string());
        }
        let engine = opened(state, id).await?.engine_cell().clone();
        engine
            .side_question(id, earlier, &question)
            .await
            .map_err(plain)
    }
    .await;
    let (answer, error) = match answered {
        Ok(answer) => (answer, None),
        Err(error) => (String::new(), Some(error)),
    };
    Payload::BtwAnswer {
        question,
        answer,
        error,
    }
}

pub async fn recap(state: &Arc<ServerState>, id: SessionId) -> Result<Payload, String> {
    let engine = opened(state, id).await?.engine_cell().clone();
    let text = engine.recap(id).await.map_err(plain)?;
    Ok(Payload::Note { text })
}

/// Make a fresh session that starts from a summary of this one, on the same
/// model, effort and style, and in the stricter approval mode when the session
/// was put in one. Its loop or schedule goes along. A `guest` (somebody not at
/// this machine) gets one that asks.
pub async fn handoff(
    state: &Arc<ServerState>,
    id: SessionId,
    focus: Option<&str>,
    guest: bool,
) -> Result<Payload, String> {
    if state.tasks.get(&id).is_some() {
        return Err("this session works in its own worktree; use /compact here".to_string());
    }
    let engine = opened(state, id).await?.engine_cell().clone();
    let summary = match engine.handoff_state(id, focus).await {
        Ok(summary) => summary,
        // Nothing went wrong: the conversation has not begun.
        Err(teumi_core::Error::Session(text)) if text == NOTHING_TO_HAND_OVER => {
            return Ok(Payload::Note { text });
        }
        Err(error) => return Err(plain(error)),
    };
    let metas = state.store.list().await.map_err(plain)?;
    let old = metas
        .into_iter()
        .find(|meta| meta.id == id)
        .map(|meta| meta.title)
        .unwrap_or_default();
    let title = match focus {
        Some(focus) => quoted(focus),
        None => format!(
            "{} (continued)",
            quoted(old.trim_end_matches(" (continued)"))
        ),
    };
    let fresh = state.store.create_session(&title).await.map_err(plain)?.id;
    state.store.append(fresh, &summary).await.map_err(plain)?;
    let events = state.store.load(id).await.map_err(plain)?;
    let events = teumi_core::branch::live_events(&events);
    let plan = teumi_types::newest_plan(&events);
    // Steps that are all done are part of the summary.
    if plan.iter().any(|item| !item.is_done()) {
        let plan = SessionEvent::Plan {
            items: plan.to_vec(),
        };
        state.store.append(fresh, &plan).await.map_err(plain)?;
    }
    let plan_state = state.store.saved_plan_state(id);
    if let Err(error) = state.store.save_plan_state(fresh, plan_state) {
        tracing::warn!(session = %fresh, %error, "a handoff does not go on planning");
    }
    // It goes on in the same folder.
    if let Some(folder) = state.store.saved_folder(id) {
        if let Err(error) = state.store.save_folder(fresh, folder) {
            tracing::warn!(session = %fresh, %error, "a handoff goes on in the server's folder");
        }
    }
    let handle = crate::dispatch::ensure_session_for(state, fresh);
    let config = &engine.config;
    let pick = state.store.saved_model_pick(id);
    let patch = ConfigPatch {
        model: pick.as_ref().map(|pick| pick.model.clone()),
        provider: pick.map(|pick| pick.provider),
        goal: state.store.saved_goal(id),
        style: config.style.as_ref().map(|style| style.name.clone()),
        effort: config.effort,
        approval_mode: state
            .store
            .saved_approval_mode(id)
            .map(crate::hub::mode_wire),
        ..ConfigPatch::default()
    };
    if let Err(error) = handle.apply_config(&patch) {
        tracing::warn!(session = %fresh, %error, "a handoff keeps the default settings");
    }
    if guest {
        handle.hold_for_guest();
    }
    let old = quoted(&old);
    let mut text = format!("fresh session, with a summary of `{old}`");
    // Last: whatever fails before leaves it running where it was.
    match crate::wake::move_to(state, id, fresh, crate::wake::system_clock()) {
        Ok(None) => {}
        Ok(Some(wire)) if wire.rounds > 0 => text.push_str("; the loop goes on here"),
        Ok(Some(_)) => text.push_str("; what was scheduled runs here"),
        Err(error) => {
            tracing::warn!(session = %fresh, %error, "a handoff leaves the wake behind");
            text.push_str(&format!("; what was scheduled stays in `{old}`"));
        }
    }
    Ok(Payload::HandoffReady {
        session_id: fresh,
        text,
    })
}

/// Levels of sub-agents under a session (a sub-agent may start its own).
const AGENT_LEVELS: usize = 4;

/// Sub-agents of a reopened session whose logs are read, the newest.
const EARLIER_AGENTS: usize = 30;

/// The sub-agents an earlier server process ran for `id`, oldest first. Their
/// rows are gone with it, but each has a session of its own.
pub async fn earlier_agents(state: &Arc<ServerState>, id: SessionId) -> Vec<SwarmRow> {
    let Ok(metas) = state.store.list().await else {
        return Vec::new();
    };
    let mut family = vec![id];
    let mut found: Vec<&SessionMeta> = Vec::new();
    for _ in 0..AGENT_LEVELS {
        let of = |meta: &&SessionMeta| meta.agent_of.is_some_and(|lead| family.contains(&lead));
        let next: Vec<&SessionMeta> = metas.iter().filter(of).collect();
        family = next.iter().map(|meta| meta.id).collect();
        found.extend(next);
    }
    found.sort_by_key(|meta| meta.created_at);
    let skip = found.len().saturating_sub(EARLIER_AGENTS);
    let mut rows = Vec::new();
    for meta in found.into_iter().skip(skip) {
        if let Ok(log) = state.store.load(meta.id).await {
            rows.push(row_of(meta, id, &log));
        }
    }
    rows
}

/// Where a sub-agent's own work begins in its log. A `/subtask` starts from a
/// copy of the conversation: its own begins at what it was told.
fn own_work(log: &[SessionEvent]) -> usize {
    let told = |event: &SessionEvent| {
        matches!(event, SessionEvent::Task { text, .. }
            if text.starts_with(teumi_types::SUBTASK_TASK_PREFIX))
    };
    log.iter().rposition(told).unwrap_or(0)
}

/// The row of a sub-agent of `lead` that is over, from its log.
fn row_of(meta: &SessionMeta, lead: SessionId, log: &[SessionEvent]) -> SwarmRow {
    let named = meta.id.to_string();
    let mut row = SwarmRow {
        id: named.clone(),
        label: meta.title.clone(),
        session_id: Some(named),
        parent_id: meta
            .agent_of
            .filter(|of| *of != lead)
            .map(|of| of.to_string()),
        ..SwarmRow::default()
    };
    let (mut tasks, mut answered) = (0, false);
    for event in &log[own_work(log)..] {
        match event {
            SessionEvent::Task { text, .. } => {
                tasks += 1;
                answered = false;
                let asked = teumi_types::agent_task(text).lines().next();
                row.task = asked.map(quoted).filter(|task| !task.is_empty());
            }
            SessionEvent::Usage { usage, .. } => row.tokens += usage.total(),
            SessionEvent::TurnTrace { turn, .. } => row.turns = row.turns.max(*turn),
            SessionEvent::Message { message, .. } => {
                answered = message.role == Role::Assistant && message.tool_calls.is_empty();
            }
            _ => {}
        }
    }
    // A `/subtask` has its label for a title; others the first words they got.
    if let Some(task) = row.task.clone().filter(|_| !row.label.contains(" · ")) {
        row.label = task;
    }
    // One that was cut off has no last answer.
    row.done = Some(answered);
    // From its first event to its last answer. That says nothing about one
    // that was cut off, or that slept until it got a second task.
    let ran = meta.updated_at.as_millisecond() - meta.created_at.as_millisecond();
    row.ms = u64::try_from(ran).ok().filter(|_| answered && tasks == 1);
    row
}

/// What the sub-agent whose session is `agent` did after the first `after`
/// events of its log. Only a sub-agent of `id`, or one of theirs, is read.
pub async fn agent_log(
    state: &Arc<ServerState>,
    id: SessionId,
    agent: SessionId,
    after: u64,
) -> Result<Payload, String> {
    let handle = opened(state, id).await?;
    let named = agent.to_string();
    let live = handle
        .live_state()
        .subagents
        .iter()
        .any(|row| row.session_id.as_deref() == Some(named.as_str()));
    if !live {
        let metas = state.store.list().await.map_err(plain)?;
        let lead = |of: SessionId| metas.iter().find(|m| m.id == of).and_then(|m| m.agent_of);
        let mut leads = std::iter::successors(lead(agent), |of| lead(*of)).take(AGENT_LEVELS);
        if !leads.any(|lead| lead == id) {
            return Err("that is no helper of this session".to_string());
        }
    }
    let mut count = state.store.event_count(agent).await.map_err(plain)?;
    let mut events = Vec::new();
    if count > after {
        let log = state.store.load(agent).await.map_err(plain)?;
        count = log.len() as u64;
        let own = own_work(&log);
        let from = usize::try_from(after).unwrap_or(usize::MAX).max(own);
        events = crate::rewind::wire_events(log.get(from..).unwrap_or_default());
        // What a file held before an edit is for a rewind, not for a page.
        events.retain(|event| !matches!(event, SessionEvent::Checkpoint { .. }));
        events = handle.secrets().clean(&events).unwrap_or(events);
    }
    Ok(Payload::AgentLog {
        session_id: id,
        agent,
        after,
        count,
        events,
    })
}

/// Start a copy of the session's agent on `task`, beside it.
pub async fn subtask(
    state: &Arc<ServerState>,
    id: SessionId,
    task: &str,
) -> Result<String, String> {
    let task = task.trim();
    if task.is_empty() {
        return Err("say what the subtask is to do".to_string());
    }
    let handle = opened(state, id).await?;
    if state.store.event_count(id).await.map_err(plain)? == 0 {
        return Err("there is no conversation to know yet; just send the task".to_string());
    }
    let label = subagent::subtask_label(task);
    let slot = handle.subtask_slot(label.clone())?;
    let copy = state.store.fork(id).await.map_err(plain)?;
    if let Err(error) = state.store.update_meta(copy, Some(label), None).await {
        tracing::warn!(session = %copy, %error, "a subtask keeps its fork title");
    }
    if let Err(error) = state.store.set_agent_of(copy, id).await {
        tracing::warn!(session = %copy, %error, "a subtask counts twice in the totals");
    }
    let engine = handle.engine_cell().clone();
    let note = format!("subtask started: {}", quoted(task));
    tokio::spawn(work(handle, engine, slot, copy, task.to_string()));
    Ok(note)
}

async fn work(
    handle: Arc<SessionHandle>,
    engine: Engine,
    slot: SubtaskSlot,
    copy: SessionId,
    task: String,
) {
    let done = subagent::subtask(&engine, handle.id, copy, &slot.label, &task).await;
    drop(slot);
    let text = match &done {
        Ok(report) if report.killed => format!("[subtask stopped by the user] {task}"),
        Ok(report) => format!("[subtask finished] {task}\n\n{}", report.brief),
        Err(error) => format!("[subtask failed] {task}\n\n{error}"),
    };
    settle(&handle, &engine, "subtask", done.ok(), text).await;
}

/// Tell the conversation what came of work beside it, and log its cost.
async fn settle(
    handle: &Arc<SessionHandle>,
    engine: &Engine,
    what: &str,
    report: Option<ExploreReport>,
    text: String,
) {
    let id = handle.id;
    let cost = report.map(|report| SessionEvent::Usage {
        model: format!("{what} ({})", report.model),
        usage: report.usage,
    });
    // Between runs the result joins the conversation at once; a run hears of
    // it before its next model request.
    let fence = handle.fence_for_rewind();
    let message = match fence {
        Ok(_) => Some(SessionEvent::Message {
            parent_id: None,
            message: Message::user(text),
        }),
        Err(_) => {
            teumi_core::jobs::tell(id, text);
            None
        }
    };
    for event in cost.iter().chain(&message) {
        if let Err(error) = engine.store.append(id, event).await {
            tracing::warn!(session = %id, %error, "a side result is not saved");
        }
    }
}

/// The word that makes a `/review` look for security problems only.
const SECURITY: &str = "security";

/// Start a reviewer on the change `what` names, beside the session.
pub async fn review(
    state: &Arc<ServerState>,
    id: SessionId,
    what: &str,
) -> Result<Payload, String> {
    let handle = opened(state, id).await?;
    let engine = handle.engine_beside();
    let dir = engine.config.working_dir.clone();
    let (focus, what) = match what.trim().split_once(char::is_whitespace) {
        Some((SECURITY, rest)) => (Focus::Security, rest),
        None if what.trim() == SECURITY => (Focus::Security, ""),
        _ => (Focus::Everything, what),
    };
    let (target, note) = changes::split_target(&dir, what).await;
    let change = changes::read(&dir, &target, review::MAX_DIFF_BYTES).await?;
    let label = subagent::child_label(teumi_types::REVIEW_AGENT, Some(&change.title), "");
    let slot = handle.subtask_slot(label)?;
    // Another commit's files are read from a checkout of their own.
    let checkout = match &change.head {
        Some(sha) => Some(Checkout::of(&dir, sha).await?),
        None => None,
    };
    let kind = match focus {
        Focus::Security => "security review",
        Focus::Everything => "review",
    };
    // The rules of the folder here, not of a change from elsewhere.
    let rules = review::project_review_rules(&dir);
    let text = format!("{kind} started: {}", quoted(&change.title));
    tokio::spawn(async move {
        let done = subagent::target_review(
            &engine,
            id,
            &slot.label,
            &review::target_review_prompt(&change, &rules, &note),
            focus,
            checkout.as_ref().map_or(dir.as_path(), Checkout::path),
            // Tests and builds run only on what is on disk here already.
            checkout.is_none(),
        )
        .await;
        drop((slot, checkout));
        let text = match &done {
            Ok(report) if report.killed => {
                format!("[review stopped by the user] {}", change.title)
            }
            Ok(report) => review::target_review_report(&change, &report.brief),
            Err(error) => format!("[review failed] {}\n\n{error}", change.title),
        };
        settle(&handle, &engine, "/review", done.ok(), text).await;
    });
    Ok(Payload::Note { text })
}

/// Bytes of a diff a client shows.
const SHOWN_DIFF_BYTES: usize = 400 * 1024;

pub async fn diff(state: &Arc<ServerState>, id: SessionId, what: &str) -> Result<Payload, String> {
    let dir = known(state, id).await?.working_dir();
    let change = changes::read(&dir, what, SHOWN_DIFF_BYTES).await?;
    Ok(Payload::Diff {
        title: change.title,
        diff: change.diff,
        cut: change.cut,
    })
}

/// The session's handle, when there is such a session and a model to ask.
pub(crate) async fn opened(
    state: &Arc<ServerState>,
    id: SessionId,
) -> Result<Arc<SessionHandle>, String> {
    match state.hub.provider_setup() {
        Some(setup) => Err(setup.reason),
        None => known(state, id).await,
    }
}

pub(crate) async fn known(
    state: &Arc<ServerState>,
    id: SessionId,
) -> Result<Arc<SessionHandle>, String> {
    state
        .store
        .event_count(id)
        .await
        .map_err(|e| format!("no such session {id}: {e}"))?;
    Ok(crate::dispatch::ensure_session_for(state, id))
}

fn plain(error: teumi_core::Error) -> String {
    match error {
        teumi_core::Error::Session(text) => text,
        other => other.to_string(),
    }
}

fn quoted(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= QUOTED_CHARS {
        return line;
    }
    let cut: String = line.chars().take(QUOTED_CHARS).collect();
    format!("{}...", cut.trim_end())
}
