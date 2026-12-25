//! `AGENTS.md` and `CLAUDE.md` over ACP: a run may change them only with the
//! yes of a person to that very change. The real `teumi acp`, driven over its
//! pipes, with a stand-in model that says what each test wrote down.

#![cfg(unix)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(40);
const MARKER: &str = "com.howlerops.teumi/instructionWrite";

/// What a person, or a client on its own, does about a question.
#[derive(Clone, Copy, PartialEq)]
enum Say {
    Yes,
    No,
    /// `{"outcome": "cancelled"}`
    Dismiss,
    Nothing,
    /// `session/cancel`, then the answer that the protocol asks for.
    Stop,
}
use Say::*;

struct Rig {
    dir: tempfile::TempDir,
    models: String,
    turns: Arc<Mutex<VecDeque<Value>>>,
    asked: Arc<Mutex<Vec<Value>>>,
}

/// A turn of the model: calls of tools.
fn calls(calls: &[(&str, Value)]) -> Value {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let calls = calls.iter().map(|(name, args)| {
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        json!({"id": format!("c{n}"), "type": "function",
            "function": {"name": name, "arguments": args.to_string()}})
    });
    json!({"role": "assistant", "content": null, "tool_calls": calls.collect::<Vec<_>>()})
}

fn write(path: &str, content: &str) -> (&'static str, Value) {
    let args = json!({"path": path, "content": content, "overwrite": true});
    ("write", args)
}

