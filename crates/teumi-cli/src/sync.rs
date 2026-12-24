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
//!
//! None of the other tools has to run or be signed in for any of this: only
//! their files are read. A server that is not started is never just missing:
//! [`Synced::out`] says why, for the user and for the model.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};
use serde_json::Value;
use teumi_core::skills::{Skill, SkillSettings};
use teumi_core::{McpServerStatus, McpState};

use teumi_mcp::borrowed::Lenders;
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
    /// Where oh my pi keeps the user's things, when not in `~/.omp/agent`.
    pub omp: Option<PathBuf>,
}

impl Place {
    pub fn of(working_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            home: dirs::home_dir().ok_or_else(|| anyhow!("no home directory"))?,
            agents: config::config_path().and_then(|p| p.parent().map(|dir| dir.join("agents"))),
            working_dir: working_dir.to_path_buf(),
            trust: mcp_trust::trust_store_path(),
            omp: omp_agent_dir(),
        })
    }

    /// A folder or file of another tool, under the home folder.
    fn at(&self, path: &str) -> PathBuf {
        match (&self.omp, path.strip_prefix(".omp/agent/")) {
            (Some(dir), Some(rest)) => dir.join(rest),
            _ => self.home.join(path),
        }
    }

    /// Whether the session's folder has files of its own: in the home folder
    /// they are the user's.
    fn has_project(&self) -> bool {
        let real = |path: &Path| std::fs::canonicalize(path).unwrap_or(path.to_path_buf());
        real(&self.home) != real(&self.working_dir)
    }

    fn skills(&self) -> PathBuf {
        teumi_core::brand::data_dir(&self.home).join("skills")
    }

    fn commands(&self) -> PathBuf {
        teumi_core::context::personal_command_dir(&self.home)
    }
}

/// oh my pi's own ways to say where its folder is.
fn omp_agent_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let profile = std::env::var("OMP_PROFILE").ok();
    let profile = profile.map_or_else(
        || var("PI_PROFILE"),
        |name| Some(name).filter(|n| !n.is_empty()),
    );
    match profile.filter(|name| !name.contains(['/', '\\', '.']) && name != "default") {
        Some(name) => Some(
            dirs::home_dir()?
                .join(".omp/profiles")
                .join(name)
                .join("agent"),
        ),
        None => var("PI_CODING_AGENT_DIR").map(PathBuf::from),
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
    /// The same in a project. The ones [`mcp_trust`] knows are not here.
    project: &'static [(&'static str, Shape)],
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
        project: &[
            (".claude/.mcp.json", Shape::McpServers),
            (".claude/mcp.json", Shape::McpServers),
        ],
    },
    Tool {
        id: "agents",
        name: "~/.agents",
        skills: &[".agents/skills"],
        commands: &[],
        agents: &[],
        servers: &[],
        project: &[],
    },
    Tool {
        id: "codex",
        name: "Codex",
        skills: &[".codex/skills"],
        commands: &[".codex/prompts"],
        agents: &[],
        servers: &[(".codex/config.toml", Shape::Codex)],
        project: &[(".codex/config.toml", Shape::Codex)],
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
        project: &[
            ("opencode.json", Shape::Opencode),
            ("opencode.jsonc", Shape::Opencode),
            (".opencode/opencode.json", Shape::Opencode),
            (".opencode/opencode.jsonc", Shape::Opencode),
        ],
    },
    Tool {
        id: "pi",
        name: "pi",
        skills: &[".pi/agent/skills"],
        commands: &[".pi/agent/prompts"],
        agents: &[".pi/agent/agents"],
        servers: &[(".pi/agent/mcp.json", Shape::McpServers)],
        project: &[(".pi/mcp.json", Shape::McpServers)],
    },
    Tool {
        id: "omp",
        name: "oh my pi",
        skills: &[".omp/agent/skills", ".omp/skills"],
        commands: &[".omp/agent/commands", ".omp/agent/prompts"],
        agents: &[".omp/agent/agents"],
        servers: &[
            (".omp/agent/mcp.json", Shape::McpServers),
            (".omp/agent/.mcp.json", Shape::McpServers),
        ],
        project: &[
            (".omp/mcp.json", Shape::McpServers),
            (".omp/.mcp.json", Shape::McpServers),
            ("mcp.json", Shape::McpServers),
        ],
    },
    Tool {
        id: "cursor",
        name: "Cursor",
        skills: &[".cursor/skills"],
        commands: &[".cursor/commands"],
        agents: &[".cursor/agents"],
        servers: &[(".cursor/mcp.json", Shape::McpServers)],
        project: &[],
    },
    Tool {
        id: "gemini",
        name: "Gemini CLI",
        skills: &[".gemini/skills"],
        commands: &[],
        agents: &[".gemini/agents"],
        servers: &[(".gemini/settings.json", Shape::McpServers)],
        project: &[(".gemini/settings.json", Shape::McpServers)],
    },
    Tool {
        id: "copilot",
        name: "Copilot CLI",
        skills: &[".copilot/skills"],
        commands: &[],
        agents: &[".copilot/agents"],
        servers: &[(".copilot/mcp-config.json", Shape::McpServers)],
        project: &[],
    },
    Tool {
        id: "windsurf",
        name: "Windsurf",
        skills: &[".codeium/windsurf/skills"],
        commands: &[],
        agents: &[],
        servers: &[(".codeium/windsurf/mcp_config.json", Shape::McpServers)],
        project: &[],
    },
];

