//! MCP servers never hold a window up: the real `teumi serve` with servers
//! that are slow, hung, broken or allow one copy only, the real client core
//! and a stand-in model server. The MCP servers are a shell script.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use teumi_mobile_core::{ConnectionState, RemoteClient};
use teumi_protocol::PageKind;

/// Less than a hung MCP server is given (60 s), so a start that waits for one
/// fails, and enough for a busy test machine.
const WAIT: Duration = Duration::from_secs(40);

/// `$1` is the kind, `$2` a path. All but `hung` answer once they run. The
/// file of `single` is made with O_EXCL (`set -C`): not every `mkdir` tells two
/// that run at once who was first.
const MCP_SERVER: &str = r#"#!/bin/sh
case "$1" in
  slow) until [ -e "$2" ]; do sleep 0.1; done ;;
  hung) cat > /dev/null ;;
  single) (set -C; : > "$2") 2> /dev/null || cat > /dev/null ;;
  broken) exit 1 ;;
esac
while read -r line; do
  id=${line#*\"id\":}
  id=${id%%[,\}]*}
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2024-11-05","capabilities":{}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"ping","description":"Answers.","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*) result='{"content":[{"type":"text","text":"pong of '$1'"}]}' ;;
    *) continue ;;
  esac
  echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
done
"#;

/// A home, folders to work in, and a model server that keeps every request.
struct Rig {
    dir: tempfile::TempDir,
    models: String,
    asked: Arc<Mutex<Vec<Value>>>,
}

impl Rig {
    fn new(kinds: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mcp.sh");
        std::fs::write(&script, MCP_SERVER).unwrap();
        let mut config = String::from("[pair]\nenabled = false\n");
        for kind in kinds {
            config.push_str(&format!(
                "[mcp.servers.{kind}]\ncommand = \"sh\"\nargs = [\"{}\", \"{kind}\", \"{}\"]\n",
                script.display(),
                dir.path().join(kind).display(),
            ));
        }
        let place = dir.path().join("home/.config/teumi");
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(place.join("config.toml"), config).unwrap();
        let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let models = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::clone(&asked);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let _ = answer_one(stream, &log);
                });
            }
        });
        Self { dir, models, asked }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Starts the server of window `n`, as the app does, in folder `folder`.
    fn window(&self, n: usize, folder: &str) -> Window {
        self.window_with(n, folder, &[])
    }

    fn window_with(&self, n: usize, folder: &str, flags: &[&str]) -> Window {
        let folder = self.path(folder);
        std::fs::create_dir_all(&folder).unwrap();
        // A name no longer than needed: a Mac takes 103 bytes with the folder.
        let socket = self.path(&format!("{n}.s"));
        let log = self.path(&format!("{n}.log"));
        let child = self
            .teumi()
            .current_dir(folder)
            .args(["serve", "--for-app", "--listen", "disabled", "--socket"])
            .arg(&socket)
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Window { child, socket, log }
    }

    fn teumi(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        // Nothing of the machine's own: no real key can be read or used.
        command.env_clear();
        for name in ["PATH", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .current_dir(self.dir.path())
            .env("HOME", self.path("home"))
            .env("ZAI_API_KEY", "made-up")
            .env("ZAI_BASE_URL", &self.models);
        command
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }
}

struct Window {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
}

impl Drop for Window {
    fn drop(&mut self) {
        // As the app ends it: its MCP servers go with it.
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        let _ = self.child.wait();
    }
}