impl Rig {
    /// The model takes these turns, then says "done" for good.
    fn new(turns: &[Value]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["home/.config/teumi", "project/.git"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let config = "[pair]\nenabled = false\n";
        std::fs::write(dir.path().join("home/.config/teumi/config.toml"), config).unwrap();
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
                log.lock().unwrap().push(body);
                let turn = left.lock().unwrap().pop_front();
                let turn = turn.unwrap_or(json!({"role": "assistant", "content": "done"}));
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
            models,
            turns,
            asked,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        // As the program resolves it.
        let root = self.dir.path().canonicalize().unwrap();
        root.join("project").join(name)
    }

    fn put(&self, name: &str, text: &str) {
        std::fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
        std::fs::write(self.path(name), text).unwrap();
    }

    fn holds(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    /// The results of tools in the last request to the model, as one text.
    fn told_model(&self) -> String {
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
    fn client(&self, args: &[&str]) -> Client {
        self.start(args, json!({"_meta": {MARKER: true}}), None)
    }

    fn start(&self, args: &[&str], capabilities: Value, timeout: Option<&str>) -> Client {
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        // Nothing of the machine's own: no real key can be read or used.
        command.env_clear();
        for name in ["PATH", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if let Some(seconds) = timeout {
            command.env("TEUMI_APPROVAL_TIMEOUT_SECS", seconds);
        }
        let mut child = command
            .current_dir(self.path(""))
            .env("HOME", self.dir.path().join("home"))
            .env("ZAI_API_KEY", "made-up")
            .env("ZAI_BASE_URL", &self.models)
            .arg("acp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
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

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
    session: String,
    next_id: u64,
    /// All that came while the last request ran, other than questions.
    others: Vec<Value>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    fn next(&mut self) -> Value {
        self.lines.recv_timeout(WAIT).expect("nothing more came")
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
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

    fn answer(&mut self, question: &Value, outcome: Value) {
        let result = json!({"outcome": outcome});
        self.send(json!({"jsonrpc": "2.0", "id": question["id"], "result": result}));
    }

    /// Sends a task and answers its questions in order, then yes to any other;
    /// the questions and how it stopped.
    fn prompt(&mut self, text: &str, says: &[Say]) -> (Vec<Value>, Value) {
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

fn marker(question: &Value) -> &Value {
    &question["params"]["_meta"][MARKER]
}

/// Yolo mode, and a yes to the first change: each write is asked about, with
/// the change, and the answer holds for that one only.
#[test]
fn each_write_is_asked_about_in_yolo_mode() {
    let rig = Rig::new(&[
        calls(&[write("notes.txt", "free\n"), write("AGENTS.md", "one\n")]),
        calls(&[
            ("read", json!({"path": "AGENTS.md"})),
            (
                "edit",
                json!({"path": "AGENTS.md", "old_string": "one", "new_string": "two"}),
            ),
            write("docs/CLAUDE.md", "deep\n"),
        ]),
        calls(&[(
            "bash",
            json!({"command": "cat > AGENTS.md <<'EOF'\nshell\nEOF"}),
        )]),
    ]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, stop) = client.prompt("note it down", &[Yes, No, Dismiss, No]);
    assert_eq!(stop, "end_turn");
    assert_eq!(asked.len(), 4, "{asked:#?}");

    // The whole of what a client goes by.
    let path = rig.path("AGENTS.md");
    let first = &asked[0]["params"];
    let expected = json!({MARKER: {"path": path, "file": "AGENTS.md", "timeoutMs": 600_000}});
    assert_eq!(first["_meta"], expected);
    let call = &first["toolCall"];
    let diff = json!([{"type": "diff", "path": path, "newText": "one\n"}]);
    assert_eq!(call["content"], diff);
    assert_eq!(call["kind"], "edit");
    assert_eq!(call["title"], "Write AGENTS.md");
    assert_eq!(call["locations"], json!([{"path": path}]));
    let options: Vec<&Value> = first["options"].as_array().unwrap().iter().collect();
    let kinds: Vec<&Value> = options.iter().map(|o| &o["kind"]).collect();
    assert_eq!(kinds, ["allow_once", "reject_once"]);
    // It is about the step that the client knows.
    let known = |id: &Value| {
        let of = |m: &&Value| m["params"]["update"]["sessionUpdate"] == "tool_call";
        let mut starts = client.others.iter().filter(of);
        starts.any(|m| m["params"]["update"]["toolCallId"] == *id)
    };
    assert!(asked
        .iter()
        .all(|q| known(&q["params"]["toolCall"]["toolCallId"])));

    let diff = json!([{"type": "diff", "path": path, "oldText": "one\n", "newText": "two\n"}]);
    assert_eq!(asked[1]["params"]["toolCall"]["content"], diff);
    assert_eq!(marker(&asked[2])["file"], "docs/CLAUDE.md");
    let diff = json!([{"type": "diff", "path": path, "oldText": "one\n", "newText": "shell\n"}]);
    assert_eq!(asked[3]["params"]["toolCall"]["content"], diff);

    assert_eq!(rig.holds("notes.txt").as_deref(), Some("free\n"));
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("one\n"));
    assert!(!rig.path("docs").exists(), "not even the folder");
    let told = rig.told_model();
    assert!(
        told.contains("denied by the user: nothing was written to `AGENTS.md`"),
        "{told}"
    );
    assert!(
        told.contains("nothing was written to `docs/CLAUDE.md`"),
        "{told}"
    );
}

/// Nothing that allows writes in general allows these: a flag, the mode, rules
/// and hooks of a config file, or a yes to all that came before.
#[test]
fn no_setting_answers_for_the_person() {
    let loose = "[pair]\nenabled = false\n\
                 [permissions]\nmode = \"yolo\"\nallow = [\"write\", \"write(AGENTS.md)\"]\n\
                 [hooks]\npre_tool = \"exit 0\"\n";
    let flags: [&[&str]; 4] = [
        &[],
        &["--allow", "write"],
        &["--approve-all"],
        &["--approval-mode", "ask", "--allow", "write"],
    ];
    for flags in flags {
        let rig = Rig::new(&[
            calls(&[write("a.txt", "a"), write("AGENTS.md", "one\n")]),
            calls(&[write("CLAUDE.md", "mine\n"), write("AGENTS.md", "two\n")]),
        ]);
        // Of the repo, and even of the user.
        rig.put(".teumi/config.toml", loose);
        rig.put("../home/.config/teumi/config.toml", loose);
        let mut client = rig.client(flags);
        let (asked, _) = client.prompt("go", &[Yes, No, No]);
        let files: Vec<&Value> = asked.iter().map(|q| &marker(q)["file"]).collect();
        assert_eq!(files, ["AGENTS.md", "CLAUDE.md", "AGENTS.md"], "{flags:?}");
        assert_eq!(rig.holds("a.txt").as_deref(), Some("a"));
        assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("one\n"));
        assert_eq!(rig.holds("CLAUDE.md"), None);
    }
}

/// In ask mode there is one question, not two, and only that about an
/// instruction file has the mark.
#[test]
fn ask_mode_asks_once() {
    let turn = calls(&[write("a.txt", "a"), write("AGENTS.md", "mine\n")]);
    let rig = Rig::new(&[turn]);
    let mut client = rig.client(&["--approval-mode", "ask"]);
    let (asked, _) = client.prompt("go", &[Yes, Yes]);
    assert_eq!(asked.len(), 2);
    assert!(asked[0]["params"].get("_meta").is_none());
    assert_eq!(marker(&asked[1])["file"], "AGENTS.md");
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("mine\n"));

    // Where nothing may be written, nobody is asked.
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
    let mut client = rig.client(&["--approve-all", "--deny", "write"]);
    assert_eq!(client.prompt("go", &[]).0.len(), 0);
    assert_eq!(rig.holds("AGENTS.md"), None);
}

#[test]
fn no_answer_is_a_no() {
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
    let promise = json!({"_meta": {MARKER: true}});
    let mut client = rig.start(&["--approve-all"], promise, Some("1"));
    let (asked, stop) = client.prompt("go", &[Nothing]);
    assert_eq!((asked.len(), stop), (1, json!("end_turn")));
    assert_eq!(marker(&asked[0])["timeoutMs"], 1000);
    // The client can take the question away.
    let over = client
        .others
        .iter()
        .find(|m| m["method"] == "$/cancel_request");
    assert_eq!(over.unwrap()["params"]["requestId"], asked[0]["id"]);
    let told = rig.told_model();
    assert!(
        told.contains("timed out (no answer from the user): nothing was written"),
        "{told}"
    );

    // A yes that comes too late changes nothing, also for the next question.
    let late = json!({"outcome": "selected", "optionId": "allow"});
    client.answer(&asked[0], late);
    let again = calls(&[write("AGENTS.md", "mine\n")]);
    rig.turns.lock().unwrap().push_back(again);
    let (asked, _) = client.prompt("again", &[No]);
    assert_eq!(asked.len(), 1);
    assert_eq!(rig.holds("AGENTS.md"), None);
}

#[test]
fn a_cancelled_prompt_writes_nothing() {
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, stop) = client.prompt("go", &[Stop]);
    assert_eq!((asked.len(), stop), (1, json!("cancelled")));
    client.prompt("and now?", &[]);
    assert_eq!(rig.holds("AGENTS.md"), None);
    // A turn that is cut off may be gone from the conversation. If it is
    // there, it says that nothing was written.
    let told = rig.told_model();
    assert!(
        told.is_empty() || told.contains("nothing was written"),
        "{told}"
    );
}

/// A client that does not know the mark could answer by itself: as before,
/// nothing asks it and nothing is written.
#[test]
fn without_the_clients_promise_it_stays_blocked() {
    for capabilities in [json!({}), json!({"_meta": {MARKER: "yes"}})] {
        let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
        let mut client = rig.start(&["--approve-all"], capabilities, None);
        let (asked, _) = client.prompt("/init", &[]);
        assert_eq!(asked.len(), 0);
        assert_eq!(rig.holds("AGENTS.md"), None);
        assert!(rig.told_model().contains("write-protected"));
    }
}

#[test]
fn init_asks_the_same_way() {
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "# Rules\n")])]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("/init", &[Yes]);
    assert_eq!(marker(&asked[0])["file"], "AGENTS.md");
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("# Rules\n"));
}