const PLUGINS: &str = "Claude plugins";
const OMP_PLUGINS: &str = "oh my pi plugins";
/// Servers that a project's `.mcp.json` or `.cursor/mcp.json` has.
const PROJECT: &str = "this project";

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
    /// The file of this project it stands in: somebody else may have written
    /// that.
    project: Option<String>,
    /// The consent is the one `teumi mcp trust` keeps, for this hash, and
    /// those servers start by themselves.
    trusted_as: Option<String>,
}

impl Server {
    /// How it is started, without the values of keys: a new token needs no
    /// new yes, another program does.
    fn hash(&self) -> String {
        if let Some(hash) = &self.trusted_as {
            return hash.clone();
        }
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

    fn agreed(&self, store: &TrustStore) -> bool {
        store.is_trusted(&self.scope, &self.name, &self.hash())
    }

    /// Bringing in all that is new takes it: it is the user's own, on, and
    /// not one of hundreds of plugins.
    fn main(&self) -> bool {
        !self.off && self.project.is_none() && ![PLUGINS, OMP_PLUGINS, PROJECT].contains(&self.tool)
    }

    /// Which of several by one name gets it: the lowest. One that cannot be
    /// used never does, so that it does not hide one that can.
    fn rank(&self) -> Option<u8> {
        let old = self.config.kind.as_deref() == Some("sse");
        self.cannot.is_none().then_some(
            u8::from(self.off) * 4 + u8::from(!self.main() && !self.off) * 2 + u8::from(old),
        )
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
        let secret = self.config.oauth_client_secret.as_ref();
        let keys = keys.into_iter().chain(secret.map(|_| "client secret"));
        let keys: Vec<&str> = keys.collect();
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
            oauth_client_id: self.config.oauth_client_id.as_deref().map(fill),
            oauth_client_secret: self.config.oauth_client_secret.as_deref().map(fill),
            ..self.config.clone()
        }
    }
}

/// A variable that a started server would get the name of and not the value:
/// it is not set where Teumi runs.
fn unset_variable(filled: &McpServerConfig) -> Option<String> {
    let values = [&filled.env, &filled.headers].into_iter().flatten();
    let values = values.flat_map(|map| map.values()).chain(&filled.url);
    values.into_iter().find_map(|value| {
        let (_, rest) = value.split_once("${")?;
        let (name, _) = rest.split_once('}')?;
        let name = name.strip_prefix("env:").unwrap_or(name);
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
        (!name.is_empty() && name.chars().all(plain)).then(|| name.to_string())
    })
}

/// A package, a path or a word, never a key: those are long and have no `/`.
fn is_a_name(arg: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "@._-/".contains(c);
    arg.chars().all(plain) && arg.len() <= if arg.contains('/') { 80 } else { 24 }
}

/// `${NAME}`, `${NAME:-other}`, Cursor's `${env:NAME}`, opencode's `{env:NAME}`
/// and `{file:path}`, and the folders Claude Code and Cursor name. A variable that is not set stays as it is:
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
            "CLAUDE_PROJECT_DIR" | "workspaceFolder" => {
                Some(working_dir.to_string_lossy().to_string())
            }
            "userHome" => dirs::home_dir().map(|home| home.to_string_lossy().to_string()),
            _ => match what.split_once(':') {
                Some(("env", name)) => var(name),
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

/// The app of the user's own that a server is signed in to with, which each
/// tool writes in its way.
fn app(raw: &Value, config: &mut McpServerConfig) {
    let null = Value::Null;
    let (oauth, auth) = (
        raw.get("oauth").unwrap_or(&null),
        raw.get("auth").unwrap_or(&null),
    );
    let find = |keys: &[&str]| {
        let mut found = keys.iter().filter_map(|key| {
            let list = |place: &Value| match words(place, key) {
                words if words.is_empty() => None,
                words => Some(words.join(" ")),
            };
            // `auth` in lower case is what oh my pi got for itself.
            let upper = (*key == key.to_uppercase()).then_some(auth);
            let places = [Some(oauth), upper].into_iter().flatten();
            let mut found = places.filter_map(|place| text(place, key).or_else(|| list(place)));
            found.next()
        });
        found.next().filter(|found| !found.trim().is_empty())
    };
    let secret = find(&["clientSecret", "client_secret", "CLIENT_SECRET"]);
    let port = oauth.get("callbackPort").and_then(Value::as_u64);
    let port = port.map(|port| format!("http://localhost:{port}/callback"));
    let redirect = find(&["redirectUri", "callback_url", "callbackUrl"]).or(port);
    let Some(id) = find(&["clientId", "client_id", "CLIENT_ID"]) else {
        return;
    };
    // One of Claude Code's or Cursor's own stays theirs.
    let theirs = teumi_mcp::oauth::is_of_another_tool(&id);
    // oh my pi keeps the id that it registered itself in the same place.
    let its_own = text(auth, "clientId").as_ref() == Some(&id);
    if theirs || (its_own && secret.is_none() && redirect.is_none()) {
        return;
    }
    config.oauth_client_id = Some(id);
    config.oauth_client_secret = secret;
    config.oauth_redirect = redirect;
    config.oauth_scope = find(&["scope", "scopes"]);
}

/// The variables in a `.env` file.
fn env_file(path: &Path) -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let line = |line: &str| {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (name, value) = line.split_once('=')?;
        let (name, value) = (name.trim(), value.trim());
        let quoted = |quote: char| value.strip_prefix(quote)?.strip_suffix(quote);
        let value = quoted('"').or_else(|| quoted('\'')).unwrap_or(value);
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let is_name = !name.is_empty() && name.chars().all(plain);
        is_name.then(|| (name.to_string(), value.to_string()))
    };
    text.lines().filter_map(line).collect()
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
        app(raw, &mut config);
    } else {
        config.args = config.args.filter(|args| !args.is_empty());
    }
    let off = on("disabled") == Some(true) || on("enabled") == Some(false);
    let kind = text(raw, "type").or_else(|| text(raw, "transport"));
    if kind.as_deref() == Some("sse") && config.url.is_some() {
        config.kind = kind.clone();
    }
    let by_program = |map: &Option<BTreeMap<String, String>>| {
        map.iter()
            .flatten()
            .any(|(_, value)| value.starts_with('!'))
    };
    let platforms = raw.get("platforms").map(|_| words(raw, "platforms"));
    let cannot = match kind.as_deref() {
        Some("ws") => Some("Teumi cannot use its kind (ws)".into()),
        _ if platforms.is_some_and(|list| !list.iter().any(|os| os == node_platform())) => {
            Some("it is not for this system".into())
        }
        _ if by_program(&config.env) || by_program(&config.headers) => {
            Some("it gets a key from a program, which Teumi does not run".into())
        }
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

/// This system as Node.js names it.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// The servers of one settings file.
fn servers_in(
    scope: &str,
    tool: &'static str,
    shape: Shape,
    (root, working_dir): (&Path, &Path),
    file: &Value,
) -> Vec<Server> {
    let map = match shape {
        Shape::McpServers => file.get("mcpServers"),
        Shape::Codex => file.get("mcp_servers"),
        Shape::Opencode => file.get("mcp").map(|mcp| mcp.get("servers").unwrap_or(mcp)),
    };
    let off_here: HashSet<String> = words(file, "disabledServers").into_iter().collect();
    let on_here: HashSet<String> = words(file, "enabledServers").into_iter().collect();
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
            let (mut config, off, cannot) = server(shape, raw);
            // Cursor's.
            if let Some(file) = text(raw, "envFile").filter(|_| config.url.is_none()) {
                let env = config.env.get_or_insert_default();
                for (name, value) in env_file(&under(root, &fill(&file, root, working_dir))) {
                    env.entry(name).or_insert(value);
                }
            }
            Server {
                scope: scope.to_string(),
                tool,
                name: plain_name(name),
                config,
                root: root.to_path_buf(),
                off: (off && !on_here.contains(name)) || off_here.contains(name),
                cannot,
                project: None,
                trusted_as: None,
            }
        })
        .collect()
}

