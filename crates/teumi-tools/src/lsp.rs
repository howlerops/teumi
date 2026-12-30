//! Live LSP diagnostics (Phase 14 tranche 10): a minimal language-server
//! client so edits surface *live* compiler insight in tool output, per file,
//! before any project-wide checker runs.
//!
//! Scope, deliberately small: one client per (language, workspace root),
//! started by the `diagnostics` tool and not before: a server indexes and
//! builds the whole project, which slows the agent's own builds, and no other
//! tool reads what it says. Until then the edit tools only note which files
//! they wrote; `didOpen` for those follows the start, and `didOpen`/`didChange`
//! every later edit. The server's `publishDiagnostics` notifications land in a
//! table the `diagnostics` tool merges ahead of the project checker. Only stdio,
//! only the four methods above — no completion/hover/renames (yet).
//!
//! Protocol notes: unlike MCP (line-delimited), LSP frames bodies with a
//! `Content-Length: N\r\n\r\n` header. The reader task must skip server
//! noise (window/logMessage) and match responses by id.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use teumi_core::hooks::scrub_std_command;

/// How long the `initialize` response may take before the server counts as
/// failed to start.
const INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// One diagnostic line, LSP severity 1..=4 (error..hint).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    pub file: String,
    pub line: u32,
    pub severity: u8,
    pub message: String,
}

impl Diag {
    pub fn severity_label(&self) -> &'static str {
        match self.severity {
            1 => "error",
            2 => "warning",
            3 => "info",
            _ => "hint",
        }
    }
}

/// Responses to requests we sent, keyed by request id; filled by the reader.
type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<serde_json::Value>>>>;

/// What a server has said, by file path.
#[derive(Default)]
struct Reports {
    diags: HashMap<String, Vec<Diag>>,
    /// Files sent and not reported on since. A clean file is reported with an
    /// empty list.
    awaited: HashSet<String>,
}

/// A running language server.
pub struct LspServer {
    lang: &'static str,
    stdin: Mutex<Option<std::process::ChildStdin>>,
    /// Reaped in Drop — dropping the handle would leave the exited server
    /// as an unreapable zombie for the life of the process.
    child: Mutex<Option<std::process::Child>>,
    next_id: AtomicU64,
    reports: Arc<Mutex<Reports>>,
    /// Requests awaiting a response (the `initialize` handshake).
    pending: Pending,
    /// Last version sent per document URI. The first sighting is `didOpen`
    /// (version 1); every later change sends the next integer. The lock is
    /// held across the send so versions reach the server in order.
    versions: Mutex<HashMap<String, i64>>,
}

