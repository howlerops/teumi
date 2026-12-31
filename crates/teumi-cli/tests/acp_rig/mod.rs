//! The real `teumi acp`, driven over its pipes, with a stand-in model that says
//! what each test wrote down, and a client that answers as the test wants.

#![allow(dead_code)] // Each test file uses a part of it.

#[cfg(unix)]
pub mod app;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

pub const WAIT: Duration = Duration::from_secs(40);
pub const MARKER: &str = "com.howlerops.teumi/instructionWrite";

/// What a person, or a client on its own, does about a question.
#[derive(Clone, Copy, PartialEq)]
pub enum Say {
    Yes,
    No,
    /// `{"outcome": "cancelled"}`
    Dismiss,
    Nothing,
    /// `session/cancel`, then the answer that the protocol asks for.
    Stop,
}
pub use Say::*;

pub struct Rig {
    /// The home of the user and the projects.
    pub dir: Arc<tempfile::TempDir>,
    /// The folder of the one it works in.
    project: String,
    pub models: String,
    pub turns: Arc<Mutex<VecDeque<Value>>>,
    pub asked: Arc<Mutex<Vec<Value>>>,
}

/// A turn of the model: calls of tools.
pub fn calls(calls: &[(&str, Value)]) -> Value {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let calls = calls.iter().map(|(name, args)| {
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        json!({"id": format!("c{n}"), "type": "function",
            "function": {"name": name, "arguments": args.to_string()}})
    });
    json!({"role": "assistant", "content": null, "tool_calls": calls.collect::<Vec<_>>()})
}

/// A turn whose connection breaks after `half` of its text.
pub fn breaks_off(half: &str) -> Value {
    json!({"breaks_off": half})
}

fn break_off(stream: &mut impl Write, half: &str) -> std::io::Result<()> {
    let delta = json!({"choices": [{"index": 0, "delta": {"content": half}}]});
    let event = format!("data: {delta}\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
         transfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{event}\r\n",
        event.len()
    )
}

/// What the model says when it is asked to sum a conversation up.
pub const SUMMARY: &str = "TASK: the work so far. DECISIONS: none. EDITS: none. OPEN ITEMS: none.";

/// Whether a request is for a summary, after the conversation or of its text.
pub fn asks_for_summary(request: &Value) -> bool {
    let messages = request["messages"].as_array();
    let ends = messages.and_then(|m| Some([m.first()?, m.last()?]));
    let parts = |m: &Value| {
        m["content"]
            .to_string()
            .contains("OPEN ITEMS: unfinished work")
    };
    ends.is_some_and(|[system, last]| parts(last) || (system["role"] == "system" && parts(system)))
}

pub fn write(path: &str, content: &str) -> (&'static str, Value) {
    let args = json!({"path": path, "content": content, "overwrite": true});
    ("write", args)
}

impl Rig {
    /// The model takes these turns, then says "done" for good.
    pub fn new(turns: &[Value]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home/.config/teumi")).unwrap();
        let config = "[pair]\nenabled = false\n";
        std::fs::write(dir.path().join("home/.config/teumi/config.toml"), config).unwrap();
        Self::within(Arc::new(dir), "project", turns)
    }

    /// One more window of the same user, with a model of its own.
    pub fn beside(&self, project: &str) -> Self {
        Self::within(Arc::clone(&self.dir), project, &[])
    }

