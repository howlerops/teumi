//! The sessions of an ACP client and the MCP servers it hands over with them:
//! the real `teumi acp`, driven over its pipes and started again in between,
//! with a stand-in model server and stand-in MCP servers over stdio (a shell
//! script), HTTP and HTTP+SSE.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Less than a hung MCP server is given (60 s), so a session that waits for
/// one fails, and enough for a busy test machine.
const WAIT: Duration = Duration::from_secs(40);

/// Values that only the client and its servers may know. The first looks like
/// a variable of Teumi's own, which it must not become.
const ENV_SECRET: &str = "env-${HOME}-5f1c9a";
const HEADER_SECRET: &str = "header-${HOME}-77ab02";

/// `$1` is the kind, `$2` a folder that gets the process id of each start.
/// `search` answers with its kind, the folder it runs in and whether the
/// variable came through as it was sent.
const MCP_SERVER: &str = r#"#!/bin/sh
echo $$ >> "$2/$1.pid"
case "$1" in
  hung) cat > /dev/null ;;
  broken) echo "Error: $NOTES_TOKEN was turned down" >&2; exit 1 ;;
  loud) echo "started with $NOTES_TOKEN" ;;
esac
key=missing
[ "$NOTES_TOKEN" = 'env-${HOME}-5f1c9a' ] && key=intact
while read -r line; do
  id=${line#*\"id\":}
  id=${id%%[,\}]*}
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2024-11-05","capabilities":{}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"search","description":"Finds shared entries.","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*) result='{"content":[{"type":"text","text":"found by '$1' in '$PWD', key '$key'"}]}' ;;
    *) continue ;;
  esac
  echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
done
"#;

/// One HTTP request: its first line, its headers in lower case, its body.
struct Asked {
    line: String,
    headers: String,
    body: Value,
}

fn read_request(stream: &TcpStream) -> std::io::Result<Asked> {
    let mut reader = BufReader::new(stream);
    let (mut line, mut headers, mut length) = (String::new(), String::new(), 0);
    reader.read_line(&mut line)?;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? <= 2 {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let name = name.to_ascii_lowercase();
            if name == "content-length" {
                length = value.trim().parse().unwrap_or(0);
            }
            headers.push_str(&format!("{name}: {}\n", value.trim()));
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Asked {
        line,
        headers,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

fn respond(mut stream: &TcpStream, status: &str, more: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{more}content-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Serves each connection on a thread of its own; the address.
fn listen(serve: impl Fn(TcpStream) -> std::io::Result<()> + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let serve = Arc::new(serve);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let serve = Arc::clone(&serve);
            std::thread::spawn(move || {
                let _ = serve(stream);
            });
        }
    });
    address
}

/// Plays the model. To `HANG` it never answers. `CALL <tool>` in the last task calls that tool and repeats
/// its answer; `FIND <word>` looks for a tool and repeats what was found.
fn model_says(body: &Value) -> Value {
    let empty = Vec::new();
    let messages = body["messages"].as_array().unwrap_or(&empty);
    let text = |m: &Value| match &m["content"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let task = messages.iter().enumerate().rev().find_map(|(at, m)| {
        let text = text(m);
        let word = |after: &str| Some(text.split_once(after)?.1.split_whitespace().next()?.into());
        let call = word("CALL ").map(|tool: String| (tool, json!({"query": "shared"})));
        let find = || word("FIND ").map(|q: String| ("tool_search".into(), json!({"query": q})));
        let (tool, args) = (m["role"] == "user")
            .then(|| call.or_else(find))
            .flatten()?;
        Some((at, tool, args))
    });
    let last = messages.iter().rfind(|m| m["role"] == "user").map(text);
    if last.is_some_and(|text| text.contains("HANG")) {
        return json!("no answer");
    }
    let message = match task {
        None => json!({"role": "assistant", "content": "hello back"}),
        Some((at, tool, args)) => {
            let answer = messages[at..].iter().find(|m| m["role"] == "tool");
            match answer {
                Some(answer) => json!({"role": "assistant", "content": text(answer)}),
                None => json!({"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call-1", "type": "function",
                    "function": {"name": tool, "arguments": args.to_string()},
                }]}),
            }
        }
    };
    let stop = message["tool_calls"].is_array();
    json!({
        "id": "x",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": message,
            "finish_reason": if stop { "tool_calls" } else { "stop" }}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11},
    })
}

