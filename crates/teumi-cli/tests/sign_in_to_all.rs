//! One step signs in to every MCP server that waits for it: `teumi mcp login`,
//! and the first row of `/sync` in the app. The servers and the browser are
//! stand-ins on this machine; each server has its own way to say no.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use teumi_mobile_core::{ConnectionState, RemoteClient};

/// The path, the head and the body of a request.
fn request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let (mut raw, mut chunk) = (Vec::new(), [0u8; 8192]);
    loop {
        let text = String::from_utf8_lossy(&raw).to_string();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let head = head.to_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "));
            if body.len() >= length.map_or(0, |n| n.trim().parse().unwrap()) {
                let path = text.split_whitespace().nth(1)?.to_string();
                return Some((path, head, body.to_string()));
            }
        }
        match stream.read(&mut chunk).ok()? {
            0 => return None,
            n => raw.extend_from_slice(&chunk[..n]),
        }
    }
}

fn query(path: &str, key: &str) -> String {
    let url = reqwest::Url::parse(&format!("http://x{path}")).unwrap();
    let pair = url.query_pairs().find(|(name, _)| name == key);
    pair.map(|(_, value)| value.to_string()).unwrap_or_default()
}

/// The MCP servers `wiki`, `late` (which greets everybody), `closed` (which
/// registers no apps), `no` (where the user says no) and `free` (which wants
/// no sign-in).
fn answer(base: &str, path: &str, head: &str, body: &str) -> (u16, String, Value) {
    let plain = |status, value| (status, String::new(), value);
    let place = path.split('?').next().unwrap();
    if let Some(rest) = place.strip_prefix("/.well-known/oauth-protected-resource/") {
        let name = rest.split('/').next().unwrap();
        return plain(
            200,
            json!({"authorization_servers": [format!("{base}/{name}")]}),
        );
    }
    if let Some(name) = place.strip_prefix("/.well-known/oauth-authorization-server/") {
        let mut meta = json!({
            "authorization_endpoint": format!("{base}/{name}/authorize"),
            "token_endpoint": format!("{base}/{name}/token"),
        });
        if name != "closed" {
            meta["registration_endpoint"] = json!(format!("{base}/{name}/register"));
        }
        return plain(200, meta);
    }
    let Some((name, what)) = place.trim_start_matches('/').split_once('/') else {
        return plain(404, json!({}));
    };
    match what {
        "register" => plain(201, json!({"client_id": "teumi"})),
        "authorize" => {
            let back = match name {
                "no" => "error=access_denied",
                _ => "code=c",
            };
            let (to, state) = (query(path, "redirect_uri"), query(path, "state"));
            let location = format!("Location: {to}?{back}&state={state}\r\n");
            (302, location, json!({}))
        }
        "token" => plain(200, json!({"access_token": format!("for-{name}")})),
        "mcp" => {
            let ask: Value = serde_json::from_str(body).unwrap_or_default();
            let method = ask["method"].as_str().unwrap_or_default();
            let known = head.contains(&format!("authorization: bearer for-{name}"));
            let greets = name == "late" && method != "tools/list";
            if !(known || name == "free" || greets) {
                return plain(401, json!({}));
            }
            let tool = json!({"name": "find", "inputSchema": {"type": "object"}});
            let result = match method {
                "tools/list" => json!({"tools": [tool]}),
                _ => json!({"protocolVersion": "2025-03-26", "capabilities": {}}),
            };
            plain(
                200,
                json!({"jsonrpc": "2.0", "id": ask["id"], "result": result}),
            )
        }
        _ => plain(404, json!({})),
    }
}

fn servers() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let at = base.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let base = at.clone();
            std::thread::spawn(move || {
                let Some((path, head, body)) = request(&mut stream) else {
                    return;
                };
                let (status, extra, value) = answer(&base, &path, &head, &body);
                let text = value.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\n{extra}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
            });
        }
    });
    base
}

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let rig = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let base = servers();
        let at = |name: &str| json!({"type": "http", "url": format!("{base}/{name}/mcp")});
        let mut all: serde_json::Map<String, Value> = ["wiki", "late", "closed", "no", "free"]
            .into_iter()
            .map(|name| (name.to_string(), at(name)))
            .collect();
        let broken = "echo 'Error: no database at port 9' >&2; exit 1";
        all.insert(
            "broken".into(),
            json!({"command": "sh", "args": ["-c", broken]}),
        );
        rig.write(
            "home/.claude.json",
            &json!({ "mcpServers": all }).to_string(),
        );
        rig.write(
            "home/.config/teumi/config.toml",
            "[pair]\nenabled = false\n",
        );
        // The browser: it follows where the server sends it.
        for name in ["open", "xdg-open"] {
            let file = format!("bin/{name}");
            rig.write(
                &file,
                "#!/bin/sh\nexec curl -s -L --noproxy '*' -o /dev/null \"$1\"\n",
            );
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(rig.path(&file), mode).unwrap();
        }
        std::fs::create_dir_all(rig.path("work")).unwrap();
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

    fn teumi(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        command.env_clear();
        if let Some(value) = std::env::var_os("TMPDIR") {
            command.env("TMPDIR", value);
        }
        let bin = self.path("bin");
        command
            .current_dir(self.path("work"))
            .env(
                "PATH",
                format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display()),
            )
            .env("HOME", self.path("home"))
            .env("ZAI_API_KEY", "made-up")
            .stdin(Stdio::null());
        command
    }

    fn says(&self, args: &[&str]) -> String {
        let output = self.teumi().args(args).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}\n{error}");
        text
    }
}

