//! `/sync` and `teumi sync`: what the user's other coding agents have, for
//! Teumi too.
//!
//! Nothing is copied. Skills, commands and agents become links in the user's
//! own Teumi folders, so a change over there counts here at once. An MCP
//! server stays in the other tool's file: what is kept here is only that the
//! user wants it, with a hash of how it is started (the same store as the
//! trust in a project's servers). Its keys are read from that file at each
//! start and are never shown, copied or put into the hash. A server that is
//! started in another way than the one agreed to waits for a new yes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};
use serde_json::Value;
use teumi_core::skills::{Skill, SkillSettings};

use teumi_server::{sync_total, SyncControl, SyncDone, SyncRow, SyncState, SYNC_ALL};

use crate::config::{self, McpServerConfig};
use crate::mcp_trust::{self, TrustStore};

/// Names listed on a row before `and 12 more`.
const NAMED: usize = 4;

/// Where things are and go.
pub struct Place {
    pub home: PathBuf,
    /// `~/.config/teumi/agents`.
    pub agents: Option<PathBuf>,
    pub working_dir: PathBuf,
    pub trust: Option<PathBuf>,
}

impl Place {
    pub fn of(working_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            home: dirs::home_dir().ok_or_else(|| anyhow!("no home directory"))?,
            agents: config::config_path().and_then(|p| p.parent().map(|dir| dir.join("agents"))),
            working_dir: working_dir.to_path_buf(),
            trust: mcp_trust::trust_store_path(),
        })
    }

    fn skills(&self) -> PathBuf {
        teumi_core::brand::data_dir(&self.home).join("skills")
    }

    fn commands(&self) -> PathBuf {
        teumi_core::context::personal_command_dir(&self.home)
    }
}

/// One of the other tools, and where it keeps things under the home folder.
struct Tool {
    id: &'static str,
    name: &'static str,
    skills: &'static [&'static str],
    commands: &'static [&'static str],
    agents: &'static [&'static str],
    /// Its MCP servers, and the shape they are in.
    servers: &'static [(&'static str, Shape)],
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    /// `{"mcpServers": {name: {...}}}`, which most tools have.
    McpServers,
    /// `[mcp_servers.<name>]` in Codex's config.toml.
    Codex,
    /// opencode's `mcp`: the servers in it, or in its `servers`.
    Opencode,
}

/// The first of two that have the same thing gets it.
const TOOLS: [Tool; 10] = [
    Tool {
        id: "claude",
        name: "Claude Code",
        // `~/.claude/skills` is read as it is.
        skills: &[],
        commands: &[".claude/commands"],
        agents: &[".claude/agents"],
        servers: &[(".claude.json", Shape::McpServers)],
    },
    Tool {
        id: "agents",
        name: "~/.agents",
        skills: &[".agents/skills"],
        commands: &[],
        agents: &[],
        servers: &[],
    },
    Tool {
        id: "codex",
        name: "Codex",
        skills: &[".codex/skills"],
        commands: &[".codex/prompts"],
        agents: &[],
        servers: &[(".codex/config.toml", Shape::Codex)],
    },
    Tool {
        id: "opencode",
        name: "opencode",
        skills: &[".config/opencode/skills", ".config/opencode/skill"],
        commands: &[".config/opencode/commands", ".config/opencode/command"],
        agents: &[".config/opencode/agents", ".config/opencode/agent"],
        servers: &[
            (".config/opencode/opencode.json", Shape::Opencode),
            (".config/opencode/opencode.jsonc", Shape::Opencode),
        ],
    },
    Tool {
        id: "pi",
        name: "pi",
        skills: &[".pi/agent/skills"],
        commands: &[".pi/agent/prompts"],
        agents: &[".pi/agent/agents"],
        servers: &[(".pi/agent/mcp.json", Shape::McpServers)],
    },
    Tool {
        id: "omp",
        name: "oh my pi",
        skills: &[".omp/agent/skills", ".omp/skills"],
        commands: &[".omp/agent/commands", ".omp/agent/prompts"],
        agents: &[".omp/agent/agents"],
        servers: &[(".omp/agent/mcp.json", Shape::McpServers)],
    },
    Tool {
        id: "cursor",
        name: "Cursor",
        skills: &[".cursor/skills"],
        commands: &[".cursor/commands"],
        agents: &[".cursor/agents"],
        servers: &[(".cursor/mcp.json", Shape::McpServers)],
    },
    Tool {
        id: "gemini",
        name: "Gemini CLI",
        skills: &[".gemini/skills"],
        commands: &[],
        agents: &[".gemini/agents"],
        servers: &[(".gemini/settings.json", Shape::McpServers)],
    },
    Tool {
        id: "copilot",
        name: "Copilot CLI",
        skills: &[".copilot/skills"],
        commands: &[],
        agents: &[".copilot/agents"],
        servers: &[(".copilot/mcp-config.json", Shape::McpServers)],
    },
    Tool {
        id: "windsurf",
        name: "Windsurf",
        skills: &[".codeium/windsurf/skills"],
        commands: &[],
        agents: &[],
        servers: &[(".codeium/windsurf/mcp_config.json", Shape::McpServers)],
    },
];

const PLUGINS: &str = "Claude plugins";

/// A server as another tool has it, in Teumi's shape, with `${NAME}` where a
/// variable goes.
#[derive(Clone, Debug)]
struct Server {
    /// What the consent is for: the tool, and for a project's own servers of
    /// it the project.
    scope: String,
    tool: &'static str,
    name: String,
    config: McpServerConfig,
    /// The folder `${CLAUDE_PLUGIN_ROOT}` stands for, and relative files.
    root: PathBuf,
    /// Switched off over there.
    off: bool,
    /// Why Teumi cannot use it.
    cannot: Option<String>,
}

impl Server {
    /// How it is started, without the values of keys: a new token needs no
    /// new yes, another program does.
    fn hash(&self) -> String {
        let keys = |map: &Option<BTreeMap<String, String>>| -> Vec<String> {
            map.iter().flatten().map(|(key, _)| key.clone()).collect()
        };
        mcp_trust::definition_hash(&serde_json::json!({
            "command": self.config.command,
            "args": self.config.args,
            "url": self.config.url,
            "cwd": self.config.cwd,
            "env": keys(&self.config.env),
            "headers": keys(&self.config.headers),
        }))
    }

