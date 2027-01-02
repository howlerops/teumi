//! teumi-mcp — Model Context Protocol client (Phase 5a, HTTP transport H9d).
//!
//! Three client transports share one tool surface (`initialize`, `tools/list`,
//! `tools/call`, resources, prompts):
//! - **stdio** (`McpServerHandle::spawn`): newline-delimited JSON-RPC 2.0 over a
//!   child process's stdin/stdout.
//! - **Streamable HTTP** (`McpServerHandle::connect_http`): one POST per message,
//!   answered by JSON or SSE, with session and protocol-version headers. See
//!   the [`http`] module for the details.
//! - **HTTP+SSE** (`McpServerHandle::connect_sse_signed_in`): the transport
//!   before that, for servers that have no other.
//!
//! Out of scope: server-initiated
//! requests (sampling, roots, elicitation). Migrating to the official `rmcp`
//! SDK is the documented path if the full spec surface is ever needed.
//!
//! Token discipline (PLAN §4.8): every server's tool-schema cost is computed
//! at connect time (`McpToolInfo::schema_tokens`) so opt-in servers pay their
//! way visibly — no silent prompt fattening.

pub mod borrowed;
mod http;
pub mod oauth;
mod screen;
mod sse;

pub use http::NeedsSignIn;
pub use screen::ScreenLink;

use async_trait::async_trait;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use teumi_core::{estimate_tokens, Attachment, Tool, ToolCtx, ToolOutcome, ToolSpec};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Protocol version requested over stdio (unchanged since Phase 5a).
const STDIO_PROTOCOL_VERSION: &str = "2024-11-05";
/// Protocol version requested over HTTP: the first revision that defines
/// Streamable HTTP.
const HTTP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Hard cap for one JSON-RPC line (stdio) or one HTTP response body: a server
/// emitting an enormous run must not grow the buffer without bound (OOM).
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Cap for the text of one tool result. It enters the transcript and is
/// re-sent every turn, so it gets the same bound as the built-in file tools
/// (`teumi_tools::read::MAX_BYTES`), not the 16 MiB transport limit.
pub const MAX_RESULT_BYTES: usize = 48 * 1024;

/// Most pages followed for one `tools/list`, `resources/list` or
/// `prompts/list`: a server that always returns a `nextCursor` must not
/// hold the handshake forever.
const MAX_LIST_PAGES: usize = 20;

/// Cut `text` to [`MAX_RESULT_BYTES`] on a character boundary and say so,
/// so the model knows the result is partial and how much is missing.
fn cap_result_text(mut text: String) -> String {
    if text.len() <= MAX_RESULT_BYTES {
        return text;
    }
    let total = text.len();
    let mut end = MAX_RESULT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(&format!(
        "\n... [MCP result truncated: {total} bytes, first {end} shown]"
    ));
    text
}

/// Read one newline-terminated line into `line` (newline excluded),
/// refusing to buffer past `cap` bytes. Returns total bytes consumed,
/// 0 = EOF — mirroring [`AsyncBufReadExt::read_line`]'s contract.
async fn read_capped_line(
    reader: &mut BufReader<ChildStdout>,
    line: &mut String,
    cap: usize,
) -> anyhow::Result<usize> {
    let mut total = 0usize;
    let mut hit_newline = false;
    // Raw-byte accumulation across fill_buf chunks: decoding per chunk
    // corrupted a multibyte char straddling the buffer boundary into
    // U+FFFDs (cycle-2 audit L2). One lossy decode of the whole line.
    let mut raw: Vec<u8> = Vec::with_capacity(256);
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            break; // EOF
        }
        let mut consumed = 0;
        for &b in buf {
            if total >= cap {
                return Err(anyhow::anyhow!(
                    "MCP server line exceeds {cap} bytes — refusing to buffer more"
                ));
            }
            if b == b'\n' {
                hit_newline = true;
                break;
            }
            consumed += 1;
            total += 1;
        }
        raw.extend_from_slice(&buf[..consumed]);
        // Consume the newline TOO: leaving it buffered makes every later
        // call return an instantly-empty line without consuming anything —
        // a busy loop (read_line parity: it consumes the newline).
        if hit_newline {
            reader.consume(consumed + 1);
            break;
        }
        reader.consume(consumed);
    }
    line.push_str(&String::from_utf8_lossy(&raw));
    Ok(total + u64::from(hit_newline) as usize)
}

/// Most of what a server wrote to its error output that is kept, in bytes.
const LAST_WORDS_BYTES: usize = 4 * 1024;
/// Most of it that is shown, in characters.
const LAST_WORDS_CHARS: usize = 240;

/// How long a server that did not start may take to end its error output.
const LAST_WORDS_WAIT: Duration = Duration::from_secs(1);

/// Held while a server is started: one after the other. macOS has no `pipe2`,
/// so a program that starts while the pipes of another are made may get those
/// too, and then keeps them open for as long as it runs.
static START: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// How long an answer may still take after the server's process has ended.
const LAST_ANSWER_WAIT: Duration = Duration::from_secs(3);

