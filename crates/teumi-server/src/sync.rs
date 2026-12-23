//! `/sync`: skills, commands, agents and MCP servers of the user's other
//! coding agents. What reads their files is the host's ([`SyncControl`]).

use crate::dispatch::ServerState;
use crate::mcp::Say;
use std::sync::Arc;
use teumi_protocol::{Payload, SyncRow};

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
    if let Some((ids, on)) = change {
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
        if done.servers {
            let trouble = crate::mcp::trouble(state);
            if !trouble.is_empty() {
                said = format!("{said}. {trouble}");
            }
        }
        text = Some(said);
    }
    let rows = blocking(move || (control.rows)()).await?;
    Ok(Payload::Sync {
        rows,
        text,
        command_rows: crate::workspace::command_rows(&state.working_dir, &state.hub.skills()),
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