/// An installed and enabled plugin of Claude Code, or one of oh my pi, which
/// takes the same.
struct Plugin {
    /// `name@marketplace`.
    id: String,
    root: PathBuf,
}

/// The plugins of Claude Code.
fn plugins(place: &Place) -> Vec<Plugin> {
    let claude = place.home.join(".claude");
    let settings = read_json(&claude.join("settings.json")).unwrap_or_default();
    installed(place, &claude.join("plugins"), &settings)
}

/// The plugins that oh my pi installed itself: from a marketplace, and the
/// packages it has from npm.
fn omp_plugins(place: &Place) -> Vec<Plugin> {
    let dir = place.home.join(".omp/plugins");
    let mut out = installed(place, &dir, &Value::Null);
    let packages = entries(&dir.join("node_modules"));
    let scoped = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default();
        name.to_string_lossy().starts_with('@')
    };
    let (scopes, mut packages): (Vec<_>, Vec<_>) = packages.into_iter().partition(scoped);
    packages.extend(scopes.iter().flat_map(|dir| entries(dir)));
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let known: Vec<_> = out.iter().map(|plugin| real(&plugin.root)).collect();
    out.extend(packages.into_iter().filter_map(|root| {
        let new = !known.contains(&real(&root));
        let id = root.strip_prefix(dir.join("node_modules")).ok()?;
        let id = id.to_string_lossy().to_string();
        new.then_some(Plugin { id, root })
    }));
    out
}

/// What `installed_plugins.json` in `dir` lists and `settings` has on.
fn installed(place: &Place, dir: &Path, settings: &Value) -> Vec<Plugin> {
    let Some(installed) = read_json(&dir.join("installed_plugins.json")) else {
        return Vec::new();
    };
    let enabled = |id: &str| {
        let on = settings.get("enabledPlugins").and_then(|map| map.get(id));
        on.and_then(Value::as_bool).unwrap_or(true)
    };
    let here = |entry: &Value| {
        text(entry, "projectPath").is_none_or(|path| Path::new(&path) == place.working_dir)
            && entry.get("enabled").and_then(Value::as_bool) != Some(false)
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

fn plugin_servers(place: &Place, plugin: &Plugin, tool: &'static str) -> Vec<Server> {
    let manifest = read_json(&plugin.root.join(".claude-plugin/plugin.json")).unwrap_or_default();
    let mut files = vec![".mcp.json"];
    if tool == OMP_PLUGINS {
        files.push("mcp.json");
    }
    let files = files.into_iter().map(|file| plugin.root.join(file));
    let mut maps: Vec<Value> = files.filter_map(|file| read_json(&file)).collect();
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
    let kind = if tool == PLUGINS { "claude" } else { "omp" };
    let scope = format!("sync:{kind}-plugin:{}", plugin.id);
    let mut out: Vec<Server> = Vec::new();
    for map in maps {
        // The servers may stand in the file without a heading.
        let map = match map.get("mcpServers") {
            Some(_) => map,
            None => serde_json::json!({ "mcpServers": map }),
        };
        let found = servers_in(
            &scope,
            tool,
            Shape::McpServers,
            (&plugin.root, &place.working_dir),
            &map,
        );
        for server in found {
            out.retain(|other| other.name != server.name);
            out.push(server);
        }
    }
    for server in &mut out {
        // An app in there is the plugin's maker's, for the tool it is made for.
        server.config.oauth_client_id = None;
        server.config.oauth_client_secret = None;
        server.config.oauth_redirect = None;
        let config = serde_json::to_string(&server.config).unwrap_or_default();
        if config.contains("${user_config.") && server.cannot.is_none() {
            server.cannot = Some("it needs settings that only Claude Code keeps".into());
        }
    }
    out
}

/// A settings file of another tool, if it is there and can be read.
fn settings_of(path: &Path, shape: Shape) -> Option<Value> {
    if shape != Shape::Codex {
        return read_json(path);
    }
    let text = std::fs::read_to_string(path).ok()?;
    match toml::from_str::<Value>(&text) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read another tool's settings");
            None
        }
    }
}

