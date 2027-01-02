//! `/rewind`: where a session can go back to, and going there (the work is
//! [`teumi_core::rewind`]'s).

use crate::hub::SessionHandle;
use crate::ServerState;
use std::sync::Arc;
use teumi_core::fsguard;
use teumi_core::rewind::{rewind_points, rewind_to, Rewind, RewindScope};
use teumi_core::{SessionEvent, SessionId};
use teumi_protocol::{Payload, RewindPointWire};

/// Rows of one `rewind_points` answer, and characters of a row's message.
const MAX_ROWS: usize = 500;
const TEXT_CHARS: usize = 200;

/// The conversation of a log as clients get it: without what rewinds left
/// behind and without what only the server needs (H7b-2).
pub fn wire_events(events: &[SessionEvent]) -> Vec<SessionEvent> {
    let mut events = teumi_core::branch::live_events(events).into_owned();
    events.retain(|event| !event.is_log_only());
    events
        .iter_mut()
        .for_each(SessionEvent::strip_provider_blocks);
    events
}

pub async fn point_rows(
    state: &Arc<ServerState>,
    id: SessionId,
) -> teumi_core::Result<Vec<RewindPointWire>> {
    let events = state.store.load(id).await?;
    let dir = crate::dispatch::ensure_session_for(state, id).working_dir();
    // It reads every file the session changed.
    let folder = dir.clone();
    fsguard::run_within(&folder, fsguard::READ_LIMIT, move || rows(&events, &dir))
        .await
        .map_err(|e| teumi_core::Error::Session(e.to_string()))
}

fn rows(events: &[SessionEvent], dir: &std::path::Path) -> Vec<RewindPointWire> {
    rewind_points(events, dir)
        .into_iter()
        .take(MAX_ROWS)
        .map(|point| RewindPointWire {
            at: point.at,
            text: teumi_view::sanitize_display(
                &point
                    .text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(TEXT_CHARS)
                    .collect::<String>(),
            ),
            turn: point.turn,
            branch: point.branch,
            files: point.files,
        })
        .collect()
}

/// Go back, then show every attached client the session as it is now.
pub async fn rewind(
    state: &Arc<ServerState>,
    id: SessionId,
    at: u64,
    scope: RewindScope,
) -> Result<Payload, String> {
    let handle = crate::dispatch::ensure_session_for(state, id);
    // No run may start (and none may be active) until this is done.
    let _fence = handle.fence_for_rewind()?;
    handle.no_subtasks()?;
    let dir = handle.working_dir();
    let done = rewind_to(state.store.as_ref(), id, &dir, at, scope)
        .await
        .map_err(|e| match e {
            teumi_core::Error::Session(text) => text,
            other => other.to_string(),
        })?;
    // Back before a move, the conversation thinks of the folder it was in
    // then, and the chat stays in the one it is in.
    let log = state.store.load(id).await.map_err(|e| e.to_string())?;
    let engine = handle.engine_cell().clone();
    engine
        .tell_folder(id, &log)
        .await
        .map_err(|e| e.to_string())?;
    show(state, &handle).await?;
    handle.refresh_context().await;
    handle.refresh_workspace_detached();
    Ok(Payload::Rewound {
        session_id: id,
        text: rewound_text(&done, scope),
        prompt: done.prompt,
    })
}

/// Send every attached client the conversation again, as it is now.
pub(crate) async fn show(
    state: &Arc<ServerState>,
    handle: &Arc<SessionHandle>,
) -> Result<(), String> {
    let (_guard, events) = state
        .store
        .load_snapshot_locked(handle.id)
        .await
        .map_err(|e| e.to_string())?;
    handle.publish_snapshot(wire_events(&events));
    Ok(())
}

/// The same after a change that left the conversation as it was: a plan that
/// waits goes on waiting.
pub(crate) async fn show_again(
    state: &Arc<ServerState>,
    handle: &Arc<SessionHandle>,
) -> Result<(), String> {
    let (_guard, events) = state
        .store
        .load_snapshot_locked(handle.id)
        .await
        .map_err(|e| e.to_string())?;
    handle.publish_hidden(wire_events(&events));
    Ok(())
}

fn rewound_text(done: &Rewind, scope: RewindScope) -> String {
    const NAMED: usize = 5;
    let list = |files: &[String]| {
        let mut names = files[..files.len().min(NAMED)].join(", ");
        if files.len() > NAMED {
            names.push_str(&format!(" and {} more", files.len() - NAMED));
        }
        names
    };
    let mut text = match (scope.conversation, done.files.as_slice()) {
        (true, []) => "conversation rewound".to_string(),
        (true, files) => format!("conversation rewound; files put back: {}", list(files)),
        (false, files) => format!("files put back: {}", list(files)),
    };
    if scope.files && !done.kept.is_empty() {
        text.push_str(&format!("; left as they are: {}", list(&done.kept)));
    }
    text
}