impl Window {
    fn until<T>(&self, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(found) = look() {
                return found;
            }
            let log = || std::fs::read_to_string(&self.log).unwrap_or_default();
            assert!(Instant::now() < end, "no {what}: {}", log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A client on a new session.
    fn connect(&self) -> RemoteClient {
        self.until("server", || UnixStream::connect(&self.socket).ok());
        let client =
            RemoteClient::connect(&format!("unix:{}", self.socket.display()), None).unwrap();
        self.until("connection", || {
            (client.state().connection == ConnectionState::Connected).then_some(())
        });
        client.new_session(None).unwrap();
        let id = self.until("session", || client.state().session_id);
        client.attach(id, 0).unwrap();
        client
    }

    /// Sends `task` and waits for `answer`.
    fn ask(&self, client: &RemoteClient, task: &str, answer: &str) {
        client.send_message(task).unwrap();
        self.until(answer, || {
            let now = client.state();
            (!now.running && format!("{now:?}").contains(answer)).then_some(())
        });
    }

    /// The `/mcp` page once it has `text`.
    fn mcp_page(&self, client: &RemoteClient, text: &str) -> String {
        self.until(text, || {
            client.request_page(None, PageKind::Mcp).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let rows = client.state().diff?.rows.clone();
            let lines: Vec<String> = rows.into_iter().map(|row| row.text).collect();
            let page = lines.join("\n");
            page.contains(text).then_some(page)
        })
    }
}

/// Plays the model: with `PING` in the task it looks the tool of `slow` up,
/// calls it and repeats the answer; anything else gets `hello back`.
fn reply(body: &Value) -> Value {
    let all = body["messages"].to_string();
    let call = |name: &str, args: Value| {
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": format!("call-{name}"), "type": "function",
            "function": {"name": name, "arguments": args.to_string()},
        }]})
    };
    let message = if all.contains("pong of slow") {
        json!({"role": "assistant", "content": "the tool said pong"})
    } else if all.contains("mcp__slow__ping (on-demand)") {
        call("mcp__slow__ping", json!({}))
    } else if all.contains("PING") {
        call("tool_search", json!({"query": "slow"}))
    } else {
        json!({"role": "assistant", "content": "hello back"})
    };
    let calls = message["tool_calls"].is_array();
    json!({
        "id": "x",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": message,
            "finish_reason": if calls { "tool_calls" } else { "stop" }}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11},
    })
}

fn answer_one(mut stream: TcpStream, log: &Mutex<Vec<Value>>) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let body = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
        // Whole once it parses.
        let head = raw.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(body) = head.and_then(|at| serde_json::from_slice(&raw[at + 4..]).ok()) {
            break body;
        }
    };
    let reply = reply(&body).to_string();
    log.lock().unwrap().push(body);
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

fn open(gate: &Path) {
    std::fs::write(gate, "").unwrap();
}

#[test]
fn five_windows_work_while_their_mcp_servers_are_slow_hung_broken_or_taken() {
    let rig = Rig::new(&["broken", "hung", "quick", "single", "slow"]);
    let folders = ["a", "a", "a", "b", "c"];
    let windows: Vec<Window> = (0..)
        .zip(folders)
        .map(|(n, folder)| rig.window(n, folder))
        .collect();
    let clients: Vec<RemoteClient> = windows.iter().map(Window::connect).collect();
    for (window, client) in windows.iter().zip(&clients) {
        window.ask(client, "say hello", "hello back");
    }
    // The state of each server is there to see.
    for (window, client) in windows.iter().zip(&clients) {
        window.mcp_page(client, "quick   ready, 1 tool");
        let page = window.mcp_page(client, "broken  not running: ");
        assert!(page.contains("hung    starting"), "{page}");
        assert!(page.contains("slow    starting"), "{page}");
    }
    // One window has the server that runs once; the others go on without.
    windows[0].until("window with the single server", || {
        let pages = windows.iter().zip(&clients);
        let pages = pages.map(|(window, client)| window.mcp_page(client, "single  "));
        let have = pages.filter(|page| page.contains("single  ready")).count();
        assert!(have < 2, "{have} windows have it");
        (have == 1).then_some(())
    });
    // The slow one joins every window once it is done.
    open(&rig.path("slow"));
    for (window, client) in windows.iter().zip(&clients) {
        window.mcp_page(client, "slow    ready, 1 tool");
    }
}