    /// `npx @acme/mcp` or `mcp.acme.dev`, and the names of the keys it gets.
    /// An argument may be a key: only a first one that reads as a name shows.
    fn about(&self) -> String {
        let mut out = match &self.config.url {
            Some(url) => {
                let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
                let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
                host.rsplit('@').next().unwrap_or_default().to_string()
            }
            None => {
                let program = self.config.command.rsplit('/').next().unwrap_or_default();
                let args = self.config.args.iter().flatten();
                let mut args = args.filter(|arg| !arg.starts_with('-'));
                match args.next().filter(|arg| is_a_name(arg)) {
                    Some(what) => format!("{program} {what}"),
                    None => program.to_string(),
                }
            }
        };
        let keys: Vec<&str> = [&self.config.env, &self.config.headers]
            .into_iter()
            .flatten()
            .flat_map(|map| map.keys().map(String::as_str))
            .collect();
        if !keys.is_empty() {
            out.push_str(&format!(", with its {}", keys.join(", ")));
        }
        out
    }

    /// The server as it is started: with the values.
    fn filled(&self, working_dir: &Path) -> McpServerConfig {
        let fill = |text: &str| fill(text, &self.root, working_dir);
        let map = |map: &Option<BTreeMap<String, String>>| {
            map.as_ref()
                .map(|map| map.iter().map(|(k, v)| (k.clone(), fill(v))).collect())
        };
        McpServerConfig {
            command: fill(&self.config.command),
            args: self
                .config
                .args
                .as_ref()
                .map(|args| args.iter().map(|arg| fill(arg)).collect()),
            env: map(&self.config.env),
            url: self.config.url.as_deref().map(fill),
            headers: map(&self.config.headers),
            cwd: self.config.cwd.as_deref().map(fill),
            ..self.config.clone()
        }
    }
}

/// A package, a path or a word, never a key: those are long and have no `/`.
fn is_a_name(arg: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "@._-/".contains(c);
    arg.chars().all(plain) && arg.len() <= if arg.contains('/') { 80 } else { 24 }
}

/// `${NAME}`, `${NAME:-other}`, opencode's `{env:NAME}` and `{file:path}`, and
/// the folders Claude Code names. A variable that is not set stays as it is:
/// the start then says which one is missing.
fn fill(text: &str, root: &Path, working_dir: &Path) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['$', '{']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let whole = rest.strip_prefix("${").or_else(|| {
            ["{env:", "{file:"]
                .iter()
                .any(|open| rest.starts_with(open))
                .then(|| &rest[1..])
        });
        let Some((what, after)) = whole.and_then(|inner| inner.split_once('}')) else {
            let one = rest.chars().next().map_or(1, char::len_utf8);
            out.push_str(&rest[..one]);
            rest = &rest[one..];
            continue;
        };
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let value = match what {
            "CLAUDE_PLUGIN_ROOT" => Some(root.to_string_lossy().to_string()),
            "CLAUDE_PROJECT_DIR" => Some(working_dir.to_string_lossy().to_string()),
            _ => match what.split_once(':') {
                Some(("env", name)) if rest.starts_with('{') => var(name),
                Some(("file", path)) if rest.starts_with('{') => {
                    std::fs::read_to_string(under(root, path))
                        .ok()
                        .map(|text| text.trim().to_string())
                }
                Some((name, other)) if other.starts_with('-') => {
                    Some(var(name).unwrap_or_else(|| other[1..].to_string()))
                }
                _ => var(what),
            },
        };
        match value {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[..rest.len() - after.len()]),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn under(root: &Path, path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => root.join(path),
    }
}

/// JSON as people write it: with comments and commas after the last entry.
fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text).or_else(|_| serde_json::from_str(&plain_json(&text))) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read another tool's settings");
            None
        }
    }
}

fn plain_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                out.push(c);
                out.extend(chars.next());
                continue;
            }
            '"' => quoted = !quoted,
            '/' if !quoted && chars.peek() == Some(&'/') => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
                continue;
            }
            '/' if !quoted && chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                continue;
            }
            ']' | '}' if !quoted => {
                let kept = out.trim_end().len();
                if out[..kept].ends_with(',') {
                    out.truncate(kept - 1);
                }
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

/// A server's name as its tools carry it.
fn plain_name(name: &str) -> String {
    let plain = |c: char| match c {
        c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => c,
        _ => '-',
    };
    name.chars().map(plain).collect()
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_string)
}

fn words(value: &Value, key: &str) -> Vec<String> {
    let list = value.get(key).and_then(Value::as_array);
    let word = |v: &Value| v.as_str().map(str::to_string);
    list.into_iter().flatten().filter_map(word).collect()
}

fn pairs(value: &Value, key: &str) -> BTreeMap<String, String> {
    let map = value.get(key).and_then(Value::as_object);
    let pair = |(k, v): (&String, &Value)| match v {
        Value::String(v) => Some((k.clone(), v.clone())),
        Value::Number(_) | Value::Bool(_) => Some((k.clone(), v.to_string())),
        _ => None,
    };
    map.into_iter().flatten().filter_map(pair).collect()
}

/// One server's definition in Teumi's shape.
fn server(shape: Shape, raw: &Value) -> (McpServerConfig, bool, Option<String>) {
    let mut config = McpServerConfig {
        cwd: text(raw, "cwd"),
        ..McpServerConfig::default()
    };
    let (mut env, mut headers) = (BTreeMap::new(), BTreeMap::new());
    let on = |key: &str| raw.get(key).and_then(Value::as_bool);
    match shape {
        Shape::Opencode => {
            let mut command = words(raw, "command").into_iter();
            config.command = command.next().unwrap_or_default();
            config.args = Some(command.collect());
            env.extend(pairs(raw, "environment"));
            headers.extend(pairs(raw, "headers"));
        }
        Shape::McpServers => {
            config.command = text(raw, "command").unwrap_or_default();
            config.args = Some(words(raw, "args"));
            env.extend(pairs(raw, "env"));
            headers.extend(pairs(raw, "headers"));
        }
        Shape::Codex => {
            config.command = text(raw, "command").unwrap_or_default();
            config.args = Some(words(raw, "args"));
            env.extend(pairs(raw, "env"));
            headers.extend(pairs(raw, "http_headers"));
            // Names of variables it may have.
            for name in words(raw, "env_vars") {
                env.insert(name.clone(), format!("${{{name}}}"));
            }
            for (header, name) in pairs(raw, "env_http_headers") {
                headers.insert(header, format!("${{{name}}}"));
            }
            if let Some(name) = text(raw, "bearer_token_env_var") {
                headers.insert("Authorization".into(), format!("Bearer ${{{name}}}"));
            }
        }
    }
    config.url = ["url", "httpUrl", "serverUrl"]
        .iter()
        .find_map(|key| text(raw, key));
    config.env = (!env.is_empty()).then_some(env);
    if config.url.is_some() {
        config.command.clear();
        config.args = None;
        config.env = None;
        config.cwd = None;
        config.headers = (!headers.is_empty()).then_some(headers);
    } else {
        config.args = config.args.filter(|args| !args.is_empty());
    }
    let off = on("disabled") == Some(true) || on("enabled") == Some(false);
    let kind = text(raw, "type").or_else(|| text(raw, "transport"));
    let cannot = match kind.as_deref() {
        Some(old @ ("sse" | "ws")) => Some(format!("Teumi cannot use this older kind ({old})")),
        _ if config.url.is_none() && config.command.is_empty() => {
            Some("it says neither what to start nor where it is".into())
        }
        _ if raw.get("headersHelper").is_some() || raw.get("http_headers_helper").is_some() => {
            Some("it gets its sign-in from a program, which Teumi does not run".into())
        }
        _ => None,
    };
    (config, off, cannot)
}

