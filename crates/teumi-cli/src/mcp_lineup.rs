//! Which MCP servers there are for a folder: the ones that start, and the
//! others with the reason. The app, `teumi mcp login` and `teumi mcp list`
//! all go by this one list, so that none of them knows of a server that
//! another does not.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use teumi_core::{other_agents, McpServerStatus, McpState};
use teumi_mcp::oauth::TokenStore;

use crate::config::{self, McpServerConfig};
use crate::{mcp_trust, sync};

/// One MCP server to start.
#[derive(Clone)]
pub struct McpStart {
    pub name: String,
    pub server: McpServerConfig,
    /// From the project's files or another coding agent, not config.toml.
    pub from_project: bool,
    /// From the program that drives Teumi over ACP, for one session.
    pub by_client: bool,
}

#[derive(Default)]
pub struct Lineup {
    pub start: Vec<McpStart>,
    /// The ones that do not start, and a second name of one that does.
    pub out: Vec<McpServerStatus>,
}

/// Set by `--no-mcp`, for as long as this process runs: a `/reload` or a
/// `/mcp reconnect` brings none back.
static OFF: AtomicBool = AtomicBool::new(false);

/// `--no-mcp`: from here on there are no servers. Those that an ACP client
/// names for its session are not the user's and still start.
pub fn turn_off() {
    OFF.store(true, Ordering::Relaxed);
}

/// Teumi's own `[mcp.servers]` first, then project servers the user trusted
/// for this workspace (V1), then those they brought in from their other
/// coding agents. On a name clash the first one stays. `working_dir` is the
/// effective one (`--working-dir`), never the process cwd.
pub fn of(cfg: &config::Config, working_dir: &Path) -> Lineup {
    if OFF.load(Ordering::Relaxed) {
        return Lineup::default();
    }
    let place = sync::Place::of(working_dir).ok();
    if let Some(place) = &place {
        sync::follow_plugins(place);
    }
    let sign_ins = TokenStore::default_store().ok();
    let signed_in = |start: &McpStart| {
        let url = start.server.url.as_deref();
        let sign_ins = url.zip(sign_ins.as_ref());
        sign_ins.is_some_and(|(url, store)| store.load(&start.name, url).is_some())
    };
    let start = |from_project| {
        move |(name, server)| McpStart {
            name,
            server,
            from_project,
            by_client: false,
        }
    };
    let own = cfg.mcp.iter().flat_map(|mcp| mcp.servers.clone());
    let mut servers: Vec<McpStart> = own.map(start(false)).collect();
    let configured = mcp_trust::configured_names(cfg);
    let trusted = mcp_trust::trusted_servers(working_dir, &configured);
    servers.extend(trusted.into_iter().map(start(true)));
    let mut out = Vec::new();
    if let Some(place) = place {
        let taken: Vec<String> = servers.iter().map(|s| s.name.clone()).collect();
        let synced = sync::synced(&place, &taken);
        let theirs = synced.ready.into_iter().map(start(true)).collect();
        out = join(&mut servers, theirs, signed_in);
        out.extend(synced.out);
    }
    Lineup {
        start: servers,
        out,
    }
}

/// Adds `theirs` to `servers`. A server that is there by another name does
/// not start twice: its tools would come twice, and it would want two
/// sign-ins. The name with a sign-in stays; with two of them they may be two
/// accounts, and both do.
fn join(
    servers: &mut Vec<McpStart>,
    theirs: Vec<McpStart>,
    signed_in: impl Fn(&McpStart) -> bool,
) -> Vec<McpServerStatus> {
    let first = servers.len();
    let mut second: Vec<(McpStart, String)> = Vec::new();
    for server in theirs {
        let twin = servers
            .iter()
            .position(|s| is_same(&s.server, &server.server));
        let Some(at) = twin else {
            servers.push(server);
            continue;
        };
        let (old, new) = (signed_in(&servers[at]), signed_in(&server));
        let is_old_way = |s: &McpStart| s.server.kind.as_deref() == Some("sse");
        if old && new {
            servers.push(server);
            continue;
        }
        // One of config.toml or the project stays whatever its name.
        let better = new || (!old && is_old_way(&servers[at]) && !is_old_way(&server));
        if at >= first && better {
            let old = std::mem::replace(&mut servers[at], server);
            let runs_as = servers[at].name.clone();
            for (_, name) in second.iter_mut().filter(|(_, name)| *name == old.name) {
                *name = runs_as.clone();
            }
            second.push((old, runs_as));
        } else {
            let runs_as = servers[at].name.clone();
            second.push((server, runs_as));
        }
    }
    let status = |(server, name): (McpStart, String)| McpServerStatus {
        remote: server.server.url.is_some(),
        name: server.name,
        from_project: true,
        signed_in: false,
        note: String::new(),
        state: McpState::Same { name },
    };
    second.into_iter().map(status).collect()
}

