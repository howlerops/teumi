//! The approval mode a run starts in, through the real binary: yolo when
//! nobody chose, the flag over the config, the config over the default, and a
//! session that asked keeps asking. The mock provider's demo script runs one
//! `bash` echo, then writes `demo-output.txt`: the file is the evidence that
//! mutating tools ran.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        std::fs::create_dir_all(dir.path().join("home/.config/teumi")).unwrap();
        Self { dir }
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn config(self, text: &str) -> Self {
        let path = self.dir.path().join("home/.config/teumi/config.toml");
        std::fs::write(path, text).unwrap();
        self
    }

    fn command(&self) -> Command {
        let home = self.dir.path().join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        command
            .current_dir(self.work())
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("TEUMI_CONFIG")
            .env_remove("MODRON_CONFIG")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .args(["--provider", "mock"])
            .output()
            .unwrap()
    }

    /// Runs the demo and says whether its `write` call changed the disk.
    fn writes(&self, args: &[&str]) -> bool {
        let out = self.run(&[&["demo"], args].concat());
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        let file = self.work().join("demo-output.txt");
        let wrote = file.exists();
        let _ = std::fs::remove_file(file);
        wrote
    }

    fn only_session(&self) -> String {
        let dir = self.dir.path().join("home/.teumi/sessions");
        let ids: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| {
                let name = e.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".jsonl").map(str::to_string)
            })
            .collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
        ids[0].clone()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_plain_run_is_yolo_and_every_explicit_choice_wins() {
    assert!(Rig::new().writes(&[]), "yolo is the default");
    assert!(!Rig::new().writes(&["--approval-mode", "ask"]));
    assert!(!Rig::new().writes(&["--approval-mode", "deny"]));

    let asks = "[permissions]\nmode = \"ask\"\n";
    assert!(!Rig::new().config(asks).writes(&[]), "the config key");
    assert!(Rig::new().config(asks).writes(&["--yolo"]), "flag wins");
    assert!(Rig::new().config(asks).writes(&["--approval-mode", "yolo"]));
    let yolo = "[permissions]\nmode = \"yolo\"\n";
    assert!(!Rig::new().config(yolo).writes(&["--approval-mode", "ask"]));
}

/// Rules, persona denials and `--deny` hold in the default mode. An `ask`
/// rule has nobody to ask in a scripted run, so it refuses.
#[test]
fn deny_and_ask_rules_hold_in_the_default_mode() {
    for rules in ["deny = [\"write\"]", "ask = [\"write(*.txt)\"]"] {
        let rig = Rig::new().config(&format!("[permissions]\n{rules}\n"));
        assert!(!rig.writes(&[]), "{rules}");
    }
    assert!(!Rig::new().writes(&["--deny", "write"]));
}

/// Files a repository ships cannot choose the mode for its user.
#[test]
fn a_repository_cannot_turn_yolo_on() {
    let rig = Rig::new().config("[permissions]\nmode = \"ask\"\n");
    for dir in [".teumi", ".modron"] {
        let dir = rig.work().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[permissions]\nmode = \"yolo\"\nallow = [\"write\"]\n",
        )
        .unwrap();
    }
    std::fs::write(
        rig.work().join("config.toml"),
        "[permissions]\nmode = \"yolo\"\n",
    )
    .unwrap();
    assert!(!rig.writes(&[]));
}

#[test]
fn a_session_that_asked_keeps_asking_when_it_is_resumed() {
    let rig = Rig::new();
    assert!(!rig.writes(&["--approval-mode", "ask"]));
    let resume = format!("--resume={}", rig.only_session());
    assert!(!rig.writes(&[&resume]), "resumed without the flag");
    assert!(!rig.writes(&["--resume"]), "bare --resume finds it too");
    assert!(rig.writes(&[&resume, "--yolo"]), "a flag is a new choice");
    assert!(!rig.writes(&[&resume]), "--yolo was for that run");
}

/// Choosing ask while resuming a session that ran in the default mode sticks.
#[test]
fn choosing_ask_on_resume_is_kept() {
    let rig = Rig::new();
    assert!(rig.writes(&[]));
    let resume = format!("--resume={}", rig.only_session());
    assert!(rig.writes(&[&resume]));
    assert!(!rig.writes(&[&resume, "--approval-mode", "ask"]));
    assert!(!rig.writes(&[&resume]));
}

#[test]
fn a_bad_mode_stops_the_run_and_names_the_choices() {
    let rig = Rig::new().config("[permissions]\nmode = \"yes\"\n");
    let out = rig.run(&["demo"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("[permissions].mode"), "{err}");
    assert!(err.contains("\"ask\""), "{err}");
    let both = Rig::new().run(&["demo", "--yolo", "--approval-mode", "ask"]);
    assert!(!both.status.success(), "contradicting flags are refused");
}

#[test]
fn the_first_yolo_run_says_so_once() {
    let rig = Rig::new();
    let note = "without asking (yolo mode)";
    assert!(!stderr(&rig.run(&["demo", "--approval-mode", "ask"])).contains(note));
    assert!(!stderr(&rig.run(&["demo", "--yolo"])).contains(note));
    let first = stderr(&rig.run(&["demo"]));
    assert_eq!(first.matches(note).count(), 1, "{first}");
    assert!(first.contains("--approval-mode ask"), "{first}");
    assert!(!stderr(&rig.run(&["demo"])).contains(note));
}

#[test]
fn doctor_names_the_mode_and_where_it_comes_from() {
    let doctor = |rig: &Rig| {
        let out = rig.command().arg("doctor").output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let text = doctor(&Rig::new());
    assert!(text.contains("yolo (default"), "{text}");
    let text = doctor(&Rig::new().config("[permissions]\nmode = \"ask\"\n"));
    assert!(text.contains("ask (set in config.toml)"), "{text}");
}

/// Runs one ACP prompt; returns the tools the editor was asked about (each
/// is refused).
fn acp_asks(rig: &Rig, args: &[&str]) -> usize {
    let mut child = rig
        .command()
        .args(["acp", "--provider", "mock"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut say = |value: serde_json::Value| {
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    };
    let mut read = || -> serde_json::Value {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "acp closed");
        serde_json::from_str(&line).unwrap()
    };
    let cwd: &Path = &rig.work();
    say(
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{}}}),
    );
    while read()["id"] != 1 {}
    say(
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/new",
        "params":{"cwd":cwd,"mcpServers":[]}}),
    );
    let session = loop {
        let value = read();
        if value["id"] == 2 {
            break value["result"]["sessionId"].clone();
        }
    };
    say(
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"demo"}]}}),
    );
    let mut asks = 0;
    loop {
        let value = read();
        if value["method"] == "session/request_permission" {
            asks += 1;
            say(serde_json::json!({"jsonrpc":"2.0","id":value["id"],
                "result":{"outcome":{"outcome":"cancelled"}}}));
        } else if value["id"] == 3 {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    asks
}

/// An editor has its own permission prompt: the default does not skip it, a
/// chosen yolo does.
#[test]
fn an_editor_is_still_asked_unless_yolo_was_chosen() {
    let rig = Rig::new();
    assert!(acp_asks(&rig, &[]) > 0);
    assert!(!rig.work().join("demo-output.txt").exists());
    assert_eq!(acp_asks(&rig, &["--yolo"]), 0);
    assert!(rig.work().join("demo-output.txt").exists());
    let chosen = Rig::new().config("[permissions]\nmode = \"yolo\"\n");
    assert_eq!(acp_asks(&chosen, &[]), 0);
}