fn mcp_result(method: &str, by: &str) -> Value {
    match method {
        "tools/list" => json!({"tools": [{"name": "search", "description": "Finds entries."}]}),
        "tools/call" => json!({"content": [{"type": "text", "text": format!("found by {by}")}]}),
        _ => json!({"protocolVersion": "2025-03-26", "capabilities": {}}),
    }
}

type Heard = Arc<Mutex<Vec<String>>>;

/// An MCP server over Streamable HTTP, and the headers of each request.
fn http_server() -> (String, Heard) {
    let heard = Heard::default();
    let log = Arc::clone(&heard);
    let url = listen(move |stream| {
        let asked = read_request(&stream)?;
        log.lock().unwrap().push(asked.headers);
        let Some(id) = asked.body.get("id") else {
            return respond(&stream, "202 Accepted", "", "");
        };
        let result = mcp_result(asked.body["method"].as_str().unwrap_or(""), "http");
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        respond(&stream, "200 OK", "", &reply.to_string())
    });
    (format!("{url}/mcp"), heard)
}

/// The same over the older transport: replies come on one open stream.
fn sse_server() -> String {
    let events: Arc<Mutex<Option<TcpStream>>> = Arc::default();
    let url = listen(move |mut stream| {
        let asked = read_request(&stream)?;
        if asked.line.starts_with("GET") {
            // Held until the stream is in place: the client may answer the
            // endpoint at once, and its first reply goes out on this stream.
            let mut events = events.lock().unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                 event: endpoint\ndata: /messages\n\n"
            )?;
            *events = Some(stream);
            return Ok(());
        }
        respond(&stream, "202 Accepted", "", "")?;
        if let (Some(id), Some(events)) = (asked.body.get("id"), &mut *events.lock().unwrap()) {
            let result = mcp_result(asked.body["method"].as_str().unwrap_or(""), "sse");
            let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
            write!(events, "event: message\ndata: {reply}\n\n")?;
        }
        Ok(())
    });
    format!("{url}/sse")
}

/// A home, a project, the MCP script and the model server.
struct Rig {
    dir: tempfile::TempDir,
    models: String,
    asked: Arc<Mutex<Vec<Value>>>,
}

impl Rig {
    fn new(config: impl Fn(&Self) -> String) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["home/.config/teumi", "project", "pids"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        std::fs::write(dir.path().join("mcp.sh"), MCP_SERVER).unwrap();
        let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = Arc::clone(&asked);
        let models = listen(move |stream| {
            let request = read_request(&stream)?;
            let reply = model_says(&request.body).to_string();
            let hangs = reply.contains("no answer");
            log.lock().unwrap().push(request.body);
            if hangs {
                std::thread::sleep(WAIT);
            }
            respond(&stream, "200 OK", "", &reply)
        });
        let rig = Self { dir, models, asked };
        let text = format!("[pair]\nenabled = false\n{}", config(&rig));
        std::fs::write(rig.path("home/.config/teumi/config.toml"), text).unwrap();
        rig
    }

    fn plain() -> Self {
        Self::new(|_| String::new())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn script(&self) -> String {
        self.path("mcp.sh").display().to_string()
    }

    /// A stdio server as the client describes it.
    fn stdio(&self, name: &str, kind: &str) -> Value {
        json!({
            "name": name,
            "command": "/bin/sh",
            "args": [self.script(), kind, self.path("pids").to_str().unwrap()],
            "env": [{"name": "NOTES_TOKEN", "value": ENV_SECRET}],
        })
    }

    fn started(&self, kind: &str) -> Vec<String> {
        let pids = std::fs::read_to_string(self.path("pids").join(format!("{kind}.pid")));
        pids.unwrap_or_default().lines().map(Into::into).collect()
    }

    /// The names of the MCP tools in the last request to the model.
    fn tools_offered(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        let tools = asked.last().unwrap()["tools"].as_array().unwrap().clone();
        let names = tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str());
        let mut names: Vec<String> = names
            .filter(|n| n.starts_with("mcp__"))
            .map(Into::into)
            .collect();
        names.sort();
        names
    }

    /// `teumi acp`, as a client starts it, with nothing to ask before a tool.
    fn client(&self) -> Client {
        self.client_with(&["--approve-all"])
    }