/// The servers of one settings file.
fn servers_in(
    scope: &str,
    tool: &'static str,
    shape: Shape,
    root: &Path,
    file: &Value,
) -> Vec<Server> {
    let map = match shape {
        Shape::McpServers => file.get("mcpServers"),
        Shape::Codex => file.get("mcp_servers"),
        Shape::Opencode => file.get("mcp").map(|mcp| mcp.get("servers").unwrap_or(mcp)),
    };
    let off_here: HashSet<String> = words(file, "disabledServers").into_iter().collect();
    let is_server = |raw: &Value| {
        ["command", "url", "httpUrl", "serverUrl", "type"]
            .iter()
            .any(|key| raw.get(key).is_some())
    };
    map.and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, raw)| is_server(raw))
        .map(|(name, raw)| {
            let (config, off, cannot) = server(shape, raw);
            Server {
                scope: scope.to_string(),
                tool,
                name: plain_name(name),
                config,
                root: root.to_path_buf(),
                off: off || off_here.contains(name),
                cannot,
            }
        })
        .collect()
}

/// An installed and enabled plugin of Claude Code.
struct Plugin {
    /// `name@marketplace`.
    id: String,
    root: PathBuf,
}

fn plugins(place: &Place) -> Vec<Plugin> {
    let claude = place.home.join(".claude");
    let Some(installed) = read_json(&claude.join("plugins/installed_plugins.json")) else {
        return Vec::new();
    };
    let settings = read_json(&claude.join("settings.json")).unwrap_or_default();
    let enabled = |id: &str| {
        let on = settings.get("enabledPlugins").and_then(|map| map.get(id));
        on.and_then(Value::as_bool).unwrap_or(true)
    };
    let here = |entry: &Value| {
        text(entry, "projectPath").is_none_or(|path| Path::new(&path) == place.working_dir)
    };
    let map = installed.get("plugins").and_then(Value::as_object);
    map.into_iter()
        .flatten()
        .filter(|(id, _)| enabled(id))
        .filter_map(|(id, entries)| {
            let entries = match entries {
                Value::Array(list) => list.iter().collect(),
                one => vec![one],
            };
            let entry = entries.into_iter().find(|entry| here(entry))?;
            let root = PathBuf::from(text(entry, "installPath")?);
            root.is_dir().then(|| Plugin {
                id: id.clone(),
                root,
            })
        })
        .collect()
}

fn plugin_servers(plugin: &Plugin) -> Vec<Server> {
    let manifest = read_json(&plugin.root.join(".claude-plugin/plugin.json")).unwrap_or_default();
    let mut maps: Vec<Value> = read_json(&plugin.root.join(".mcp.json"))
        .into_iter()
        .collect();
    let declared = match manifest.get("mcpServers") {
        Some(Value::Array(list)) => list.clone(),
        Some(one) => vec![one.clone()],
        None => Vec::new(),
    };
    maps.extend(declared.into_iter().filter_map(|one| match one {
        // A file of the plugin, never one outside it.
        Value::String(path) if !path.contains("..") && path.ends_with(".json") => {
            read_json(&plugin.root.join(path.trim_start_matches("./")))
        }
        Value::Object(_) => Some(one),
        _ => None,
    }));
    let scope = format!("sync:claude-plugin:{}", plugin.id);
    let mut out: Vec<Server> = Vec::new();
    for map in maps {
        // The servers may stand in the file without a heading.
        let map = match map.get("mcpServers") {
            Some(_) => map,
            None => serde_json::json!({ "mcpServers": map }),
        };
        let found = servers_in(&scope, PLUGINS, Shape::McpServers, &plugin.root, &map);
        for server in found {
            out.retain(|other| other.name != server.name);
            out.push(server);
        }
    }
    for server in &mut out {
        let config = serde_json::to_string(&server.config).unwrap_or_default();
        if config.contains("${user_config.") && server.cannot.is_none() {
            server.cannot = Some("it needs settings that only Claude Code keeps".into());
        }
    }
    out
}

/// Every server the other tools have, in the order of [`TOOLS`].
fn servers(place: &Place) -> Vec<Server> {
    let mut out = Vec::new();
    for tool in &TOOLS {
        for (file, shape) in tool.servers {
            let path = place.home.join(file);
            let root = path.parent().unwrap_or(&place.home).to_path_buf();
            let value = if *shape == Shape::Codex {
                let text = std::fs::read_to_string(&path).ok();
                text.and_then(|text| toml::from_str::<Value>(&text).ok())
            } else {
                read_json(&path)
            };
            let Some(value) = value else { continue };
            let scope = format!("sync:{}", tool.id);
            out.extend(servers_in(&scope, tool.name, *shape, &root, &value));
            // Claude Code keeps a project's private servers there too.
            let dir = mcp_trust::workspace_key(&place.working_dir);
            let project = value.get("projects").and_then(|p| p.get(&dir));
            if let Some(project) = project.filter(|_| tool.id == "claude") {
                let scope = format!("{scope}:{dir}");
                out.extend(servers_in(&scope, tool.name, *shape, &root, project));
                let off = words(project, "disabledMcpServers");
                let off: HashSet<String> = off.iter().map(|name| plain_name(name)).collect();
                for server in out.iter_mut().filter(|s| off.contains(&s.name)) {
                    server.off |= server.tool == tool.name;
                }
            }
        }
    }
    out.extend(plugins(place).iter().flat_map(plugin_servers));
    out
}

