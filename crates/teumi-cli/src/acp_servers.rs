//! The MCP servers that an ACP client names when it starts or loads a session
//! (`mcpServers` of `session/new` and `session/load`). What the client sends
//! along (headers, variables) stays in memory: nothing here writes or logs
//! it, and an error names the server and the field, never a value.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use teumi_core::mcp_set::McpSet;

use crate::config::McpServerConfig;
use crate::mcp_lineup::McpStart;

/// Most characters of a server's name: a provider takes 64 for the name of a
/// tool, which has the server's in it.
const MAX_NAME: usize = 32;

/// The servers in `params`, to start in `cwd`. None when the field is absent
/// or null; an error when one cannot be read.
pub fn of(params: &Value, cwd: &Path) -> Result<Vec<McpStart>, String> {
    let mut servers: Vec<McpStart> = Vec::new();
    for (at, entry) in list(params, "mcpServers")?.iter().enumerate() {
        let said = text(entry, "name").map_err(|why| format!("mcpServers[{at}]: {why}"))?;
        let server = read(entry, cwd).map_err(|why| format!("mcpServers[{at}]: {why}"))?;
        let name = tool_name(said);
        if name.is_empty() {
            return Err(format!("mcpServers[{at}]: `name` has no letter or digit"));
        }
        // Two that look alike keep their tools apart.
        let mut only = name.clone();
        let mut n = 2;
        while servers.iter().any(|s| s.name == only) {
            only = format!("{name}_{n}");
            n += 1;
        }
        servers.push(McpStart {
            name: only,
            server,
            from_project: false,
            by_client: true,
        });
    }
    Ok(servers)
}

fn read(entry: &Value, cwd: &Path) -> Result<McpServerConfig, String> {
    let kind = match entry.get("type") {
        None => "stdio",
        Some(kind) => kind.as_str().unwrap_or(""),
    };
    match kind {
        "stdio" => {
            let args = list(entry, "args")?.iter().map(|arg| match arg {
                Value::String(arg) => Ok(arg.clone()),
                _ => Err("`args` has an entry that is no text".to_string()),
            });
            Ok(McpServerConfig {
                command: text(entry, "command")?.to_string(),
                args: Some(args.collect::<Result<_, _>>()?),
                env: Some(pairs(entry, "env")?),
                cwd: Some(cwd.display().to_string()),
                ..McpServerConfig::default()
            })
        }
        "http" | "sse" => Ok(McpServerConfig {
            url: Some(text(entry, "url")?.to_string()),
            headers: Some(pairs(entry, "headers")?),
            kind: Some(kind.to_string()),
            ..McpServerConfig::default()
        }),
        _ => Err("`type` is not one of stdio, http, sse".into()),
    }
}

fn text<'a>(entry: &'a Value, field: &str) -> Result<&'a str, String> {
    let text = entry.get(field).and_then(Value::as_str);
    text.filter(|text| !text.is_empty())
        .ok_or_else(|| format!("`{field}` is missing"))
}

fn list<'a>(entry: &'a Value, field: &str) -> Result<&'a [Value], String> {
    match entry.get(field) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(format!("`{field}` is not a list")),
    }
}

/// A list of `{"name": ..., "value": ...}`.
fn pairs(entry: &Value, field: &str) -> Result<BTreeMap<String, String>, String> {
    let pair = |item: &Value| {
        let part = |key| item.get(key).and_then(Value::as_str).map(str::to_string);
        part("name").zip(part("value"))
    };
    let items = list(entry, field)?.iter().map(pair);
    let items: Option<_> = items.collect();
    items.ok_or_else(|| format!("`{field}` has an entry without a name or a value"))
}

/// `name` as a part of a tool's name, which takes ASCII letters, digits, `-`
/// and `_`: a client's is written for people.
fn tool_name(name: &str) -> String {
    let fits = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut out = String::new();
    for c in name.chars() {
        match c {
            c if fits(c) => out.push(c),
            _ if out.ends_with('_') => {}
            _ => out.push('_'),
        }
    }
    let out: String = out.trim_matches('_').chars().take(MAX_NAME).collect();
    out.trim_end_matches('_').to_string()
}

/// Starts `servers` in the background, in a set over `under`: the session has
/// both, and one of its own hides the one of the same name under it. They
/// stop with the set.
pub fn begin(servers: Vec<McpStart>, under: &Arc<McpSet>) -> Arc<McpSet> {
    let set = Arc::new(McpSet::over(Arc::clone(under)));
    set.list(servers.iter().map(McpStart::row).collect());
    servers.into_iter().for_each(|server| start(server, &set));
    set
}

fn start(server: McpStart, set: &Arc<McpSet>) {
    let work = tokio::spawn(server.start(Arc::downgrade(set)));
    set.own(work.abort_handle());
}

/// Starts those of `servers` once more that did not start in `set`: what was in
/// the way may be gone since, and nobody but the client could try again.
pub fn again(servers: &[McpStart], set: &Arc<McpSet>) {
    for server in servers {
        if set.start_again(&server.name) {
            start(server.clone(), set);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_for_people_becomes_one_for_a_tool() {
        assert_eq!(tool_name("tracker"), "tracker");
        assert_eq!(tool_name("my-server_2"), "my-server_2");
        assert_eq!(tool_name(" Team Notes (shared) "), "Team_Notes_shared");
        assert_eq!(tool_name("\u{77e5}\u{8b58}"), "");
        assert_eq!(
            tool_name(&"long name ".repeat(9)),
            "long_name_long_name_long_name_lo"
        );
        assert_eq!(tool_name(&format!("{} b", "a".repeat(31))), "a".repeat(31));
    }
}