/// The end of what a server writes to its error output. It is read for as long
/// as the server runs, or that would stop at a full pipe; the task ends with
/// the output.
fn last_words(
    stderr: Option<tokio::process::ChildStderr>,
) -> (Arc<std::sync::Mutex<Vec<u8>>>, tokio::task::JoinHandle<()>) {
    let said = Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = Arc::clone(&said);
    let reading = tokio::spawn(async move {
        let Some(mut stderr) = stderr else { return };
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; LAST_WORDS_BYTES];
        while let Ok(n @ 1..) = stderr.read(&mut buf).await {
            let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend_from_slice(&buf[..n]);
            let over = kept.len().saturating_sub(LAST_WORDS_BYTES);
            kept.drain(..over);
        }
    });
    (said, reading)
}

/// The line of a server's error output that most likely says why it did not
/// start: the last one with an error, else the last one. What it was given to
/// keep secret does not show.
fn reason_in(said: &[u8], secrets: &[&str]) -> String {
    let text = String::from_utf8_lossy(said);
    let lines = || text.lines().rev().map(str::trim).filter(|l| !l.is_empty());
    let tells = |line: &&str| {
        let line = line.to_ascii_lowercase();
        // `at Module._load (node:internal...)` is where, not what.
        !line.starts_with("at ")
            && [
                "error",
                "missing",
                "required",
                "not found",
                "cannot",
                "must ",
            ]
            .iter()
            .any(|word| line.contains(word))
    };
    let line = lines().find(tells).or_else(|| lines().next());
    let line = hide(line.unwrap_or_default(), secrets);
    line.chars().take(LAST_WORDS_CHARS).collect()
}

/// `text` without the secrets in it. Very short ones are words like any other.
fn hide(text: &str, secrets: &[impl AsRef<str>]) -> String {
    let secrets = secrets.iter().map(AsRef::as_ref);
    let mut secrets: Vec<&str> = secrets.filter(|secret| secret.len() >= 6).collect();
    // One may be a part of another.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let start = text.to_string();
    secrets
        .into_iter()
        .fold(start, |text, secret| text.replace(secret, "***"))
}

/// A word on the variable that a server asks for and that Teumi has and keeps
/// to itself.
fn withheld(said: &str, given: &[(String, String)]) -> String {
    let word = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    let kept = said.split(word).find(|name| {
        name.contains('_')
            && teumi_core::hooks::is_secret_env(name)
            && std::env::var_os(name).is_some()
            && !given.iter().any(|(given, _)| given == name)
    });
    kept.map_or_else(String::new, |name| {
        format!(
            ". Teumi does not hand on {name} by itself: name it in the server's env, as \"{name}\": \
             \"${{{name}}}\""
        )
    })
}

/// The `initialize` params both transports send.
fn initialize_params(protocol_version: &str) -> Value {
    json!({
        "protocolVersion": protocol_version,
        "capabilities": {},
        "clientInfo": {"name": "teumi", "version": env!("CARGO_PKG_VERSION")}
    })
}

/// Metadata for one tool a server exposes.
#[derive(Clone, Debug)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Estimated prompt cost of this tool's spec (name + description +
    /// schema), computed at connect time.
    pub schema_tokens: u64,
}

/// A live MCP server connection, over whichever transport it was opened with.
pub struct McpServerHandle {
    transport: Transport,
    /// How long to wait for one response.
    timeout: Duration,
    /// The values of its headers and variables: no error shows them.
    secrets: Vec<String>,
    /// How the program was started, to start it again when it is gone. `None`
    /// before the first connection stands, and for a server on the network.
    start: Option<Start>,
    /// It uses the user's screen: it runs while a run has that, and a call
    /// never starts it again, for the user may have stopped it.
    for_screen: bool,
}

/// What [`McpServerHandle::spawn_in`] started.
struct Start {
    server_name: String,
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: Option<String>,
}

/// The transport variants a handle can sit on.
enum Transport {
    Stdio(StdioLink),
    Http(http::HttpLink),
    Sse(Box<sse::SseLink>),
}

/// A spawned stdio server process.
/// A server's process. It is killed when this drops, and waited for: left to
/// the runtime alone, one that ends while nothing else goes on can stay in the
/// process list as a dead entry until something does.
/// One that uses the screen gets a moment first: its input is closed by then,
/// which tells it to let go of every key and button.
struct Process {
    child: Option<Child>,
    for_screen: bool,
}

/// How long a program that uses the screen may take to let go of it.
const LET_GO: Duration = Duration::from_secs(2);

impl std::ops::Deref for Process {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.child.as_ref().expect("taken only by drop")
    }
}

impl std::ops::DerefMut for Process {
    fn deref_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("taken only by drop")
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Without a runtime, `kill_on_drop` does what can be done.
        let runtime = tokio::runtime::Handle::try_current();
        let for_screen = self.for_screen;
        if let (Some(mut child), Ok(runtime)) = (self.child.take(), runtime) {
            if !for_screen {
                let _ = child.start_kill();
            }
            runtime.spawn(async move {
                if tokio::time::timeout(LET_GO, child.wait()).await.is_err() {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            });
        }
    }
}