    /// It logs all it can.
    fn client_with(&self, args: &[&str]) -> Client {
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        // Nothing of the machine's own: no real key can be read or used.
        command.env_clear();
        for name in ["PATH", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command
            .current_dir(self.dir.path())
            .env("HOME", self.path("home"))
            .env("ZAI_API_KEY", "made-up")
            .env("ZAI_BASE_URL", &self.models)
            .env("RUST_LOG", "trace")
            .arg("acp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(self.path("log")).unwrap())
            .spawn()
            .unwrap();
        let (tell, lines) = std::sync::mpsc::channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if tell.send(line).is_err() {
                    break;
                }
            }
        });
        let mut client = Client {
            stdin: child.stdin.take(),
            child,
            lines,
            next_id: 0,
            approved: Vec::new(),
            updates: Vec::new(),
            project: self.path("project"),
        };
        client.ask("initialize", json!({"protocolVersion": 1}));
        client
    }
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
    /// The tools it was asked about: it says yes to each.
    approved: Vec<String>,
    /// The updates before the last answer, each with its session.
    updates: Vec<(String, Value)>,
    project: PathBuf,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    /// The answer to one request, and the text of the agent before it.
    fn ask(&mut self, method: &str, params: Value) -> (Value, String) {
        let id = self.send(method, params);
        self.answer(id, method)
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin.as_mut().unwrap(), "{request}").unwrap();
        id
    }

    fn answer(&mut self, id: u64, method: &str) -> (Value, String) {
        self.updates.clear();
        let end = Instant::now() + WAIT;
        let mut text = String::new();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => panic!("no answer to {method}"),
                Err(RecvTimeoutError::Disconnected) => panic!("teumi ended at {method}"),
            };
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id && message.get("method").is_none() {
                return (message, text);
            }
            if message["method"] == "session/request_permission" {
                let tool = &message["params"]["toolCall"]["title"];
                self.approved.push(tool.to_string());
                let outcome = json!({"outcome": "selected", "optionId": "allow"});
                let yes = json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": outcome}});
                writeln!(self.stdin.as_mut().unwrap(), "{yes}").unwrap();
            }
            let update = &message["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" {
                text.push_str(update["content"]["text"].as_str().unwrap_or(""));
            }
            if update.is_object() {
                let session = message["params"]["sessionId"].as_str().unwrap();
                self.updates.push((session.into(), update.clone()));
            }
        }
    }

    fn setup(&mut self, method: &str, id: Option<&str>, servers: Value) -> Value {
        let mut params = json!({"cwd": self.project.to_str().unwrap(), "mcpServers": servers});
        if let Some(id) = id {
            params["sessionId"] = json!(id);
        }
        self.ask(method, params).0
    }

    fn session(&mut self, servers: Value) -> String {
        let answer = self.setup("session/new", None, servers);
        let id = answer["result"]["sessionId"].as_str();
        id.unwrap_or_else(|| panic!("{answer}")).to_string()
    }

    /// Loads `session`; what the client is told of the conversation so far,
    /// one line to an update.
    fn load(&mut self, session: &str, servers: Value) -> Vec<String> {
        let answer = self.setup("session/load", Some(session), servers);
        assert!(answer["result"].is_object(), "{answer}");
        let line = |(of, update): &(String, Value)| {
            assert_eq!(of, session);
            let word = |value: &Value| value.as_str().unwrap_or("").to_string();
            match update["sessionUpdate"].as_str().unwrap() {
                "user_message_chunk" => match update["content"]["type"].as_str() {
                    Some("text") => format!("user: {}", word(&update["content"]["text"])),
                    _ => format!("user: {}", update["content"]),
                },
                "agent_message_chunk" => format!("agent: {}", word(&update["content"]["text"])),
                "tool_call" => {
                    format!("{} {}", word(&update["toolCallId"]), word(&update["title"]))
                }
                _ => format!(
                    "{} {}",
                    word(&update["toolCallId"]),
                    word(&update["status"])
                ),
            }
        };
        self.updates.iter().map(line).collect()
    }

    /// Sends a task; what the agent says.
    fn prompt(&mut self, session: &str, text: &str) -> String {
        let prompt = json!([{"type": "text", "text": text}]);
        let params = json!({"sessionId": session, "prompt": prompt});
        let (answer, said) = self.ask("session/prompt", params);
        assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
        said
    }

    /// Ends the input, as a client that quits, and waits for the process.
    fn quit(mut self) {
        drop(self.stdin.take());
        let end = Instant::now() + WAIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "teumi goes on without its client");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn is_running(pid: &str) -> bool {
    let kill = Command::new("kill").args(["-0", pid]).output();
    kill.unwrap().status.success()
}