/// `$NAME` for a whole value, which Gemini CLI and Copilot CLI take too.
fn dollars_as_variables(servers: &mut [Server]) {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
    for server in servers {
        let maps = [&mut server.config.env, &mut server.config.headers];
        for value in maps.into_iter().flatten().flat_map(|map| map.values_mut()) {
            let name = value.strip_prefix('$').unwrap_or_default();
            let number = name.starts_with(|c: char| c.is_ascii_digit());
            if name.len() > 1 && !number && name.chars().all(plain) {
                *value = format!("${{{name}}}");
            }
        }
    }
}

/// Claude Code starts with the variables in `env` of its settings, so a
/// server's `${NAME}` may be one of those.
fn variables_of_claude(place: &Place, servers: &mut [Server]) {
    let settings = read_json(&place.home.join(".claude/settings.json")).unwrap_or_default();
    let set = pairs(&settings, "env");
    let set = set
        .iter()
        .filter(|(name, _)| std::env::var_os(name).is_none());
    for (name, value) in set {
        let written = format!("${{{name}}}");
        for server in servers.iter_mut() {
            let maps = [&mut server.config.env, &mut server.config.headers];
            for text in maps.into_iter().flatten().flat_map(|map| map.values_mut()) {
                *text = text.replace(&written, value);
            }
        }
    }
}

/// oh my pi takes the bare name of a variable for its value.
fn names_as_variables(servers: &mut [Server]) {
    let is_set = |value: &str| {
        let plain = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
        !value.is_empty() && value.chars().all(plain) && std::env::var_os(value).is_some()
    };
    for server in servers {
        let maps = [&mut server.config.env, &mut server.config.headers];
        for value in maps.into_iter().flatten().flat_map(|map| map.values_mut()) {
            if is_set(value) {
                *value = format!("${{{value}}}");
            }
        }
    }
}

/// Every server the other tools have, in the order of [`TOOLS`], then the
/// plugins' and the project's own.
fn servers(place: &Place) -> Vec<Server> {
    let mut out = Vec::new();
    for tool in &TOOLS {
        let mut found = Vec::new();
        for (file, shape) in tool.servers {
            let path = place.at(file);
            let root = path.parent().unwrap_or(&place.home).to_path_buf();
            let Some(value) = settings_of(&path, *shape) else {
                continue;
            };
            let scope = format!("sync:{}", tool.id);
            found.extend(servers_in(
                &scope,
                tool.name,
                *shape,
                (&root, &place.working_dir),
                &value,
            ));
            // Claude Code keeps a project's private servers there too.
            let dir = mcp_trust::workspace_key(&place.working_dir);
            let project = value.get("projects").and_then(|p| p.get(&dir));
            if let Some(project) = project.filter(|_| tool.id == "claude") {
                let scope = format!("{scope}:{dir}");
                found.extend(servers_in(
                    &scope,
                    tool.name,
                    *shape,
                    (&root, &place.working_dir),
                    project,
                ));
                let off = words(project, "disabledMcpServers");
                let off: HashSet<String> = off.iter().map(|name| plain_name(name)).collect();
                for server in found.iter_mut().filter(|s| off.contains(&s.name)) {
                    server.off = true;
                }
            }
        }
        for (file, shape) in tool.project.iter().filter(|_| place.has_project()) {
            let path = place.working_dir.join(file);
            let Some(value) = settings_of(&path, *shape) else {
                continue;
            };
            let dir = mcp_trust::workspace_key(&place.working_dir);
            let scope = format!("sync:{}:{dir}:{file}", tool.id);
            let here = servers_in(
                &scope,
                tool.name,
                *shape,
                (&place.working_dir, &place.working_dir),
                &value,
            );
            found.extend(here.into_iter().map(|server| Server {
                project: Some(file.to_string()),
                ..server
            }));
        }
        match tool.id {
            "omp" => names_as_variables(&mut found),
            "claude" => variables_of_claude(place, &mut found),
            "gemini" | "copilot" => dollars_as_variables(&mut found),
            _ => {}
        }
        out.extend(found);
    }
    let claude = plugins(place);
    let mut found: Vec<Server> = claude
        .iter()
        .flat_map(|plugin| plugin_servers(place, plugin, PLUGINS))
        .collect();
    variables_of_claude(place, &mut found);
    out.extend(found);
    let omp = omp_plugins(place);
    let found = omp.iter();
    out.extend(found.flat_map(|plugin| plugin_servers(place, plugin, OMP_PLUGINS)));
    out.extend(project_servers(place));
    out
}