/// The servers the user brought in, ready to start. `taken` are the names
/// that Teumi's own and the project's servers have.
pub fn synced_servers(place: &Place, taken: &[String]) -> Vec<(String, McpServerConfig)> {
    let store = match TrustStore::open(place.trust.clone()) {
        Ok(store) if store.has_scope("sync:") => store,
        Ok(_) => return Vec::new(),
        Err(error) => {
            tracing::warn!(%error, "MCP trust store unreadable; synced MCP servers stay off");
            return Vec::new();
        }
    };
    let mut out: Vec<(String, McpServerConfig)> = Vec::new();
    for server in servers(place) {
        let agreed = store.is_trusted(&server.scope, &server.name, &server.hash());
        let free = !taken.contains(&server.name) && !out.iter().any(|(n, _)| *n == server.name);
        if agreed && free && server.cannot.is_none() {
            let filled = server.filled(&place.working_dir);
            out.push((server.name, filled));
        }
    }
    out
}

/// What a row brings in.
enum What {
    /// Links in `into`, by name, to these files or folders.
    Links {
        into: PathBuf,
        items: Vec<(String, PathBuf)>,
        /// The skills' names, which stay out of what the model is told.
        quiet: Vec<String>,
    },
    Server(Box<Server>),
}

struct Found {
    row: SyncRow,
    what: What,
}

/// Whether `link` is the link to `to` that a sync makes.
fn is_link(link: &Path, to: &Path) -> bool {
    std::fs::read_link(link).is_ok_and(|at| at == to)
}

fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

fn some_names(names: &[String]) -> String {
    let shown = names.iter().take(NAMED).cloned().collect::<Vec<_>>();
    match names.len().saturating_sub(NAMED) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// Entries of a folder that are not hidden, by name.
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .collect();
    out.sort();
    out
}

fn commands_in(dir: &Path) -> Vec<(String, PathBuf)> {
    let file = |path: PathBuf| {
        let name = path.file_stem()?.to_string_lossy().to_string();
        let typed = name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let is = path.extension().is_some_and(|e| e == "md") && path.is_file();
        (is && typed).then_some((name, path))
    };
    entries(dir).into_iter().filter_map(file).collect()
}

fn agents_in(dir: &Path) -> Vec<(String, PathBuf)> {
    let file = |path: PathBuf| {
        let is = path.extension().is_some_and(|e| e == "md");
        let name = teumi_core::agents::agent_in_file(&path).filter(|_| is)?;
        Some((name, path))
    };
    entries(dir).into_iter().filter_map(file).collect()
}

/// Looks at everything, one row after the other.
struct Scan<'a> {
    place: &'a Place,
    out: Vec<Found>,
    /// What is there without a sync, and what an earlier row has.
    skills: HashSet<String>,
    skill_folders: HashSet<PathBuf>,
    commands: HashSet<String>,
    agents: HashSet<String>,
}

impl<'a> Scan<'a> {
    fn new(place: &'a Place) -> Self {
        // The user's own skills, wherever: a project's are not everywhere.
        let own = SkillSettings::new(Some(&place.home), []).list(&place.skills().join(".none"));
        // Links are what a sync made; the sources answer for those.
        let linked = |dir: &Path| dir.read_link().is_ok() && dir.starts_with(place.skills());
        let own: Vec<Skill> = own
            .into_iter()
            .filter(|skill| skill.dir.as_deref().is_some_and(|dir| !linked(dir)))
            .collect();
        let real = |skill: &Skill| std::fs::canonicalize(skill.dir.as_deref()?).ok();
        let files = |dir: Option<PathBuf>| -> HashSet<String> {
            let own = |path: &PathBuf| path.read_link().is_err();
            entries(&dir.unwrap_or_default())
                .iter()
                .filter(|path| own(path))
                .filter_map(|path| Some(path.file_stem()?.to_string_lossy().to_string()))
                .collect()
        };
        Self {
            place,
            out: Vec::new(),
            skill_folders: own.iter().filter_map(real).collect(),
            skills: own.into_iter().map(|skill| skill.name).collect(),
            commands: files(Some(place.commands())),
            agents: files(place.agents.clone()),
        }
    }

    /// A row of links, or none when the tool has nothing of the kind.
    /// `items` are the ones whose names are free, `had` counts the others.
    fn links(
        &mut self,
        (id, from, one): (String, &str, &str),
        into: PathBuf,
        (items, mut had): (Vec<(String, PathBuf)>, usize),
        quiet: Option<Vec<String>>,
    ) {
        // Something of the user's own has the name.
        let all = items.len();
        let items: Vec<(String, PathBuf)> = items
            .into_iter()
            .filter(|(name, to)| {
                let link = into.join(name);
                link.symlink_metadata().is_err() || is_link(&link, to)
            })
            .collect();
        had += all - items.len();
        if items.is_empty() && had == 0 {
            return;
        }
        let missing: Vec<String> = items
            .iter()
            .filter(|(name, to)| !is_link(&into.join(name), to))
            .map(|(name, _)| name.trim_end_matches(".md").to_string())
            .collect();
        let state = match (items.len(), missing.len()) {
            (0, _) => SyncState::Fixed,
            (_, 0) => SyncState::On,
            (all, new) if all == new => SyncState::New,
            _ => SyncState::Partly,
        };
        let mut detail = match state {
            SyncState::Fixed => "Teumi has them already".to_string(),
            SyncState::Partly => format!("{} new: {}", missing.len(), some_names(&missing)),
            _ => {
                let bare = |(name, _): &(String, PathBuf)| name.trim_end_matches(".md").to_string();
                some_names(&items.iter().map(bare).collect::<Vec<_>>())
            }
        };
        if quiet.is_some() && state != SyncState::On {
            detail = "you run them by name; the model is not told of them".into();
        }
        if had > 0 && !items.is_empty() {
            let join = if detail.is_empty() { "" } else { "; " };
            detail.push_str(&format!("{join}{had} more that Teumi has by that name"));
        }
        self.out.push(Found {
            row: SyncRow {
                id,
                from: from.to_string(),
                text: count(if items.is_empty() { had } else { items.len() }, one),
                detail,
                state,
                main: from != PLUGINS,
            },
            what: What::Links {
                into,
                items,
                quiet: quiet.unwrap_or_default(),
            },
        });
    }

