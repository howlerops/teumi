//! Terminal startup: which server the app talks to, and whether it starts
//! one. The decision is pure ([`decide`]): the websocket probe, the unix
//! socket probe and the `teumi` binary lookup are injected, so every branch
//! is testable. The I/O helpers ([`probe_ws`], [`probe_unix`], [`find_bin`],
//! [`ServerChild`]) are small and only the terminal binary uses them. Native
//! only (the web build never starts a process).

use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use teumi_mobile_core::{split_url_token, ConfigPatch, Effort, SandboxPolicy};
use teumi_protocol::{ApprovalModeWire, DEFAULT_PORT};
use teumi_types::instances::ServerRecord;
use uuid::Uuid;

use crate::session::{Resume, ServerNews};

/// How long one websocket probe may take (connect and reply).
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a server the app started may take to accept connections. It
/// needs a fraction of a second: nothing slow stands before that. The rest is
/// for a machine that is busy, as when many windows open together.
pub const START_TIMEOUT: Duration = Duration::from_secs(20);
/// From here on the wait for the server is said on the terminal.
const START_SLOW: Duration = Duration::from_secs(2);
/// Time between SIGTERM and SIGKILL when the app stops its own server.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// The usage text printed by `--help` and after a bad argument.
pub const USAGE: &str =
    "usage: teumi-app-tui [--demo | --url <ws url> | --socket <path>] [--token <t>]
                 [--session <uuid> | --new | --continue] [--provider <p>] [--model <m>]
                 [--pair | --no-pair] [--no-mcp] [--keep-server] [--insecure-lan]
                 [--approval-mode <ask|yolo|deny>] [--effort <low|medium|high|xhigh|max>] [--goal <text>]
                 [--agent <name>] [--sandbox <off|seatbelt|bwrap>]
                 [--allow <tool>]... [--deny <tool>]...
                 [--working-dir <dir>] [--sessions-dir <dir>]
  no flags: start `teumi serve` for this window, or use one you started
            yourself in this folder (~/.teumi/serve.sock); each window has
            its own server, so windows run side by side
  --session joins a session that is open in another window
  TEUMI_URL connects to that server, or starts one there
  --resume <id> is --session; --yolo and --approve-all are --approval-mode yolo
  yolo (run commands and edits without asking) is the default at this machine;
            [permissions] mode in config.toml changes it
  --approval-mode, --effort, --goal, --agent, --sandbox, --allow and --deny set the
            attached session's config (future turns only)
  --provider, --model, --pair, --no-pair, --working-dir and --sessions-dir
            go to a server the app starts; the last two are refused with
            --url and --socket
  --no-mcp  starts none of your MCP servers; refused with a server that runs
            already
  --insecure-lan allows plain ws:// to a non-loopback host (trusted LAN only)
  env: TEUMI_URL (server url), TEUMI_BIN (the teumi binary),
       TEUMI_DEVICE_TOKEN (device token, when --token is not given)
  log of a server the app starts: $XDG_STATE_HOME/teumi/app-serve.log
               (or ~/.local/state/teumi/app-serve.log)";

/// The parsed command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub demo: bool,
    pub url: Option<String>,
    pub socket: Option<String>,
    pub token: Option<String>,
    pub session: Option<Uuid>,
    pub new: bool,
    pub cont: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// `--pair` or `--no-pair`: pair mode on or off, whatever the settings say.
    pub pair: Option<bool>,
    /// `--no-mcp`: the server is started without MCP servers.
    pub no_mcp: bool,
    pub keep_server: bool,
    pub insecure_lan: bool,
    pub approval_mode: Option<ApprovalModeWire>,
    pub effort: Option<Effort>,
    pub goal: Option<String>,
    pub agent: Option<String>,
    pub sandbox: Option<SandboxPolicy>,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub working_dir: Option<String>,
    pub sessions_dir: Option<String>,
    pub help: bool,
}

/// The approval mode a word names (the `--approval-mode` values).
pub fn approval_word(word: &str) -> Option<ApprovalModeWire> {
    [ApprovalModeWire::Ask, ApprovalModeWire::ApproveAll, ApprovalModeWire::Deny]
        .into_iter()
        .find(|mode| mode.label() == word)
}

/// The effort level a word names (the `--effort` values).
pub fn effort_word(word: &str) -> Option<Effort> {
    match word {
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

/// The sandbox policy a word names (the `--sandbox` values).
pub fn sandbox_word(word: &str) -> Option<SandboxPolicy> {
    match word {
        "off" => Some(SandboxPolicy::Off),
        "seatbelt" => Some(SandboxPolicy::Seatbelt),
        "bwrap" | "bubblewrap" => Some(SandboxPolicy::Bubblewrap),
        _ => None,
    }
}

/// Parses the flags. Value flags take the next argument; `--allow` and
/// `--deny` repeat.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--demo" => out.demo = true,
            "--new" => out.new = true,
            "--continue" => out.cont = true,
            "--pair" | "--no-pair" => {
                let pair = flag == "--pair";
                if out.pair.is_some_and(|before| before != pair) {
                    return Err("--pair and --no-pair are exclusive".into());
                }
                out.pair = Some(pair);
            }
            "--no-mcp" => out.no_mcp = true,
            "--keep-server" => out.keep_server = true,
            "--insecure-lan" => out.insecure_lan = true,
            "--yolo" | "--approve-all" => out.approval_mode = Some(ApprovalModeWire::ApproveAll),
            "--approval-mode" => {
                let word = value(&mut it, &flag)?;
                out.approval_mode = Some(
                    approval_word(&word)
                        .ok_or_else(|| "--approval-mode: use ask, yolo or deny".to_string())?,
                );
            }
            "-h" | "--help" => out.help = true,
            "--url" => out.url = Some(value(&mut it, &flag)?),
            "--socket" => out.socket = Some(value(&mut it, &flag)?),
            "--token" => out.token = Some(value(&mut it, &flag)?),
            "--provider" => out.provider = Some(value(&mut it, &flag)?),
            "--model" => out.model = Some(value(&mut it, &flag)?),
            "--goal" => out.goal = Some(value(&mut it, &flag)?),
            "--agent" => out.agent = Some(value(&mut it, &flag)?),
            "--allow" => out.allow.push(value(&mut it, &flag)?),
            "--deny" => out.deny.push(value(&mut it, &flag)?),
            "--working-dir" => out.working_dir = Some(value(&mut it, &flag)?),
            "--sessions-dir" => out.sessions_dir = Some(value(&mut it, &flag)?),
            "--effort" => {
                let word = value(&mut it, &flag)?;
                out.effort =
                    Some(effort_word(&word).ok_or_else(|| {
                        "--effort: use low, medium, high, xhigh or max".to_string()
                    })?);
            }
            "--sandbox" => {
                let word = value(&mut it, &flag)?;
                out.sandbox = Some(
                    sandbox_word(&word)
                        .ok_or_else(|| "--sandbox: use off, seatbelt or bwrap".to_string())?,
                );
            }
            "--session" | "--resume" => {
                let text = value(&mut it, &flag)?;
                out.session = Some(Uuid::parse_str(&text).map_err(|e| format!("{flag}: {e}"))?);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if out.new && out.cont {
        return Err("--new and --continue are exclusive".into());
    }
    if (out.new || out.cont) && out.session.is_some() {
        return Err("--session is exclusive with --new and --continue".into());
    }
    if out.demo && out.url.is_some() {
        return Err("--demo and --url are exclusive".into());
    }
    if out.url.is_some() && out.socket.is_some() {
        return Err("--url and --socket are exclusive".into());
    }
    Ok(out)
}

fn value(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    it.next().ok_or_else(|| format!("{flag} needs a value"))
}

/// Which session to attach to when no `--session` is given.
pub fn resume_of(args: &Args) -> Resume {
    if args.new {
        Resume::New
    } else if args.cont {
        Resume::Continue
    } else {
        Resume::Latest
    }
}

/// The config the flags ask for, in the order they are sent after attach:
/// approval, sandbox, effort, goal, persona, then the tool lists.
pub fn startup_patches(args: &Args) -> Vec<ConfigPatch> {
    let mut out = Vec::new();
    if let Some(mode) = args.approval_mode {
        out.push(ConfigPatch { approval_mode: Some(mode), ..ConfigPatch::default() });
    }
    if let Some(sandbox) = args.sandbox {
        out.push(ConfigPatch { sandbox: Some(sandbox), ..ConfigPatch::default() });
    }
    if let Some(effort) = args.effort {
        out.push(ConfigPatch { effort: Some(effort), ..ConfigPatch::default() });
    }
    if let Some(goal) = &args.goal {
        out.push(ConfigPatch { goal: Some(goal.clone()), ..ConfigPatch::default() });
    }
    if let Some(agent) = &args.agent {
        out.push(ConfigPatch { persona: Some(agent.clone()), ..ConfigPatch::default() });
    }
    if !args.allow.is_empty() || !args.deny.is_empty() {
        out.push(ConfigPatch {
            allow: (!args.allow.is_empty()).then(|| args.allow.clone()),
            deny: (!args.deny.is_empty()).then(|| args.deny.clone()),
            ..ConfigPatch::default()
        });
    }
    out
}

/// The settings a restarted app takes over, as JSON [`ConfigPatch`]es.
pub const RESTART_CONFIG_ENV: &str = "TEUMI_RESTART_CONFIG";

/// The arguments `/restart` starts the app with: the ones it had, without
/// those that chose a session or changed its settings (the settings of now
/// travel in [`RESTART_CONFIG_ENV`]), plus the session it was on.
pub fn restart_args(args: &[String], session: Option<Uuid>) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--new" | "--continue" | "--yolo" | "--approve-all" => {}
            "--session" | "--resume" | "--effort" | "--goal" | "--agent" | "--sandbox"
            | "--allow" | "--deny" => {
                it.next();
            }
            _ => out.push(arg.clone()),
        }
    }
    if let Some(id) = session {
        out.extend(["--session".to_string(), id.to_string()]);
    }
    out
}