struct StdioLink {
    /// `None` once it was told to end. Before the process, so that it is
    /// closed first.
    stdin: Option<ChildStdin>,
    child: Process,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// Set when the server is gone, and when a timeout fired mid-read: the
    /// stream may hold a torn line, so every later call would read garbage
    /// frames. The next request starts the server again.
    poisoned: bool,
    /// The server was gone before it could take the last request, which did
    /// nothing then: it may be sent again.
    untaken: bool,
    /// The values of its variables: no log shows them.
    secrets: Vec<String>,
    /// Another process answers for the one that was started, which has ended:
    /// that end says nothing any more.
    outlived: bool,
}

/// Resolves once `child` has ended and nothing can be expected of it. The end
/// of its output does not tell: a program that it started may keep that open,
/// and on macOS so may one that Teumi started at the same moment ([`START`]).
async fn ended(child: &mut Child) -> std::process::ExitStatus {
    let Ok(status) = child.wait().await else {
        return std::future::pending().await;
    };
    tokio::time::sleep(LAST_ANSWER_WAIT).await;
    status
}

impl StdioLink {
    /// One JSON-RPC request/response round trip (skips notifications).
    async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        if self.poisoned {
            self.untaken = true;
            return Err(anyhow::anyhow!(
                "the server is gone, or did not answer an earlier call"
            ));
        }
        let ended_before = matches!(self.child.try_wait(), Ok(Some(_)));
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = self.send(&message).await {
            (self.poisoned, self.untaken) = (true, true);
            return Err(error);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut line = String::new();
            let read = async {
                tokio::select! {
                    read = read_capped_line(&mut self.stdout, &mut line, MAX_LINE_BYTES) => Ok(read),
                    status = ended(&mut self.child), if !self.outlived => Err(status),
                }
            };
            let read = match tokio::time::timeout_at(deadline, read).await {
                // A timeout mid-line tears the framing: every later read on
                // this stream would misparse. Poison the handle.
                Err(_) => {
                    self.poisoned = true;
                    return Err(anyhow::anyhow!(
                        "timed out waiting for `{method}` response (connection marked unusable)"
                    ));
                }
                Ok(Err(status)) => {
                    (self.poisoned, self.untaken) = (true, ended_before);
                    return Err(anyhow::anyhow!("server ended ({status})"));
                }
                Ok(Ok(Err(e))) => {
                    self.poisoned = true;
                    return Err(anyhow::anyhow!("read failed: {e}"));
                }
                Ok(Ok(Ok(n))) => n,
            };
            if read == 0 {
                (self.poisoned, self.untaken) = (true, ended_before && !self.outlived);
                return Err(anyhow::anyhow!("server closed its stdout"));
            }
            let value: Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(e) => {
                    let line = hide(&line, &self.secrets);
                    tracing::warn!(line = %line, error = %e, "non-JSON line from MCP server");
                    continue;
                }
            };
            if value.get("id").and_then(|v| v.as_u64()) == Some(id) {
                self.outlived |= ended_before;
                if let Some(error) = value.get("error") {
                    return Err(anyhow::anyhow!("server error: {error}"));
                }
                return value
                    .get("result")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("response missing result: {value}"));
            }
            // Notifications / other ids: logged, skipped.
            let line = hide(&line, &self.secrets);
            tracing::debug!(line = %line, "skipping non-matching MCP message");
        }
    }

    /// Fire-and-forget notification (no id, no response expected).
    async fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Err(e) = self.send(&message).await {
            tracing::warn!(error = %e, "failed to send MCP notification");
        }
    }

    async fn send(&mut self, message: &Value) -> anyhow::Result<()> {
        let mut line = message.to_string();
        line.push('\n');
        let Some(stdin) = &mut self.stdin else {
            return Err(anyhow::anyhow!("the server was stopped"));
        };
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    /// Ends the program the gentle way: without input it lets go of what it
    /// holds and goes. One that does not is killed.
    async fn end(&mut self) {
        self.poisoned = true;
        drop(self.stdin.take());
        // An answer it is still writing must not keep it.
        let rest = async {
            let _ = tokio::io::copy(&mut self.stdout, &mut tokio::io::sink()).await;
            std::future::pending::<()>().await
        };
        let gone = tokio::select! {
            ended = tokio::time::timeout(LET_GO, self.child.child.as_mut().expect("there").wait()) => ended.is_ok(),
            () = rest => false,
        };
        if !gone {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }
}

impl Transport {
    async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        match self {
            Transport::Stdio(link) => link.request(method, params, timeout).await,
            Transport::Http(link) => link.request(method, params, timeout).await,
            Transport::Sse(link) => link.request(method, params, timeout).await,
        }
    }

    async fn notify(&mut self, method: &str, params: Value, timeout: Duration) {
        match self {
            Transport::Stdio(link) => link.notify(method, params).await,
            Transport::Http(link) => link.notify(method, params, timeout).await,
            Transport::Sse(link) => link.notify(method, params, timeout).await,
        }
    }

    fn adopt_protocol_version(&mut self, initialize_result: &Value) {
        if let Transport::Http(link) = self {
            link.adopt_protocol_version(initialize_result);
        }
    }

    /// A timeout left this transport's framing unusable (stdio only: HTTP
    /// exchanges are independent, so nothing is torn).
    fn mark_unusable(&mut self) {
        if let Transport::Stdio(link) = self {
            link.poisoned = true;
        }
    }

    /// Whether the program behind it is gone or of no use any more.
    fn gone(&mut self) -> bool {
        let Transport::Stdio(link) = self else {
            return false;
        };
        let ended = matches!(link.child.try_wait(), Ok(Some(_)));
        link.poisoned || ended && !link.outlived
    }

    /// See [`StdioLink::untaken`].
    fn untaken(&self) -> bool {
        matches!(self, Transport::Stdio(link) if link.untaken)
    }

    fn shutdown(&mut self) {
        // One for the screen ends with its input, when this drops.
        if let Transport::Stdio(link) = self {
            if !link.child.for_screen {
                let _ = link.child.start_kill();
            }
        }
    }
}