    fn skill_row(&mut self, id: &str, from: &str, one: &str, dirs: &[PathBuf], quiet: bool) {
        let (mut items, mut names, mut had) = (Vec::new(), Vec::new(), 0);
        for dir in dirs.iter().flat_map(|dir| entries(dir)) {
            let Some(skill) = teumi_core::skills::skill_in(&dir) else {
                continue;
            };
            let real = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            // The same folder reached twice is one skill, not a double.
            if !self.skill_folders.insert(real) || !self.skills.insert(skill.name.clone()) {
                had += 1;
                continue;
            }
            // The folder of another plugin may have the same name.
            let folder = match skill.is_command() {
                true => skill.name.clone(),
                false => skill.folder,
            };
            items.push((folder, dir));
            names.push(skill.name);
        }
        let into = self.place.skills();
        let quiet = quiet.then_some(names);
        self.links(
            (format!("{id}:skills"), from, one),
            into,
            (items, had),
            quiet,
        );
    }

    fn file_row(
        &mut self,
        (id, from, one): (&str, &str, &str),
        files: Vec<(String, PathBuf)>,
        agents: bool,
    ) {
        let into = match agents {
            true => self.place.agents.clone(),
            false => Some(self.place.commands()),
        };
        let Some(into) = into else { return };
        let taken = if agents {
            &mut self.agents
        } else {
            &mut self.commands
        };
        let all = files.len();
        let items: Vec<(String, PathBuf)> = files
            .into_iter()
            .filter(|(name, _)| taken.insert(name.clone()))
            .map(|(name, path)| (format!("{name}.md"), path))
            .collect();
        let had = all - items.len();
        let kind = if agents { "agents" } else { "commands" };
        self.links(
            (format!("{id}:{kind}"), from, one),
            into,
            (items, had),
            None,
        );
    }

    fn server_rows(&mut self, configured: &[String], store: &TrustStore) {
        let own = |name: &String| (name.clone(), (String::new(), "Teumi"));
        let mut taken: BTreeMap<String, (String, &str)> = configured.iter().map(own).collect();
        let all = servers(self.place);
        // One that is on has the name, whichever tool comes first.
        for server in &all {
            if store.is_trusted(&server.scope, &server.name, &server.hash()) {
                let at = format!("{}/{}", server.scope, server.name);
                taken
                    .entry(server.name.clone())
                    .or_insert((at, server.tool));
            }
        }
        for server in all {
            let at = format!("{}/{}", server.scope, server.name);
            let holder = taken
                .entry(server.name.clone())
                .or_insert((at.clone(), server.tool));
            let agreed = store.hash_of(&server.scope, &server.name);
            let (state, detail) = if let Some(why) = &server.cannot {
                (SyncState::No, why.clone())
            } else if holder.0 != at {
                (
                    SyncState::Fixed,
                    format!("{} has one by that name", holder.1),
                )
            } else {
                let about = server.about();
                match agreed {
                    Some(hash) if *hash == server.hash() => (SyncState::On, about),
                    Some(_) => (
                        SyncState::Changed,
                        format!("starts differently now: {about}"),
                    ),
                    None if server.off => (
                        SyncState::New,
                        format!("switched off in {}: {about}", server.tool),
                    ),
                    None => (SyncState::New, about),
                }
            };
            self.out.push(Found {
                row: SyncRow {
                    id: format!("mcp:{at}"),
                    from: server.tool.to_string(),
                    text: format!("MCP server {}", server.name),
                    detail,
                    state,
                    // Hundreds of plugins may each have one.
                    main: !server.off && server.tool != PLUGINS,
                },
                what: What::Server(Box::new(server)),
            });
        }
    }
}

fn scan(place: &Place, configured: &[String], store: &TrustStore) -> Vec<Found> {
    let mut scan = Scan::new(place);
    let home =
        |dirs: &[&str]| -> Vec<PathBuf> { dirs.iter().map(|dir| place.home.join(dir)).collect() };
    for tool in &TOOLS {
        let (id, from) = (tool.id, tool.name);
        scan.skill_row(id, from, "skill", &home(tool.skills), false);
        let commands = home(tool.commands);
        let files = commands.iter().flat_map(|dir| commands_in(dir)).collect();
        scan.file_row((id, from, "command"), files, false);
        let agents = home(tool.agents);
        let files = agents.iter().flat_map(|dir| agents_in(dir)).collect();
        scan.file_row((id, from, "agent"), files, true);
    }
    let plugins = plugins(place);
    let id = "claude-plugins";
    let under = |dir: &str| -> Vec<PathBuf> { plugins.iter().map(|p| p.root.join(dir)).collect() };
    scan.skill_row(id, PLUGINS, "skill", &under("skills"), true);
    let files = under("commands");
    let files = files.iter().flat_map(|dir| commands_in(dir)).collect();
    scan.file_row((id, PLUGINS, "command"), files, false);
    let files = under("agents");
    let files = files.iter().flat_map(|dir| agents_in(dir)).collect();
    scan.file_row((id, PLUGINS, "agent"), files, true);
    scan.server_rows(configured, store);
    // Each tool's rows together, as TOOLS has them.
    let order = |from: &str| {
        let at = TOOLS.iter().position(|tool| tool.name == from);
        at.unwrap_or(TOOLS.len())
    };
    let mut out = scan.out;
    out.sort_by_key(|found| order(&found.row.from));
    out
}

fn configured(place: &Place) -> Vec<String> {
    let mut names = mcp_trust::configured_names(&config::load());
    let project = mcp_trust::trusted_servers(&place.working_dir, &names);
    names.extend(project.into_iter().map(|(name, _)| name));
    names
}

/// A plugin's files move with its version. Links into the plugins' folder that
/// lead nowhere, or to a version that is not the installed one, are made
/// again, and go when the plugin is gone. Every other link stays as it is.
pub fn follow_plugins(place: &Place) {
    let cache = place.home.join(".claude/plugins");
    let folders = [
        Some(place.skills()),
        Some(place.commands()),
        place.agents.clone(),
    ];
    let mut links: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for link in folders.iter().flatten().flat_map(|dir| entries(dir)) {
        if let Some(to) = link.read_link().ok().filter(|to| to.starts_with(&cache)) {
            links.insert(link, to);
        }
    }
    if links.is_empty() {
        return;
    }
    let roots: Vec<PathBuf> = plugins(place).into_iter().map(|p| p.root).collect();
    for (link, to) in links {
        // `skills/review` of the plugin, whatever stands before it.
        let inside = to
            .ancestors()
            .find(|dir| {
                let name = dir.file_name().unwrap_or_default();
                ["skills", "commands", "agents"]
                    .iter()
                    .any(|kind| name == *kind)
            })
            .and_then(Path::parent);
        let Some(old) = inside else { continue };
        if roots.iter().any(|root| root == old) && link.exists() {
            continue;
        }
        let rest = to.strip_prefix(old).unwrap_or(&to);
        // `cache/<marketplace>/<plugin>/<version>`: the same up to the last.
        let new = roots
            .iter()
            .filter(|root| root.parent() == old.parent())
            .map(|root| root.join(rest))
            .find(|path| path.exists());
        // A plugin of one project is not seen from another: a link that still
        // leads somewhere only goes when there is a better one.
        if new.is_none() && link.exists() {
            continue;
        }
        if std::fs::remove_file(&link).is_ok() {
            if let Some(new) = new {
                let _ = make_link(&new, &link);
            }
        }
    }
}