#[test]
fn a_task_sent_before_a_server_is_ready_gets_its_tools_while_it_runs() {
    let rig = Rig::new(&["hung", "slow"]);
    let window = rig.window(0, "a");
    let client = window.connect();
    client.send_message("PING").unwrap();
    window.until("request", || (!rig.asked().is_empty()).then_some(()));
    open(&rig.path("slow"));
    window.until("answer", || {
        let now = client.state();
        let said = format!("{now:?}").contains("the tool said pong");
        (said && !now.running).then_some(())
    });
    let has_tool = |body: &Value| body["tools"].to_string().contains("mcp__slow__ping");
    let asked = rig.asked();
    assert!(!has_tool(&asked[0]), "{}", asked[0]);
    let first = asked[0]["messages"].to_string();
    assert!(first.contains("still starting: hung, slow"), "{first}");
    assert!(has_tool(&asked[1]), "{}", asked[1]);
    // What was told on the way stays where it was said, and what holds now
    // comes after it.
    let last = asked.last().unwrap()["messages"].to_string();
    let before = last.find("still starting: hung, slow. ").expect(&last);
    let now = last.rfind("still starting: hung. ").expect(&last);
    assert!(before < now, "{last}");
}

/// `--no-mcp`: nothing of the user's starts, in a one-shot run and in the app,
/// also not when the servers are started afresh, and the model hears of none.
#[test]
fn no_mcp_starts_no_server_at_all() {
    let rig = Rig::new(&["single"]);
    let one_shot = |flags: &[&str]| {
        let run = rig.teumi().args(flags).arg("say hello").output().unwrap();
        let said = String::from_utf8_lossy(&run.stdout).into_owned();
        assert!(said.contains("hello back"), "{run:?}");
    };
    one_shot(&["--no-mcp"]);
    let window = rig.window_with(0, "a", &["--no-mcp"]);
    let client = window.connect();
    window.ask(&client, "say hello", "hello back");
    client.reload().unwrap();
    client.send_message("again").unwrap();
    window.until("third request", || (rig.asked().len() > 2).then_some(()));
    let asked = rig.asked();
    let told = format!("{asked:?}");
    assert!(
        !told.contains("## MCP servers") && !told.contains("mcp__single"),
        "{told}"
    );
    assert!(!rig.path("single").exists(), "the server was started");
    // The same config without the flag does start it.
    one_shot(&[]);
    assert!(rig.path("single").exists());
}

/// An editor gives up on an agent that does not answer its first message.
#[test]
fn an_editor_gets_its_answer_while_a_server_hangs() {
    let rig = Rig::new(&["hung"]);
    let mut acp = Command::new(env!("CARGO_BIN_EXE_teumi"));
    acp.env_clear().env("HOME", rig.path("home"));
    if let Some(path) = std::env::var_os("PATH") {
        acp.env("PATH", path);
    }
    let mut acp = acp
        .current_dir(rig.dir.path())
        .env("ZAI_API_KEY", "made-up")
        .env("ZAI_BASE_URL", &rig.models)
        .arg("acp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1}});
    writeln!(acp.stdin.as_mut().unwrap(), "{ask}").unwrap();
    let (said, heard) = std::sync::mpsc::channel();
    let mut out = std::io::BufReader::new(acp.stdout.take().unwrap());
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufRead::read_line(&mut out, &mut line);
        let _ = said.send(line);
    });
    let line = heard.recv_timeout(WAIT);
    let _ = acp.kill();
    let _ = acp.wait();
    let line = line.expect("an answer before the server gives up");
    assert!(line.contains("protocolVersion"), "{line}");
}

/// The first start of all: nothing in the home folder, no key, no server.
#[test]
fn an_empty_home_is_enough_to_start() {
    let rig = Rig::new(&[]);
    std::fs::remove_dir_all(rig.path("home")).unwrap();
    std::fs::create_dir_all(rig.path("home")).unwrap();
    let window = rig.window(0, "a");
    let client = window.connect();
    let page = window.mcp_page(&client, "No MCP servers are set up");
    assert!(page.contains("/browser on"), "{page}");
}
