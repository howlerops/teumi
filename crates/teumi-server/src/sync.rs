//! `/sync`: skills, commands, agents and MCP servers of the user's other
//! coding agents. What reads their files is the host's ([`SyncControl`]).

use crate::dispatch::ServerState;
use crate::mcp::Say;
use std::collections::BTreeMap;
use std::sync::Arc;
use teumi_core::{McpServerStatus, McpState};
use teumi_protocol::{McpAction, Payload, SyncRow, SyncState, SYNC_LOGIN};

/// The id of every main row that is new.
pub const SYNC_ALL: &str = "all";

/// What came of a change.
#[derive(Debug, Default)]
pub struct SyncDone {
    pub text: String,
    /// MCP servers changed: they start again.
    pub servers: bool,
    /// Agent files changed: they are read again.
    pub agents: bool,
    /// Skills the model is not to be told of, and ones that are gone.
    pub hide: Vec<String>,
    pub show: Vec<String>,
    /// There was nothing to change.
    pub nothing: bool,
}

type Rows = dyn Fn() -> anyhow::Result<Vec<SyncRow>> + Send + Sync;
type Set = dyn Fn(&[String], bool) -> anyhow::Result<SyncDone> + Send + Sync;

/// Looks at the other tools' files, and brings something in or takes it out
/// (set by `teumi serve`).
#[derive(Clone)]
pub struct SyncControl {
    pub rows: Arc<Rows>,
    pub set: Arc<Set>,
}

impl std::fmt::Debug for SyncControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SyncControl")
    }
}

/// `change` is what to bring in or take out; none only looks.
pub(crate) async fn act(
    state: &Arc<ServerState>,
    change: Option<(Vec<String>, bool)>,
    say: Say,
) -> Result<Payload, String> {
    let control = state
        .hub
        .sync_control()
        .ok_or("this server cannot do that; use `teumi sync` on its machine")?;
    let mut text = None;
    let login = |ids: &[String]| match ids {
        [id] => id.strip_prefix(SYNC_LOGIN).map(str::to_string),
        _ => None,
    };
    if let Some(name) = change.as_ref().and_then(|(ids, _)| login(ids)) {
        let done = crate::mcp::act(state, McpAction::Login, name, say).await?;
        if let Payload::Note { text: said } = done {
            text = Some(said);
        }
    } else if let Some((ids, on)) = change {
        let set = Arc::clone(&control.set);
        let done = blocking(move || set(&ids, on)).await?;
        let skills = state.hub.skills();
        if !(done.hide.is_empty() && done.show.is_empty()) {
            done.hide
                .iter()
                .for_each(|name| skills.set_hidden(name, true));
            done.show
                .iter()
                .for_each(|name| skills.set_hidden(name, false));
            crate::tasks::persist_hidden_skills(&skills.hidden())
                .map_err(|e| format!("could not save it: {e:#}"))?;
        }
        let mut said = done.text;
        if done.servers || done.agents {
            if done.servers {
                say("starting the MCP servers (a new one is downloaded first)".into());
            }
            crate::workspace::reload(&state.hub, &state.working_dir)
                .await
                .map_err(|e| format!("{said}, but nothing was read again: {e:#}"))?;
        }
        // "Nothing new" hides nothing that is here and does not work.
        if done.servers || done.nothing {
            let trouble = crate::mcp::trouble(state);
            if !trouble.is_empty() {
                said = format!("{said}. {trouble}");
            }
        }
        text = Some(said);
    }
    let mut rows = blocking(move || (control.rows)()).await?;
    let servers = crate::mcp::servers(state);
    let failed = state.hub.mcp_not_signed_in().clone();
    rows.iter_mut()
        .for_each(|row| stands(row, &servers, &failed));
    Ok(Payload::Sync {
        rows,
        text,
        command_rows: crate::workspace::command_rows(&state.working_dir, &state.hub.skills()),
    })
}

/// Puts on the row of a server that was brought in how it stands: on is not
/// yet running.
fn stands(row: &mut SyncRow, servers: &[McpServerStatus], failed: &BTreeMap<String, String>) {
    let name = row.id.strip_prefix("mcp:");
    let Some(name) = name.and_then(|id| id.rsplit('/').next()) else {
        return;
    };
    if row.state != SyncState::On {
        return;
    }
    let server = servers.iter().find(|server| server.name == name);
    let what = match server.map(|server| &server.state) {
        Some(McpState::Ready { .. }) => match server.map(|server| server.note.as_str()) {
            None | Some("") => return,
            Some(note) => format!("works with {note}"),
        },
        Some(McpState::SignIn) => {
            row.sign_in = name.to_string();
            match failed.get(name) {
                Some(why) => format!("needs your sign-in; the last one did not work: {why}"),
                None => match server.map(|server| server.note.as_str()) {
                    None | Some("") => "needs your sign-in".to_string(),
                    Some(note) => format!("needs your sign-in: {note}"),
                },
            }
        }
        Some(McpState::Starting) => "starting".into(),
        Some(McpState::Failed { reason }) => format!("not running: {reason}"),
        Some(McpState::Same { name }) => format!("the same server as {name}, which runs for both"),
        // Brought in by `teumi sync` meanwhile.
        Some(McpState::Known { .. }) | None => "not started yet: /reload".into(),
    };
    row.detail = teumi_view::sanitize_display(&what);
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
