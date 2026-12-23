//! Work beside a session's conversation, for the user: side questions,
//! recaps, handoffs and subtasks (the engine's half is `teumi_core::side`).

use crate::hub::{SessionHandle, SubtaskSlot};
use crate::ServerState;
use std::sync::Arc;
use teumi_core::{subagent, Engine, Message, SessionEvent, SessionId};
use teumi_protocol::{ConfigPatch, Payload};
use teumi_types::SideTurn;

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
/// was put in one. A `guest` (somebody not at this machine) gets one that asks.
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
    let summary = engine.handoff_state(id, focus).await.map_err(plain)?;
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
    let handle = crate::dispatch::ensure_session_for(state, fresh);
    let config = &engine.config;
    let patch = ConfigPatch {
        model: engine
            .selector
            .pinned()
            .then(|| config.default_model.clone()),
        provider: engine
            .selector
            .pinned()
            .then(|| config.default_provider.clone()),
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
    Ok(Payload::HandoffReady {
        session_id: fresh,
        text: format!("fresh session, with a summary of `{}`", quoted(&old)),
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
    let id = handle.id;
    let done = subagent::subtask(&engine, id, copy, &slot.label, &task).await;
    drop(slot);
    let mut events = Vec::new();
    let text = match done {
        Ok(report) if report.killed => format!("[subtask stopped by the user] {task}"),
        Ok(report) => {
            events.push(SessionEvent::Usage {
                model: format!("subtask ({})", report.model),
                usage: report.usage,
            });
            format!("[subtask finished] {task}\n\n{}", report.brief)
        }
        Err(error) => format!("[subtask failed] {task}\n\n{error}"),
    };
    // Between runs the result joins the conversation at once; a run hears of
    // it before its next model request.
    match handle.fence_for_rewind() {
        Ok(_fence) => {
            events.push(SessionEvent::Message {
                parent_id: None,
                message: Message::user(text),
            });
            append(&engine, id, &events).await;
        }
        Err(_) => {
            teumi_core::jobs::tell(id, text);
            append(&engine, id, &events).await;
        }
    }
}

async fn append(engine: &Engine, id: SessionId, events: &[SessionEvent]) {
    for event in events {
        if let Err(error) = engine.store.append(id, event).await {
            tracing::warn!(session = %id, %error, "a subtask's result is not saved");
        }
    }
}

/// The session's handle, when there is such a session and a model to ask.
async fn opened(state: &Arc<ServerState>, id: SessionId) -> Result<Arc<SessionHandle>, String> {
    if let Some(setup) = state.hub.provider_setup() {
        return Err(setup.reason);
    }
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