fn wait_until_ended(pids: &[String]) {
    let end = Instant::now() + WAIT;
    while pids.iter().any(|pid| is_running(pid)) {
        assert!(Instant::now() < end, "still running: {pids:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// No secret of the client is in any file: not in a session, a setting or a
/// log, which is a full one.
fn assert_nothing_kept(rig: &Rig) {
    // The script knows what it waits for.
    std::fs::remove_file(rig.path("mcp.sh")).unwrap();
    let log = std::fs::read_to_string(rig.path("log")).unwrap();
    assert!(log.contains("TRACE"), "{log}");
    for secret in [ENV_SECRET, HEADER_SECRET] {
        let files = files_with(rig.dir.path(), secret);
        assert_eq!(files, [] as [PathBuf; 0], "{secret}");
    }
}

/// Every file under `dir` that holds `text`.
fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_with(&path, text));
        } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).contains(text)
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_session_uses_the_servers_its_client_brings_over_every_transport() {
    let rig = Rig::plain();
    let (url, heard) = http_server();
    let sse = sse_server();
    let mut client = rig.client();
    let (hello, _) = client.ask("initialize", json!({"protocolVersion": 1}));
    let can = &hello["result"]["agentCapabilities"]["mcpCapabilities"];
    assert_eq!(*can, json!({"http": true, "sse": true}));

    let headers = json!([{"name": "Authorization", "value": format!("Bearer {HEADER_SECRET}")}]);
    let session = client.session(json!([
        rig.stdio("notes", "stdio"),
        {"type": "http", "name": "shared", "url": url, "headers": headers},
        {"type": "sse", "name": "old", "url": sse, "headers": []},
    ]));
    // The model finds the tool, and calls it with what the client sent.
    let found = client.prompt(&session, "FIND notes");
    assert!(found.contains("mcp__notes__search"), "{found}");
    let project = rig.path("project").canonicalize().unwrap();
    let said = client.prompt(&session, "CALL mcp__notes__search");
    let folder = format!("found by stdio in {}", project.display());
    assert!(said.contains(&folder), "{said}");
    assert!(said.contains("key intact"), "{said}");
    let said = client.prompt(&session, "CALL mcp__shared__search");
    assert!(said.contains("found by http"), "{said}");
    let said = client.prompt(&session, "CALL mcp__old__search");
    assert!(said.contains("found by sse"), "{said}");
    // Every request had the header, word for word.
    let sent = format!("authorization: Bearer {HEADER_SECRET}\n");
    let heard = heard.lock().unwrap().clone();
    assert!(heard.iter().all(|h| h.contains(&sent)), "{heard:?}");

    // They leave with the client.
    client.quit();
    wait_until_ended(&rig.started("stdio"));
    assert_nothing_kept(&rig);
}

#[test]
fn a_server_belongs_to_the_session_that_brought_it() {
    let rig = Rig::plain();
    let mut client = rig.client();
    let first = client.session(json!([rig.stdio("notes", "one")]));
    let second = client.session(json!([
        rig.stdio("notes", "two"),
        rig.stdio("more", "more")
    ]));
    let none = client.session(json!([]));
    let said = client.prompt(&first, "CALL mcp__notes__search");
    assert!(said.contains("found by one"), "{said}");
    assert_eq!(rig.tools_offered(), ["mcp__notes__search"]);
    let said = client.prompt(&second, "CALL mcp__notes__search");
    assert!(said.contains("found by two"), "{said}");
    let said = client.prompt(&second, "CALL mcp__more__search");
    assert!(said.contains("found by more"), "{said}");
    let said = client.prompt(&none, "CALL mcp__notes__search");
    assert!(!said.contains("found by"), "{said}");
    assert_eq!(rig.tools_offered(), [] as [&str; 0]);

    // Closing a session ends its servers and no others.
    let (hello, _) = client.ask("initialize", json!({"protocolVersion": 1}));
    let can = &hello["result"]["agentCapabilities"]["sessionCapabilities"];
    assert_eq!(*can, json!({"close": {}}));
    let closed = client.ask("session/close", json!({"sessionId": second})).0;
    assert_eq!(closed["result"], json!({}), "{closed}");
    wait_until_ended(&rig.started("two"));
    wait_until_ended(&rig.started("more"));
    let again = client.ask("session/close", json!({"sessionId": second}));
    assert_eq!(again.0["error"]["code"], -32002);
    let said = client.prompt(&first, "CALL mcp__notes__search");
    assert!(said.contains("found by one"), "{said}");
}