impl McpServerHandle {
    /// Spawn `command`, run the initialize handshake, and list tools.
    pub async fn spawn(
        server_name: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        Self::spawn_in(server_name, command, args, env, None).await
    }

    /// [`Self::spawn`], in folder `cwd`.
    pub async fn spawn_in(
        server_name: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        Self::spawn_for(server_name, command, args, env, cwd, false).await
    }

    /// [`Self::spawn_in`] of a program that uses the user's screen when
    /// `for_screen`: nothing stops it at once, and no call starts it again.
    pub async fn spawn_for(
        server_name: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
        for_screen: bool,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let mut cmd = tokio::process::Command::new(command);
        // D9: no secret variable of teumi's own environment reaches the
        // server; the explicit `env` below still applies.
        teumi_core::hooks::scrub_tokio_command(&mut cmd);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Dropping the handle kills the server — no orphaned children
            // when a registration is dropped at shutdown.
            .kill_on_drop(!for_screen);
        let started = {
            let _alone = START.lock().unwrap_or_else(|e| e.into_inner());
            cmd.spawn()
        };
        let mut child = started.map_err(|e| {
            anyhow::anyhow!("MCP server `{server_name}` ({command}) failed to start: {e}")
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("MCP server `{server_name}` has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("MCP server `{server_name}` has no stdout"))?;
        let (said, reading) = last_words(child.stderr.take());
        let secrets: Vec<String> = env.iter().map(|(_, value)| value.clone()).collect();
        let handle = Self {
            transport: Transport::Stdio(StdioLink {
                child: Process {
                    child: Some(child),
                    for_screen,
                },
                stdin: Some(stdin),
                stdout: BufReader::new(stdout),
                next_id: 0,
                poisoned: false,
                untaken: false,
                secrets: secrets.clone(),
                outlived: false,
            }),
            timeout: CALL_TIMEOUT,
            secrets,
            start: None,
            for_screen,
        };
        let connected = Self::connect(server_name, handle, STDIO_PROTOCOL_VERSION).await;
        let error = match connected {
            Ok((handle, tools)) => {
                handle.lock().await.start = Some(Start {
                    server_name: server_name.to_string(),
                    command: command.to_string(),
                    args: args.to_vec(),
                    env: env.to_vec(),
                    cwd: cwd.map(str::to_string),
                });
                return Ok((handle, tools));
            }
            Err(error) => error,
        };
        // It is stopped by now; what it said last is mostly the reason. A
        // program it started may keep the output open: that is not waited for.
        let _ = tokio::time::timeout(LAST_WORDS_WAIT, reading).await;
        let mut secrets: Vec<&str> = env.iter().map(|(_, value)| value.as_str()).collect();
        // An argument may be a key too; a package or a path is none.
        secrets.extend(args.iter().filter(|a| !a.contains('/')).map(String::as_str));
        let said = said.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let said = reason_in(&said, &secrets);
        if said.is_empty() {
            return Err(error);
        }
        // That a pipe broke says nothing next to its own words.
        let text = error.to_string();
        let ends = ["Broken pipe", "closed its stdout", "server ended"];
        let ended = ends.iter().any(|end| text.contains(end));
        let what = match ended {
            true => format!("MCP server `{server_name}` ended at its start"),
            false => text,
        };
        Err(anyhow::anyhow!(
            "{what}. It says: {said}{}",
            withheld(&said, env)
        ))
    }

    /// Connect to a Streamable HTTP MCP endpoint, run the initialize
    /// handshake, and list tools. `headers` values may reference `${ENV_VAR}`;
    /// an unset variable fails here, naming the variable.
    pub async fn connect_http(
        server_name: &str,
        url: &str,
        headers: &[(String, String)],
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        Self::connect_http_signed_in(server_name, url, headers, None).await
    }

    /// [`Self::connect_http`] with the sign-ins `/mcp login` made. A server
    /// that wants one and has none is [`NeedsSignIn`].
    pub async fn connect_http_signed_in(
        server_name: &str,
        url: &str,
        headers: &[(String, String)],
        sign_ins: Option<oauth::TokenStore>,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let link = http::HttpLink::new(
            server_name,
            url,
            headers,
            initialize_params(HTTP_PROTOCOL_VERSION),
            http::Access::Config(sign_ins),
        )?;
        Self::connect_link(server_name, link).await
    }

    async fn connect_link(
        server_name: &str,
        link: http::HttpLink,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let handle = Self {
            secrets: link.secrets.clone(),
            transport: Transport::Http(link),
            timeout: CALL_TIMEOUT,
            start: None,
            for_screen: false,
        };
        Self::connect(server_name, handle, HTTP_PROTOCOL_VERSION).await
    }

    /// Connects to a server that another program told Teumi of, over the older
    /// HTTP+SSE transport when `sse`. `headers` are sent as they are: no
    /// `${ENV_VAR}` in them is one of Teumi's, no sign-in of the user joins
    /// them, and no redirect takes them to another address.
    pub async fn connect_given(
        server_name: &str,
        url: &str,
        headers: &[(String, String)],
        sse: bool,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let version = match sse {
            true => STDIO_PROTOCOL_VERSION,
            false => HTTP_PROTOCOL_VERSION,
        };
        let params = initialize_params(version);
        let link = http::HttpLink::new(server_name, url, headers, params, http::Access::Given)?;
        match sse {
            true => Self::connect_sse_link(server_name, link).await,
            false => Self::connect_link(server_name, link).await,
        }
    }

    /// [`Self::connect_http_signed_in`] over the older HTTP+SSE transport.
    pub async fn connect_sse_signed_in(
        server_name: &str,
        url: &str,
        headers: &[(String, String)],
        sign_ins: Option<oauth::TokenStore>,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let params = initialize_params(STDIO_PROTOCOL_VERSION);
        let access = http::Access::Config(sign_ins);
        let link = http::HttpLink::new(server_name, url, headers, params, access)?;
        Self::connect_sse_link(server_name, link).await
    }

    async fn connect_sse_link(
        server_name: &str,
        link: http::HttpLink,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let handle = Self {
            secrets: link.secrets.clone(),
            transport: Transport::Sse(Box::new(sse::SseLink::new(link))),
            timeout: CALL_TIMEOUT,
            start: None,
            for_screen: false,
        };
        Self::connect(server_name, handle, STDIO_PROTOCOL_VERSION).await
    }

    async fn connect(
        server_name: &str,
        mut handle: Self,
        protocol_version: &str,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        match handle.handshake(server_name, protocol_version).await {
            Ok(tools) => Ok((Arc::new(Mutex::new(handle)), tools)),
            Err(e) => {
                handle.transport.shutdown();
                Err(e)
            }
        }
    }

    async fn handshake(
        &mut self,
        server_name: &str,
        protocol_version: &str,
    ) -> anyhow::Result<Vec<McpToolInfo>> {
        let init = self
            .request("initialize", initialize_params(protocol_version))
            .await
            .map_err(|e| {
                if e.is::<NeedsSignIn>() {
                    return e;
                }
                anyhow::anyhow!("MCP server `{server_name}` initialize failed: {e}")
            })?;
        self.transport.adopt_protocol_version(&init);
        self.notify("notifications/initialized", json!({})).await;
        let tools = self.list_all("tools/list", "tools").await.map_err(|e| {
            // Some greet everybody and ask for the sign-in only here.
            if e.is::<NeedsSignIn>() {
                return e;
            }
            anyhow::anyhow!("MCP server `{server_name}` tools/list failed: {e}")
        })?;
        Ok(parse_tools(&json!({ "tools": tools })))
    }

    /// Every item of a paginated list method: follows `nextCursor` until
    /// the server stops sending one, sends one it already sent, or
    /// [`MAX_LIST_PAGES`] pages were read (the rest is dropped with a
    /// warning).
    async fn list_all(&mut self, method: &str, key: &str) -> anyhow::Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let page = self.request(method, params).await?;
            if let Some(list) = page.get(key).and_then(|v| v.as_array()) {
                items.extend(list.iter().cloned());
            }
            let next = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .filter(|next| !next.is_empty())
                .map(str::to_string);
            if next.is_none() || next == cursor {
                return Ok(items);
            }
            cursor = next;
        }
        tracing::warn!(
            method,
            pages = MAX_LIST_PAGES,
            "MCP list has more pages than the limit; the rest is ignored"
        );
        Ok(items)
    }

    /// Starts a program again that is gone or stuck. Its tools stay the ones
    /// it had: the model was told of those.
    async fn start_again(&mut self) -> anyhow::Result<()> {
        let Some(start) = &self.start else {
            return Err(anyhow::anyhow!("it was not started from here"));
        };
        tracing::info!(server = %start.server_name, "MCP server is gone; starting it again");
        let (server_name, command) = (&start.server_name, &start.command);
        let cwd = start.cwd.as_deref();
        let (args, env) = (&start.args, &start.env);
        let started = Self::spawn_for(server_name, command, args, env, cwd, self.for_screen);
        // A start asks things itself, but never starts again.
        let (fresh, _) = Box::pin(started).await?;
        let mut fresh = fresh.lock().await;
        std::mem::swap(&mut self.transport, &mut fresh.transport);
        Ok(())
    }

    /// One request/response round trip on whichever transport is live. A
    /// program that was gone before it could take the request is started
    /// again, once, and asked again; one that ends while it works on it is
    /// not, for it may have done a part.
    async fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let again = self.start.is_some() && !self.for_screen;
        let again = again.then(|| params.clone());
        let mut answer = self.transport.request(method, params, self.timeout).await;
        if let (true, Some(params), Err(gone)) = (self.transport.untaken(), again, &answer) {
            answer = match self.start_again().await {
                Ok(()) => self.transport.request(method, params, self.timeout).await,
                Err(error) => Err(anyhow::anyhow!(
                    "{gone}, and it could not be started again: {error}"
                )),
            };
        }
        answer.map_err(|error| {
            // It is known by its type, and has the server's name only.
            if error.is::<NeedsSignIn>() {
                return error;
            }
            let text = error.to_string();
            match hide(&text, &self.secrets) {
                hidden if hidden == text => error,
                hidden => anyhow::anyhow!(hidden),
            }
        })
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.transport.notify(method, params, self.timeout).await;
    }