/// What [`RESTART_CONFIG_ENV`] holds. Text that does not parse is dropped:
/// the app then starts with the defaults.
pub fn restart_patches(text: Option<&str>) -> Vec<ConfigPatch> {
    text.and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default()
}

/// The device token to authenticate with: `--token`, else the URL's
/// `?token=`, else `TEUMI_DEVICE_TOKEN`. Empty values count as absent.
pub fn resolve_token(
    explicit: Option<&str>,
    url: Option<&str>,
    device_env: Option<&str>,
) -> Option<String> {
    explicit
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| url.and_then(|u| split_url_token(u).1))
        .or_else(|| device_env.filter(|t| !t.is_empty()).map(str::to_string))
}

/// Where the closed-over startup inputs come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Env {
    /// `TEUMI_URL`, when set and not empty.
    pub url: Option<String>,
    /// The default unix socket (`~/.teumi/serve.sock`).
    pub socket: PathBuf,
    /// The record next to the default socket: which folder the server there
    /// serves, and whether it is another window's own.
    pub running: Option<ServerRecord>,
    /// Another window is starting a server on the default address right now.
    pub starting: bool,
    /// The server that has the `--session` session open, if any.
    pub holder: Option<ServerRecord>,
    /// The socket for a server of this window's own.
    pub own_socket: PathBuf,
    /// The folder this window works in.
    pub folder: PathBuf,
}

/// Where the connection's server came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `--url` or `--socket` was given.
    Given,
    /// Nothing was given: a server already answered at the default address.
    Running,
}

/// What the terminal host does at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// The built-in demo script.
    Demo,
    /// Connect to a server that is (or may be) already running. `url` is a
    /// ws(s) address with any `?token=` removed, or `unix:<path>`.
    Connect { url: String, source: Source },
    /// Start `teumi serve --listen <listen>` as our child, then connect.
    /// With `socket` the server takes no port and listens there only.
    Spawn { url: String, listen: String, socket: Option<PathBuf>, bin: PathBuf },
    /// Nothing to connect to and no way to start it. `reason` is shown.
    Fail { reason: String },
}

/// The local server address when neither `--url` nor `TEUMI_URL` is set.
pub fn default_url() -> String {
    format!("ws://127.0.0.1:{DEFAULT_PORT}")
}

/// The startup order: `--demo`; `--socket` and `--url` (connect, no probe);
/// `TEUMI_URL` (connect when it answers, else start a server there). With
/// none of these, every window gets a server of its own, so windows run side
/// by side, each in its own folder and none stopping with another:
///
/// 1. `--session` of a session open in another window: join it there.
/// 2. A server the user started (`teumi serve`) for this folder: use it.
/// 3. The default address is free: start a server there.
/// 4. It is taken: start a server on this window's own socket.
///
/// Flags that only a started server can take (`--working-dir`,
/// `--sessions-dir`) refuse a named server.
pub fn decide(
    args: &Args,
    env: &Env,
    probe_ws: impl Fn(&str) -> bool,
    probe_unix: impl Fn(&Path) -> bool,
    find_bin: impl FnOnce() -> Option<PathBuf>,
) -> Plan {
    if args.demo {
        return Plan::Demo;
    }
    if let Some(socket) = &args.socket {
        return connect_plan(args, format!("unix:{socket}"), Source::Given);
    }
    if let Some(url) = &args.url {
        return connect_plan(args, url.clone(), Source::Given);
    }
    let Some(raw) = &env.url else {
        return own_plan(args, env, probe_ws, probe_unix, find_bin);
    };
    let (url, _) = split_url_token(raw);
    if probe_ws(&url) {
        return connect_plan(args, url, Source::Running);
    }
    let Some(endpoint) = WsEndpoint::parse(&url) else {
        return Plan::Fail { reason: format!("TEUMI_URL is not a ws://host:port address: {url}") };
    };
    if !endpoint.is_local() {
        return Plan::Fail {
            reason: format!(
                "nothing answers at {url}, and teumi-app only starts a server on this machine"
            ),
        };
    }
    match find_bin() {
        Some(bin) => Plan::Spawn { listen: endpoint.listen_addr(), url, socket: None, bin },
        None => no_binary(&url),
    }
}