/// The line on `name` in the list at the end.
fn line<'a>(text: &'a str, name: &str) -> &'a str {
    let mut lines = text.lines().rev();
    let own = |line: &&str| line.starts_with(&format!("  {name} "));
    lines
        .find(own)
        .unwrap_or_else(|| panic!("no {name} in {text}"))
}

#[test]
fn one_command_signs_in_to_all_and_says_what_works() {
    let rig = Rig::new();
    // Bringing them in says at once which ones want something.
    let text = rig.says(&["sync", "--all"]);
    assert!(line(&text, "free").ends_with("works, 1 tool"), "{text}");
    assert!(line(&text, "late").ends_with("wants a sign-in"), "{text}");
    assert!(
        line(&text, "broken").contains("no database at port 9"),
        "{text}"
    );
    assert!(
        text.contains("`teumi mcp login` signs in to every one"),
        "{text}"
    );

    let text = rig.says(&["mcp", "login"]);
    for name in ["wiki", "late", "free"] {
        assert!(line(&text, name).ends_with("works, 1 tool"), "{text}");
    }
    assert!(line(&text, "no").contains("no sign-in: "), "{text}");
    let closed = line(&text, "closed");
    assert!(closed.contains("registered there beforehand"), "{text}");
    assert!(closed.contains("[mcp.servers.closed]"), "{text}");
    assert!(
        line(&text, "broken").contains("no database at port 9"),
        "{text}"
    );
    assert!(!text.contains("sign in to free"), "{text}");

    // What has a sign-in is not asked again.
    let text = rig.says(&["mcp", "login"]);
    assert!(!text.contains("sign in to wiki"), "{text}");
}

fn until<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < end, "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The server of the app's window, and what the window has.
struct App {
    child: std::process::Child,
    client: RemoteClient,
}

