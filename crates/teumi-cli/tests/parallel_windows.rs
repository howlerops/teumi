//! Several windows of Teumi at work at the same time, for one user on one
//! machine: the real `teumi serve` of each, over one home folder. Three of them
//! share a project. The model is scripted, so it costs nothing.
//!
//! The windows start each round together. In a round each one runs a command,
//! remembers something, and changes its own line of a file that all windows of
//! the project change. One of them is killed at work and opened again.
//!
//! `TEUMI_ROUNDS=100` plays a longer one.
//!
//! The end-to-end suite opens the terminal app itself several times (WIN in
//! e2e/README.md), with MCP servers that do not answer or run only once.

#![cfg(unix)]

mod acp_rig;

use acp_rig::app::{complete, on_screen, serve, wait_for};
use acp_rig::{calls, Rig};
use serde_json::{json, Value};
use std::process::Child;
use std::sync::Barrier;
use teumi_mobile_core::RemoteClient;

struct Window {
    name: &'static str,
    rig: Rig,
    server: Child,
    app: RemoteClient,
    session: uuid::Uuid,
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

impl Window {
    fn open(name: &'static str, rig: Rig) -> Self {
        let (server, app) = serve(&rig);
        app.new_session(None).unwrap();
        wait_for("the session", || app.state().session_id.is_some());
        let session = app.state().session_id.unwrap();
        app.attach(session, 0).unwrap();
        wait_for("its model", || !app.state().model.is_empty());
        Self {
            name,
            rig,
            server,
            app,
            session,
        }
    }

    fn say(&self, text: &str, turns: Vec<Value>) {
        *self.rig.turns.lock().unwrap() = turns.into();
        self.app.send_message(text).unwrap();
    }

    fn answered(&self, text: &str) {
        wait_for(&format!("the answer to {text}"), || {
            let state = self.app.state();
            assert_eq!(state.last_error, None, "{text}");
            !state.running && state.turn_finished == Some(true) && on_screen(&state, text)
        });
    }

    fn round(&self, n: u64) {
        let name = self.name;
        let text = format!("{name} round {n}");
        let line = |n| format!("{name}: {n};");
        self.say(
            &text,
            vec![
                calls(&[
                    ("bash", json!({"command": format!("echo {name}-{n} >> ran.log")})),
                    ("read", json!({"path": "shared.txt"})),
                ]),
                calls(&[(
                    "edit",
                    json!({"path": "shared.txt", "old_string": line(n - 1), "new_string": line(n)}),
                )]),
                calls(&[(
                    "remember",
                    json!({"title": format!("Fact {name}-{n}"), "body": format!("{name} learnt {n}")}),
                )]),
                json!({"role": "assistant", "content": format!("{name} did {n}.")}),
            ],
        );
        self.answered(&text);
    }

    /// Killed in the middle of a command, and opened again.
    fn die(&mut self) {
        let begun = self.rig.path("begun");
        let command = json!({"command": "touch begun; sleep 30; echo late >> ran.log"});
        self.say(
            &format!("{} dies", self.name),
            vec![calls(&[("bash", command)])],
        );
        wait_for("the command", || begun.exists());
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        (self.server, self.app) = serve(&self.rig);
        self.app.attach(self.session, 0).unwrap();
        let first = format!("{} round 1", self.name);
        wait_for("the conversation", || {
            let state = self.app.state();
            !state.model.is_empty() && on_screen(&state, &first)
        });
    }
}

#[test]
fn windows_at_work_together_do_not_disturb_each_other() {
    let rounds = std::env::var("TEUMI_ROUNDS").map_or(6, |n| n.parse().unwrap());
    let first = Rig::new(&[]);
    let rigs = [
        ("anna", first.beside("project")),
        ("bert", first.beside("project")),
        ("cleo", first.beside("project")),
        ("dora", first.beside("other")),
    ];
    let start = "anna: 0;\nbert: 0;\ncleo: 0;\ndora: 0;\n";
    for (_, rig) in &rigs {
        rig.put("shared.txt", start);
    }
    let together = Barrier::new(rigs.len());
    let windows: Vec<Window> = std::thread::scope(|scope| {
        let play = |(name, rig)| {
            let together = &together;
            scope.spawn(move || {
                let mut window = Window::open(name, rig);
                for n in 1..=rounds {
                    together.wait();
                    window.round(n);
                    if name == "bert" && n == rounds / 2 {
                        window.die();
                    }
                }
                window
            })
        };
        let running: Vec<_> = rigs.into_iter().map(play).collect();
        let done = running.into_iter().map(|window| window.join().unwrap());
        done.collect()
    });

    for window in &windows {
        let name = window.name;
        let shared = window.rig.holds("shared.txt").unwrap();
        assert!(
            shared.contains(&format!("{name}: {rounds};")),
            "{name}: {shared}"
        );
        let ran = window.rig.holds("ran.log").unwrap();
        for n in 1..=rounds {
            let times = ran.lines().filter(|l| *l == format!("{name}-{n}")).count();
            assert_eq!(times, 1, "{name}-{n}");
        }
        // Each conversation is that of its window alone.
        let asked = window.rig.asked.lock().unwrap();
        let last = asked
            .iter()
            .rfind(|r| !r["tools"].as_array().unwrap().is_empty());
        let last = last.unwrap();
        complete(last);
        let users = last["messages"].as_array().unwrap().iter();
        let users = users
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].to_string());
        let users: Vec<String> = users.filter(|text| text.contains(" round ")).collect();
        assert_eq!(users.len() as u64, rounds, "{users:?}");
        assert!(users.iter().all(|text| text.contains(name)), "{users:?}");
    }

    // What each window remembered is still there, in the memory of its project.
    let memory = windows[0].rig.dir.path().join("home/.teumi/memory");
    let mut remembered = String::new();
    let mut folders = vec![memory];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.file_name().unwrap() == "MEMORY.md" {
                remembered += &std::fs::read_to_string(path).unwrap();
            }
        }
    }
    for window in &windows {
        for n in 1..=rounds {
            let fact = format!("Fact {}-{n}]", window.name);
            assert_eq!(remembered.matches(&fact).count(), 1, "{fact}: {remembered}");
        }
    }
}
