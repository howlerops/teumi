//! `/mcp` and `/browser`: how the MCP servers stand, sign-in, sign-out and a
//! fresh start. What touches config.toml, the browser and the sign-in store is
//! the host's ([`McpControl`]).

use crate::dispatch::ServerState;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use teumi_core::mcp_set::McpSet;
use teumi_core::{McpServerStatus, McpState};
use teumi_protocol::{McpAction, Payload};
use teumi_view::{compact_tokens, sanitize_display};

/// How long the word on servers that do not run waits for a slow one.
const START_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Tells the user something while the work goes on.
pub type Say = Arc<dyn Fn(String) + Send + Sync>;

type ControlFuture = Pin<Box<dyn Future<Output = anyhow::Result<McpDone>> + Send>>;

/// What came of it.
pub struct McpDone {
    pub text: String,
    /// The servers have to start again for it to count.
    pub restart: bool,
}

/// Sign-in, sign-out and the browser's server entry (set by `teumi serve`).
/// The name is the server's, or for `browser` what the user typed.
#[derive(Clone)]
pub struct McpControl(pub Arc<dyn Fn(McpAction, String, Say) -> ControlFuture + Send + Sync>);

impl std::fmt::Debug for McpControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpControl")
    }
}

pub(crate) async fn act(
    state: &Arc<ServerState>,
    action: McpAction,
    name: String,
    say: Say,
) -> Result<Payload, String> {
    let name = name.trim().to_string();
    let mut text = String::new();
    let mut restart = action == McpAction::Reconnect;
    if !restart {
        let control = state
            .hub
            .mcp_control()
            .ok_or("this server cannot do that; use `teumi mcp` on its machine")?;
        let done = (control.0)(action, name.clone(), Arc::clone(&say))
            .await
            .map_err(|e| format!("{e:#}"))?;
        (text, restart) = (done.text, done.restart);
    }
    if restart {
        say("starting the MCP servers (a new one is downloaded first)".into());
        crate::workspace::reload(&state.hub, &state.working_dir)
            .await
            .map_err(|e| {
                format!(
                    "{text}{}the MCP servers did not start again: {e:#}",
                    gap(&text)
                )
            })?;
        let all = servers(state);
        let one: Vec<McpServerStatus> = all.iter().filter(|s| s.name == name).cloned().collect();
        let shown = if one.is_empty() { &all[..] } else { &one[..] };
        text = format!("{text}{}{}", gap(&text), short(shown));
    }
    Ok(Payload::Note { text })
}

fn gap(text: &str) -> &'static str {
    if text.is_empty() {
        ""
    } else {
        ". "
    }
}

pub(crate) fn servers(state: &ServerState) -> Vec<McpServerStatus> {
    let engine = state.hub.template();
    engine.map_or_else(Vec::new, |engine| engine.tools.mcp().servers())
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// One line on each server.
fn state_words(server: &McpServerStatus) -> String {
    match &server.state {
        McpState::Starting => "starting".into(),
        McpState::Ready { tools, .. } => format!("ready, {}", plural(tools.len(), "tool")),
        McpState::SignIn => format!("wants a sign-in: /mcp login {}", server.name),
        McpState::Failed { reason } => format!("not running: {reason}"),
        McpState::Same { name } => format!("the same server as {name}, which runs for both"),
        McpState::Known { from } => format!("in {from}, not brought in: /sync"),
    }
}

/// Which servers the user wants and does not have, each with the reason and
/// the next step, a sentence to each.
pub(crate) fn trouble_of(servers: &[McpServerStatus]) -> String {
    let starting = servers.iter().filter(|s| s.state == McpState::Starting);
    let starting: Vec<&str> = starting.map(|s| s.name.as_str()).collect();
    let mut parts: Vec<String> = Vec::new();
    if !starting.is_empty() {
        parts.push(format!("Still starting: {}", starting.join(", ")));
    }
    parts.extend(servers.iter().filter_map(|server| {
        let name = &server.name;
        match &server.state {
            McpState::SignIn => Some(format!("{name} needs a sign-in: /mcp login {name}")),
            McpState::Failed { reason } => Some(format!("{name} is not running: {reason}")),
            _ => None,
        }
    }));
    sanitize_display(&parts.join(". "))
}

fn short(servers: &[McpServerStatus]) -> String {
    if servers.is_empty() {
        return "no MCP servers".into();
    }
    let lines: Vec<String> = servers
        .iter()
        .map(|s| sanitize_display(&format!("{}: {}", s.name, state_words(s))))
        .collect();
    lines.join("; ")
}

/// [`trouble_of`] the servers that sessions have now.
pub(crate) fn trouble(state: &ServerState) -> String {
    trouble_of(&servers(state))
}

/// Tells the user once in the life of this server which MCP servers do not
/// run, when all have started or not. Nothing waits for it.
pub(crate) fn tell_trouble(state: &Arc<ServerState>, say: Say) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let Some(mcp) = state.hub.template().map(|e| Arc::clone(e.tools.mcp())) else {
            return;
        };
        // Not before the window has its session: what is said of that takes
        // the same line.
        let shown = tokio::time::sleep(std::time::Duration::from_millis(1500));
        tokio::join!(mcp.wait(Some(START_WAIT), McpSet::is_settled), shown);
        let text = trouble_of(&mcp.servers());
        if !text.is_empty() && state.hub.first_mcp_trouble() {
            say(text);
        }
    });
}

