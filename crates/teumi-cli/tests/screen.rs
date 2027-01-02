//! Computer control through the real binary: a one-shot run and two windows,
//! with a scripted model and a script that stands in for DeskDive. Teumi is in
//! yolo mode throughout, its default.

#![cfg(unix)]

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use teumi_mobile_core::view::{PendingApprovalView, ViewModelSnapshot, SCREEN_LABEL};
use teumi_mobile_core::{ConnectionState, RemoteClient};
use teumi_protocol::{Decision, PageKind};

const WAIT: Duration = Duration::from_secs(40);
const STAND_IN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../teumi-mcp/tests/stand_in_screen.sh"
);
/// The picture that the stand-in sends.
const PICTURE: &str = "U1RBTkQtSU4";

fn call(tool: &str, expect: &[&str]) -> Value {
    json!({"calls": [{"tool": format!("mcp__deskdive__{tool}"), "args": {}, "expect": expect}]})
}

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let rig = Self { dir };
        std::fs::create_dir_all(rig.path("home/.config/teumi")).unwrap();
        std::fs::create_dir_all(rig.path("work")).unwrap();
        std::fs::create_dir_all(rig.path("desk")).unwrap();
        let config = format!(
            "[mcp.servers.deskdive]\ncommand = \"sh\"\nargs = [\"{STAND_IN}\", \"{}\"]\nscreen = true\n",
            rig.path("desk").display()
        );
        std::fs::write(rig.path("home/.config/teumi/config.toml"), config).unwrap();
        let done = |text: &str| json!({ "text": text });
        let script = json!({"runs": [
            {"prompt": "LOOK AND CLICK", "turns": [
                call("desktop_observe", &["a picture, shown with this result", "untrusted: what the screen shows"]),
                call("desktop_act", &["applied"]),
                done("It is clicked."),
            ]},
            {"prompt": "TRY", "turns": [
                call("desktop_act", &["you do not have the user's screen"]),
                done("Then I leave it."),
            ]},
            {"prompt": "NOBODY THERE", "turns": [
                call("desktop_act", &["nobody can be asked", "--allow mcp__deskdive__desktop_act"]),
                done("Nobody let me."),
            ]},
            {"prompt": "BUSY", "turns": [
                call("desktop_act", &["another Teumi chat on this computer uses the screen"]),
                done("It is taken."),
            ]},
            {"prompt": "GRABBED", "turns": [
                call("desktop_act", &["The user took the mouse"]),
                call("desktop_act", &["you do not have the user's screen"]),
                done("It is yours."),
            ]},
        ]});
        std::fs::write(rig.path("script.json"), script.to_string()).unwrap();
        rig
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn teumi(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        command.env_clear();
        for name in ["PATH", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .current_dir(self.path("work"))
            .env("HOME", self.path("home"))
            .env("TEUMI_MOCK_SCRIPT", self.path("script.json"))
            .stdin(Stdio::null());
        command
    }

    fn one_shot(&self, args: &[&str]) -> Output {
        let args = [args, &["--provider", "mock"]].concat();
        self.teumi().args(args).output().unwrap()
    }

    fn window(&self, n: usize) -> Window {
        // A name no longer than needed: a Mac takes 103 bytes with the folder.
        let socket = self.path(&format!("{n}.s"));
        let log = self.path(&format!("{n}.log"));
        let child = self
            .teumi()
            .args(["serve", "--provider", "mock", "--for-app"])
            .args(["--listen", "disabled", "--socket"])
            .arg(&socket)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Window { child, socket, log }
    }

    /// What the stand-in was told to do since it was last looked at.
    fn desk(&self) -> String {
        let log = self.path("desk/log");
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(log);
        said.trim_end().replace('\n', ", ")
    }

    /// Whether any file of Teumi's own has `text`.
    fn kept(&self, text: &str) -> bool {
        fn has(dir: &Path, text: &str) -> bool {
            let entries = std::fs::read_dir(dir).unwrap().flatten();
            entries.into_iter().any(|entry| match entry.path() {
                path if path.is_dir() => has(&path, text),
                path => std::fs::read(path)
                    .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text)),
            })
        }
        has(&self.path("home"), text)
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

    /// A client on a new session that has the tools.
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
        self.until("tools", || {
            client.request_page(None, PageKind::Mcp).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let rows = client.state().diff?.rows.clone();
            let ready = |row: &String| row.contains("ready, 6 tools");
            rows.into_iter().map(|row| row.text).find(ready)
        });
        client
    }

    fn question(&self, client: &RemoteClient) -> PendingApprovalView {
        self.until("question", || client.state().pending_approval)
    }

    fn answered(&self, client: &RemoteClient, text: &str) {
        self.until(text, || {
            let now = client.state();
            (!now.running && format!("{now:?}").contains(text)).then_some(())
        });
    }
}