impl Drop for LspServer {
    fn drop(&mut self) {
        // best-effort shutdown; process exit closes pipes either way
        let _ = self.notify("shutdown", serde_json::json!({}));
        let _ = self.notify("exit", serde_json::json!({}));
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// One server per (language, workspace root).
type ServerKey = (&'static str, PathBuf);

/// What there is of a server.
enum Slot {
    /// Nobody has asked for diagnostics yet: the files written so far.
    Noted(BTreeSet<PathBuf>),
    /// Asked for. Writes queue behind the start.
    Starting,
    Running(Arc<LspServer>),
    /// It is not installed or did not start, and is not tried again.
    Failed,
}

/// The default server command for a language. The args are complete. Whether
/// it is there and works shows when it answers `initialize`, and not before:
/// `pyright-langserver` and `gopls` know no `--version`.
fn server_command(lang: &str) -> Option<(&'static str, &'static [&'static str])> {
    match lang {
        "rust" => Some(("rust-analyzer", &[])),
        "go" => Some(("gopls", &["serve"])),
        "python" => Some(("pyright-langserver", &["--stdio"])),
        "typescript" => Some(("typescript-language-server", &["--stdio"])),
        _ => None,
    }
}

/// Language for a path, by extension.
pub fn language_for(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("rs") => Some("rust"),
        Some("go") => Some("go"),
        Some("py") | Some("pyi") => Some("python"),
        Some("ts") | Some("tsx") | Some("js") | Some("jsx") => Some("typescript"),
        _ => None,
    }
}

/// `file://` URI for `path`. Every byte outside the unreserved set
/// (`A-Z a-z 0-9 - . _ ~ /`) is percent-encoded as UTF-8 `%XX`, so spaces,
/// `#`, `%`, `?` and non-ASCII characters yield a valid URI.
pub fn file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut s = if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.into_owned()
    };
    if !s.starts_with('/') {
        s.insert(0, '/');
    }
    let mut uri = String::with_capacity("file://".len() + s.len());
    uri.push_str("file://");
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(char::from(b));
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// Local path for a URI reported by a server: strips `file://` and decodes
/// percent-escapes so diagnostics show real paths.
fn path_from_uri(uri: &str) -> String {
    percent_decode(uri.strip_prefix("file://").unwrap_or(uri))
}

fn percent_decode(s: &str) -> String {
    fn hex_digit(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Version bookkeeping: returns the next version for `uri`. The first call
/// yields 1 (the `didOpen` version); each later call increases by one.
fn bump_version(versions: &mut HashMap<String, i64>, uri: &str) -> i64 {
    let version = versions.entry(uri.to_string()).or_insert(0);
    *version += 1;
    *version
}

impl LspServer {
    /// Spawn + initialize. Synchronous by design: the outbox's own thread
    /// calls it, so no tool waits for it.
    pub fn spawn(lang: &'static str, bin: &str, args: &[&str], root: &Path) -> Option<LspServer> {
        Self::spawn_with_timeout(lang, bin, args, root, INIT_TIMEOUT)
    }

    fn spawn_with_timeout(
        lang: &'static str,
        bin: &str,
        args: &[&str],
        root: &Path,
        init_timeout: Duration,
    ) -> Option<LspServer> {
        // D9: provider secrets never reach the language server's environment.
        let mut command = std::process::Command::new(bin);
        teumi_core::hooks::scrub_std_command(&mut command);
        scrub_std_command(&mut command);
        let mut child = command
            .args(args)
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let reports: Arc<Mutex<Reports>> = Arc::default();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let server = LspServer {
            lang,
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            next_id: AtomicU64::new(1),
            reports: Arc::clone(&reports),
            pending: Arc::clone(&pending),
            versions: Mutex::new(HashMap::new()),
        };
        // Reader task: owns stdout, fills the reports and routes
        // responses to waiting requests. Server->client requests are ignored.
        std::thread::spawn(move || {
            reader_loop(stdout, &reports, &pending);
            // The server is gone, and nothing more comes from it.
            pending.lock().unwrap().clear();
            reports.lock().unwrap().awaited.clear();
        });
        server.initialize(root, init_timeout).then_some(server)
    }

    /// Sends `initialize`, waits (bounded) for its response, then sends
    /// `initialized`. A timeout, a closed pipe or an error response means
    /// the server failed to start.
    fn initialize(&self, root: &Path, timeout: Duration) -> bool {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let params = serde_json::json!({
            "processId": std::process::id(),
            "rootUri": file_uri(root),
            "capabilities": {},
        });
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": params,
        });
        let sent = self.write_body(&body).is_some();
        let response = if sent {
            rx.recv_timeout(timeout).ok()
        } else {
            None
        };
        self.pending.lock().unwrap().remove(&id);
        let Some(response) = response else {
            tracing::warn!(lang = self.lang, "LSP server did not answer initialize");
            return false;
        };
        if response.get("error").is_some() {
            tracing::warn!(lang = self.lang, "LSP server rejected initialize");
            return false;
        }
        self.notify("initialized", serde_json::json!({}));
        // rust-analyzer starts analysis after a (settings-empty) config
        // push; harmless to every other server.
        self.notify(
            "workspace/didChangeConfiguration",
            serde_json::json!({"settings": {}}),
        );
        tracing::info!(lang = self.lang, "LSP server initialized");
        true
    }

    fn notify(&self, method: &str, params: serde_json::Value) -> Option<()> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_body(&body)
    }

    fn write_body(&self, body: &serde_json::Value) -> Option<()> {
        let json = serde_json::to_string(body).ok()?;
        let mut guard = self.stdin.lock().unwrap();
        let stdin = guard.as_mut()?;
        stdin
            .write_all(format!("Content-Length: {}\r\n\r\n{json}", json.len()).as_bytes())
            .ok()?;
        stdin.flush().ok()
    }

    /// `path` has new content: what was said about the old one no longer holds.
    fn expect_report(&self, path: &Path) {
        let mut reports = self.reports.lock().unwrap();
        let file = path.to_string_lossy().into_owned();
        reports.diags.remove(&file);
        reports.awaited.insert(file);
    }

    /// didOpen on first sight of a file, didChange with the next version after.
    pub fn did_write(&self, path: &Path, text: &str) {
        let uri = file_uri(path);
        let mut versions = self.versions.lock().unwrap();
        let version = bump_version(&mut versions, &uri);
        self.expect_report(path);
        let sent = if version == 1 {
            self.notify(
                "textDocument/didOpen",
                serde_json::json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": self.lang,
                        "version": version,
                        "text": text,
                    }
                }),
            )
        } else {
            self.notify(
                "textDocument/didChange",
                serde_json::json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": text }],
                }),
            )
        };
        if sent.is_none() {
            // The server is gone, and reports on nothing.
            self.reports.lock().unwrap().awaited.clear();
        }
    }

    /// What the server says now, and whether that is an answer: it found
    /// something, or it reported on every file it was sent.
    fn report(&self) -> (Vec<Diag>, bool) {
        let reports = self.reports.lock().unwrap();
        let diags: Vec<Diag> = reports.diags.values().flatten().cloned().collect();
        let done = !diags.is_empty() || reports.awaited.is_empty();
        (diags, done)
    }
}