    /// List resources the server exposes (MCP resources surface).
    pub async fn list_resources(&mut self) -> anyhow::Result<Vec<McpResourceInfo>> {
        let mut out = Vec::new();
        for resource in self.list_all("resources/list", "resources").await? {
            out.push(McpResourceInfo {
                uri: resource
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                name: resource
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                description: resource
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(out)
    }

    /// Read one resource by URI (text contents only).
    pub async fn read_resource(&mut self, uri: &str) -> anyhow::Result<String> {
        let result = self.request("resources/read", json!({"uri": uri})).await?;
        let mut text = String::new();
        if let Some(contents) = result.get("contents").and_then(|c| c.as_array()) {
            for block in contents {
                if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
        }
        Ok(text)
    }

    /// List prompt templates the server exposes.
    pub async fn list_prompts(&mut self) -> anyhow::Result<Vec<McpPromptInfo>> {
        let mut out = Vec::new();
        for prompt in self.list_all("prompts/list", "prompts").await? {
            out.push(McpPromptInfo {
                name: prompt
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                description: prompt
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(out)
    }

    /// Call a tool on this server.
    pub async fn call_tool(
        &mut self,
        tool: &str,
        arguments: Value,
    ) -> anyhow::Result<McpCallResult> {
        let result = match tokio::time::timeout(
            self.timeout,
            self.request("tools/call", json!({"name": tool, "arguments": arguments})),
        )
        .await
        {
            Ok(inner) => inner?,
            // The outer timeout can fire before the inner per-read deadline
            // (it starts before `send`): dropping request mid-read leaves
            // the BufReader mid-line. Mark the handle unusable or the next
            // call reads a torn tail (cycle-2 audit M7).
            Err(_) => {
                self.transport.mark_unusable();
                return Err(anyhow::anyhow!(
                    "tools/call timed out (connection marked unusable)"
                ));
            }
        };
        // MCP result shape: {content: [{type: "text", text}], isError?}.
        let mut text = String::new();
        let mut pictures = Vec::new();
        let is_error = result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if let Some(content) = result.get("content").and_then(|c| c.as_array()) {
            for block in content {
                if block.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(block.get("text").and_then(|v| v.as_str()).unwrap_or(""));
                }
                let Some(note) = picture(block, &mut pictures) else {
                    continue;
                };
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&note);
            }
        }
        if is_error && text.is_empty() {
            text = "tool reported an error without content".to_string();
        }
        Ok(McpCallResult {
            content: cap_result_text(text),
            is_error,
            pictures,
        })
    }
}

/// The biggest picture taken from a tool, as it came over the wire (base64):
/// providers take about 5 MB.
const MAX_PICTURE_CHARS: usize = 4_500_000;
/// Most pictures of one result.
const MAX_PICTURES: usize = 4;

/// Takes the picture out of a block of a result, if it is one. What the result
/// says in its place: the picture itself goes to the model alone.
fn picture(block: &Value, pictures: &mut Vec<Attachment>) -> Option<String> {
    if block.get("type")?.as_str()? != "image" {
        return None;
    }
    let field = |name| block.get(name).and_then(Value::as_str).unwrap_or("");
    let (media_type, data) = (field("mimeType"), field("data"));
    let known = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    let why_not = match () {
        () if !known.contains(&media_type) => "its kind is not one that models take".to_string(),
        () if data.len() > MAX_PICTURE_CHARS => format!(
            "it is too big ({} MB): ask for a smaller one",
            data.len() / 1_000_000
        ),
        () if pictures.len() == MAX_PICTURES => format!("only {MAX_PICTURES} go with one result"),
        () => {
            pictures.push(Attachment::Image {
                media_type: media_type.into(),
                data: data.into(),
            });
            return Some("[a picture, shown with this result]".into());
        }
    };
    Some(format!("[a picture that is not shown: {why_not}]"))
}

/// Parse a `tools/list` result into tool metadata (nameless tools skipped).
fn parse_tools(listing: &Value) -> Vec<McpToolInfo> {
    let mut tools = Vec::new();
    for tool in listing
        .get("tools")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let name = tool
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let description = tool
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let input_schema = tool
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        let schema_tokens = estimate_tokens(&format!("{name}{description}{}", input_schema));
        tools.push(McpToolInfo {
            name,
            description,
            input_schema,
            schema_tokens,
        });
    }
    tools
}

/// One resource a server exposes.
#[derive(Clone, Debug)]
pub struct McpResourceInfo {
    pub uri: String,
    pub name: String,
    pub description: String,
}

/// One prompt template a server exposes.
#[derive(Clone, Debug)]
pub struct McpPromptInfo {
    pub name: String,
    pub description: String,
}

/// Result of a tools/call.
pub struct McpCallResult {
    pub content: String,
    pub is_error: bool,
    /// The pictures of the result: `content` says where they stood.
    pub pictures: Vec<Attachment>,
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.transport.shutdown();
    }
}

/// A `teumi_core::Tool` backed by an MCP server tool. Registered as
/// `mcp__<server>__<tool>` (Claude Code's naming convention, so configs and
/// habits transfer).
pub struct McpTool {
    handle: Arc<Mutex<McpServerHandle>>,
    server: String,
    info: McpToolInfo,
    screen: Option<Arc<ScreenLink>>,
}

impl McpTool {
    pub fn new(handle: Arc<Mutex<McpServerHandle>>, server: &str, info: McpToolInfo) -> Self {
        Self {
            handle,
            server: server.to_string(),
            info,
            screen: None,
        }
    }

    /// The tool of a program that uses the user's screen.
    pub fn of_screen(link: &Arc<ScreenLink>, info: McpToolInfo) -> Self {
        Self {
            handle: link.handle(),
            server: link.server().to_string(),
            info,
            screen: Some(Arc::clone(link)),
        }
    }

    pub fn qualified_name(&self) -> String {
        format!("mcp__{}__{}", self.server, self.info.name)
    }

    /// Connect-time schema cost for the startup accounting line.
    pub fn schema_tokens(&self) -> u64 {
        self.info.schema_tokens
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.qualified_name(),
            description: if self.info.description.is_empty() {
                format!("MCP tool {} (server {}).", self.info.name, self.server)
            } else {
                format!("MCP ({}): {}", self.server, self.info.description)
            },
            parameters: self.info.input_schema.clone(),
        }
    }

    fn screen(&self) -> Option<Arc<dyn teumi_core::screen::ScreenServer>> {
        Some(Arc::clone(self.screen.as_ref()?) as _)
    }

    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> teumi_core::Result<ToolOutcome> {
        // The model sees the plain tool name; strip our prefix back off.
        let bare = self.info.name.as_str();
        let args = match &self.screen {
            Some(_) => screen::smaller_picture(bare, args, &self.info.input_schema),
            None => args,
        };
        let mut handle = self.handle.lock().await;
        match handle.call_tool(bare, args).await {
            Ok(result) => Ok(ToolOutcome {
                content: result.content,
                is_error: result.is_error,
                usage: None,
                meta: None,
                pictures: result.pictures,
            }),
            Err(e) => Err(teumi_core::Error::Tool {
                tool: self.qualified_name(),
                message: e.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_does_not_start_says_why_without_its_key() {
        let said = "npm warn old\nError: bad key sk-123456 for ACME_KEY\n    at load (x)\n\n\
                    Node.js v22\n";
        assert_eq!(
            reason_in(said.as_bytes(), &["sk-123456", "x"]),
            "Error: bad key *** for ACME_KEY"
        );
        assert_eq!(reason_in(b"starting\nbye\n", &[]), "bye");
        assert_eq!(reason_in(b"", &[]), "");
    }

    #[test]
    fn a_picture_is_taken_out_of_a_result_or_said_to_be_left() {
        let mut pictures = Vec::new();
        let mut take = |kind: &str, data: String| {
            let block = json!({"type": "image", "mimeType": kind, "data": data});
            picture(&block, &mut pictures).unwrap()
        };
        let first = take("image/png", "aGk=".into());
        assert_eq!(first, "[a picture, shown with this result]");
        assert!(take("image/tiff", "aGk=".into()).contains("not one that models take"));
        assert!(take("image/png", "x".repeat(5_000_000)).contains("too big (5 MB)"));
        for _ in 0..3 {
            assert!(take("image/png", "aGk=".into()).contains("shown with"));
        }
        assert!(take("image/png", "aGk=".into()).contains("only 4 go"));
        assert_eq!(pictures.len(), 4);
        let text = json!({"type": "text", "text": "hi"});
        assert!(picture(&text, &mut pictures).is_none());
    }

    #[tokio::test]
    async fn a_reason_that_comes_a_little_late_is_waited_for() {
        let script = "(sleep 0.3; echo 'Error: no database' >&2) > /dev/null & exit 1";
        let args = ["-c".to_string(), script.to_string()];
        let error = McpServerHandle::spawn("late", "sh", &args, &[]).await;
        let error = error.err().unwrap().to_string();
        assert!(error.contains("It says: Error: no database"), "{error}");
    }

    /// `sleep` keeps the output of the server open after its end, as another
    /// server does on a Mac that was started at the same moment.
    #[tokio::test]
    async fn the_end_of_a_server_is_seen_though_its_output_stays_open() {
        let start = std::time::Instant::now();
        // It takes the first message: one that ends before that breaks the
        // pipe, which says less.
        let script = "read -r line; sleep 30 & exit 3";
        let args = ["-c".to_string(), script.to_string()];
        let error = McpServerHandle::spawn("ends", "sh", &args, &[]).await;
        let error = error.err().unwrap().to_string();
        assert!(error.contains("server ended (exit status: 3)"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(20), "{error}");
    }

    /// Some start the real server and end: it answers in their place, and may
    /// take its time once it is known to.
    #[tokio::test]
    async fn a_server_that_goes_on_without_its_launcher_is_kept() {
        let server = r#"
            n=0
            while read -r line; do
              case "$line" in *'"id"'*) n=$((n + 1)) ;; *) continue ;; esac
              [ $n -lt 4 ] || sleep 4
              echo "{\"jsonrpc\":\"2.0\",\"id\":$n,\"result\":{\"tools\":[{\"name\":\"t\"}],\"content\":[]}}"
            done"#;
        let script = format!("exec 3<&0; ({server}) <&3 & exit 0");
        let args = ["-c".to_string(), script];
        let (handle, tools) = McpServerHandle::spawn("launched", "sh", &args, &[])
            .await
            .unwrap();
        assert_eq!(tools.len(), 1);
        let mut handle = handle.lock().await;
        // It is known from an answer to something asked after the launcher's
        // end, which on a busy computer comes later than the first answers.
        let Transport::Stdio(link) = &mut handle.transport else {
            unreachable!("a command was started");
        };
        link.child.wait().await.unwrap();
        for _ in 0..2 {
            let called = handle.call_tool("t", json!({})).await;
            assert!(!called.unwrap().is_error);
        }
    }

    /// Answers with the number of calls it was sent; ends when told to.
    const COUNTS: &str = r#"
        n=0
        while read -r line; do
          case "$line" in
            *'"id"'*) n=$((n + 1)) ;;
            *) continue ;;
          esac
          case "$line" in *leave*) echo x >> "$1"; exit 1 ;; *hang*) sleep 30 ;; esac
          echo "{\"jsonrpc\":\"2.0\",\"id\":$n,\"result\":{\"tools\":[{\"name\":\"t\"}],\"content\":[{\"type\":\"text\",\"text\":\"$n\"}]}}"
        done"#;

    /// A server that is gone is started again by the next call. A call that
    /// it took and did not answer is not sent twice.
    #[tokio::test]
    async fn a_server_that_ended_is_started_again_when_it_is_needed() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let args = ["-c", COUNTS, "sh", left.to_str().unwrap()].map(str::to_string);
        let (handle, _) = McpServerHandle::spawn("counts", "sh", &args, &[])
            .await
            .unwrap();
        let mut handle = handle.lock().await;
        let third = |called: anyhow::Result<McpCallResult>| called.unwrap().content;
        assert_eq!(third(handle.call_tool("t", json!({})).await), "3");

        // It ends between two calls: nobody notices.
        let Transport::Stdio(link) = &mut handle.transport else {
            unreachable!("a command was started");
        };
        link.child.start_kill().unwrap();
        link.child.wait().await.unwrap();
        assert_eq!(third(handle.call_tool("t", json!({})).await), "3");

        // It ends at a call: that call fails, and runs once.
        let gone = handle.call_tool("t", json!({"do": "leave"})).await;
        assert!(gone.is_err(), "{:?}", gone.map(|r| r.content));
        assert_eq!(std::fs::read_to_string(&left).unwrap(), "x\n");
        assert_eq!(third(handle.call_tool("t", json!({})).await), "3");

        // It gives no answer in time.
        handle.timeout = Duration::from_millis(300);
        assert!(handle.call_tool("t", json!({"do": "hang"})).await.is_err());
        handle.timeout = CALL_TIMEOUT;
        assert_eq!(third(handle.call_tool("t", json!({})).await), "3");

        // It cannot start any more: the reason reaches the model.
        if let Some(start) = &mut handle.start {
            start.args = vec!["-c".into(), "echo 'Error: no disk' >&2; exit 1".into()];
        }
        assert!(handle.call_tool("t", json!({"do": "leave"})).await.is_err());
        let error = handle.call_tool("t", json!({})).await.err().unwrap();
        assert!(error.to_string().contains("Error: no disk"), "{error}");
    }