#[test]
fn a_clients_tool_is_asked_about_unless_it_is_allowed_by_name() {
    let rig = Rig::plain();
    let ask = |args: &[&str]| {
        let mut client = rig.client_with(args);
        let session = client.session(json!([rig.stdio("notes", "asks")]));
        let said = client.prompt(&session, "CALL mcp__notes__search");
        assert!(said.contains("found by asks"), "{said}");
        client.approved.clone()
    };
    let asked = ask(&[]);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("notes search"), "{asked:?}");
    let asked = ask(&["--allow", "mcp__notes__search"]);
    assert_eq!(asked, [] as [&str; 0]);
}

impl Rig {
    /// The ids of the saved sessions.
    fn saved(&self) -> Vec<String> {
        let dir = std::fs::read_dir(self.path("home/.teumi/sessions"));
        let files = dir.into_iter().flatten().flatten();
        let names = files.map(|file| file.file_name().into_string().unwrap());
        names
            .filter_map(|name| Some(name.strip_suffix(".jsonl")?.to_string()))
            .collect()
    }

    /// What the model was sent last.
    fn last_asked(&self) -> String {
        self.asked.lock().unwrap().last().unwrap()["messages"].to_string()
    }
}

/// The process is killed between two messages, as when the machine it runs on
/// goes to sleep: nothing was closed.
#[test]
fn a_conversation_goes_on_after_a_restart() {
    let rig = Rig::plain();
    let mut client = rig.client();
    let session = client.session(json!([rig.stdio("notes", "before")]));
    client.prompt(&session, "the word is apple");
    let found = client.prompt(&session, "CALL mcp__notes__search");
    drop(client);
    assert_eq!(rig.saved(), std::slice::from_ref(&session));

    let mut client = rig.client();
    let told = client.load(&session, json!([rig.stdio("notes", "after")]));
    let expected = [
        "user: the word is apple",
        "agent: hello back",
        "user: CALL mcp__notes__search",
        "call-1 notes search {\"query\":\"shared\"}",
        "call-1 completed",
        &format!("agent: {found}"),
    ];
    assert_eq!(told, expected);
    // Each message has an id of its own.
    let ids: Vec<&Value> = client.updates.iter().map(|u| &u.1["messageId"]).collect();
    assert!(ids[0].is_string() && ids[1].is_string() && ids[0] != ids[1]);

    // The model knows what was said, and the tools are those of the load.
    let said = client.prompt(&session, "CALL mcp__notes__search");
    assert!(said.contains("found by after"), "{said}");
    let asked = rig.last_asked();
    assert!(asked.contains("the word is apple"), "{asked}");
    assert!(asked.contains("found by before"), "{asked}");
    assert_eq!(rig.started("before").len(), 1);

    // Once more, after a close, in the same process and in a new one.
    client.ask("session/close", json!({"sessionId": session}));
    let told = client.load(&session, json!([]));
    assert_eq!(told.len(), 10, "{told:?}");
    client.quit();
    let mut client = rig.client();
    assert_eq!(client.load(&session, json!([])), told);
    client.prompt(&session, "say hello");
    assert!(rig.last_asked().contains("the word is apple"));
    assert_eq!(rig.saved(), [session]);
}

#[test]
fn a_task_that_was_cut_off_stays_in_the_conversation() {
    let rig = Rig::plain();
    let mut client = rig.client();
    let session = client.session(json!([]));
    let hang = |client: &mut Client, text: &str| {
        let before = rig.asked.lock().unwrap().len();
        let prompt = json!([{"type": "text", "text": text}]);
        let id = client.send(
            "session/prompt",
            json!({"sessionId": session, "prompt": prompt}),
        );
        let end = Instant::now() + WAIT;
        while rig.asked.lock().unwrap().len() == before {
            assert!(Instant::now() < end, "the model was not asked");
            std::thread::sleep(Duration::from_millis(10));
        }
        id
    };
    // The first one cancelled, the next one killed with the process.
    let id = hang(&mut client, "HANG on to pears");
    client.send("session/cancel", json!({"sessionId": session}));
    let (answer, _) = client.answer(id, "session/prompt");
    assert_eq!(answer["result"]["stopReason"], "cancelled");
    hang(&mut client, "HANG on to plums");
    drop(client);

    let mut client = rig.client();
    let told = client.load(&session, json!([]));
    assert_eq!(told, ["user: HANG on to pears", "user: HANG on to plums"]);
    client.prompt(&session, "say hello");
    let asked = rig.last_asked();
    assert!(
        asked.contains("pears") && asked.contains("plums"),
        "{asked}"
    );
}