/// [`decide`] when no server is named.
fn own_plan(
    args: &Args,
    env: &Env,
    probe_ws: impl Fn(&str) -> bool,
    probe_unix: impl Fn(&Path) -> bool,
    find_bin: impl FnOnce() -> Option<PathBuf>,
) -> Plan {
    // A one-shot run holds a session but answers nowhere (no address): the
    // attach on this window's own server then says where it is open.
    if let Some(holder) = env.holder.as_ref().filter(|h| !h.address.is_empty()) {
        return no_mcp_refusal(args, &holder.address)
            .unwrap_or(Plan::Connect { url: holder.address.clone(), source: Source::Running });
    }
    let answers = probe_unix(&env.socket);
    // A flag for the server asks for one started with it.
    let server_flags = args.provider.is_some()
        || args.model.is_some()
        || args.pair.is_some()
        || args.no_mcp
        || args.sessions_dir.is_some();
    let usable = env.running.as_ref().is_some_and(|r| !r.for_app && r.serves(&env.folder));
    if answers && usable && !server_flags {
        let url = format!("unix:{}", env.socket.display());
        return Plan::Connect { url, source: Source::Running };
    }
    let url = default_url();
    let taken = answers || env.starting || probe_ws(&url);
    match find_bin() {
        Some(bin) if taken => own_socket_plan(env, bin),
        Some(bin) => {
            Plan::Spawn { listen: format!("127.0.0.1:{DEFAULT_PORT}"), url, socket: None, bin }
        }
        None => no_binary(&url),
    }
}

/// A server on this window's own socket, with no port.
pub fn own_socket_plan(env: &Env, bin: PathBuf) -> Plan {
    Plan::Spawn {
        url: format!("unix:{}", env.own_socket.display()),
        listen: "disabled".into(),
        socket: Some(env.own_socket.clone()),
        bin,
    }
}

fn no_binary(url: &str) -> Plan {
    Plan::Fail {
        reason: format!(
            "no server to use at {url}, and no teumi binary was found to start one \
             (looked at TEUMI_BIN, next to this app, and on PATH)"
        ),
    }
}

/// The longest socket path every supported system takes (macOS: 104 bytes
/// with the final NUL).
const SOCKET_PATH_MAX: usize = 103;

/// The socket of a server window `pid` starts for itself:
/// `<data dir>/run/app-<pid>.sock`, or one in the temp dir when that path is
/// too long for a socket.
pub fn own_socket(data_dir: &Path, pid: u32) -> PathBuf {
    let path = data_dir.join("run").join(format!("app-{pid}.sock"));
    if path.as_os_str().len() <= SOCKET_PATH_MAX {
        return path;
    }
    // A directory of its own: the server creates it owner-only.
    // The name cannot be guessed, so nobody else prepares it.
    std::env::temp_dir().join(format!("teumi-{}", Uuid::new_v4().simple())).join("app.sock")
}

/// `--no-mcp` with a server that runs already: it has its MCP servers, so
/// going on would do what the flag is there to prevent.
fn no_mcp_refusal(args: &Args, url: &str) -> Option<Plan> {
    args.no_mcp.then(|| Plan::Fail {
        reason: format!(
            "--no-mcp applies only when teumi-app starts the server, and {url} is already \
             running with its own MCP servers; close it, or leave out --no-mcp"
        ),
    })
}

/// A connect plan, or the reason it is refused: a flag that needs a started
/// server, or a plain `ws://` address off the loopback without `--insecure-lan`.
fn connect_plan(args: &Args, url: String, source: Source) -> Plan {
    if let Some(refusal) = no_mcp_refusal(args, &url) {
        return refusal;
    }
    if args.working_dir.is_some() || args.sessions_dir.is_some() {
        return Plan::Fail {
            reason: format!(
                "--working-dir and --sessions-dir apply only when teumi-app starts the \
                 server, and {url} is already running; leave them out, or leave out \
                 the server's address"
            ),
        };
    }
    if let Some(endpoint) = WsEndpoint::parse(&url) {
        if !endpoint.is_local() && !args.insecure_lan {
            return Plan::Fail {
                reason: format!(
                    "{url} is plain ws:// to a non-loopback host; pass --insecure-lan to \
                     allow it (trusted LAN only)"
                ),
            };
        }
    }
    Plan::Connect { url, source }
}

/// The binary lookup: `TEUMI_BIN` when set (and it must be a file: no
/// silent fallback), else `teumi` next to the app's executable, else
/// `teumi` on `PATH`. The pre-rename `modron` is the last resort in each
/// place (an old install whose server binary was never replaced).
pub fn find_bin(
    env_bin: Option<&str>,
    exe_dir: Option<&Path>,
    path_var: Option<&str>,
    is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(bin) = env_bin.filter(|s| !s.is_empty()) {
        let bin = PathBuf::from(bin);
        return is_file(&bin).then_some(bin);
    }
    for name in ["teumi", LEGACY_BIN] {
        if let Some(dir) = exe_dir {
            let candidate = dir.join(name);
            if is_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for name in ["teumi", LEGACY_BIN] {
        let found = path_var
            .into_iter()
            .flat_map(|p| p.split(':'))
            .filter(|dir| !dir.is_empty())
            .map(|dir| Path::new(dir).join(name))
            .find(|candidate| is_file(candidate));
        if found.is_some() {
            return found;
        }
    }
    None
}

/// The server binary's name before the rename (old installs).
const LEGACY_BIN: &str = "modron";

/// The `ws://host:port/path` parts of a server address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsEndpoint {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl WsEndpoint {
    /// Parses `ws://host[:port][/path]`. The port defaults to
    /// [`DEFAULT_PORT`]. Other schemes give `None`.
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("ws://")?;
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (hostport, DEFAULT_PORT),
        };
        (!host.is_empty()).then(|| Self { host: host.into(), port, path: path.into() })
    }

    /// Loopback only: the app starts servers on this machine, nowhere else.
    pub fn is_local(&self) -> bool {
        matches!(self.host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
    }

    /// The bind address for a server the app starts.
    pub fn listen_addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

/// True when a unix socket accepts a connection at `path` (the default
/// socket of the old terminal client, `--socket`).
#[cfg(unix)]
pub fn probe_unix(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// No unix sockets off unix: the websocket address is the only probe.
#[cfg(not(unix))]
pub fn probe_unix(_path: &Path) -> bool {
    false
}

/// True when the address answers a websocket upgrade with `101` within
/// [`PROBE_TIMEOUT`]. Plain TCP, no Origin header, so a server that refuses
/// browser origins still answers.
pub fn probe_ws(url: &str) -> bool {
    let Some(endpoint) = WsEndpoint::parse(url) else {
        return false;
    };
    let target = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next());
    let Some(target) = target else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&target, PROBE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(PROBE_TIMEOUT));
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        endpoint.path, endpoint.host, endpoint.port
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while head.len() < 12 {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    head.starts_with(b"HTTP/1.1 101")
}

/// Where the log of a server the app starts goes:
/// `$XDG_STATE_HOME/teumi/app-serve.log`, else `~/.local/state/teumi/`.
pub fn log_path(xdg_state_home: Option<&str>, home: Option<&str>) -> PathBuf {
    // `<state base>/teumi`, moved from `<state base>/modron` on first use.
    let state_base =
        match (xdg_state_home.filter(|s| !s.is_empty()), home.filter(|s| !s.is_empty())) {
            (Some(xdg), _) => PathBuf::from(xdg),
            (None, Some(home)) => PathBuf::from(home).join(".local/state"),
            (None, None) => std::env::temp_dir(),
        };
    let dir = teumi_types::brand::xdg_dir(&state_base);
    dir.join("app-serve.log")
}

/// How to start a server: the binary, the bind address and the flags passed
/// through. `dir` and `home` override the working directory and `HOME` of
/// the server (tests use them; the app inherits both).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerSpec {
    pub bin: PathBuf,
    pub listen: String,
    /// Listen on this unix socket and wait for it, not for the port.
    pub socket: Option<PathBuf>,
    /// The server stops when this process is gone, however it ends. Off for
    /// a server that outlives the app (`--keep-server`).
    pub for_app: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// `--pair` or `--no-pair` of the server.
    pub pair: Option<bool>,
    /// `--no-mcp` of the server.
    pub no_mcp: bool,
    /// `--approval-mode` of the server, so every session it starts has it.
    pub approval_mode: Option<ApprovalModeWire>,
    pub log: PathBuf,
    pub dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// `--working-dir` and `--sessions-dir` of the server (its own flags).
    pub working_dir: Option<String>,
    pub sessions_dir: Option<String>,
}

