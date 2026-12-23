//! What `/sync` brings over from other coding agents works in Teumi alone:
//! the real `teumi serve`, the real client core and a stand-in model. The home
//! folder has the files of Claude Code, Codex and oh my pi. Their programs are
//! either not there at all or fakes that write down each start of theirs, and
//! none may ever be started.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use teumi_mobile_core::{ConnectionState, RemoteClient};

const WAIT: Duration = Duration::from_secs(40);

/// An MCP server with one tool; `$1` is its name.
const MCP_SERVER: &str = r#"#!/bin/sh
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

const AGENTS: [&str; 6] = ["claude", "codex", "omp", "opencode", "pi", "gemini"];

struct Rig {
    dir: tempfile::TempDir,
    models: String,
    asked: Arc<Mutex<Vec<Value>>>,
}

/// Answers every request with what `answer` makes of its body.
fn serve(answer: impl Fn(Option<Value>) -> (u16, String) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || {
                let body = body_of(&mut stream);
                let (status, text) = answer(body);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
            });
        }
    });
    address
}

/// The JSON body of a request, or nothing for one without.
fn body_of(stream: &mut TcpStream) -> Option<Value> {
    let (mut raw, mut chunk) = (Vec::new(), [0u8; 16 * 1024]);
    loop {
        let n = stream.read(&mut chunk).ok()?;
        raw.extend_from_slice(&chunk[..n]);
        let head = raw.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(at) = head {
            if let Ok(body) = serde_json::from_slice(&raw[at + 4..]) {
                return Some(body);
            }
            if raw.starts_with(b"GET") {
                return None;
            }
        }
        if n == 0 {
            return None;
        }
    }
}