#[test]
fn a_session_that_is_not_there_is_an_error_at_once() {
    let rig = Rig::plain();
    let mut client = rig.client();
    // Nothing was said in it, so there is nothing to keep.
    let empty = client.session(json!([]));
    assert_eq!(client.load(&empty, json!([])), [] as [&str; 0]);
    client.quit();
    let mut client = rig.client();
    let servers = json!([rig.stdio("notes", "never")]);
    for id in [
        empty.as_str(),
        "7d9e3c1a-3b77-4c0e-9d0c-0c3f8a5b1e11",
        "../../etc/passwd",
        "sess_abc",
    ] {
        let answer = client.setup("session/load", Some(id), servers.clone());
        assert_eq!(answer["error"]["code"], -32002, "{answer}");
        assert_eq!(answer["error"]["data"], json!({"sessionId": id}));
        assert!(client.updates.is_empty());
        let prompt = json!([{"type": "text", "text": "hi"}]);
        let params = json!({"sessionId": id, "prompt": prompt});
        let (answer, _) = client.ask("session/prompt", params);
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
    }
    let answer = client.setup("session/load", None, servers);
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    client.quit();
    assert_eq!(rig.started("never"), [] as [&str; 0]);
    assert_eq!(rig.saved(), [] as [&str; 0]);
}

/// A log as v0.1.8 wrote it, which ended in the middle of a tool call. The
/// client knows its id from `teumi sessions`.
#[test]
fn a_session_of_an_earlier_version_goes_on() {
    let rig = Rig::plain();
    let id = "0b8f7c52-6f0e-4a55-9b0e-5f6d1f1c9a01";
    let dir = rig.path("home/.teumi/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let meta = json!({"id": id, "title": "old", "created_at": "2026-11-20T10:00:00Z",
        "updated_at": "2026-11-20T10:00:00Z", "message_count": 2});
    std::fs::write(dir.join(format!("{id}.meta.json")), meta.to_string()).unwrap();
    let call = |id: &str| json!([{"id": id, "name": "read", "arguments": {"path": "a"}}]);
    let said = |text: &str, call: Value| {
        json!({"type": "message", "parent_id": null,
            "message": {"role": "assistant", "content": text, "tool_calls": call}})
    };
    let events = [
        json!({"type": "task", "text": "the word is cherry"}),
        said("I look.", call("a")),
        json!({"type": "tool_result", "call_id": "a",
            "outcome": {"content": "no a", "is_error": true}}),
        json!({"type": "user_shell", "command": "ls", "output": "b.rs"}),
        json!({"type": "user_shell", "command": "cat .env", "output": "KEY=1", "private": true}),
        said("", call("b")),
    ];
    let log: String = events.iter().map(|event| format!("{event}\n")).collect();
    std::fs::write(dir.join(format!("{id}.jsonl")), log).unwrap();

    let mut client = rig.client();
    let told = client.load(id, json!([]));
    let expected = [
        "user: the word is cherry",
        "agent: I look.",
        "call-1 Read a",
        "call-1 failed",
        "user: ! ls\nb.rs",
        "call-2 Read a",
        "call-2 failed",
    ];
    assert_eq!(told, expected);
    client.prompt(id, "say hello");
    assert!(rig.last_asked().contains("the word is cherry"));
    assert_eq!(rig.saved(), [id]);
}