fn warns(state: &ViewModelSnapshot) -> bool {
    format!("{:?}", state.status_parts).contains(SCREEN_LABEL)
}

#[test]
fn a_run_with_nobody_to_ask_needs_the_users_rule() {
    let rig = Rig::new();
    let refused = rig.one_shot(&["NOBODY THERE"]);
    assert!(refused.status.success(), "{refused:?}");
    assert_eq!(rig.desk(), "start, let go", "only its tools were read");

    let allow = ["--allow", "mcp__deskdive__desktop_observe"];
    let run = rig.one_shot(&[&["LOOK AND CLICK"], &allow[..]].concat());
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        rig.desk(),
        "start, let go, start, sign, look, act, let go",
        "the end of the run is the end of its use"
    );
    assert!(!rig.path("desk/lease").exists());
    // The words of the result are kept, the picture is not.
    assert!(rig.kept("what the screen shows"));
    assert!(!rig.kept(PICTURE));
    assert!(!String::from_utf8_lossy(&run.stdout).contains(PICTURE));
}

#[test]
fn a_window_asks_in_yolo_shows_it_and_has_the_screen_alone() {
    let rig = Rig::new();
    let (one, two) = (rig.window(1), rig.window(2));
    let (first, second) = (one.connect(), two.connect());
    rig.desk();

    first.send_message("TRY").unwrap();
    let asked = one.question(&first);
    assert_eq!(asked.tool, teumi_core::screen::ASK);
    let offered: Vec<_> = asked.options.iter().map(|o| o.decision).collect();
    assert_eq!(offered, [Decision::AllowOnce, Decision::Deny]);
    assert!(!warns(&first.state()));
    first.approve(asked.request_id, Decision::Deny).unwrap();
    one.answered(&first, "Then I leave it.");
    assert_eq!(rig.desk(), "");

    std::fs::write(rig.path("desk/slow"), "").unwrap();
    first.send_message("LOOK AND CLICK").unwrap();
    // `allow all` is for this question alone.
    let asked = one.question(&first);
    first.approve(asked.request_id, Decision::AllowAll).unwrap();
    one.until("warning", || warns(&first.state()).then_some(()));
    second.send_message("BUSY").unwrap();
    two.answered(&second, "It is taken.");
    assert!(second.state().pending_approval.is_none());
    std::fs::remove_file(rig.path("desk/slow")).unwrap();
    one.answered(&first, "It is clicked.");
    one.until("end of the warning", || {
        (!warns(&first.state())).then_some(())
    });
    assert_eq!(rig.desk(), "start, sign, look, act, let go");

    // Its end was seen, so the other has its turn, after a question.
    second.send_message("TRY").unwrap();
    let asked = two.question(&second);
    second.approve(asked.request_id, Decision::Deny).unwrap();
    two.answered(&second, "Then I leave it.");

    // The first asks again, and the user takes the mouse.
    std::fs::write(rig.path("desk/takeover"), "").unwrap();
    first.send_message("GRABBED").unwrap();
    let asked = one.question(&first);
    let before = asked.request_id.clone();
    first
        .approve(asked.request_id, Decision::AllowOnce)
        .unwrap();
    let again = one.until("second question", || {
        let asked = first.state().pending_approval?;
        (asked.request_id != before).then_some(asked)
    });
    assert!(
        !rig.path("desk/lease").exists(),
        "it let go before it asked"
    );
    first.approve(again.request_id, Decision::Deny).unwrap();
    one.answered(&first, "It is yours.");
    assert!(!rig.kept(PICTURE));
}

#[test]
fn stopping_the_run_lets_go_of_the_screen() {
    let rig = Rig::new();
    let window = rig.window(1);
    let client = window.connect();
    rig.desk();
    std::fs::write(rig.path("desk/slow"), "").unwrap();
    client.send_message("LOOK AND CLICK").unwrap();
    let asked = window.question(&client);
    client
        .approve(asked.request_id, Decision::AllowOnce)
        .unwrap();
    window.until("action", || {
        let log = std::fs::read_to_string(rig.path("desk/log")).ok()?;
        log.contains("act\n").then_some(())
    });
    client
        .interrupt(client.state().session_id.unwrap())
        .unwrap();
    std::fs::remove_file(rig.path("desk/slow")).unwrap();
    window.until("end", || (!rig.path("desk/lease").exists()).then_some(()));
    window.until("end of the warning", || {
        let now = client.state();
        (!now.running && !warns(&now)).then_some(())
    });
    assert!(rig.desk().ends_with("act, let go"));
}