/// The `/mcp` page.
pub(crate) fn page(mcp: &McpSet) -> String {
    if mcp.is_looking() {
        return "Looking up the MCP servers. Open this page again in a moment.\n".into();
    }
    let (known, servers): (Vec<_>, Vec<_>) = mcp
        .servers()
        .into_iter()
        .partition(|s| matches!(s.state, McpState::Known { .. }));
    if servers.is_empty() && known.is_empty() {
        return "No MCP servers are set up.\n\n/browser on gives the agent a browser.\n/sync \
                brings in those of your other coding agents.\nOther servers go into config.toml as [mcp.servers.<name>], with a command or a url.\n"
            .into();
    }
    let width = servers
        .iter()
        .map(|s| s.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::from("# servers\n");
    for server in &servers {
        let line = format!("{:<width$}  {}", server.name, state_words(server));
        out.push_str(&format!("{}\n", sanitize_display(&line)));
    }
    let one = |server: &&McpServerStatus| !matches!(server.state, McpState::Same { .. });
    for server in servers.iter().filter(one) {
        out.push_str(&format!("\n# {}\n", sanitize_display(&server.name)));
        let place = if server.remote {
            "over the network"
        } else {
            "a program on this machine"
        };
        let origin = if server.from_project {
            "the project's files or another coding agent's"
        } else {
            "config.toml"
        };
        out.push_str(&format!("{place}, from {origin}\n"));
        if server.name == "chrome" && !server.remote {
            out.push_str(
                "joins your running Chrome (144 or newer) once you allow remote debugging at \
                 chrome://inspect/#remote-debugging\n",
            );
        }
        if server.signed_in {
            out.push_str("signed in through the browser\n");
        }
        if let McpState::Ready { tools, tokens } = &server.state {
            out.push_str(&format!(
                "about {} tokens if the agent read every description; it looks them up one by \
                 one instead\n",
                compact_tokens(*tokens)
            ));
            for tool in tools {
                out.push_str(&format!("  {}\n", sanitize_display(tool)));
            }
        }
    }
    if !known.is_empty() {
        out.push_str("\n# not brought in\n");
        for server in &known {
            let line = format!("{}  {}", server.name, state_words(server));
            out.push_str(&format!("{}\n", sanitize_display(&line)));
        }
    }
    out.push_str(
        "\n/mcp reconnect starts them all again. /mcp login <name> and /mcp logout <name> are \
         for servers with a sign-in in the browser.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_says_how_each_server_stands() {
        let server = |name: &str, state| McpServerStatus {
            name: name.into(),
            remote: name == "tracker",
            from_project: false,
            signed_in: false,
            state,
        };
        let tools = vec!["open".to_string(), "click".to_string()];
        let all = vec![
            server("new", McpState::Starting),
            server(
                "chrome",
                McpState::Ready {
                    tools,
                    tokens: 8200,
                },
            ),
            server("tracker", McpState::SignIn),
            server(
                "old",
                McpState::Failed {
                    reason: "no such\u{1b}[31m program".into(),
                },
            ),
        ];
        let set = McpSet::looking();
        assert!(page(&set).contains("Looking up"));
        set.list(all);
        let text = page(&set);
        assert!(text.contains("new      starting\n"), "{text}");
        assert!(text.contains("chrome   ready, 2 tools\n"), "{text}");
        assert!(
            text.contains("tracker  wants a sign-in: /mcp login tracker\n"),
            "{text}"
        );
        assert!(text.contains("old      not running: no such"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
        assert!(text.contains("  click\n"), "{text}");
        assert!(page(&McpSet::default()).contains("/browser on"));
    }
}