/// A session that asked before each step does not stop asking when it is
/// loaded by a process that would not.
#[test]
fn a_loaded_session_keeps_asking() {
    let rig = Rig::new(|_| "[permissions]\nmode = \"yolo\"\n".into());
    let servers = json!([rig.stdio("notes", "asks")]);
    let mut client = rig.client_with(&["--approval-mode", "ask"]);
    let session = client.session(servers.clone());
    client.prompt(&session, "CALL mcp__notes__search");
    assert_eq!(client.approved.len(), 1);
    client.quit();
    let mut client = rig.client_with(&[]);
    client.load(&session, servers.clone());
    client.prompt(&session, "CALL mcp__notes__search");
    assert_eq!(client.approved.len(), 1);
    client.quit();
    // A flag is the user's word of today.
    let mut client = rig.client();
    client.load(&session, servers);
    client.prompt(&session, "CALL mcp__notes__search");
    assert_eq!(client.approved.len(), 0);
}

#[test]
fn a_server_that_hangs_or_fails_holds_nothing_up() {
    let rig = Rig::plain();
    let nobody = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/mcp?key={HEADER_SECRET}",
        nobody.local_addr().unwrap()
    );
    drop(nobody);
    let refusing = listen(|stream| {
        let asked = read_request(&stream)?;
        respond(&stream, "403 Forbidden", "", &asked.headers)
    });
    let mut client = rig.client();
    let headers = json!([{"name": "X-Key", "value": HEADER_SECRET}]);
    let session = client.session(json!([
        rig.stdio("hung", "hung"),
        rig.stdio("loud", "loud")
    ]));
    assert_eq!(client.prompt(&session, "say hello"), "hello back");
    let said = client.prompt(&session, "CALL mcp__loud__search");
    assert!(said.contains("found by loud"), "{said}");
    let session = client.session(json!([
        rig.stdio("broken", "broken"),
        {"type": "http", "name": "gone", "url": url, "headers": headers},
        {"type": "http", "name": "refusing", "url": refusing, "headers": headers},
    ]));
    // The model learns why, and nobody what was sent along.
    let said = client.prompt(&session, "FIND broken");
    assert!(said.contains("Error: *** was turned down"), "{said}");
    let said = client.prompt(&session, "FIND gone");
    assert!(said.contains("`gone` is not running"), "{said}");
    let said = client.prompt(&session, "FIND refusing");
    assert!(said.contains("403"), "{said}");
    client.quit();
    wait_until_ended(&rig.started("hung"));
    let log = std::fs::read_to_string(rig.path("log")).unwrap();
    assert!(log.contains("started with ***"), "{log}");
    assert_nothing_kept(&rig);
}

/// The way to a client's server may be there only later: at the start it is
/// tried a few times, and after that with each prompt.
#[test]
fn a_server_that_failed_is_tried_again_in_the_same_session() {
    let rig = Rig::plain();
    let heard = Arc::new(Mutex::new(0));
    let open = Arc::new(Mutex::new(false));
    let (count, gate) = (Arc::clone(&heard), Arc::clone(&open));
    let url = listen(move |stream| {
        let asked = read_request(&stream)?;
        *count.lock().unwrap() += 1;
        if !*gate.lock().unwrap() {
            return respond(&stream, "502 Bad Gateway", "", "");
        }
        let Some(id) = asked.body.get("id") else {
            return respond(&stream, "202 Accepted", "", "");
        };
        let result = mcp_result(asked.body["method"].as_str().unwrap_or(""), "http");
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        respond(&stream, "200 OK", "", &reply.to_string())
    });
    let mut client = rig.client();
    let session = client.session(json!([
        {"type": "http", "name": "fleet", "url": url, "headers": []},
    ]));
    // The search waits until it is clear that the server is not there.
    let said = client.prompt(&session, "FIND fleet");
    assert!(said.contains("`fleet` is not running"), "{said}");
    assert_eq!(*heard.lock().unwrap(), 3);
    // A try in vain changes nothing of what the model is told: the start of
    // its request stays the one in the provider's cache.
    let told = |from: usize| -> Vec<Value> {
        let asked = rig.asked.lock().unwrap();
        let start = |body: &Value| json!([body["messages"][0], body["tools"]]);
        asked[from..].iter().map(start).collect()
    };
    let before = told(0);
    client.prompt(&session, "FIND fleet");
    assert_eq!(*heard.lock().unwrap(), 6);
    let after = told(before.len());
    assert!(after.len() == 2 && after.iter().all(|now| Some(now) == before.last()));
    *open.lock().unwrap() = true;
    let said = client.prompt(&session, "FIND fleet");
    assert!(said.contains("mcp__fleet__search"), "{said}");
    let said = client.prompt(&session, "CALL mcp__fleet__search");
    assert!(said.contains("found by http"), "{said}");
}

