//! Chats that earlier releases wrote, opened by this build: with the client of
//! the apps and over ACP. `old_chats/record.py` recorded them with the released
//! programs; run it on each release and add what it writes.
//!
//! Each chat has files made and changed, a command that ended and one that was
//! stopped, a rewind, a restart, since 0.1.21 a summary, and at the end the
//! program was killed in the middle of a command.
//!
//! Known and left out: the app and ACP still show, and tell the model, what
//! `teumi rewind` without `--turn` took back in a shell up to 0.1.22, which
//! noted it beside the log. And a chat that goes back to an older release:
//! 0.1.21 shows parts again that 0.1.22 took back.

#![cfg(unix)]

mod acp_rig;

use acp_rig::app::{complete, on_screen, serve, wait_for};
use acp_rig::{calls, Rig};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The user's messages in each of them.
const SAID: [&str; 8] = [
    "Please make notes with three lines",
    "Now change two to a figure",
    "Please count the lines",
    "Please wait a minute",
    "Never mind. Tell me what is in notes.txt and absent.txt",
    "Then drop three, please",
    "Good, and then? It costs 5 \u{20ac}",
    "Please build it",
];
const NEXT: &str = "Is it built?";

struct Old {
    version: String,
    rig: Rig,
    id: String,
    summed_up: bool,
}

/// Each old chat, in a home of its own as that release left it.
fn all() -> Vec<Old> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/old_chats");
    let entries = std::fs::read_dir(folder).unwrap();
    let mut folders: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    folders.retain(|path| path.is_dir());
    folders.sort();
    assert!(folders.len() > 5, "{folders:?}");
    folders.iter().map(|folder| open(folder)).collect()
}

fn open(folder: &Path) -> Old {
    let version = folder.file_name().unwrap().to_str().unwrap().to_owned();
    let rig = Rig::new(&[]);
    rig.put("notes.txt", "one\n2\nthree\n");
    let work = rig.path("");
    let work = work.parent().unwrap().to_str().unwrap();
    let meta = std::fs::read_to_string(folder.join("chat.meta.json")).unwrap();
    let meta: Value = serde_json::from_str(&meta).unwrap();
    let id = meta["id"].as_str().unwrap().to_owned();
    // The releases up to 0.1.7 were called modron.
    let home = if version == "v0.1.0" {
        ".modron"
    } else {
        ".teumi"
    };
    let sessions = rig.dir.path().join("home").join(home).join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for file in ["chat.jsonl", "chat.meta.json", "chat.rewind"] {
        // From 0.1.23 on a rewind stands in the log itself.
        if file == "chat.rewind" && !folder.join(file).exists() {
            continue;
        }
        let text = std::fs::read_to_string(folder.join(file)).unwrap();
        let to = sessions.join(file.replace("chat", &id));
        std::fs::write(to, text.replace("/WORK", work)).unwrap();
    }
    let log = std::fs::read_to_string(folder.join("chat.jsonl")).unwrap();
    Old {
        summed_up: log.contains(r#""type":"compaction""#),
        version,
        rig,
        id,
    }
}

impl Old {
    /// What the model got when the user went on.
    fn asked(&self) -> Value {
        let asked = self.rig.asked.lock().unwrap();
        let of_the_chat = |r: &&Value| {
            r["tools"].as_array().is_some_and(|t| !t.is_empty())
                && r["messages"].to_string().contains(NEXT)
        };
        asked.iter().find(of_the_chat).expect("a request").clone()
    }

    fn check(&self) {
        let (version, request) = (&self.version, self.asked());
        complete(&request);
        let sent = request["messages"].to_string();
        // The summary stands for what came before it.
        let summary = sent.contains("The user has notes.txt with three lines");
        assert_eq!(summary, self.summed_up, "{version}: {sent}");
        for text in SAID {
            assert!(
                sent.contains(text),
                "{version}: the model is not told `{text}`"
            );
        }
        // The last command was cut off: the model must not take it for done.
        let mut results = request["messages"].as_array().unwrap().iter();
        let last = results.rfind(|m| m["role"] == "tool").unwrap();
        let last = last["content"].to_string();
        assert!(
            last.contains("cut off") || last.contains("interrupted"),
            "{version}: {last}"
        );
        assert_eq!(self.rig.holds("notes.txt").unwrap(), "one\n2\nTHREE\n");
    }

    /// The model looks at the file, changes it and is done.
    fn goes_on(&self) {
        let change = json!({"path": "notes.txt", "old_string": "three", "new_string": "THREE"});
        let turns = [
            calls(&[("read", json!({"path": "notes.txt"}))]),
            calls(&[("edit", change)]),
            json!({"role": "assistant", "content": "Now it is."}),
        ];
        *self.rig.turns.lock().unwrap() = turns.into();
    }
}

#[test]
fn chats_of_earlier_releases_go_on_in_the_app() {
    for old in all() {
        let version = &old.version;
        eprintln!("{version}");
        let (mut server, app) = serve(&old.rig);
        app.attach(old.id.parse().unwrap(), 0).unwrap();
        wait_for("the conversation", || on_screen(&app.state(), SAID[7]));
        let state = app.state();
        for text in SAID {
            assert!(on_screen(&state, text), "{version}: `{text}` is not there");
        }
        let shown = format!("{:?}", state.history);
        assert!(shown.contains("Line two is a figure now."), "{version}");
        old.goes_on();
        app.send_message(NEXT).unwrap();
        wait_for("the answer", || {
            let state = app.state();
            assert_eq!(state.last_error, None, "{version}");
            state.turn_finished == Some(true)
                && format!("{:?}", state.history).contains("Now it is.")
        });
        let _ = (server.kill(), server.wait());
        old.check();
    }
}

#[test]
fn chats_of_earlier_releases_go_on_over_acp() {
    for old in all() {
        let version = &old.version;
        eprintln!("{version}");
        let mut client = old.rig.client(&["--approve-all"]);
        let folder = old.rig.path("");
        let load = json!({"sessionId": old.id, "cwd": folder, "mcpServers": []});
        let answer = client.request("session/load", load);
        assert!(answer.get("error").is_none(), "{version}: {answer}");
        client.session = old.id.clone();
        old.goes_on();
        let (_, stop) = client.prompt(NEXT, &[]);
        assert_eq!(stop, "end_turn", "{version}");
        old.check();
    }
}

#[test]
fn chats_of_earlier_releases_go_on_in_a_shell() {
    for old in all() {
        let version = &old.version;
        eprintln!("{version}");
        let teumi = |args: &[&str]| old.rig.job(&old.rig.program(), args);
        let list = teumi(&["sessions", "list"]);
        assert!(list.contains(SAID[0]), "{version}: {list}");
        let turns = teumi(&["rewind", "--list"]);
        assert!(turns.contains(SAID[7]), "{version}: {turns}");
        // 0.1.0 did not write down where the part that it took back ends.
        if version != "v0.1.0" {
            old.goes_on();
            let by_id = format!("--resume={}", old.id);
            teumi(&["--approve-all", &by_id, NEXT]);
            old.check();
            let asked = old.asked()["messages"].to_string();
            assert!(
                !asked.contains("Line three is gone"),
                "{version}: taken back"
            );
        }
        teumi(&["rewind", "--turn", "2"]);
        let notes = old.rig.holds("notes.txt").unwrap();
        assert_eq!(notes, "one\ntwo\nthree\n", "{version}");
    }
}