/// Whether two definitions are one server: the same program with the same
/// arguments and variables, or the same address with the same headers.
fn is_same(a: &McpServerConfig, b: &McpServerConfig) -> bool {
    // `https://mcp.acme.dev/v1/sse` and `.../v1/mcp` are the old and the new
    // way to one server.
    let address = |server: &McpServerConfig| {
        let url = server.url.as_deref()?.trim_end_matches('/').to_string();
        let end = url.strip_suffix("/sse").or(url.strip_suffix("/mcp"));
        Some(end.map_or(url.clone(), str::to_string))
    };
    let some = |map: &Option<std::collections::BTreeMap<String, String>>| {
        map.clone().filter(|map| !map.is_empty())
    };
    let args = |server: &McpServerConfig| server.args.clone().filter(|args| !args.is_empty());
    address(a) == address(b)
        && some(&a.headers) == some(&b.headers)
        && a.command == b.command
        && args(a) == args(b)
        && some(&a.env) == some(&b.env)
        && a.cwd == b.cwd
}

impl Lineup {
    /// The server called `name`, by that name or the one it runs under.
    pub fn find(&self, name: &str) -> Option<&McpStart> {
        let same = self.out.iter().find_map(|server| match &server.state {
            McpState::Same { name: runs_as } if server.name == name => Some(runs_as.as_str()),
            _ => None,
        });
        let name = same.unwrap_or(name);
        self.start.iter().find(|server| server.name == name)
    }

    /// What to say when there is no `name` that starts.
    pub fn missing(&self, name: &str) -> String {
        let out = self.out.iter().find(|server| server.name == name);
        if let Some(why) = out.and_then(|s| other_agents::left_out_of(s, &self.out)) {
            return why;
        }
        let names: Vec<&str> = self.start.iter().map(|s| s.name.as_str()).collect();
        let names = match names.is_empty() {
            true => "(none)".to_string(),
            false => names.join(", "),
        };
        format!("unknown MCP server `{name}` - set up: {names}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(name: &str, url: &str) -> McpStart {
        McpStart {
            name: name.into(),
            server: McpServerConfig {
                url: Some(url.into()),
                ..McpServerConfig::default()
            },
            from_project: true,
            by_client: false,
        }
    }

    fn joined(theirs: Vec<McpStart>, signed_in: &[&str]) -> (Vec<String>, Vec<(String, String)>) {
        let mut servers = Vec::new();
        let out = join(&mut servers, theirs, |s| {
            signed_in.contains(&s.name.as_str())
        });
        let same = |server: McpServerStatus| match server.state {
            McpState::Same { name } => (server.name, name),
            other => panic!("{other:?}"),
        };
        let names = servers.into_iter().map(|s| s.name).collect();
        (names, out.into_iter().map(same).collect())
    }

    #[test]
    fn a_server_with_two_names_starts_once() {
        let two = || {
            let new = "https://mcp.acme.test/v1/mcp";
            vec![at("atlassian", new), at("jira", new)]
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let (start, same) = joined(two(), &[]);
        assert_eq!(start, ["atlassian"]);
        assert_eq!(same, [pair("jira", "atlassian")]);
        // The one with the sign-in stays.
        let (start, same) = joined(two(), &["jira"]);
        assert_eq!(start, ["jira"]);
        assert_eq!(same, [pair("atlassian", "jira")]);
        // Two sign-ins may be two accounts.
        assert_eq!(joined(two(), &["jira", "atlassian"]).0.len(), 2);
    }

    #[test]
    fn the_new_way_to_a_server_wins_over_the_old_one() {
        let mut old = at("atlassian", "https://mcp.acme.test/v1/sse");
        old.server.kind = Some("sse".into());
        let (start, same) = joined(vec![old, at("jira", "https://mcp.acme.test/v1/mcp/")], &[]);
        assert_eq!(start, ["jira"]);
        assert_eq!(same, [("atlassian".to_string(), "jira".to_string())]);
    }

    #[test]
    fn another_key_or_address_is_another_server() {
        let mut keyed = at("work", "https://mcp.acme.test/mcp");
        keyed.server.headers = Some([("X-Key".to_string(), "a".to_string())].into());
        let mut home = at("home", "https://mcp.acme.test/mcp");
        home.server.headers = Some([("X-Key".to_string(), "b".to_string())].into());
        let other = at("other", "https://mcp.acme.test/two");
        assert_eq!(joined(vec![keyed, home, other], &[]).0.len(), 3);
    }
}