/// Why the app's own server did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The `teumi` it started does not know a flag this app gives it: an
    /// older version is installed. `version` is what it says of itself.
    TooOld {
        bin: PathBuf,
        version: Option<String>,
    },
    Failed(String),
}

impl From<String> for StartError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooOld { bin, version } => {
                let is = version.as_deref().map(|v| format!("{v}, ")).unwrap_or_default();
                write!(
                    f,
                    "The installed teumi ({is}{}) is too old for this app ({}).",
                    bin.display(),
                    env!("CARGO_PKG_VERSION")
                )
            }
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// What was written to `log` after byte `from`, or the end of it.
fn log_since(log: &Path, from: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(from.max(len.saturating_sub(16 * 1024)))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// What a server that stopped wrote to `log` after byte `from`: its error
/// line, or else the last thing it said.
fn last_words(log: &Path, from: u64) -> Option<String> {
    let text = log_since(log, from)?;
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let error = lines.clone().rfind(|line| line.to_lowercase().starts_with("error"));
    let line = error.or_else(|| lines.next_back())?;
    Some(teumi_view::short(&teumi_view::sanitize_display(line), 400))
}

/// What the server `pid` said it was doing last.
fn last_step(log: &Path, from: u64, pid: u32) -> Option<String> {
    let text = log_since(log, from)?;
    let step = teumi_types::instances::last_start_step(&text, pid)?;
    Some(teumi_view::short(&teumi_view::sanitize_display(step), 100))
}

/// The version `bin` says it has (`teumi 0.1.8`).
pub fn version_of(bin: &Path) -> Option<String> {
    let out = Command::new(bin).arg("--version").stdin(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let version = text.split_whitespace().nth(1)?;
    version.starts_with(|c: char| c.is_ascii_digit()).then(|| version.to_string())
}

/// A `teumi serve` the app started. It is the app's child: dropping it
/// stops the server (SIGTERM, then SIGKILL after two seconds) unless
/// [`ServerChild::detach`] was called (`--keep-server`).
pub struct ServerChild {
    child: Child,
    keep: bool,
}

impl ServerChild {
    /// Spawns the server with stdout and stderr in the log file, then waits
    /// up to `timeout` for its address to accept connections. A server that
    /// exits first, or never listens, is an error (the child is stopped).
    pub fn start(spec: &ServerSpec, timeout: Duration) -> Result<Self, StartError> {
        Self::start_unless(spec, timeout, None)
    }

    /// [`ServerChild::start`] beside the app's screen: nothing is printed,
    /// and it gives up once `leaving` is set.
    fn start_unless(
        spec: &ServerSpec,
        timeout: Duration,
        leaving: Option<&AtomicBool>,
    ) -> Result<Self, StartError> {
        if let Some(dir) = spec.log.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&spec.log)
                .map_err(|e| format!("cannot open {}: {e}", spec.log.display()))
        };
        let (out, err) = (open()?, open()?);
        let before = out.metadata().map_or(0, |meta| meta.len());
        let mut cmd = Command::new(&spec.bin);
        cmd.arg("serve").args(["--listen", &spec.listen]);
        if let Some(socket) = &spec.socket {
            cmd.arg("--socket").arg(socket);
        }
        if spec.for_app {
            cmd.arg("--for-app");
        }
        if let Some(provider) = &spec.provider {
            cmd.args(["--provider", provider]);
        }
        if let Some(model) = &spec.model {
            cmd.args(["--model", model]);
        }
        if let Some(pair) = spec.pair {
            cmd.arg(if pair { "--pair" } else { "--no-pair" });
        }
        if spec.no_mcp {
            cmd.arg("--no-mcp");
        }
        if let Some(mode) = spec.approval_mode {
            cmd.args(["--approval-mode", mode.label()]);
        }
        if let Some(dir) = &spec.working_dir {
            cmd.args(["--working-dir", dir]);
        }
        if let Some(dir) = &spec.sessions_dir {
            cmd.args(["--sessions-dir", dir]);
        }
        if let Some(dir) = &spec.dir {
            cmd.current_dir(dir);
        }
        if let Some(home) = &spec.home {
            cmd.env("HOME", home);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::from(out)).stderr(Stdio::from(err));
        own_session(&mut cmd);
        let child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", spec.bin.display()))?;
        OWNED_SERVER.store(child.id() as i32, Ordering::SeqCst);
        let mut server = Self { child, keep: false };
        let addr: Option<SocketAddr> = match &spec.socket {
            Some(_) => None,
            None => Some(
                spec.listen
                    .parse()
                    .map_err(|e| format!("bad listen address {}: {e}", spec.listen))?,
            ),
        };
        let answers = || match (&spec.socket, &addr) {
            (Some(socket), _) => probe_unix(socket),
            (None, Some(addr)) => {
                TcpStream::connect_timeout(addr, Duration::from_millis(100)).is_ok()
            }
            (None, None) => false,
        };
        let started = Instant::now();
        let mut said_slow = leaving.is_some();
        loop {
            if leaving.is_some_and(|leaving| leaving.load(Ordering::SeqCst)) {
                return Err("The app closes.".to_string().into());
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                let said = last_words(&spec.log, before);
                // How the command line refuses a flag it does not know.
                if said.as_deref().is_some_and(|said| said.contains("unexpected argument '--")) {
                    let version = version_of(&spec.bin);
                    return Err(StartError::TooOld { bin: spec.bin.clone(), version });
                }
                let said = said.map(|said| format!(" It said:\n  {said}")).unwrap_or_default();
                return Err(format!("Its server stopped at once ({status}).{said}").into());
            }
            if answers() {
                return Ok(server);
            }
            if !said_slow && started.elapsed() >= START_SLOW {
                said_slow = true;
                eprintln!("Teumi is starting. This takes longer than usual.");
            }
            if started.elapsed() >= timeout {
                // Not its last line: the windows share the log.
                let step = last_step(&spec.log, before, server.pid());
                let step = step.map(|step| format!(" It was still {step}.")).unwrap_or_default();
                return Err(format!(
                    "Its server did not answer on {} within {}s.{step}",
                    spec.socket
                        .as_ref()
                        .map_or_else(|| spec.listen.clone(), |s| s.display().to_string()),
                    timeout.as_secs(),
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The server's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Leaves the server running when the app exits (`--keep-server`).
    pub fn detach(&mut self) {
        self.keep = true;
        OWNED_SERVER.store(0, Ordering::SeqCst);
    }
}

impl Drop for ServerChild {
    fn drop(&mut self) {
        if !self.keep {
            terminate(&mut self.child);
            OWNED_SERVER.store(0, Ordering::SeqCst);
        }
    }
}

/// How often the app looks whether its server still runs.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// A server that stops this often within [`STOPS_WITHIN`] is not started again.
const STOPS: usize = 3;
const STOPS_WITHIN: Duration = Duration::from_secs(60);

/// Keeps the app's own server up: one that dies is started again on the same
/// address, so the window goes on. Dropping this stops the server.
pub struct Keeper {
    leaving: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Keeper {
    /// `tell` hears what becomes of the server.
    pub fn new(
        server: ServerChild,
        spec: ServerSpec,
        tell: impl Fn(ServerNews) + Send + 'static,
    ) -> Self {
        let leaving = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&leaving);
        let thread = std::thread::spawn(move || keep_up(server, &spec, &asked, &tell));
        Self { leaving, thread: Some(thread) }
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.leaving.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn keep_up(
    mut server: ServerChild,
    spec: &ServerSpec,
    leaving: &AtomicBool,
    tell: &impl Fn(ServerNews),
) {
    let mut stops: Vec<Instant> = Vec::new();
    loop {
        let status = loop {
            // The server stops when it goes out of scope here.
            if leaving.load(Ordering::SeqCst) {
                return;
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                break status;
            }
            std::thread::park_timeout(LOOK_EVERY);
        };
        server.detach();
        // The signal that ends the app stopped it.
        if SIGNALLED.load(Ordering::SeqCst) {
            return;
        }
        tell(ServerNews::Down { crashed: !status.success() });
        let now = Instant::now();
        stops.retain(|at| now.duration_since(*at) < STOPS_WITHIN);
        stops.push(now);
        let log = spec.log.display();
        if stops.len() >= STOPS {
            tell(ServerNews::Gone(format!(
                "Teumi's server stopped {STOPS} times within a minute and stays off. /restart \
                 starts Teumi again in this session. Its log is {log}."
            )));
            return;
        }
        // Another window's server may have the address by now.
        let taken = match &spec.socket {
            Some(socket) => probe_unix(socket),
            None => TcpStream::connect(&spec.listen).is_ok(),
        };
        let again = match taken {
            true => Err("Another program has its address.".to_string().into()),
            false => ServerChild::start_unless(spec, START_TIMEOUT, Some(leaving)),
        };
        match again {
            Ok(new) => server = new,
            Err(_) if leaving.load(Ordering::SeqCst) => return,
            Err(error) => {
                tell(ServerNews::Gone(format!(
                    "Teumi's server stopped and could not start again. {error} /restart starts \
                     Teumi again in this session. Its log is {log}."
                )));
                return;
            }
        }
        tell(ServerNews::Up);
    }
}

/// Whether a server that this process started stops with it.
pub fn owns_server() -> bool {
    OWNED_SERVER.load(Ordering::SeqCst) != 0
}

/// Starts `cmd` in a session of its own, so it and every process it starts
/// have no terminal. Its output goes to a file already, but the terminal
/// stays reachable without it: the macOS kernel writes notices such as "nfs
/// server ...: is alive again" to the terminal of the process whose read
/// waits on a stalled mount, and `sudo` or `ssh` ask for a password on
/// `/dev/tty`. Both would land in the middle of the app's screen.
fn own_session(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the hook runs in the forked child before exec and makes one
    // async-signal-safe call. A fresh child leads no process group, so
    // setsid cannot fail there; a failure would only leave the terminal as
    // it was, so it does not stop the server from starting.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

/// The running server the app has to stop when it exits (0: none).
static OWNED_SERVER: AtomicI32 = AtomicI32::new(0);
/// A signal ends the app: its server is not started again.
static SIGNALLED: AtomicBool = AtomicBool::new(false);

/// From here on a closed terminal (SIGHUP) or a SIGTERM stops the app's
/// server, runs `restore` and ends the process. The server is in a session
/// of its own, so the terminal's SIGHUP no longer reaches it. This has its
/// own thread: the terminal loop may never see the signal, because crossterm
/// does not return from reading a terminal that is gone.
pub fn stop_on_signal(restore: impl FnOnce() + Send + 'static) {
    use signal_hook::consts::{SIGHUP, SIGTERM};
    let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGHUP, SIGTERM]) else {
        return;
    };
    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            stop_owned_server();
            restore();
            std::process::exit(128 + signal);
        }
    });
}

/// [`terminate`] without the [`Child`], which the main thread holds. The
/// process id is safe to signal: only this process can reap it.
fn stop_owned_server() {
    SIGNALLED.store(true, Ordering::SeqCst);
    let pid = OWNED_SERVER.swap(0, Ordering::SeqCst);
    if pid == 0 {
        return;
    }
    // SAFETY: plain system calls on a child of this process.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
        let deadline = Instant::now() + KILL_GRACE;
        while Instant::now() < deadline {
            if libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) != 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        libc::kill(pid, libc::SIGKILL);
    }
}

/// SIGTERM, then SIGKILL once [`KILL_GRACE`] has passed, and reaps. A server
/// that waits for a drive that does not answer cannot be killed until it
/// does: after another [`KILL_GRACE`] the app quits without it.
fn terminate(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if gone_within(child, KILL_GRACE) {
        return;
    }
    let _ = child.kill();
    gone_within(child, KILL_GRACE);
}

/// Whether `child` has ended, waiting for it at most `limit`.
fn gone_within(child: &mut Child, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn args() -> Args {
        Args::default()
    }

    fn env(url: Option<&str>) -> Env {
        Env {
            url: url.map(str::to_string),
            socket: PathBuf::from("/home/u/.teumi/serve.sock"),
            own_socket: PathBuf::from("/home/u/.teumi/run/app-7.sock"),
            folder: PathBuf::from("/work/a"),
            ..Env::default()
        }
    }

    /// The record of a server in `folder`; `for_app`: another window's own.
    fn server(folder: &str, for_app: bool) -> ServerRecord {
        ServerRecord {
            pid: 1,
            address: "unix:/home/u/.teumi/run/app-1.sock".into(),
            working_dir: folder.into(),
            for_app,
        }
    }

    fn bin() -> Option<PathBuf> {
        Some(PathBuf::from("/opt/teumi"))
    }

    /// The plan for a server on this window's own socket.
    fn own() -> Plan {
        own_socket_plan(&env(None), PathBuf::from("/opt/teumi"))
    }

    fn no_probe(_: &str) -> bool {
        panic!("the websocket probe must not run here")
    }

    fn no_socket(_: &Path) -> bool {
        panic!("the socket probe must not run here")
    }

    fn no_bin() -> Option<PathBuf> {
        panic!("the binary lookup must not run here")
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn demo_flag_wins_over_everything() {
        let a = Args { demo: true, ..args() };
        assert_eq!(
            decide(&a, &env(Some("ws://127.0.0.1:9")), no_probe, no_socket, no_bin),
            Plan::Demo
        );
    }

    #[test]
    fn url_flag_connects_without_probing() {
        let a = Args { url: Some("ws://example.test:7000".into()), insecure_lan: true, ..args() };
        assert_eq!(
            decide(&a, &env(Some("ws://127.0.0.1:9")), no_probe, no_socket, no_bin),
            Plan::Connect { url: "ws://example.test:7000".into(), source: Source::Given }
        );
    }

    #[test]
    fn socket_flag_connects_to_that_unix_socket_without_probing() {
        let a = Args { socket: Some("/run/m.sock".into()), ..args() };
        assert_eq!(
            decide(&a, &env(None), no_probe, no_socket, no_bin),
            Plan::Connect { url: "unix:/run/m.sock".into(), source: Source::Given }
        );
    }

    #[test]
    fn a_plain_ws_url_off_the_loopback_needs_insecure_lan() {
        let a = Args { url: Some("ws://10.0.0.5:7699".into()), ..args() };
        match decide(&a, &env(None), no_probe, no_socket, no_bin) {
            Plan::Fail { reason } => assert!(reason.contains("--insecure-lan"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        let lan = Args { insecure_lan: true, ..a };
        assert_eq!(
            decide(&lan, &env(None), no_probe, no_socket, no_bin),
            Plan::Connect { url: "ws://10.0.0.5:7699".into(), source: Source::Given }
        );
    }

    #[test]
    fn a_server_the_user_started_in_this_folder_is_used() {
        let env = Env { running: Some(server("/work/a", false)), ..env(None) };
        let socket = env.socket.clone();
        assert_eq!(
            decide(&args(), &env, no_probe, |p| p == socket, no_bin),
            Plan::Connect { url: "unix:/home/u/.teumi/serve.sock".into(), source: Source::Running }
        );
        // `teumi --working-dir <this folder>` is the same folder, not an error.
        let typed = Args { working_dir: Some("/work/a".into()), ..args() };
        assert!(matches!(decide(&typed, &env, no_probe, |_| true, no_bin), Plan::Connect { .. }));
        // A model for the server needs a server started with it.
        let model = Args { model: Some("m".into()), ..args() };
        assert_eq!(decide(&model, &env, |_| true, |_| true, bin), own());
        let alone = Args { pair: Some(false), ..args() };
        assert_eq!(decide(&alone, &env, |_| true, |_| true, bin), own());
        let bare = Args { no_mcp: true, ..args() };
        assert_eq!(decide(&bare, &env, |_| true, |_| true, bin), own());
    }

    #[test]
    fn a_second_window_starts_its_own_server() {
        for running in [
            // Another window's own server, in this folder or in another.
            Some(server("/work/a", true)),
            Some(server("/work/b", true)),
            // The user's server for another folder.
            Some(server("/work/b", false)),
            // A server from before the record existed.
            None,
        ] {
            let env = Env { running, ..env(None) };
            let typed = Args { working_dir: Some("/work/a".into()), ..args() };
            assert_eq!(decide(&args(), &env, |_| true, |_| true, bin), own(), "{env:?}");
            assert_eq!(decide(&typed, &env, |_| true, |_| true, bin), own(), "{env:?}");
        }
    }

    #[test]
    fn windows_opened_together_do_not_both_take_the_default_address() {
        let free = decide(&args(), &env(None), |_| false, |_| false, bin);
        assert!(matches!(&free, Plan::Spawn { socket: None, url, .. } if *url == default_url()));
        let late = Env { starting: true, ..env(None) };
        assert_eq!(decide(&args(), &late, |_| false, |_| false, bin), own());
    }

    #[test]
    fn a_session_open_in_another_window_is_joined_there() {
        let holder = server("/work/b", true);
        let env = Env { holder: Some(holder.clone()), ..env(None) };
        assert_eq!(
            decide(&args(), &env, no_probe, no_socket, no_bin),
            Plan::Connect { url: holder.address, source: Source::Running }
        );
    }

    #[test]
    fn an_own_socket_path_fits_the_system_limit() {
        let short = own_socket(Path::new("/Users/me/.teumi"), 42);
        assert_eq!(short, PathBuf::from("/Users/me/.teumi/run/app-42.sock"));
        let deep = own_socket(&Path::new("/").join("d".repeat(120)), 42);
        assert!(deep.starts_with(std::env::temp_dir()), "{}", deep.display());
    }

    #[test]
    fn an_explicit_env_url_skips_the_socket_and_falls_back_to_the_probe() {
        let plan = decide(
            &args(),
            &env(Some("ws://127.0.0.1:7123")),
            |u| u.ends_with(":7123"),
            |_| panic!("no socket probe"),
            no_bin,
        );
        assert_eq!(
            plan,
            Plan::Connect { url: "ws://127.0.0.1:7123".into(), source: Source::Running }
        );
    }

    #[test]
    fn a_taken_port_without_the_socket_is_not_ours() {
        // Another program, or another user's server, has the default port.
        assert_eq!(decide(&args(), &env(None), |u| u == default_url(), |_| false, bin), own());
    }

    #[test]
    fn a_token_in_the_env_url_is_not_probed_or_kept() {
        let plan = decide(
            &args(),
            &env(Some("ws://127.0.0.1:7125?token=abc")),
            |u| u == "ws://127.0.0.1:7125",
            |_| false,
            no_bin,
        );
        assert_eq!(
            plan,
            Plan::Connect { url: "ws://127.0.0.1:7125".into(), source: Source::Running }
        );
    }

    #[test]
    fn nothing_answering_and_a_binary_spawns_on_the_port() {
        let bin = PathBuf::from("/opt/teumi");
        let plan = decide(
            &args(),
            &env(Some("ws://localhost:7124")),
            |_| false,
            |_| false,
            || Some(bin.clone()),
        );
        assert_eq!(
            plan,
            Plan::Spawn {
                url: "ws://localhost:7124".into(),
                listen: "127.0.0.1:7124".into(),
                socket: None,
                bin
            }
        );
    }

    #[test]
    fn nothing_answering_and_no_binary_fails_with_a_reason() {
        match decide(&args(), &env(None), |_| false, |_| false, || None) {
            Plan::Fail { reason } => assert!(reason.contains("no teumi binary"), "{reason}"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_remote_address_is_never_started_locally() {
        match decide(&args(), &env(Some("ws://10.1.2.3:7699")), |_| false, |_| false, no_bin) {
            Plan::Fail { reason } => assert!(reason.contains("only starts"), "{reason}"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_non_ws_env_url_fails_with_a_reason() {
        match decide(&args(), &env(Some("https://127.0.0.1:7699")), |_| false, |_| false, no_bin) {
            Plan::Fail { reason } => assert!(reason.contains("TEUMI_URL"), "{reason}"),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn working_and_sessions_dirs_are_refused_with_a_named_server() {
        let a = Args { working_dir: Some("/w".into()), ..args() };
        match decide(&a, &env(Some("ws://127.0.0.1:7126")), |_| true, |_| false, no_bin) {
            Plan::Fail { reason } => assert!(reason.contains("--working-dir"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        let b = Args {
            sessions_dir: Some("/s".into()),
            url: Some("ws://127.0.0.1:1".into()),
            ..args()
        };
        assert!(matches!(decide(&b, &env(None), no_probe, no_socket, no_bin), Plan::Fail { .. }));
    }

    #[test]
    fn no_mcp_never_joins_a_server_that_runs_already() {
        let refused = |plan: Plan| match plan {
            Plan::Fail { reason } => assert!(reason.contains("--no-mcp"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        };
        let bare = Args { no_mcp: true, ..args() };
        let named = Args { url: Some("ws://127.0.0.1:1".into()), ..bare.clone() };
        refused(decide(&named, &env(None), no_probe, no_socket, no_bin));
        let running = env(Some("ws://127.0.0.1:7126"));
        refused(decide(&bare, &running, |_| true, no_socket, no_bin));
        let held = Env { holder: Some(server("/work/b", true)), ..env(None) };
        refused(decide(&bare, &held, no_probe, no_socket, no_bin));
    }

    #[test]
    fn working_dir_reaches_a_server_the_app_starts() {
        let a = Args { working_dir: Some("/w".into()), ..args() };
        let plan = decide(
            &a,
            &env(Some("ws://127.0.0.1:7126")),
            |_| false,
            |_| false,
            || Some(PathBuf::from("/opt/teumi")),
        );
        assert!(matches!(plan, Plan::Spawn { .. }), "{plan:?}");
    }

    #[test]
    fn env_bin_is_used_only_when_it_is_a_file() {
        let is_file = |p: &Path| p == Path::new("/x/teumi");
        assert_eq!(find_bin(Some("/x/teumi"), None, None, is_file), Some("/x/teumi".into()));
        // Set but missing: no fallback to PATH.
        assert_eq!(find_bin(Some("/y/teumi"), None, Some("/x"), is_file), None);
    }

    #[test]
    fn exe_dir_beats_path_and_path_is_searched_in_order() {
        let is_file = |p: &Path| p == Path::new("/app/teumi") || p == Path::new("/b/teumi");
        assert_eq!(
            find_bin(None, Some(Path::new("/app")), Some("/a:/b"), is_file),
            Some("/app/teumi".into())
        );
        assert_eq!(
            find_bin(None, Some(Path::new("/z")), Some("/a::/b"), is_file),
            Some("/b/teumi".into())
        );
        assert_eq!(find_bin(None, None, None, is_file), None);
    }

    #[test]
    fn an_old_modron_server_binary_is_the_last_resort() {
        let only_old = |p: &Path| p == Path::new("/app/modron") || p == Path::new("/b/modron");
        assert_eq!(
            find_bin(None, Some(Path::new("/app")), Some("/a:/b"), only_old),
            Some("/app/modron".into())
        );
        assert_eq!(
            find_bin(None, Some(Path::new("/z")), Some("/a:/b"), only_old),
            Some("/b/modron".into())
        );
        // The new name wins over the old one in the same directory and
        // across PATH.
        let both = |p: &Path| {
            p == Path::new("/app/modron")
                || p == Path::new("/app/teumi")
                || p == Path::new("/b/teumi")
        };
        assert_eq!(find_bin(None, Some(Path::new("/app")), None, both), Some("/app/teumi".into()));
        assert_eq!(
            find_bin(None, Some(Path::new("/z")), Some("/a:/b"), both),
            Some("/b/teumi".into())
        );
    }

    #[test]
    fn endpoint_parsing() {
        assert_eq!(
            WsEndpoint::parse("ws://127.0.0.1:7000/x"),
            Some(WsEndpoint { host: "127.0.0.1".into(), port: 7000, path: "/x".into() })
        );
        assert_eq!(WsEndpoint::parse("ws://localhost").map(|e| e.port), Some(DEFAULT_PORT));
        assert_eq!(WsEndpoint::parse("wss://localhost:1"), None);
        assert_eq!(WsEndpoint::parse("ws://:1"), None);
    }

    #[test]
    fn args_parse_and_reject_conflicts() {
        let a = parse_args(
            ["--url", "ws://h:1", "--token", "t", "--provider", "mock", "--keep-server"]
                .map(String::from),
        )
        .expect("parse");
        assert_eq!(a.url.as_deref(), Some("ws://h:1"));
        assert_eq!(a.provider.as_deref(), Some("mock"));
        assert!(a.keep_server);
        assert!(parse_args(["--new", "--continue"].map(String::from)).is_err());
        assert!(
            parse_args(["--new", "--session", &Uuid::nil().to_string()].map(String::from)).is_err()
        );
        assert!(parse_args(["--demo", "--url", "ws://h:1"].map(String::from)).is_err());
        assert!(parse_args(["--url", "ws://h:1", "--socket", "/s"].map(String::from)).is_err());
        assert!(parse_args(["--url"].map(String::from)).is_err());
        assert!(parse_args(["--bogus"].map(String::from)).is_err());
        assert_eq!(resume_of(&parse_args(Vec::new()).unwrap()), Resume::Latest);
        assert_eq!(resume_of(&parse_args(["--continue".to_string()]).unwrap()), Resume::Continue);
        assert_eq!(resume_of(&parse_args(["--new".to_string()]).unwrap()), Resume::New);
    }

    #[test]
    fn the_config_flags_parse_into_their_fields_table_driven() {
        let id = Uuid::from_u128(7);
        type FlagCase = (Vec<&'static str>, Box<dyn Fn(&Args) -> bool>);
        let cases: Vec<FlagCase> = vec![
            (
                vec!["--yolo"],
                Box::new(|a: &Args| a.approval_mode == Some(ApprovalModeWire::ApproveAll)),
            ),
            (
                vec!["--approve-all"],
                Box::new(|a: &Args| a.approval_mode == Some(ApprovalModeWire::ApproveAll)),
            ),
            (
                vec!["--approval-mode", "ask"],
                Box::new(|a: &Args| a.approval_mode == Some(ApprovalModeWire::Ask)),
            ),
            (vec![], Box::new(|a: &Args| a.approval_mode.is_none())),
            (vec!["--effort", "max"], Box::new(|a: &Args| a.effort == Some(Effort::Max))),
            (
                vec!["--sandbox", "bwrap"],
                Box::new(|a: &Args| a.sandbox == Some(SandboxPolicy::Bubblewrap)),
            ),
            (vec!["--goal", "ship it"], Box::new(|a: &Args| a.goal.as_deref() == Some("ship it"))),
            (
                vec!["--agent", "reviewer"],
                Box::new(|a: &Args| a.agent.as_deref() == Some("reviewer")),
            ),
            (
                vec!["--allow", "bash", "--allow", "read"],
                Box::new(|a: &Args| a.allow == strings(&["bash", "read"])),
            ),
            (vec!["--deny", "bash"], Box::new(|a: &Args| a.deny == strings(&["bash"]))),
            (
                vec!["--working-dir", "/w", "--sessions-dir", "/s"],
                Box::new(|a: &Args| {
                    a.working_dir.as_deref() == Some("/w")
                        && a.sessions_dir.as_deref() == Some("/s")
                }),
            ),
            (vec!["--insecure-lan"], Box::new(|a: &Args| a.insecure_lan)),
            (vec!["--pair"], Box::new(|a: &Args| a.pair == Some(true))),
            (vec!["--no-pair"], Box::new(|a: &Args| a.pair == Some(false))),
            (vec!["--no-mcp"], Box::new(|a: &Args| a.no_mcp)),
        ];
        for (flags, check) in cases {
            let parsed = parse_args(flags.iter().map(|s| s.to_string())).expect("parse");
            assert!(check(&parsed), "{flags:?} -> {parsed:?}");
        }
        let resumed = parse_args(["--resume".to_string(), id.to_string()]).expect("resume");
        assert_eq!(resumed.session, Some(id));
    }

    #[test]
    fn bad_config_values_and_unknown_flags_are_errors_with_a_reason() {
        for (flags, want) in [
            (vec!["--effort", "huge"], "--effort"),
            (vec!["--sandbox", "jail"], "--sandbox"),
            (vec!["--approval-mode", "maybe"], "use ask, yolo or deny"),
            (vec!["--allow"], "needs a value"),
            (vec!["--frobnicate"], "unknown argument --frobnicate"),
            (vec!["--pair", "--no-pair"], "exclusive"),
        ] {
            let err = parse_args(flags.iter().map(|s| s.to_string())).expect_err("error");
            assert!(err.contains(want), "{flags:?}: {err}");
        }
    }

    /// `teumi` hands its own flags to this app, and the two are built apart:
    /// every flag it can send must be known here.
    #[test]
    fn every_flag_teumi_hands_over_is_known() {
        let source = include_str!("../../crates/teumi-cli/src/app.rs");
        let sent: Vec<&str> = source
            .split("args.push(\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .filter(|word| word.starts_with("--"))
            .collect();
        assert!(sent.len() > 15 && sent.contains(&"--no-pair"), "{sent:?}");
        for flag in sent {
            if let Err(err) = parse_args([flag.to_string(), "ask".to_string()]) {
                assert_ne!(err, format!("unknown argument {flag}"));
            }
        }
    }

    #[test]
    fn startup_patches_follow_the_flag_order() {
        let a = Args {
            approval_mode: Some(ApprovalModeWire::Ask),
            sandbox: Some(SandboxPolicy::Off),
            effort: Some(Effort::High),
            goal: Some("g".into()),
            agent: Some("reviewer".into()),
            allow: strings(&["read"]),
            ..args()
        };
        let patches = startup_patches(&a);
        assert_eq!(patches.len(), 6);
        assert_eq!(patches[0].approval_mode, Some(ApprovalModeWire::Ask));
        assert_eq!(patches[1].sandbox, Some(SandboxPolicy::Off));
        assert_eq!(patches[2].effort, Some(Effort::High));
        assert_eq!(patches[3].goal.as_deref(), Some("g"));
        assert_eq!(patches[4].persona.as_deref(), Some("reviewer"));
        assert_eq!(patches[5].allow, Some(strings(&["read"])));
        assert_eq!(patches[5].deny, None, "an unset list is left alone");
        assert!(startup_patches(&args()).is_empty());
    }

    #[test]
    fn the_token_comes_from_the_flag_then_the_url_then_the_env() {
        assert_eq!(resolve_token(Some("a"), Some("ws://h?token=b"), Some("c")), Some("a".into()));
        assert_eq!(resolve_token(None, Some("ws://h?token=b"), Some("c")), Some("b".into()));
        assert_eq!(resolve_token(None, Some("ws://h"), Some("c")), Some("c".into()));
        assert_eq!(resolve_token(Some(""), None, Some("")), None);
        assert_eq!(resolve_token(None, None, None), None);
    }

    #[test]
    fn log_path_prefers_xdg_then_home() {
        assert_eq!(log_path(Some("/s"), Some("/h")), PathBuf::from("/s/teumi/app-serve.log"));
        assert_eq!(
            log_path(Some(""), Some("/h")),
            PathBuf::from("/h/.local/state/teumi/app-serve.log")
        );
    }

    fn fake_server(reply: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(reply);
            }
        });
        format!("ws://127.0.0.1:{port}")
    }

    #[test]
    fn probe_accepts_a_websocket_upgrade_only() {
        assert!(probe_ws(&fake_server(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")));
        assert!(!probe_ws(&fake_server(b"HTTP/1.1 200 OK\r\n\r\n")));
        let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = closed.local_addr().expect("addr").port();
        drop(closed);
        assert!(!probe_ws(&format!("ws://127.0.0.1:{port}")));
    }
}

#[cfg(test)]
mod stale_socket_tests {
    use super::*;

    /// A unix socket file whose server is gone: bound, then dropped. The
    /// file stays on disk and nothing listens on it.
    #[test]
    fn a_stale_socket_file_is_not_a_probe_hit_and_startup_falls_through() {
        // Not in the target folder: a checkout may be deeper than the path of
        // a socket may be long (macOS: 103 bytes).
        let dir = std::env::temp_dir().join(format!("teumi-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        let socket = dir.join("serve.sock");
        let _ = std::fs::remove_file(&socket);
        drop(std::os::unix::net::UnixListener::bind(&socket).expect("bind"));
        assert!(socket.exists(), "the stale file is on disk");
        assert!(!probe_unix(&socket), "a stale socket must not count as running");

        let env = Env { socket: socket.clone(), ..Env::default() };
        let plan = decide(
            &parse_args(Vec::<String>::new()).expect("args"),
            &env,
            |_| false,
            probe_unix,
            || Some(PathBuf::from("teumi")),
        );
        assert!(
            matches!(plan, Plan::Spawn { .. }),
            "no server answers, so the app starts one instead of connecting to the stale socket: {plan:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_keeps_the_place_and_the_settings_but_not_the_first_choice_of_session() {
        let args: Vec<String> = "--new --yolo --working-dir /w --effort high --model m --goal g"
            .split(' ')
            .map(String::from)
            .collect();
        let id = Uuid::from_u128(7);
        let again = restart_args(&args, Some(id));
        assert_eq!(again.join(" "), format!("--working-dir /w --model m --session {id}"));
        assert_eq!(parse_args(again).map(|args| args.session), Ok(Some(id)));

        // The server starts again too, so a mode that asks goes with it.
        let asks = ["--approval-mode", "ask"].map(String::from);
        assert_eq!(restart_args(&asks, None), asks);

        let kept = vec![ConfigPatch { effort: Some(Effort::Low), ..ConfigPatch::default() }];
        let json = serde_json::to_string(&kept).unwrap();
        assert_eq!(restart_patches(Some(&json)), kept);
        assert_eq!(restart_patches(Some("not json")), vec![]);
        assert_eq!(restart_patches(None), vec![]);
    }
}