/// Work for the thread that talks to the servers.
enum Job {
    /// Start the server and send it these files as they are on disk.
    Start(ServerKey, BTreeSet<PathBuf>),
    /// A file's new content.
    Write(ServerKey, PathBuf, String),
}

/// Every language server of the process. One thread starts them and hands them
/// the writes, in order, so no edit waits for a server.
struct Servers {
    slots: Arc<Mutex<HashMap<ServerKey, Slot>>>,
    jobs: mpsc::Sender<Job>,
}

impl Servers {
    /// `start` starts the server for a language in a workspace.
    fn new(start: impl Fn(&'static str, &Path) -> Option<LspServer> + Send + 'static) -> Self {
        let (jobs, queue) = mpsc::channel();
        let slots: Arc<Mutex<HashMap<ServerKey, Slot>>> = Arc::default();
        let known = Arc::clone(&slots);
        std::thread::spawn(move || {
            for job in queue {
                match job {
                    Job::Start(key, files) => {
                        let slot = match start(key.0, &key.1) {
                            Some(server) => {
                                for path in files {
                                    // A file that is gone or no text has
                                    // nothing to report.
                                    if let Ok(text) = std::fs::read_to_string(&path) {
                                        server.did_write(&path, &text);
                                    }
                                }
                                Slot::Running(Arc::new(server))
                            }
                            None => Slot::Failed,
                        };
                        known.lock().unwrap().insert(key, slot);
                    }
                    Job::Write(key, path, text) => {
                        let server = match known.lock().unwrap().get(&key) {
                            Some(Slot::Running(server)) => Arc::clone(server),
                            _ => continue,
                        };
                        server.did_write(&path, &text);
                    }
                }
            }
        });
        Self { slots, jobs }
    }

    fn did_write(&self, path: &Path, text: &str, root: &Path) {
        let Some(lang) = language_for(path) else {
            return;
        };
        let key = (lang, root.to_path_buf());
        let mut slots = self.slots.lock().unwrap();
        match slots
            .entry(key.clone())
            .or_insert_with(|| Slot::Noted(BTreeSet::new()))
        {
            Slot::Noted(files) => {
                files.insert(path.to_path_buf());
                return;
            }
            Slot::Failed => return,
            Slot::Starting => {}
            // From now on, and not from when the server hears of it.
            Slot::Running(server) => server.expect_report(path),
        }
        let write = Job::Write(key, path.to_path_buf(), text.to_string());
        let _ = self.jobs.send(write);
    }

    fn diagnostics(&self, root: &Path, limit: Duration) -> Vec<Diag> {
        for (key, slot) in self.slots.lock().unwrap().iter_mut() {
            if let (true, Slot::Noted(files)) = (key.1 == root, &mut *slot) {
                let files = std::mem::take(files);
                *slot = Slot::Starting;
                let _ = self.jobs.send(Job::Start(key.clone(), files));
            }
        }
        let deadline = Instant::now() + limit;
        loop {
            let mut waiting = false;
            let mut found = Vec::new();
            for (key, slot) in self.slots.lock().unwrap().iter() {
                match slot {
                    _ if key.1 != root => {}
                    Slot::Starting => waiting = true,
                    Slot::Running(server) => {
                        let (diags, done) = server.report();
                        waiting |= !done;
                        found.extend(diags);
                    }
                    Slot::Noted(_) | Slot::Failed => {}
                }
            }
            if !waiting || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn servers() -> &'static Servers {
    static SERVERS: OnceLock<Servers> = OnceLock::new();
    SERVERS.get_or_init(|| {
        Servers::new(|lang, root| {
            let (bin, args) = server_command(lang)?;
            LspServer::spawn(lang, bin, args, root)
        })
    })
}

/// A tool wrote `text` to `path` in workspace `root`. A server that runs is
/// told in the background; otherwise the file is noted for when one starts.
pub fn did_write(path: &Path, text: &str, root: &Path) {
    servers().did_write(path, text, root);
}

/// What the language servers say about workspace `root`, starting those for
/// the files written there. Waits up to `limit` for them to start and report,
/// and not at all when there are none. A server that needs longer goes on, and
/// has its answer ready the next time.
pub fn diagnostics(root: &Path, limit: Duration) -> Vec<Diag> {
    servers().diagnostics(root, limit)
}

/// Reader: parse framed messages; hand responses to waiting requests; store
/// publishDiagnostics payloads.
fn reader_loop(stdout: std::process::ChildStdout, reports: &Mutex<Reports>, pending: &Pending) {
    let mut reader = std::io::BufReader::new(stdout);
    loop {
        // Header lines until an empty line.
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let trimmed = line.trim_end();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some(v) = trimmed.strip_prefix("Content-Length:") {
                        content_length = v.trim().parse().ok();
                    }
                }
            }
        }
        let Some(len) = content_length else { continue };
        // A hostile or buggy server must not OOM the agent with one
        // oversized Content-Length header: skip absurd frames whole
        // (draining the declared length keeps framing in sync).
        const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
        if len == 0 || len > MAX_FRAME_BYTES {
            let mut remaining = len;
            let mut sink = [0u8; 65536];
            while remaining > 0 {
                let want = remaining.min(sink.len());
                match reader.read_exact(&mut sink[..want]) {
                    Ok(()) => remaining -= want,
                    Err(_) => return,
                }
            }
            tracing::warn!(len, "skipped an oversized LSP frame");
            continue;
        }
        let mut body = vec![0u8; len];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let Ok(msg) = serde_json::from_slice::<serde_json::Value>(&body) else {
            continue;
        };
        // A response (id, no method) goes to whichever request awaits it.
        if msg.get("method").is_none() {
            if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                let waiter = pending.lock().unwrap().remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(msg);
                }
            }
            continue;
        }
        if msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics") {
            let params = msg
                .get("params")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let uri = params
                .get("uri")
                .and_then(|u| u.as_str())
                .unwrap_or_default()
                .to_string();
            let file = path_from_uri(&uri);
            let diags: Vec<Diag> = params
                .get("diagnostics")
                .and_then(|d| d.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            Some(Diag {
                                file: file.clone(),
                                line: item.pointer("/range/start/line")?.as_u64()? as u32 + 1,
                                severity: item.get("severity").and_then(|s| s.as_u64()).unwrap_or(4)
                                    as u8,
                                message: item
                                    .get("message")?
                                    .as_str()?
                                    .lines()
                                    .next()
                                    .unwrap_or("")
                                    .chars()
                                    .take(200)
                                    .collect(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut reports = reports.lock().unwrap();
            reports.awaited.remove(&file);
            reports.diags.insert(file, diags);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn language_detection_covers_the_supported_set() {
        assert_eq!(language_for(Path::new("a/b/c.rs")), Some("rust"));
        assert_eq!(language_for(Path::new("x.GO")), Some("go"));
        assert_eq!(language_for(Path::new("m.pyi")), Some("python"));
        assert_eq!(language_for(Path::new("t.tsx")), Some("typescript"));
        assert_eq!(language_for(Path::new("t.txt")), None);
    }

    #[test]
    fn file_uri_percent_encodes_unsafe_bytes() {
        assert_eq!(
            file_uri(Path::new("/a b/c#d%e?f/x.rs")),
            "file:///a%20b/c%23d%25e%3Ff/x.rs"
        );
        assert_eq!(
            file_uri(Path::new("/proj/caf\u{e9}/\u{65e5}.rs")),
            "file:///proj/caf%C3%A9/%E6%97%A5.rs"
        );
        // The unreserved set passes through untouched.
        assert_eq!(
            file_uri(Path::new("/tmp/x-y_z.~a/b.rs")),
            "file:///tmp/x-y_z.~a/b.rs"
        );
    }

    #[test]
    fn file_uri_decodes_back_to_the_same_path() {
        let p = "/a b/c#d%e?f/caf\u{e9}.rs";
        assert_eq!(path_from_uri(&file_uri(Path::new(p))), p);
    }

    #[test]
    fn document_versions_increase_per_uri() {
        let mut versions = HashMap::new();
        assert_eq!(bump_version(&mut versions, "file:///a.rs"), 1, "didOpen");
        assert_eq!(bump_version(&mut versions, "file:///a.rs"), 2);
        assert_eq!(bump_version(&mut versions, "file:///a.rs"), 3);
        assert_eq!(
            bump_version(&mut versions, "file:///b.rs"),
            1,
            "per document"
        );
        assert_eq!(bump_version(&mut versions, "file:///a.rs"), 4);
    }

    /// Python fake server: answers initialize, publishes one diagnostic for
    /// each text with `bad` in it. Proves framing + handshake + collection.
    fn write_fake_server(dir: &Path) -> PathBuf {
        let script = r#"
import json, sys
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line == b"\r\n":
            break
        k, _, v = line.decode().partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", 0))
    return json.loads(sys.stdin.buffer.read(n))
def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    sys.stdout.buffer.flush()
while True:
    try:
        msg = read_msg()
    except Exception:
        break
    method = msg.get("method", "")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif method in ("textDocument/didOpen", "textDocument/didChange"):
        params = msg["params"]
        uri = params["textDocument"]["uri"]
        text = params["textDocument"].get("text") or params["contentChanges"][0]["text"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": uri, "diagnostics": [
                  {"range": {"start": {"line": 2, "character": 0}},
                   "severity": 1, "message": "fake error\nmore detail"}] if "bad" in text else []}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": None})
    elif method == "exit":
        break
"#;
        let script_path = dir.join("fake_lsp.py");
        std::fs::write(&script_path, script).unwrap();
        script_path
    }

    #[test]
    fn fake_server_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let script_path = write_fake_server(dir.path());

        let server = LspServer::spawn(
            "rust",
            "python3",
            &[script_path.to_str().unwrap()],
            dir.path(),
        )
        .expect("fake server spawns + initializes");
        let target = dir.path().join("lib.rs");
        server.did_write(&target, "bad\n");
        // Generous bound: under parallel test load the fake server's
        // spawn + publish can exceed a tight window; this is a correctness
        // test, not a latency one.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let diags = loop {
            let d = server.report().0;
            if !d.is_empty() || std::time::Instant::now() >= deadline {
                break d;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        assert!(!diags.is_empty(), "server published diagnostics");
        let d = &diags[0];
        assert_eq!(d.line, 3, "LSP lines are 0-based → 1-based");
        assert_eq!(d.severity, 1);
        assert_eq!(d.message, "fake error", "first line only: {d:?}");
        assert!(d.file.ends_with("lib.rs"), "{d:?}");
    }

    #[cfg(unix)]
    #[test]
    fn server_that_never_answers_initialize_fails_to_start() {
        let dir = tempfile::tempdir().unwrap();
        // Runs forever, never reads stdin, never answers.
        let started = Instant::now();
        let server = LspServer::spawn_with_timeout(
            "rust",
            "/bin/sleep",
            &["30"],
            dir.path(),
            Duration::from_millis(300),
        );
        assert!(server.is_none(), "no initialize response means no server");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Servers that count their starts and run the stand-in.
    fn stand_ins(script: &Path) -> (Servers, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let (count, script) = (Arc::clone(&starts), script.display().to_string());
        let servers = Servers::new(move |lang, root| {
            count.fetch_add(1, Ordering::SeqCst);
            LspServer::spawn(lang, "python3", &[&script], root)
        });
        (servers, starts)
    }

    const LONG: Duration = Duration::from_secs(30);

    /// A server slows the project's builds, and only `diagnostics` reads it.
    #[test]
    fn a_write_starts_no_server_and_diagnostics_starts_one_for_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let (servers, starts) = stand_ins(&write_fake_server(dir.path()));
        for root in [&a, &b] {
            std::fs::create_dir(root).unwrap();
            // The server gets what is on disk when it starts.
            std::fs::write(root.join("x.rs"), "bad").unwrap();
            servers.did_write(&root.join("x.rs"), "old", root);
        }
        assert!(servers.diagnostics(dir.path(), LONG).is_empty());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(starts.load(Ordering::SeqCst), 0);

        let found = servers.diagnostics(&a, LONG);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].file.ends_with("a/x.rs"), "{found:?}");
        assert_eq!(servers.diagnostics(&a, LONG), found);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    /// Later writes reach the running server, an error that was fixed is not
    /// reported again, and a clean project is known to be clean at once.
    #[test]
    fn a_fixed_error_is_gone_and_a_clean_file_ends_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let (servers, _) = stand_ins(&write_fake_server(dir.path()));
        let file = dir.path().join("x.rs");
        std::fs::write(&file, "bad").unwrap();
        servers.did_write(&file, "bad", dir.path());
        assert_eq!(servers.diagnostics(dir.path(), LONG).len(), 1);
        servers.did_write(&file, "good", dir.path());
        let start = Instant::now();
        assert!(servers.diagnostics(dir.path(), LONG).is_empty());
        assert!(start.elapsed() < LONG, "{:?}", start.elapsed());
    }

    #[test]
    fn a_server_that_cannot_start_ends_the_wait_and_is_not_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&starts);
        // Runs, and ends without an answer, as a rustup stand-in for a
        // component that is not installed does.
        let servers = Servers::new(move |lang, root| {
            count.fetch_add(1, Ordering::SeqCst);
            LspServer::spawn(lang, "python3", &["-c", "exit(1)"], root)
        });
        let start = Instant::now();
        for _ in 0..2 {
            servers.did_write(&dir.path().join("x.rs"), "bad", dir.path());
            assert!(servers.diagnostics(dir.path(), LONG).is_empty());
        }
        assert!(start.elapsed() < INIT_TIMEOUT, "{:?}", start.elapsed());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_server_that_is_slow_holds_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let (go, wait) = mpsc::channel::<()>();
        let servers = Servers::new(move |_, _| {
            let _ = wait.recv_timeout(LONG);
            None
        });
        let file = dir.path().join("x.rs");
        servers.did_write(&file, "one", dir.path());
        let start = Instant::now();
        assert!(servers
            .diagnostics(dir.path(), Duration::from_millis(100))
            .is_empty());
        servers.did_write(&file, "two", dir.path());
        assert!(start.elapsed() < LONG, "{:?}", start.elapsed());
        let _ = go.send(());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    /// The real servers (ignored by default: each must be on PATH, and a first
    /// index takes seconds). Run with
    /// `cargo test -p teumi-tools --lib -- --ignored`. One that is not
    /// installed is named and passed over.
    #[test]
    #[ignore]
    fn the_real_servers_start_and_report_a_type_error() {
        let cargo = "[package]\nname = \"lsp-live\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let broken = "pub fn broken() -> u32 { \"not a number\" }\n";
        let projects = [
            ("src/lib.rs", broken, "Cargo.toml", cargo),
            ("a.py", "x: int = 'text'\n", "pyproject.toml", ""),
            (
                "a.go",
                "package a\n\nvar X int = \"text\"\n",
                "go.mod",
                "module a\n\ngo 1.21\n",
            ),
            ("a.ts", "const x: number = 'text';\n", "tsconfig.json", "{}"),
        ];
        for (name, text, project, config) in projects {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
            std::fs::write(root.join(project), config).unwrap();
            let (bin, _) = server_command(language_for(&file).unwrap()).unwrap();
            let start = Instant::now();
            did_write(&file, text, &root);
            // A first answer can be "nothing", before a server has looked at
            // the types.
            let mut found = Vec::new();
            while found.is_empty() && start.elapsed() < Duration::from_secs(20) {
                found = diagnostics(&root, Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(100));
            }
            if found.is_empty() {
                eprintln!("{bin}: did not start, passed over");
                continue;
            }
            let ours = found.iter().find(|d| d.file.ends_with(name));
            let ours = ours.unwrap_or_else(|| panic!("{bin}: {found:?}"));
            assert_eq!(ours.severity_label(), "error", "{found:?}");
            eprintln!("{bin}: {:?} after {:?}", ours.message, start.elapsed());
            // Fixed: it must not come back.
            let fixed = text.replace("\"not a number\"", "1").replace("'text'", "1");
            let fixed = fixed.replace("\"text\"", "1");
            std::fs::write(&file, &fixed).unwrap();
            did_write(&file, &fixed, &root);
            let start = Instant::now();
            let left = diagnostics(&root, Duration::from_secs(10));
            assert!(left.is_empty(), "{bin}: {left:?}");
            eprintln!("{bin}: clean after {:?}", start.elapsed());
        }
    }
}