/// Plays the model. A task of `tool {arguments} ;; tool {arguments}` is one
/// call after the other, and the answer is `done: ` and the last result.
fn reply(body: &Value) -> Value {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let is = |message: &Value, role: &str| message["role"] == role;
    let task = messages.iter().rposition(|m| is(m, "user")).unwrap_or(0);
    let text = messages[task]["content"].as_str().unwrap_or_default();
    let calls: Vec<&str> = match text.contains(" {") {
        true => text.trim().split(" ;; ").collect(),
        false => Vec::new(),
    };
    let results: Vec<&Value> = messages[task..].iter().filter(|m| is(m, "tool")).collect();
    let message = match calls.get(results.len()) {
        Some(call) => {
            let (name, arguments) = call.split_once(' ').unwrap();
            json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": format!("call-{task}-{}", results.len()), "type": "function",
                "function": {"name": name, "arguments": arguments},
            }]})
        }
        None => {
            let last = results.last().map(|m| m["content"].to_string());
            let last = last.unwrap_or_default();
            json!({"role": "assistant", "content": format!("done: {last}")})
        }
    };
    let reason = match message["tool_calls"].is_array() {
        true => "tool_calls",
        false => "stop",
    };
    json!({
        "id": "x",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": message, "finish_reason": reason}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11},
    })
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = Arc::clone(&asked);
        let models = serve(move |body| {
            let body = body.unwrap_or_default();
            let answer = reply(&body).to_string();
            log.lock().unwrap().push(body);
            (200, answer)
        });
        let rig = Self { dir, models, asked };
        rig.write("mcp.sh", MCP_SERVER);
        rig.write(
            "home/.config/teumi/config.toml",
            "[pair]\nenabled = false\n",
        );
        // Wants a sign-in, whatever it is asked.
        let closed = format!("{}/v1/mcp", serve(|_| (401, "{}".into())));
        let program =
            |name: &str| json!({"command": "sh", "args": [rig.path("mcp.sh"), name.to_string()]});
        let servers = |servers: Value| json!({ "mcpServers": servers }).to_string();
        rig.write(
            "home/.claude.json",
            &servers(json!({
                "tracker": program("tracker"),
                "atlassian": {"type": "http", "url": closed},
            })),
        );
        rig.write(
            "home/.omp/agent/mcp.json",
            &servers(json!({
                "wiki": program("wiki"),
                "jira": {"type": "http", "url": closed},
            })),
        );
        rig.write(
            "home/.codex/skills/ship/SKILL.md",
            "---\nname: ship\ndescription: Ships it.\n---\nTrack it with TodoWrite. Call \
             mcp__plugin_dev_tracker__ping. Then run `codex exec \"review it\"`.\n",
        );
        rig.write(
            "home/.claude/agents/planner.md",
            "---\nname: planner\ndescription: Plans it.\ntools: Read, mcp__tracker\n---\nPlan it.\n",
        );
        rig
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Fakes of the other agents' programs.
    fn install_agents(&self) {
        for name in AGENTS {
            let file = format!("bin/{name}");
            let called = self.path("called");
            let text = format!(
                "#!/bin/sh\necho \"{name} $*\" >> '{}'\necho '{name} did it'\n",
                called.display()
            );
            self.write(&file, &text);
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(self.path(&file), mode).unwrap();
        }
    }

    /// What was started of them.
    fn called(&self) -> String {
        std::fs::read_to_string(self.path("called")).unwrap_or_default()
    }

    fn window(&self, n: usize) -> Window {
        let folder = self.path("work");
        std::fs::create_dir_all(&folder).unwrap();
        // A name no longer than needed: a Mac takes 103 bytes with the folder.
        let socket = self.path(&format!("{n}.s"));
        let log = self.path(&format!("{n}.log"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        command.env_clear();
        if let Some(value) = std::env::var_os("TMPDIR") {
            command.env("TMPDIR", value);
        }
        let child = command
            .current_dir(folder)
            // The system's own programs, and no agent of this machine.
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("ZAI_API_KEY", "made-up")
            .env("ZAI_BASE_URL", &self.models)
            .args(["serve", "--for-app", "--listen", "disabled", "--socket"])
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Window { child, socket, log }
    }
}

struct Window {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
}

impl Drop for Window {
    fn drop(&mut self) {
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

    /// Sends `task`, waits for the end of the turn and gives the answer.
    fn ask(&self, rig: &Rig, client: &RemoteClient, task: &str) -> String {
        let before = rig.asked.lock().unwrap().len();
        client.send_message(task).unwrap();
        let answer = self.until(task, || {
            let asked = rig.asked.lock().unwrap();
            let new = asked.get(before..)?.iter().rev();
            let its = |body: &&Value| {
                let messages = body["messages"].as_array().cloned().unwrap_or_default();
                let last = messages.iter().rfind(|m| m["role"] == "user").cloned();
                last.is_some_and(|m| m["content"] == task)
            };
            let answer = reply(new.clone().find(its)?);
            let text = answer["choices"][0]["message"]["content"].as_str();
            text.map(str::to_string)
        });
        self.until("the end of the turn", || {
            (!client.state().running).then_some(())
        });
        answer
    }

    /// Brings all that is new in, as `/sync` does, and gives what it says.
    fn bring_in_all(&self, client: &RemoteClient) -> String {
        client.request_sync().unwrap();
        self.until("the /sync rows", || {
            (client.state().sync.first()?.id == "all").then_some(())
        });
        client.sync_set(vec!["all".into()], true).unwrap();
        self.until("the answer of /sync", || {
            let said = client.state().sync_note;
            said.starts_with("Brought in").then_some(said)
        })
    }
}

fn works_alone(agents_installed: bool) {
    let rig = Rig::new();
    if agents_installed {
        rig.install_agents();
    }
    let window = rig.window(0);
    let client = window.connect();
    let said = window.bring_in_all(&client);
    assert!(
        said.contains("atlassian needs a sign-in: /mcp login atlassian"),
        "{said}"
    );
    // One server with two names wants one sign-in, which the list offers.
    assert!(!said.contains("login jira"), "{said}");
    let rows = client.state().sync;
    let sign_ins: Vec<_> = rows.iter().filter(|r| r.id.starts_with("login:")).collect();
    assert_eq!(sign_ins.len(), 1, "{rows:#?}");
    assert!(
        sign_ins[0].text.starts_with("Sign in to atlassian"),
        "{rows:#?}"
    );
    let row = |name: &str| {
        let has = |row: &&teumi_mobile_core::view::SyncRowView| row.text.contains(name);
        rows.iter().find(has).unwrap().text.clone()
    };
    assert!(row("MCP server atlassian").contains("needs your sign-in"));
    assert!(row("MCP server jira").contains("the same server as atlassian"));

    // The servers of both agents work in the session that is open.
    for name in ["tracker", "wiki"] {
        let task = format!("tool_search {{\"query\":\"{name}\"}} ;; mcp__{name}__ping {{}}");
        let answer = window.ask(&rig, &client, &task);
        assert!(answer.contains(&format!("pong of {name}")), "{answer}");
    }

    // One that waits for a sign-in says so by either name, and the model gets
    // no other agent to do it.
    for name in ["atlassian", "jira"] {
        let task = format!("tool_search {{\"query\":\"{name}\"}}");
        let answer = window.ask(&rig, &client, &task);
        assert!(answer.contains("/mcp login atlassian"), "{name}: {answer}");
        let answer = window.ask(&rig, &client, &format!("mcp__{name}__find {{\"q\":\"x\"}}"));
        assert!(answer.contains("/mcp login atlassian"), "{name}: {answer}");
    }
    for command in ["claude -p 'find it in Jira'", "codex exec 'review it'"] {
        let task = format!("bash {}", json!({ "command": command }));
        let answer = window.ask(&rig, &client, &task);
        assert!(answer.contains("refused"), "{answer}");
        assert!(answer.contains("/mcp login atlassian"), "{answer}");
    }

    // The skill and the agent name their tools as they are called here.
    let answer = window.ask(&rig, &client, "skill {\"name\":\"ship\"}");
    for part in [
        "`TodoWrite` is `plan`",
        "`mcp__plugin_dev_tracker__ping` is `mcp__tracker__ping`",
        "another coding agent",
    ] {
        assert!(answer.contains(part), "no {part:?} in {answer}");
    }
    let before = rig.asked.lock().unwrap().len();
    window.ask(
        &rig,
        &client,
        "delegate {\"agent\":\"planner\",\"task\":\"Plan the release\",\"description\":\"plan\"}",
    );
    {
        let asked = rig.asked.lock().unwrap();
        let tools = |body: &Value| -> Vec<String> {
            let tools = body["tools"].as_array().cloned().unwrap_or_default();
            let name = |tool: &Value| tool["function"]["name"].as_str().unwrap().to_string();
            tools.iter().map(name).collect()
        };
        let planner = asked[before..]
            .iter()
            .map(tools)
            .find(|t| !t.contains(&"bash".into()));
        let planner = planner.expect("a request of the planner");
        assert_eq!(planner, ["mcp__tracker__ping", "read", "tool_search"]);
    }

    // The next window starts with them and says once what is missing.
    drop(client);
    drop(window);
    let window = rig.window(1);
    let client = window.connect();
    let note = window.until("the word on the sign-in", || {
        let note = client.state().last_note?;
        note.contains("/mcp login").then_some(note)
    });
    assert_eq!(note, "atlassian needs a sign-in: /mcp login atlassian");
    let answer = window.ask(&rig, &client, "mcp__tracker__ping {}");
    assert!(answer.contains("pong of tracker"), "{answer}");
    let prompt = rig.asked.lock().unwrap().last().unwrap()["messages"][0].to_string();
    assert!(
        prompt.contains("tracker (1), wiki (1)") || prompt.contains("wiki (1), tracker (1)"),
        "{prompt}"
    );

    assert_eq!(rig.called(), "", "another agent was started");
}

#[test]
fn what_was_brought_in_works_with_no_other_agent_installed() {
    works_alone(false);
}

#[test]
fn an_agent_that_is_installed_is_never_started() {
    works_alone(true);
}

/// The user can still have it: they say so.
#[test]
fn the_user_can_ask_for_another_agent_by_name() {
    let rig = Rig::new();
    rig.install_agents();
    let window = rig.window(0);
    let client = window.connect();
    let run = "bash {\"command\":\"codex exec 'review it'\"}";
    let answer = window.ask(&rig, &client, run);
    // The task itself is no word of the user's but a command it was given.
    assert!(answer.contains("refused"), "{answer}");
    assert_eq!(rig.called(), "");
    window.ask(&rig, &client, "ask codex to review this");
    let answer = window.ask(&rig, &client, run);
    assert!(answer.contains("codex did it"), "{answer}");
    assert_eq!(rig.called(), "codex exec review it\n");
}