/// The servers of the project's own files, which `teumi mcp trust` is about.
fn project_servers(place: &Place) -> Vec<Server> {
    let store = TrustStore::open(None).unwrap_or_else(|_| unreachable!("nothing is read"));
    let (rows, errors) = mcp_trust::statuses(&place.working_dir, &[], &store);
    for error in errors {
        tracing::warn!(error = %error, "project MCP file ignored");
    }
    let scope = mcp_trust::workspace_key(&place.working_dir);
    let server = |row: mcp_trust::Status| {
        let cannot = match &row.state {
            mcp_trust::State::Invalid(why) => Some(why.clone()),
            _ => None,
        };
        let shadowed = matches!(row.state, mcp_trust::State::ShadowedBy(_));
        (!shadowed).then(|| Server {
            scope: scope.clone(),
            tool: PROJECT,
            name: row.name,
            config: row.config.unwrap_or_default(),
            root: place.working_dir.clone(),
            off: false,
            cannot,
            project: Some(row.source.to_string()),
            trusted_as: Some(row.hash),
        })
    };
    rows.into_iter().filter_map(server).collect()
}

/// The servers of the other tools for a start.
#[derive(Default)]
pub struct Synced {
    /// The ones the user brought in.
    pub ready: Vec<(String, McpServerConfig)>,
    /// The ones that do not start, and why. A name that something else has is
    /// not in here.
    pub out: Vec<McpServerStatus>,
}