impl App {
    fn start(rig: &Rig) -> Self {
        let socket = rig.path("s");
        let child = rig
            .teumi()
            .args(["serve", "--for-app", "--listen", "disabled", "--socket"])
            .arg(&socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("server", || UnixStream::connect(&socket).ok());
        let client = RemoteClient::connect(&format!("unix:{}", socket.display()), None).unwrap();
        until("connection", || {
            (client.state().connection == ConnectionState::Connected).then_some(())
        });
        Self { child, client }
    }

    /// The note on `/sync` that begins with `start`.
    fn note(&self, start: &str) -> String {
        until(start, || {
            let note = self.client.state().sync_note;
            note.starts_with(start).then_some(note)
        })
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_first_row_of_sync_signs_in_to_all() {
    let rig = Rig::new();
    let app = App::start(&rig);
    let client = &app.client;
    client.request_sync().unwrap();
    until("rows", || {
        (client.state().sync.first()?.id == "all").then_some(())
    });
    client.sync_set(vec!["all".into()], true).unwrap();
    let said = app.note("Brought in");
    assert!(
        said.contains("/mcp login goes through all of them"),
        "{said}"
    );
    let first = client.state().sync[0].clone();
    assert!(
        first.text.starts_with("Sign in to all 4 servers"),
        "{first:?}"
    );
    client.sync_set(vec![first.id], true).unwrap();
    let said = app.note("Signed in to");
    assert!(said.starts_with("Signed in to 2 of 4. Working: "), "{said}");
    for part in ["wiki (1 tool)", "late (1 tool)", "free (1 tool)"] {
        assert!(said.contains(part), "{said}");
    }
    assert!(
        said.contains("closed: no sign-in, it lets in only apps"),
        "{said}"
    );
    assert!(said.contains("no database at port 9"), "{said}");
    // The reason stays on the row of the server.
    let rows = client.state().sync;
    let row = rows
        .iter()
        .find(|row| row.text.contains("MCP server closed"));
    let text = &row.unwrap().text;
    assert!(text.contains("the last one did not work"), "{text}");
}

/// What Claude Code and oh my pi saved, for `wiki` and three more.
fn lend(rig: &Rig) -> (PathBuf, String) {
    let text = std::fs::read_to_string(rig.path("home/.claude.json")).unwrap();
    let all: Value = serde_json::from_str(&text).unwrap();
    let one = |name: &str, token: &str, until: u64| {
        let url = &all["mcpServers"][name]["url"];
        json!({
            "serverName": name, "serverUrl": url, "clientId": "theirs",
            "accessToken": token, "refreshToken": "not-to-be-used", "expiresAt": until,
        })
    };
    let later = 4_000_000_000_000;
    let saved = json!({
        "claudeAiOauth": {"accessToken": "not-to-be-used"},
        "mcpOAuth": {
            "wiki|1": one("wiki", "for-wiki", later),
            "late|2": one("late", "for-late", 1_000_000_000_000),
            "closed|3": one("closed", "an-old-one", later),
        },
    })
    .to_string();
    rig.write("home/.claude/.credentials.json", &saved);
    (rig.path("home/.claude/.credentials.json"), saved)
}

#[test]
fn the_sign_ins_of_other_agents_are_used_once_the_user_says_so() {
    let rig = Rig::new();
    let (file, saved) = lend(&rig);
    let text = rig.says(&["sync", "--all"]);
    // No part of all that is new, and offered.
    assert!(line(&text, "wiki").ends_with("wants a sign-in"), "{text}");
    let list = rig.says(&["sync"]);
    assert!(
        list.contains("use the sign-ins that Claude Code and oh my pi saved"),
        "{list}"
    );

    let text = rig.says(&["sync", "--sign-ins", "on"]);
    let text = format!("{text}{}", rig.says(&["sync"]));
    assert!(
        line(&text, "wiki").ends_with("works, 1 tool, with Claude Code's sign-in"),
        "{text}"
    );
    let late = line(&text, "late");
    assert!(
        late.contains("wants a sign-in (Claude Code's sign-in has run out"),
        "{text}"
    );
    assert!(
        line(&text, "closed").contains("was turned down there"),
        "{text}"
    );
    assert!(line(&text, "no").ends_with("wants a sign-in"), "{text}");

    // One of Teumi's own takes over; theirs stays as it was, and here is no
    // copy of it.
    let text = rig.says(&["mcp", "login", "wiki"]);
    assert!(!text.contains("Claude Code's"), "{text}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
    let text = rig.says(&["mcp", "login"]);
    assert!(line(&text, "wiki").ends_with("works, 1 tool"), "{text}");
    assert!(line(&text, "late").ends_with("works, 1 tool"), "{text}");
    let config = std::fs::read_to_string(rig.path("home/.config/teumi/config.toml")).unwrap();
    assert!(config.contains("reuse_sign_ins = true"), "{config}");
    let found = Command::new("grep")
        .args(["-rlE", "not-to-be-used|an-old-one"])
        .arg(rig.path("home"))
        .output()
        .unwrap();
    let found = String::from_utf8_lossy(&found.stdout).to_string();
    assert_eq!(found.trim(), file.display().to_string());

    rig.says(&["mcp", "logout", "wiki"]);
    let text = rig.says(&["sync", "--sign-ins", "off"]);
    let text = format!("{text}{}", rig.says(&["sync"]));
    assert!(line(&text, "wiki").ends_with("wants a sign-in"), "{text}");
}

#[test]
fn a_row_of_sync_turns_the_sign_ins_of_other_agents_on_and_off() {
    let rig = Rig::new();
    lend(&rig);
    rig.says(&["sync", "--all"]);
    let app = App::start(&rig);
    let client = &app.client;
    client.request_sync().unwrap();
    let row = |id: &str| {
        let rows = client.state().sync;
        rows.into_iter().find(|row| row.id == id)
    };
    let server = |name: &str| {
        let rows = client.state().sync;
        let named = format!("MCP server {name}");
        let row = rows.into_iter().find(|row| row.text.contains(&named));
        row.map(|row| row.text).unwrap_or_default()
    };
    let offered = until("the row", || row("sign-ins"));
    client.sync_set(vec![offered.id], true).unwrap();
    app.note("Teumi uses the sign-ins");
    until("wiki", || {
        server("wiki")
            .contains("works with Claude Code's sign-in")
            .then_some(())
    });
    let late = server("late");
    assert!(late.contains("Claude Code's sign-in has run out"), "{late}");

    client.sync_set(vec!["sign-ins".into()], false).unwrap();
    app.note("Teumi leaves the sign-ins");
    until("no loan", || {
        (!server("wiki").contains("Claude Code's")).then_some(())
    });
}