    fn within(dir: Arc<tempfile::TempDir>, project: &str, turns: &[Value]) -> Self {
        std::fs::create_dir_all(dir.path().join(project).join(".git")).unwrap();
        let turns = Arc::new(Mutex::new(turns.iter().cloned().collect::<VecDeque<_>>()));
        let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let models = format!("http://{}", listener.local_addr().unwrap());
        let (left, log) = (Arc::clone(&turns), Arc::clone(&asked));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let sums_up = asks_for_summary(&body);
                log.lock().unwrap().push(body);
                let turn = match sums_up {
                    true => Some(json!({"role": "assistant", "content": SUMMARY})),
                    false => left.lock().unwrap().pop_front(),
                };
                let turn = turn.unwrap_or(json!({"role": "assistant", "content": "done"}));
                if let Some(half) = turn["breaks_off"].as_str() {
                    let _ = break_off(&mut stream, half);
                    continue;
                }
                let stop = match turn["tool_calls"].is_array() {
                    true => "tool_calls",
                    false => "stop",
                };
                let reply = json!({
                    "id": "x", "object": "chat.completion",
                    "choices": [{"index": 0, "message": turn, "finish_reason": stop}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11},
                })
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        Self {
            dir,
            project: project.into(),
            models,
            turns,
            asked,
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        // As the program resolves it.
        let root = self.dir.path().canonicalize().unwrap();
        root.join(&self.project).join(name)
    }

    pub fn put(&self, name: &str, text: &str) {
        std::fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
        std::fs::write(self.path(name), text).unwrap();
    }

    pub fn holds(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    /// The results of tools in the last request to the model, as one text.
    pub fn told_model(&self) -> String {
        let asked = self.asked.lock().unwrap();
        let messages = asked
            .iter()
            .rev()
            .take(1)
            .flat_map(|body| body["messages"].as_array());
        let results = messages.flatten().filter(|m| m["role"] == "tool");
        results.map(|m| format!("{}\n", m["content"])).collect()
    }

    /// `teumi acp`, with a client that shows such questions to a person.
    pub fn client(&self, args: &[&str]) -> Client {
        self.start(args, json!({"_meta": {MARKER: true}}), None)
    }

    pub fn start(&self, args: &[&str], capabilities: Value, timeout: Option<&str>) -> Client {
        let mut command = self.command(args);
        if let Some(seconds) = timeout {
            command.env("TEUMI_APPROVAL_TIMEOUT_SECS", seconds);
        }
        self.connect(command, capabilities)
    }

    /// `teumi acp`, not started yet.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = self.program();
        command
            .arg("acp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        command
    }

    /// Teumi in this rig's surroundings, without a word of what it is to do.
    pub fn program(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        // Nothing of the machine's own: no real key can be read or used.
        command.env_clear();
        for name in ["PATH", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .current_dir(self.path(""))
            .env("HOME", self.dir.path().join("home"))
            .env("ZAI_API_KEY", "made-up")
            .env("ZAI_BASE_URL", &self.models)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// What a one-off job prints on stdout. `acp` is a command of this rig,
    /// whose surroundings it gets.
    pub fn job(&self, acp: &Command, args: &[&str]) -> String {
        let mut command = Command::new(acp.get_program());
        command.env_clear().current_dir(self.path(""));
        command.envs(acp.get_envs().filter_map(|(k, v)| Some((k, v?))));
        let out = command.args(args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn connect(&self, mut command: Command, capabilities: Value) -> Client {
        let mut child = command.spawn().unwrap();
        let (tell, lines) = std::sync::mpsc::channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if tell.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take().unwrap();
        let mut client = Client {
            child,
            stdin,
            lines,
            session: String::new(),
            next_id: 0,
            others: Vec::new(),
        };
        let hello = json!({"protocolVersion": 1, "clientCapabilities": capabilities});
        let answer = client.request("initialize", hello);
        let told = &answer["result"]["agentCapabilities"]["_meta"][MARKER];
        assert_eq!(told, true, "{answer}");
        let new = json!({"cwd": self.path(""), "mcpServers": []});
        let answer = client.request("session/new", new);
        client.session = answer["result"]["sessionId"].as_str().unwrap().into();
        client
    }
}

pub struct Client {
    pub child: Child,
    pub stdin: ChildStdin,
    pub lines: Receiver<Value>,
    pub session: String,
    pub next_id: u64,
    /// All that came while the last request ran, other than questions.
    pub others: Vec<Value>,
}

/// The text of the agent in these messages, as it came.
pub fn said(messages: &[Value]) -> String {
    let updates = messages.iter().map(|m| &m["params"]["update"]);
    let texts = updates.filter(|u| u["sessionUpdate"] == "agent_message_chunk");
    texts
        .filter_map(|u| u["content"]["text"].as_str())
        .collect()
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    pub fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    pub fn next(&mut self) -> Value {
        self.lines.recv_timeout(WAIT).expect("nothing more came")
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.next();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    pub fn answer(&mut self, question: &Value, outcome: Value) {
        let result = json!({"outcome": outcome});
        self.send(json!({"jsonrpc": "2.0", "id": question["id"], "result": result}));
    }

    /// Sends a task and answers its questions in order, then yes to any other;
    /// the questions and how it stopped.
    pub fn prompt(&mut self, text: &str, says: &[Say]) -> (Vec<Value>, Value) {
        self.next_id += 1;
        let id = self.next_id;
        let session = self.session.clone();
        let prompt = json!([{"type": "text", "text": text}]);
        let params = json!({"sessionId": session, "prompt": prompt});
        self.send(
            json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": params}),
        );
        self.others.clear();
        let mut asked: Vec<Value> = Vec::new();
        loop {
            let message = self.next();
            if message["method"] == "session/request_permission" {
                let say = says.get(asked.len()).copied().unwrap_or(Yes);
                let choose = |option: &str| json!({"outcome": "selected", "optionId": option});
                match say {
                    Yes => self.answer(&message, choose("allow")),
                    No => self.answer(&message, choose("deny")),
                    Dismiss => self.answer(&message, json!({"outcome": "cancelled"})),
                    Nothing => {}
                    Stop => {
                        let params = json!({"sessionId": session});
                        self.send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                            "params": params}));
                        self.answer(&message, json!({"outcome": "cancelled"}));
                    }
                }
                asked.push(message);
            } else if message["id"] == id && message.get("method").is_none() {
                return (asked, message["result"]["stopReason"].clone());
            } else {
                self.others.push(message);
            }
        }
    }
}

pub fn marker(question: &Value) -> &Value {
    &question["params"]["_meta"][MARKER]
}