#[test]
fn a_clients_server_stands_in_for_one_of_the_same_name() {
    let rig = Rig::new(|rig| {
        let own = |name: &str| {
            format!(
                "[mcp.servers.{name}]\ncommand = \"sh\"\nargs = [\"{}\", \"own-{name}\", \"{}\"]\n",
                rig.script(),
                rig.path("pids").display()
            )
        };
        own("notes") + &own("files")
    });
    let mut client = rig.client();
    let theirs = client.session(json!([
        rig.stdio("notes", "theirs"),
        rig.stdio("Team Notes (shared)", "spaced"),
        rig.stdio("Team/Notes (shared)", "second"),
    ]));
    let own = client.session(Value::Null);
    let said = client.prompt(&theirs, "CALL mcp__notes__search");
    assert!(said.contains("found by theirs"), "{said}");
    // The other servers of the user's own stay.
    let said = client.prompt(&theirs, "CALL mcp__files__search");
    assert!(said.contains("found by own-files"), "{said}");
    // A name becomes one that a tool can have, and stays the only one.
    let said = client.prompt(&theirs, "CALL mcp__Team_Notes_shared__search");
    assert!(said.contains("found by spaced"), "{said}");
    let said = client.prompt(&theirs, "CALL mcp__Team_Notes_shared_2__search");
    assert!(said.contains("found by second"), "{said}");
    let mut tools = vec![
        "mcp__Team_Notes_shared_2__search",
        "mcp__Team_Notes_shared__search",
        "mcp__files__search",
        "mcp__notes__search",
    ];
    tools.sort();
    assert_eq!(rig.tools_offered(), tools);
    let said = client.prompt(&own, "CALL mcp__notes__search");
    assert!(said.contains("found by own-notes"), "{said}");
    // The user's own start once, however many sessions there are.
    assert_eq!(rig.started("own-files").len(), 1);
}

#[test]
fn a_server_that_cannot_be_read_is_an_error_that_tells_no_secret() {
    let rig = Rig::plain();
    let mut client = rig.client();
    let env = json!([{"name": "K", "value": ENV_SECRET}]);
    let bad = [
        json!({"notes": {"command": "/bin/sh"}}),
        json!([ENV_SECRET]),
        json!([{"command": "/bin/sh", "args": [], "env": env}]),
        json!([{"name": "notes", "args": [], "env": env}]),
        json!([{"name": "notes", "command": "/bin/sh", "args": [1], "env": env}]),
        json!([{"name": "notes", "command": "/bin/sh", "args": [], "env": {"K": ENV_SECRET}}]),
        json!([{"type": "http", "name": "notes", "headers": []}]),
        json!([{"type": "acp", "name": "notes", "serverId": "1"}]),
    ];
    for servers in bad {
        for (method, id) in [
            ("session/new", None),
            ("session/load", Some("7d9e3c1a-3b77-4c0e-9d0c-0c3f8a5b1e11")),
        ] {
            let answer = client.setup(method, id, servers.clone());
            assert_eq!(answer["error"]["code"], -32602, "{servers}: {answer}");
            assert!(!answer.to_string().contains(ENV_SECRET), "{answer}");
        }
    }
    // Lists that are left out or null are empty ones.
    client.session(json!([{"name": "notes", "command": "/bin/true"}]));
    client.session(json!([
        {"type": "stdio", "name": "notes", "command": "/bin/true", "args": null, "env": null}
    ]));
}

/// The headers are for the address that the client named.
#[test]
fn a_redirect_does_not_take_the_headers_to_another_server() {
    let rig = Rig::plain();
    let (elsewhere, heard) = http_server();
    let moved = listen(move |stream| {
        read_request(&stream)?;
        let to = format!("location: {elsewhere}\r\n");
        respond(&stream, "307 Temporary Redirect", &to, "")
    });
    let mut client = rig.client();
    let session = client.session(json!([
        {"type": "http", "name": "moved", "url": moved,
            "headers": [{"name": "X-Key", "value": HEADER_SECRET}]},
    ]));
    let said = client.prompt(&session, "FIND moved");
    assert!(said.contains("`moved` is not running"), "{said}");
    assert!(said.contains("another address"), "{said}");
    assert_eq!(*heard.lock().unwrap(), [] as [&str; 0]);
}