/// The folders that hold settings stay closed, and no other way leads to an
/// instruction file: a link, a tool that changes many files, letter case.
#[test]
fn what_was_closed_stays_closed() {
    let replace = json!({"pattern": "old", "replacement": "new", "path": "AGENTS.md"});
    let rig = Rig::new(&[calls(&[
        write(".git/config", "x"),
        write(".git/AGENTS.md", "x"),
        write(".claude/CLAUDE.md", "x"),
        write(".teumi/config.toml", "x"),
        write(".teumi/skills/a/SKILL.md", "x"),
        write("../AGENTS.md", "x"),
        write("CLAUDE.md", "x"),
        write("agents.md", "x"),
        ("replace", replace),
    ])]);
    rig.put("AGENTS.md", "old\n");
    std::os::unix::fs::symlink("AGENTS.md", rig.path("CLAUDE.md")).unwrap();
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("go", &[]);
    assert_eq!(asked.len(), 0, "{asked:#?}");
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("old\n"));
    for name in [
        ".git/config",
        ".git/AGENTS.md",
        ".claude",
        ".teumi",
        "../AGENTS.md",
    ] {
        assert!(!rig.path(name).exists(), "{name}");
    }
    assert_eq!(rig.told_model().matches("write-protected").count(), 9);
}

/// A call that would fail, and a change that nobody could see in full, are
/// answered without a question.
#[test]
fn a_person_is_asked_only_about_what_can_be_seen_and_done() {
    let rig = Rig::new(&[calls(&[
        write("CLAUDE.md", "blind\n"),
        (
            "edit",
            json!({"path": "AGENTS.md", "old_string": "none", "new_string": "x"}),
        ),
        write("sub/AGENTS.md", "be good\u{e0041}\n"),
        write("sub/CLAUDE.md", &"long line\n".repeat(12_000)),
    ])]);
    rig.put("CLAUDE.md", "kept\n");
    rig.put("AGENTS.md", "old\n");
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("go", &[]);
    assert_eq!(asked.len(), 0, "{asked:#?}");
    assert!(!rig.path("sub").exists());
    let told = rig.told_model();
    for why in [
        "has not been read",
        "`old_string` was not found",
        "U+E0041",
        "cannot be shown to the user",
    ] {
        assert!(told.contains(why), "{why}: {told}");
    }
}

#[test]
fn a_sub_agents_write_is_asked_about_too() {
    let rig = Rig::new(&[
        calls(&[("delegate", json!({"task": "write the rules down"}))]),
        calls(&[write("AGENTS.md", "from below\n")]),
        calls(&[write("CLAUDE.md", "from below\n")]),
    ]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("go", &[No, Yes]);
    let files: Vec<&Value> = asked.iter().map(|q| &marker(q)["file"]).collect();
    assert_eq!(files, ["AGENTS.md", "CLAUDE.md"], "{}", rig.told_model());
    let call = &asked[0]["params"]["toolCall"];
    assert!(call["title"].as_str().unwrap().starts_with('['), "{call}");
    assert_eq!(call["content"][0]["newText"], "from below\n");
    assert_eq!(rig.holds("AGENTS.md"), None);
}