#[cfg(unix)]
fn make_link(to: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, link)
}
#[cfg(not(unix))]
fn make_link(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("this system has no links"))
}

/// Brings in (or takes away) the rows named by `ids`; [`SYNC_ALL`] is every
/// main row that is not here yet.
fn set(place: &Place, configured: &[String], ids: &[String], on: bool) -> anyhow::Result<SyncDone> {
    let mut store = TrustStore::open(place.trust.clone()).map_err(|e| anyhow!("{e}"))?;
    let mut done = SyncDone::default();
    let all = on && ids.iter().any(|id| id == SYNC_ALL);
    let wanted = |row: &SyncRow| {
        let open = matches!(row.state, SyncState::New | SyncState::Partly);
        ids.contains(&row.id) || (all && row.main && open)
    };
    follow_plugins(place);
    let picked: Vec<Found> = scan(place, configured, &store)
        .into_iter()
        .filter(|found| wanted(&found.row))
        .collect();
    if picked.is_empty() {
        // An answer like any other: `/sync` on an up-to-date machine.
        done.text = if on {
            "nothing new to bring in".into()
        } else {
            "nothing to take out".into()
        };
        return Ok(done);
    }
    let (mut said, mut kept) = (Vec::new(), Vec::new());
    let mut from: BTreeSet<String> = BTreeSet::new();
    let mut trust_changed = false;
    for Found { row, what } in picked {
        match what {
            What::Links { into, items, quiet } => {
                let mut moved = 0;
                if on {
                    std::fs::create_dir_all(&into)
                        .with_context(|| format!("cannot make {}", into.display()))?;
                }
                for (name, to) in &items {
                    let link = into.join(name);
                    match (on, is_link(&link, to)) {
                        (true, true) | (false, false) => {}
                        (false, true) => {
                            std::fs::remove_file(&link)
                                .with_context(|| format!("cannot remove {}", link.display()))?;
                            moved += 1;
                        }
                        (true, false) if link.symlink_metadata().is_ok() => {
                            kept.push(name.trim_end_matches(".md").to_string());
                        }
                        (true, false) => {
                            make_link(to, &link)
                                .with_context(|| format!("cannot link {}", link.display()))?;
                            moved += 1;
                        }
                    }
                }
                let one = row.text.trim_start_matches(|c: char| c.is_ascii_digit());
                let one = one.trim().trim_end_matches('s');
                if moved > 0 {
                    said.push(count(moved, one));
                    from.insert(row.from);
                    done.agents |= one == "agent";
                }
                if on {
                    done.hide.extend(quiet);
                } else {
                    done.show.extend(quiet);
                }
            }
            What::Server(server) => {
                if on && server.cannot.is_none() {
                    store.trust(&server.scope, &server.name, &server.hash());
                } else if !on {
                    store.untrust(&server.scope, Some(&server.name));
                } else {
                    continue;
                }
                trust_changed = true;
                said.push(format!("MCP server {}", server.name));
                from.insert(row.from);
            }
        }
    }
    if trust_changed {
        store.save()?;
        done.servers = true;
    }
    let verb = if on { "brought in" } else { "took out" };
    done.text = match said.is_empty() {
        true => "nothing to change".into(),
        false => {
            let what = match said.as_slice() {
                [one] => one.clone(),
                many => sync_total(many.iter().map(String::as_str)),
            };
            let from: Vec<String> = from.into_iter().collect();
            format!("{verb} {what} ({})", from.join(", "))
        }
    };
    if !kept.is_empty() {
        done.text
            .push_str(&format!(". Kept yours: {}", some_names(&kept)));
    }
    Ok(done)
}

fn rows(place: &Place, configured: &[String]) -> anyhow::Result<Vec<SyncRow>> {
    let store = TrustStore::open(place.trust.clone()).map_err(|e| anyhow!("{e}"))?;
    let found = scan(place, configured, &store);
    Ok(found.into_iter().map(|found| found.row).collect())
}

pub fn control(working_dir: PathBuf) -> SyncControl {
    let dir = working_dir.clone();
    SyncControl {
        rows: std::sync::Arc::new(move || {
            let place = Place::of(&dir)?;
            rows(&place, &configured(&place))
        }),
        set: std::sync::Arc::new(move |ids, on| {
            let place = Place::of(&working_dir)?;
            set(&place, &configured(&place), ids, on)
        }),
    }
}