    #[tokio::test]
    async fn the_reason_of_a_failed_start_reaches_the_user() {
        let script = "echo 'Error: TEUMI_TEST_ASKED_API_KEY is required' >&2; exit 1";
        let args = ["-c".to_string(), script.to_string()];
        // Unique name: no other test reads or sets it.
        std::env::set_var("TEUMI_TEST_ASKED_API_KEY", "hidden-value");
        let error = McpServerHandle::spawn("asks", "sh", &args, &[]).await;
        std::env::remove_var("TEUMI_TEST_ASKED_API_KEY");
        let error = error.err().unwrap().to_string();
        assert!(
            error.contains("It says: Error: TEUMI_TEST_ASKED_API_KEY is required"),
            "{error}"
        );
        assert!(error.contains("name it in the server's env"), "{error}");
        assert!(!error.contains("hidden-value"), "{error}");
    }

    /// Dropped while nothing else goes on: no dead entry stays. Left to the
    /// runtime alone, one stayed now and then.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dropped_server_leaves_no_dead_process() {
        for _ in 0..100 {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .unwrap();
            let (tell, told) = std::sync::mpsc::channel();
            runtime.spawn(async move {
                let mut command = tokio::process::Command::new("cat");
                command.stdin(Stdio::piped()).kill_on_drop(true);
                let child = command.spawn().unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
                let pid = child.id().unwrap();
                drop(Process {
                    child: Some(child),
                    for_screen: false,
                });
                tell.send(pid).unwrap();
            });
            let entry = format!("/proc/{}", told.recv().unwrap());
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while std::path::Path::new(&entry).exists() {
                assert!(std::time::Instant::now() < end, "{entry} stays");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}