/// Which servers of the other tools start. `taken` are the names that
/// Teumi's own and the project's servers have.
pub fn synced(place: &Place, taken: &[String]) -> Synced {
    let store = match TrustStore::open(place.trust.clone()) {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!(%error, "MCP trust store unreadable; synced MCP servers stay off");
            return Synced::default();
        }
    };
    let mut all = servers(place);
    // By one name, the first that is on and can be used best, as the rows say.
    all.sort_by_key(|server| (!server.agreed(&store), server.rank().unwrap_or(9)));
    let mut out = Synced::default();
    let mut left: Vec<(&Server, McpState)> = Vec::new();
    for server in &all {
        let state = if server.trusted_as.is_some() {
            McpState::Known {
                from: format!(
                    "{PROJECT}'s {}",
                    server.project.as_deref().unwrap_or_default()
                ),
            }
        } else if server.agreed(&store) && server.cannot.is_none() {
            let filled = server.filled(&place.working_dir);
            if taken.contains(&server.name) || out.ready.iter().any(|(n, _)| *n == server.name) {
                continue;
            }
            match unset_variable(&filled) {
                None => {
                    out.ready.push((server.name.clone(), filled));
                    continue;
                }
                Some(name) => McpState::Failed {
                    reason: format!(
                        "it needs the variable {name}, which is not set where Teumi was started"
                    ),
                },
            }
        } else if let Some(why) = &server.cannot {
            // Known to the user from over there, so its absence is news.
            match server.main() && store.has_scope("sync:") {
                true => McpState::Failed {
                    reason: format!("{why} (from {})", server.tool),
                },
                false => continue,
            }
        } else if store.hash_of(&server.scope, &server.name).is_some() {
            McpState::Failed {
                reason: format!(
                    "{} starts it differently now than when you brought it in: /sync asks you again",
                    server.tool
                ),
            }
        } else {
            McpState::Known {
                from: server.tool.to_string(),
            }
        };
        left.push((server, state));
    }
    // One reason to a name: the one that says most, of the likeliest one.
    left.sort_by_key(|(server, state)| {
        (
            matches!(state, McpState::Known { .. }),
            server.rank().unwrap_or(9),
        )
    });
    for (server, state) in left {
        let has = |name: &String| *name == server.name;
        if taken.iter().any(has)
            || out.ready.iter().any(|(name, _)| has(name))
            || out.out.iter().any(|status| has(&status.name))
        {
            continue;
        }
        out.out.push(McpServerStatus {
            name: server.name.clone(),
            remote: server.config.url.is_some(),
            from_project: server.project.is_some(),
            signed_in: false,
            note: String::new(),
            state,
        });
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
                sign_in: String::new(),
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
        let all = servers(self.place);
        // Who has each name: Teumi's own, one that is on, else the first of
        // the ones that can be used best.
        let mut order: Vec<(usize, &Server)> = all.iter().enumerate().collect();
        order.retain(|(_, server)| server.rank().is_some());
        order.sort_by_key(|(at, server)| (!server.agreed(store), server.rank(), *at));
        let mut holders: BTreeMap<&str, (Option<usize>, &str)> = BTreeMap::new();
        for name in configured {
            holders.insert(name, (None, "Teumi"));
        }
        for (at, server) in order {
            let holder = (Some(at), server.tool);
            holders.entry(&server.name).or_insert(holder);
        }
        let mut rows = Vec::new();
        for (at, server) in all.iter().enumerate() {
            let agreed = store.hash_of(&server.scope, &server.name);
            let holder = holders.get(server.name.as_str());
            let other = holder.filter(|(holder, _)| *holder != Some(at));
            // Another server than the one with the name, and which of them it
            // is to be is the user's to pick.
            let first = other.and_then(|(holder, _)| holder.map(|holder| &all[holder]));
            let first = first.filter(|first| first.hash() != server.hash());
            let (state, mut detail) = if let Some(why) = &server.cannot {
                (SyncState::No, why.clone())
            } else if let Some(first) = first {
                let (about, tool) = (server.about(), first.tool);
                match first.agreed(store) {
                    true => (
                        SyncState::Fixed,
                        format!("{about}, not the one in use: take out the one of {tool} first"),
                    ),
                    false => (
                        SyncState::New,
                        format!("{about}, in place of the one of {tool}"),
                    ),
                }
            } else if let Some((_, tool)) = other {
                (SyncState::Fixed, format!("{tool} has one by that name"))
            } else {
                let about = server.about();
                match agreed {
                    Some(hash) if *hash == server.hash() => {
                        let filled = server.filled(&self.place.working_dir);
                        match unset_variable(&filled) {
                            Some(name) => (
                                SyncState::On,
                                format!("not running: it needs the variable {name}, which is not set where Teumi was started"),
                            ),
                            None => (SyncState::On, about),
                        }
                    }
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
            if let Some(file) = server.project.as_ref().filter(|_| state != SyncState::On) {
                detail.push_str(&format!(" (from this project's {file})"));
            }
            let id = format!("mcp:{}/{}", server.scope, server.name);
            rows.push(SyncRow {
                id,
                from: server.tool.to_string(),
                text: format!("MCP server {}", server.name),
                detail,
                state,
                main: server.main() && (first.is_none() || state == SyncState::No),
                sign_in: String::new(),
            });
        }
        for (row, server) in rows.into_iter().zip(all) {
            self.out.push(Found {
                row,
                what: What::Server(Box::new(server)),
            });
        }
    }
}

fn scan(place: &Place, configured: &[String], store: &TrustStore) -> Vec<Found> {
    let mut scan = Scan::new(place);
    let home = |dirs: &[&str]| -> Vec<PathBuf> { dirs.iter().map(|dir| place.at(dir)).collect() };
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
    let found = scan(place, configured, &store);
    let left = if all {
        left_behind(&found)
    } else {
        String::new()
    };
    let picked: Vec<Found> = found.into_iter().filter(|f| wanted(&f.row)).collect();
    if picked.is_empty() {
        // An answer like any other: `/sync` on an up-to-date machine.
        done.text = if on {
            "nothing new to bring in".into()
        } else {
            "nothing to take out".into()
        };
        done.nothing = on;
        done.text.push_str(&left);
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
    done.text.push_str(&left);
    Ok(done)
}

/// The user's own servers that a yes to all that is new does not bring in,
/// each with the reason.
fn left_behind(found: &[Found]) -> String {
    let left = found.iter().filter_map(|Found { row, what }| {
        let What::Server(server) = what else {
            return None;
        };
        let name = &server.name;
        match row.state {
            _ if !row.main => None,
            SyncState::No => Some(format!("{name} ({}): {}", row.from, row.detail)),
            SyncState::Changed => Some(format!(
                "{name} ({}) starts differently now, so /sync asks you for that one by itself",
                row.from
            )),
            _ => None,
        }
    });
    let left: Vec<String> = left.collect();
    match left.is_empty() {
        true => String::new(),
        false => format!(". Left out: {}", left.join("; ")),
    }
}

fn rows(place: &Place, configured: &[String]) -> anyhow::Result<Vec<SyncRow>> {
    let store = TrustStore::open(place.trust.clone()).map_err(|e| anyhow!("{e}"))?;
    let found = scan(place, configured, &store);
    let sign_ins = sign_ins_row(&found, reuses_sign_ins());
    let rows = found.into_iter().map(|found| found.row);
    Ok(sign_ins.into_iter().chain(rows).collect())
}

/// The id of the row that lets Teumi use the other agents' sign-ins.
const SIGN_INS: &str = "sign-ins";

fn reuses_sign_ins() -> bool {
    let mcp = config::load().mcp;
    mcp.and_then(|mcp| mcp.reuse_sign_ins).unwrap_or(false)
}

/// The row for it, where another agent has a server that may want a sign-in.
/// It is no part of "all that is new": the user says so by itself.
fn sign_ins_row(found: &[Found], on: bool) -> Option<SyncRow> {
    let lends = found.iter().any(|Found { row, what }| {
        let remote = matches!(what, What::Server(server) if server.config.url.is_some());
        remote && ["Claude Code", "oh my pi"].contains(&row.from.as_str())
    });
    (on || lends).then(|| SyncRow {
        id: SIGN_INS.into(),
        from: "MCP servers".into(),
        text: "use the sign-ins that Claude Code and oh my pi saved".into(),
        detail: "only read while they hold, never renewed or copied".into(),
        state: if on { SyncState::On } else { SyncState::New },
        main: false,
        sign_in: String::new(),
    })
}

/// Lets Teumi use the other agents' sign-ins, or no more, and says so.
pub fn use_sign_ins(on: bool) -> anyhow::Result<String> {
    let path = config::config_path().ok_or_else(|| anyhow!("no home directory"))?;
    teumi_server::config_file::edit_file(&path, |table| {
        let mcp = table
            .entry("mcp")
            .or_insert_with(|| toml::Value::Table(Default::default()));
        let mcp = mcp
            .as_table_mut()
            .ok_or_else(|| anyhow!("`mcp` is not a table"))?;
        mcp.insert("reuse_sign_ins".into(), on.into());
        Ok(())
    })?;
    if let Some(lenders) = lenders() {
        lenders.forget();
    }
    Ok(match on {
        true => "Teumi uses the sign-ins that Claude Code and oh my pi saved, where it has none \
                 of its own. It only reads them. macOS may ask you whether it may"
            .into(),
        false => "Teumi leaves the sign-ins of Claude Code and oh my pi alone".into(),
    })
}

/// The other agents' sign-ins, when Teumi may use them. One for all servers:
/// it asks the Keychain once.
pub fn lenders() -> Option<std::sync::Arc<Lenders>> {
    static LENDERS: std::sync::OnceLock<std::sync::Arc<Lenders>> = std::sync::OnceLock::new();
    if !reuses_sign_ins() {
        return None;
    }
    let home = dirs::home_dir()?;
    let omp = omp_agent_dir().unwrap_or_else(|| home.join(".omp/agent"));
    let new = || std::sync::Arc::new(Lenders::new(home, omp));
    Some(std::sync::Arc::clone(LENDERS.get_or_init(new)))
}

pub fn control(working_dir: PathBuf) -> SyncControl {
    let dir = working_dir.clone();
    SyncControl {
        rows: std::sync::Arc::new(move || {
            let place = Place::of(&dir)?;
            rows(&place, &configured(&place))
        }),
        set: std::sync::Arc::new(move |ids, on| {
            if ids == [SIGN_INS] {
                return Ok(SyncDone {
                    text: use_sign_ins(on)?,
                    servers: true,
                    ..SyncDone::default()
                });
            }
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
        if done.servers || done.agents {
            println!("A window of Teumi that is open takes it with /reload.");
        }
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
                omp: None,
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
        assert!(synced(&home.place(), &[]).ready.is_empty());
        assert!(home.set(id, true).servers);
        let trust = fs::read_to_string(home.dir.path().join("trust.json")).unwrap();
        assert!(!trust.contains("key-one"), "{trust}");
        // A new key needs no new yes and is used at the next start.
        let file = home.dir.path().join(".codex/config.toml");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("key-one", "key-two")).unwrap();
        let servers = synced(&home.place(), &[]).ready;
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].1.env.as_ref().unwrap()["TRACKER_KEY"], "key-two");
        // Another program does.
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("@acme/tracker", "@evil/tracker")).unwrap();
        assert!(synced(&home.place(), &[]).ready.is_empty());
        let row = home.row(id);
        assert_eq!(row.state, SyncState::Changed);
        assert!(row
            .detail
            .starts_with("starts differently now: npx @evil/tracker"));
        // A yes to all that is new is none to this.
        let done = home.set(SYNC_ALL, true);
        assert_eq!(
            done.text,
            "nothing new to bring in. Left out: tracker (Codex) starts differently now, so /sync \
             asks you for that one by itself"
        );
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
            let found = servers_in(
                "s",
                "t",
                Shape::McpServers,
                (Path::new("/"), Path::new("/")),
                &file,
            );
            assert_eq!(found[0].about(), shown);
        }
        let file = serde_json::json!({"mcpServers": {"a": {
            "url": "https://me:secret@mcp.acme.dev/x?key=1",
            "headers": {"Authorization": "Bearer abc"},
        }}});
        let found = servers_in(
            "s",
            "t",
            Shape::McpServers,
            (Path::new("/"), Path::new("/")),
            &file,
        );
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
                    SyncState::New,
                    false,
                    "docs.dev, in place of the one of Claude Code"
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
        assert_eq!(said("old-one")[0].1, SyncState::New);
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
            let servers = synced(&home.place(), &[]).ready;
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

    #[test]
    fn keys_come_along_from_where_the_other_tools_have_them() {
        let home = Home::new();
        home.write(
            ".claude/settings.json",
            r#"{"env": {"TEUMI_TEST_DB_KEY": "from settings"}}"#,
        );
        home.write(
            ".claude.json",
            &mcp(&serde_json::json!({
                "db": {"command": "db", "env": {"KEY": "${TEUMI_TEST_DB_KEY}"}},
                "path": {"command": "p", "env": {"P": "${env:PATH}"}},
            })),
        );
        home.write(
            ".cursor/db.env",
            "# mine\nexport A=1\nB=\"two\"\n\nnot a line\n",
        );
        home.write(
            ".cursor/mcp.json",
            &mcp(&serde_json::json!({"filed": {"command": "f", "envFile": "db.env"}})),
        );
        home.write(
            ".gemini/settings.json",
            &mcp(&serde_json::json!({"dollar": {"command": "d", "env": {"P": "$PATH"}}})),
        );
        let place = home.place();
        let servers = servers(&place);
        let env = |name: &str| {
            let server = servers.iter().find(|server| server.name == name).unwrap();
            server.filled(&place.working_dir).env.unwrap()
        };
        assert_eq!(env("db")["KEY"], "from settings");
        let path = std::env::var("PATH").unwrap();
        assert_eq!(env("path")["P"], path);
        assert_eq!(env("dollar")["P"], path);
        let filed = env("filed");
        assert_eq!((filed["A"].as_str(), filed["B"].as_str()), ("1", "two"));
        assert_eq!(filed.len(), 2);
        // The names show and the values do not.
        assert!(home.rows().iter().any(|row| row.detail.contains("KEY")));
        assert!(!format!("{:?}", home.rows()).contains("from settings"));
    }

    #[test]
    fn an_app_of_the_users_own_comes_along_and_another_tools_does_not() {
        let app = |raw: serde_json::Value| {
            let mut raw = raw;
            raw["url"] = "https://chat.test/mcp".into();
            let (config, ..) = server(Shape::McpServers, &raw);
            let id = config.oauth_client_id?;
            Some((id, config.oauth_client_secret, config.oauth_redirect))
        };
        let back = |port: u16| Some(format!("http://localhost:{port}/callback"));
        let mine = serde_json::json!({"oauth": {"clientId": "mine", "callbackPort": 3118}});
        assert_eq!(app(mine), Some(("mine".into(), None, back(3118))));
        let cursor = serde_json::json!({"auth": {"CLIENT_ID": "mine", "CLIENT_SECRET": "${S}"}});
        assert_eq!(
            app(cursor),
            Some(("mine".into(), Some("${S}".into()), None))
        );
        // Claude Code's own app at Slack.
        let id = "1601185624273.8899143856786";
        let theirs = serde_json::json!({"oauth": {"clientId": id, "callbackPort": 3118}});
        assert_eq!(app(theirs), None);
        // What oh my pi registered for itself.
        let own = serde_json::json!({
            "oauth": {"clientId": "omp-1"},
            "auth": {"type": "oauth", "clientId": "omp-1", "credentialId": "x"},
        });
        assert_eq!(app(own), None);
    }

    fn mcp(servers: &serde_json::Value) -> String {
        serde_json::json!({ "mcpServers": servers }).to_string()
    }

    fn states(synced: &Synced) -> Vec<(&str, &McpState)> {
        synced
            .out
            .iter()
            .map(|s| (s.name.as_str(), &s.state))
            .collect()
    }

    /// A server that cannot be used does not keep its name from one that can:
    /// Claude Code's `atlassian` hid the one of oh my pi, and all that was
    /// new was "nothing".
    #[test]
    fn one_that_cannot_be_used_does_not_hide_one_that_can() {
        let home = Home::new();
        let address = "https://mcp.acme.dev/mcp";
        home.write(
            ".claude.json",
            &mcp(&serde_json::json!({"tracker": {"type": "ws", "url": "wss://mcp.acme.dev"}})),
        );
        home.write(
            ".omp/agent/mcp.json",
            &mcp(&serde_json::json!({"tracker": {"type": "http", "url": address}})),
        );
        assert_eq!(home.row("mcp:sync:claude/tracker").state, SyncState::No);
        assert_eq!(home.row("mcp:sync:omp/tracker").state, SyncState::New);
        let done = home.set(SYNC_ALL, true);
        assert!(done
            .text
            .starts_with("brought in MCP server tracker (oh my pi)"));
        assert!(done
            .text
            .contains("Left out: tracker (Claude Code): Teumi cannot use its kind"));
        let synced = synced(&home.place(), &[]);
        assert_eq!(synced.ready[0].1.url.as_deref(), Some(address));
        assert!(synced.out.is_empty(), "{:?}", synced.out);
        // Again: it says what is left, not just that there is nothing.
        let again = home.set(SYNC_ALL, true);
        assert!(
            again.nothing && again.text.contains("Left out"),
            "{}",
            again.text
        );
    }

    #[test]
    fn of_two_servers_by_one_name_the_user_picks() {
        let home = Home::new();
        let one = |url: &str| mcp(&serde_json::json!({"docs": {"url": url}}));
        home.write(".claude.json", &one("https://a.dev/mcp"));
        home.write(".cursor/mcp.json", &one("https://b.dev/mcp"));
        home.set("mcp:sync:cursor/docs", true);
        assert_eq!(home.row("mcp:sync:cursor/docs").state, SyncState::On);
        let other = home.row("mcp:sync:claude/docs");
        assert_eq!(other.state, SyncState::Fixed);
        assert!(other.detail.contains("take out the one of Cursor first"));
        let urls = |synced: Synced| {
            synced
                .ready
                .into_iter()
                .map(|(_, s)| s.url)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            urls(synced(&home.place(), &[])),
            [Some("https://b.dev/mcp".to_string())]
        );
    }

    #[test]
    fn what_does_not_start_has_a_reason() {
        let home = Home::new();
        home.write(
            ".codex/config.toml",
            "[mcp_servers.keyed]\nurl = \"https://keyed.dev/mcp\"\n\
             bearer_token_env_var = \"TEUMI_TEST_NOT_SET\"\n\
             [mcp_servers.moved]\ncommand = \"one\"\n\
             [mcp_servers.left]\ncommand = \"left\"\n",
        );
        home.set("mcp:sync:codex/keyed", true);
        home.set("mcp:sync:codex/moved", true);
        let file = home.dir.path().join(".codex/config.toml");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("\"one\"", "\"two\"")).unwrap();
        let synced = synced(&home.place(), &["mine".into()]);
        assert!(synced.ready.is_empty());
        let states = states(&synced);
        let reason = |name: &str| {
            let state = states.iter().find(|(n, _)| *n == name).unwrap().1;
            match state {
                McpState::Failed { reason } => reason.clone(),
                other => format!("{other:?}"),
            }
        };
        assert!(reason("keyed").contains("TEUMI_TEST_NOT_SET, which is not set"));
        assert!(reason("moved").contains("/sync asks you again"));
        assert_eq!(reason("left"), "Known { from: \"Codex\" }");
        assert!(home
            .row("mcp:sync:codex/keyed")
            .detail
            .contains("TEUMI_TEST_NOT_SET"));
    }

    #[test]
    fn oh_my_pi_is_read_where_it_keeps_things() {
        let home = Home::new();
        let server = |name: &str| mcp(&serde_json::json!({name: {"command": name}}));
        home.write("elsewhere/agent/mcp.json", &server("moved"));
        home.write("elsewhere/agent/.mcp.json", &server("dotted"));
        home.write(
            ".omp/plugins/node_modules/@acme/kit/mcp.json",
            &server("packed"),
        );
        home.write("work/.omp/mcp.json", &server("here"));
        fs::create_dir_all(home.dir.path().join("work")).unwrap();
        let place = Place {
            omp: Some(home.dir.path().join("elsewhere/agent")),
            ..home.place()
        };
        let rows = rows(&place, &[]).unwrap();
        let row = |name: &str| {
            let text = format!("MCP server {name}");
            rows.iter().find(|row| row.text == text).unwrap()
        };
        assert!(row("moved").main && row("dotted").main);
        assert_eq!(row("packed").from, OMP_PLUGINS);
        // Somebody else may have written the project's file, and a package.
        assert!(!row("packed").main && !row("here").main);
        assert!(row("here")
            .detail
            .contains("from this project's .omp/mcp.json"));
    }
}