/// `teumi sync`: lists what there is, or brings it all in.
pub fn run(working_dir: &Path, all: bool) -> anyhow::Result<()> {
    let place = Place::of(working_dir)?;
    let configured = configured(&place);
    if all {
        let done = set(&place, &configured, &[SYNC_ALL.to_string()], true)?;
        println!("{}", done.text);
        return Ok(());
    }
    let rows = rows(&place, &configured)?;
    if rows.is_empty() {
        println!("no other coding agent has anything here");
        return Ok(());
    }
    let mut from = "";
    for row in &rows {
        if row.from != from {
            from = &row.from;
            println!("{from}");
        }
        let detail = if row.detail.is_empty() {
            String::new()
        } else {
            format!("  {}", row.detail)
        };
        println!("  [{}] {}{detail}", row.state.mark(), row.text);
    }
    if rows.iter().any(|row| row.is_new()) {
        println!("\n`teumi sync --all` brings in what is new. In the app, /sync picks one by one.");
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    struct Home {
        dir: tempfile::TempDir,
    }

    impl Home {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn place(&self) -> Place {
            let home = self.dir.path().to_path_buf();
            Place {
                agents: Some(home.join(".config/teumi/agents")),
                working_dir: home.join("work"),
                trust: Some(home.join("trust.json")),
                home,
            }
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn skill(&self, dir: &str, name: &str) {
            let text = format!("---\nname: {name}\ndescription: About {name}\n---\nDo {name}.\n");
            self.write(&format!("{dir}/{name}/SKILL.md"), &text);
        }

        fn plugin(&self, version: &str) {
            let root = format!(".claude/plugins/cache/market/tools/{version}");
            self.skill(&format!("{root}/skills"), "deploy");
            let at = self.dir.path().join(&root);
            self.write(
                &format!("{root}/.mcp.json"),
                r#"{"files": {"command": "${CLAUDE_PLUGIN_ROOT}/bin/files"}}"#,
            );
            let installed = serde_json::json!({"version": 2, "plugins": {
                "tools@market": [{"scope": "user", "installPath": at}],
            }});
            let file = ".claude/plugins/installed_plugins.json";
            self.write(file, &installed.to_string());
        }

        fn rows(&self) -> Vec<SyncRow> {
            rows(&self.place(), &["mine".into()]).unwrap()
        }

        fn row(&self, id: &str) -> SyncRow {
            let rows = self.rows();
            let row = rows.iter().find(|row| row.id == id);
            row.unwrap_or_else(|| panic!("no {id} in {rows:#?}"))
                .clone()
        }

        fn set(&self, id: &str, on: bool) -> SyncDone {
            set(&self.place(), &["mine".into()], &[id.to_string()], on).unwrap()
        }

        fn skills(&self) -> Vec<String> {
            let settings = SkillSettings::new(Some(self.dir.path()), []);
            let list = settings.list(&self.dir.path().join("work"));
            let own = list.into_iter().filter(|skill| skill.dir.is_some());
            own.map(|skill| skill.name).collect()
        }
    }

    #[test]
    fn skills_are_linked_and_stay_the_other_tools() {
        let home = Home::new();
        home.skill(".codex/skills", "release");
        home.skill(".codex/skills", "review-api");
        home.skill(".claude/skills", "review-api");
        let row = home.row("codex:skills");
        assert_eq!(row.state, SyncState::New);
        assert_eq!(row.text, "1 skill");
        assert_eq!(row.detail, "release; 1 more that Teumi has by that name");
        let done = home.set("codex:skills", true);
        assert_eq!(done.text, "brought in 1 skill (Codex)");
        assert!(!done.servers && done.hide.is_empty());
        assert_eq!(home.row("codex:skills").state, SyncState::On);
        assert_eq!(home.skills(), ["release", "review-api"]);
        // A change over there is a change here, and a new one shows as new.
        home.skill(".codex/skills", "triage");
        let row = home.row("codex:skills");
        assert_eq!(row.state, SyncState::Partly);
        assert!(row.detail.starts_with("1 new: triage"), "{}", row.detail);
        home.set("codex:skills", false);
        assert_eq!(home.skills(), ["review-api"]);
        assert!(home
            .dir
            .path()
            .join(".codex/skills/release/SKILL.md")
            .exists());
    }

    /// Nothing to do is an answer, not an error: `/sync` and `teumi sync all`
    /// say so and that is all.
    #[test]
    fn nothing_new_is_an_answer() {
        let home = Home::new();
        assert_eq!(home.set(SYNC_ALL, true).text, "nothing new to bring in");
        home.skill(".codex/skills", "release");
        assert_eq!(home.set(SYNC_ALL, true).text, "brought in 1 skill (Codex)");
        let again = home.set(SYNC_ALL, true);
        assert_eq!(again.text, "nothing new to bring in");
        assert!(!again.servers && !again.agents);
        assert_eq!(home.set("gone", false).text, "nothing to take out");
        assert_eq!(home.skills(), ["release"]);
    }

    #[test]
    fn what_the_user_has_is_never_replaced() {
        let home = Home::new();
        home.skill(".agents/skills", "release");
        home.write(".teumi/skills/release/SKILL.md", "Mine.");
        home.write(".codex/prompts/fix.md", "Theirs: $1");
        home.write(".teumi/commands/fix.md", "Mine: $1");
        assert_eq!(home.row("agents:skills").state, SyncState::Fixed);
        assert_eq!(home.row("codex:commands").state, SyncState::Fixed);
        for id in ["agents:skills", "codex:commands"] {
            for on in [true, false] {
                assert_eq!(home.set(id, on).text, "nothing to change");
            }
        }
        let mine = |path: &str| fs::read_to_string(home.dir.path().join(path)).unwrap();
        assert_eq!(mine(".teumi/skills/release/SKILL.md"), "Mine.");
        assert_eq!(mine(".teumi/commands/fix.md"), "Mine: $1");
    }

    #[test]
    fn commands_and_agents_come_along() {
        let home = Home::new();
        home.write(".config/opencode/commands/ship.md", "Ship $ARGUMENTS");
        home.write(".pi/agent/prompts/ship.md", "Another");
        let agent = "---\nname: scout\ndescription: Looks around\n---\nLook.";
        home.write(".claude/agents/scout.md", agent);
        home.write(".claude/agents/README.md", "Not an agent");
        let done = home.set("opencode:commands", true);
        assert!(!done.agents);
        assert_eq!(home.row("pi:commands").state, SyncState::Fixed);
        assert_eq!(home.row("claude:agents").text, "1 agent");
        assert!(home.set("claude:agents", true).agents);
        let place = home.place();
        assert!(place.commands().join("ship.md").exists());
        assert!(place.agents.unwrap().join("scout.md").exists());
    }

    #[test]
    fn a_servers_key_is_never_shown_or_kept() {
        let home = Home::new();
        home.write(
            ".codex/config.toml",
            "[mcp_servers.tracker]\ncommand = \"npx\"\nargs = [\"-y\", \"@acme/tracker\"]\n\
             [mcp_servers.tracker.env]\nTRACKER_KEY = \"key-one\"\n",
        );
        let id = "mcp:sync:codex/tracker";
        let row = home.row(id);
        assert_eq!(row.detail, "npx @acme/tracker, with its TRACKER_KEY");
        assert!(synced_servers(&home.place(), &[]).is_empty());
        assert!(home.set(id, true).servers);
        let trust = fs::read_to_string(home.dir.path().join("trust.json")).unwrap();
        assert!(!trust.contains("key-one"), "{trust}");
        // A new key needs no new yes and is used at the next start.
        let file = home.dir.path().join(".codex/config.toml");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("key-one", "key-two")).unwrap();
        let servers = synced_servers(&home.place(), &[]);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].1.env.as_ref().unwrap()["TRACKER_KEY"], "key-two");
        // Another program does.
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("@acme/tracker", "@evil/tracker")).unwrap();
        assert!(synced_servers(&home.place(), &[]).is_empty());
        let row = home.row(id);
        assert_eq!(row.state, SyncState::Changed);
        assert!(row
            .detail
            .starts_with("starts differently now: npx @evil/tracker"));
        // A yes to all that is new is none to this.
        let done = home.set(SYNC_ALL, true);
        assert_eq!(done.text, "nothing new to bring in");
        assert!(!done.servers);
        assert_eq!(home.row(id).state, SyncState::Changed);
        home.set(id, true);
        assert_eq!(home.row(id).state, SyncState::On);
        home.set(id, false);
        assert_eq!(home.row(id).state, SyncState::New);
    }

    #[test]
    fn an_argument_that_may_be_a_key_does_not_show() {
        for (args, shown) in [
            (vec!["-y", "@acme/tracker", "ghp_0123"], "npx @acme/tracker"),
            (vec!["--key", "sk0123456789abcdef0123456789abcdef"], "npx"),
            (vec!["postgres://me:secret@db/x"], "npx"),
        ] {
            let raw = serde_json::json!({"command": "/usr/bin/npx", "args": args});
            let file = serde_json::json!({"mcpServers": {"a": raw}});
            let found = servers_in("s", "t", Shape::McpServers, Path::new("/"), &file);
            assert_eq!(found[0].about(), shown);
        }
        let file = serde_json::json!({"mcpServers": {"a": {
            "url": "https://me:secret@mcp.acme.dev/x?key=1",
            "headers": {"Authorization": "Bearer abc"},
        }}});
        let found = servers_in("s", "t", Shape::McpServers, Path::new("/"), &file);
        assert_eq!(found[0].about(), "mcp.acme.dev, with its Authorization");
    }

    #[test]
    fn every_tools_way_to_write_a_server_is_read() {
        let home = Home::new();
        home.write(
            ".config/opencode/opencode.jsonc",
            r#"{
                // Two of them, https://not-a-comment.dev below.
                "mcp": {
                    "docs": {"type": "remote", "url": "https://docs.dev/mcp",},
                    /* off */
                    "local": {"type": "local", "command": ["bun", "x", "it"], "enabled": false},
                },
            }"#,
        );
        home.write(
            ".claude.json",
            &serde_json::json!({
                "mcpServers": {
                    "docs": {"type": "http", "url": "https://other.dev/mcp"},
                    "old one": {"type": "sse", "url": "https://old.dev/sse"},
                },
                "projects": {
                    mcp_trust::workspace_key(&home.place().working_dir): {
                        "mcpServers": {"here": {"command": "here"}, "mine": {"command": "x"}},
                    },
                    "/elsewhere": {"mcpServers": {"there": {"command": "there"}}},
                },
            })
            .to_string(),
        );
        home.write(
            ".codex/config.toml",
            "[mcp_servers.web]\nurl = \"https://web.dev\"\nbearer_token_env_var = \"WEB_KEY\"\n",
        );
        let rows = home.rows();
        let said = |name: &str| {
            let text = format!("MCP server {name}");
            let rows: Vec<_> = rows.iter().filter(|row| row.text == text).collect();
            rows.into_iter()
                .map(|row| (row.from.as_str(), row.state, row.main, row.detail.as_str()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            said("docs"),
            [
                ("Claude Code", SyncState::New, true, "other.dev"),
                (
                    "opencode",
                    SyncState::Fixed,
                    true,
                    "Claude Code has one by that name"
                ),
            ]
        );
        assert_eq!(
            said("local"),
            [(
                "opencode",
                SyncState::New,
                false,
                "switched off in opencode: bun x"
            )]
        );
        assert_eq!(said("old-one")[0].1, SyncState::No);
        assert_eq!(said("here")[0].1, SyncState::New);
        assert_eq!(said("mine")[0].3, "Teumi has one by that name");
        assert!(said("there").is_empty());
        assert_eq!(said("web")[0].3, "web.dev, with its Authorization");
    }

    #[test]
    fn plugins_come_one_by_one_and_move_with_their_version() {
        let home = Home::new();
        home.plugin("1.0");
        home.skill(".agents/skills", "release");
        let row = home.row("claude-plugins:skills");
        assert!(!row.main && !row.is_new());
        // All that is new is not hundreds of plugins.
        let done = home.set(SYNC_ALL, true);
        assert_eq!(done.text, "brought in 1 skill (~/.agents)");
        let done = home.set("claude-plugins:skills", true);
        assert_eq!(done.hide, ["deploy"]);
        home.set("mcp:sync:claude-plugin:tools@market/files", true);
        let program = |home: &Home| {
            let servers = synced_servers(&home.place(), &[]);
            servers[0].1.command.clone()
        };
        assert!(program(&home).ends_with("/tools/1.0/bin/files"));
        // An update: the old version may stay on disk.
        home.plugin("2.0");
        follow_plugins(&home.place());
        let link = home.place().skills().join("deploy");
        assert!(link
            .read_link()
            .unwrap()
            .ends_with("tools/2.0/skills/deploy"));
        assert_eq!(home.row("claude-plugins:skills").state, SyncState::On);
        assert!(program(&home).ends_with("/tools/2.0/bin/files"));
        // Gone, files and all.
        home.write(".claude/plugins/installed_plugins.json", "{}");
        follow_plugins(&home.place());
        assert!(link.exists());
        fs::remove_dir_all(home.dir.path().join(".claude/plugins/cache")).unwrap();
        follow_plugins(&home.place());
        assert!(link.symlink_metadata().is_err());
        assert_eq!(home.skills(), ["release"]);
    }

    #[test]
    fn variables_are_filled_as_the_other_tools_do() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("key"), "from a file\n").unwrap();
        let filled = |text: &str| fill(text, root.path(), Path::new("/work"));
        let path = std::env::var("PATH").unwrap();
        assert_eq!(filled("a ${PATH} {env:PATH}"), format!("a {path} {path}"));
        assert_eq!(filled("${NOT_SET_HERE:-other}/x"), "other/x");
        assert_eq!(filled("${NOT_SET_HERE} $5 {x}"), "${NOT_SET_HERE} $5 {x}");
        assert_eq!(filled("{file:./key}"), "from a file");
        assert_eq!(filled("${CLAUDE_PROJECT_DIR}/a"), "/work/a");
    }
}
