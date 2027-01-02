//! A chat goes on in another folder: the real `teumi serve` with real tools,
//! a one-off job, and an editor over ACP. The model is scripted.

#![cfg(unix)]

mod acp_rig;

use acp_rig::app::{complete, on_screen, serve, serve_with, wait_for};
use acp_rig::{calls, write, Rig, Say};
use serde_json::{json, Value};
use teumi_mobile_core::RemoteClient;

/// A rig with the folders `old` and `new`, two projects.
fn projects() -> (Rig, Rig) {
    let root = Rig::new(&[]);
    let (old, new) = (root.beside("old"), root.beside("new"));
    old.put("AGENTS.md", "Rules of the old one.");
    new.put("AGENTS.md", "Rules of the new one.");
    (old, new)
}

fn say(rig: &Rig, app: &RemoteClient, text: &str, turns: Vec<Value>) {
    *rig.turns.lock().unwrap() = turns.into();
    app.send_message(text).unwrap();
    wait_for(&format!("the answer to {text}"), || {
        let state = app.state();
        assert_eq!(state.last_error, None, "{text}");
        !state.running && state.turn_finished == Some(true) && on_screen(&state, text)
    });
}

/// Waits for `text` as the last line of the conversation or as a note.
fn until_noted(app: &RemoteClient, text: &str) {
    wait_for(text, || {
        let state = app.state();
        assert_eq!(state.last_error, None, "{text}");
        let last = state.history.last().map(|row| format!("{:?}", row.entry));
        let said = [last, state.last_note];
        said.iter().flatten().any(|line| line.contains(text))
    });
}

/// The last request to the model, as one text.
fn last_asked(rig: &Rig) -> String {
    let asked = rig.asked.lock().unwrap();
    let last = asked.last().unwrap();
    complete(last);
    last.to_string()
}

fn file(path: &str) -> Value {
    calls(&[write(path, "made")])
}

fn where_am_i() -> Value {
    calls(&[("bash", json!({"command": "pwd -P > here.txt"}))])
}

#[test]
fn the_work_goes_on_in_the_new_folder() {
    let (old, new) = projects();
    let (mut server, app) = serve(&old);
    app.new_session(None).unwrap();
    wait_for("the session", || app.state().session_id.is_some());
    let session = app.state().session_id.unwrap();
    app.attach(session, 0).unwrap();
    say(&old, &app, "begin", vec![file("one.txt")]);
    assert!(last_asked(&old).contains("Rules of the old one."));

    app.move_session(session, "../new".into()).unwrap();
    until_noted(&app, "this chat works in");
    assert!(app.state().folder.unwrap().ends_with("/new"));
    say(&old, &app, "go on", vec![where_am_i(), file("two.txt")]);
    let new_path = new.path("").display().to_string();
    let new_path = new_path.trim_end_matches('/');
    assert_eq!(new.holds("here.txt").unwrap().trim_end(), new_path);
    assert!(new.holds("two.txt").is_some() && old.holds("two.txt").is_none());
    let asked = last_asked(&old);
    assert!(asked.contains("The user moved this chat"), "{asked}");
    assert!(asked.contains("Rules of the new one."), "{asked}");
    assert!(!asked.contains("Rules of the old one."), "{asked}");
    let folder = || {
        let state = app.state();
        let row = state.sessions.iter().find(|row| row.id == session)?;
        row.working_dir.clone()
    };
    app.list_sessions().unwrap();
    wait_for("its row", || folder().as_deref() == Some(new_path));

    // Opened again by a server of the old folder, it is still there.
    server.kill().unwrap();
    server.wait().unwrap();
    let (mut server, app) = serve(&old);
    app.attach(session, 0).unwrap();
    wait_for("the conversation", || on_screen(&app.state(), "go on"));
    say(&old, &app, "third", vec![file("three.txt")]);
    assert!(new.holds("three.txt").is_some() && old.holds("three.txt").is_none());
    assert_eq!(last_asked(&old).matches("moved this chat").count(), 1);

    // A rewind to before the move puts back what was changed here, leaves the
    // other folder alone and says so; the chat stays, and is told again.
    app.request_rewind_points().unwrap();
    wait_for("the points", || !app.state().rewinds.is_empty());
    let first = app.state().rewinds.last().unwrap().clone();
    app.rewind(first.at, true, true).unwrap();
    until_noted(&app, "rewound");
    assert!(new.holds("two.txt").is_none() && new.holds("three.txt").is_none());
    assert!(old.holds("one.txt").is_some());
    let note = app.state().last_note.unwrap();
    assert!(note.contains("one.txt"), "{note}");
    say(&old, &app, "afresh", vec![where_am_i()]);
    assert_eq!(new.holds("here.txt").unwrap().trim_end(), new_path);

    // Its folder is gone: it goes on where the server is, and knows.
    server.kill().unwrap();
    server.wait().unwrap();
    std::fs::remove_dir_all(new.path("")).unwrap();
    let (mut server, app) = serve(&old);
    app.attach(session, 0).unwrap();
    wait_for("the conversation", || on_screen(&app.state(), "afresh"));
    say(&old, &app, "back", vec![where_am_i()]);
    assert!(old.holds("here.txt").unwrap().trim_end().ends_with("/old"));
    let asked = last_asked(&old);
    assert!(asked.contains("opened in another folder"), "{asked}");
    server.kill().unwrap();
    server.wait().unwrap();
}

/// A one-off job, a rewind and a copy of a moved chat follow it.
#[test]
fn the_command_line_finds_it_there() {
    let (old, new) = projects();
    let (mut server, app) = serve(&old);
    app.new_session(None).unwrap();
    wait_for("the session", || app.state().session_id.is_some());
    let session = app.state().session_id.unwrap();
    app.attach(session, 0).unwrap();
    say(&old, &app, "begin", vec![]);
    app.move_session(session, "../new".into()).unwrap();
    until_noted(&app, "this chat works in");
    app.fork_session(session).unwrap();
    let copy = || {
        app.state()
            .sessions
            .iter()
            .map(|row| row.id)
            .find(|id| *id != session)
    };
    wait_for("the copy", || {
        app.list_sessions().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        copy().is_some()
    });
    let copy = copy().unwrap();
    app.attach(copy, 0).unwrap();
    wait_for("the copy's text", || {
        let state = app.state();
        state.session_id == Some(copy) && !state.model.is_empty() && on_screen(&state, "begin")
    });
    say(&old, &app, "copy", vec![file("copy.txt")]);
    assert!(new.holds("copy.txt").is_some() && old.holds("copy.txt").is_none());
    server.kill().unwrap();
    server.wait().unwrap();

    let program = old.command(&[]);
    let resume = format!("--resume={session}");
    *old.turns.lock().unwrap() = vec![file("job.txt")].into();
    old.job(&program, &["--yolo", &resume, "go on"]);
    assert!(new.holds("job.txt").is_some() && old.holds("job.txt").is_none());
    let id = session.to_string();
    old.job(&program, &["rewind", "--session", &id]);
    assert!(new.holds("job.txt").is_none());

    // Another folder that is named wins, and the model hears of it.
    *old.turns.lock().unwrap() = vec![file("named.txt")].into();
    let here = old.path("").display().to_string();
    old.job(
        &program,
        &["--yolo", "--working-dir", &here, &resume, "and here"],
    );
    assert!(old.holds("named.txt").is_some() && new.holds("named.txt").is_none());
    assert!(last_asked(&old).contains("opened in another folder"));
}

/// An editor names the folder itself: loading the session with another one is
/// the move.
#[test]
fn an_editor_moves_it_by_loading_it_elsewhere() {
    let (old, new) = projects();
    let ask = ["--approval-mode", "ask"];
    let mut client = old.client(&ask);
    client.prompt("one", &[]);
    let session = client.session.clone();
    let load = json!({"sessionId": session, "cwd": new.path(""), "mcpServers": []});
    let loaded = client.request("session/load", load);
    assert!(loaded["result"].is_object(), "{loaded}");
    *old.turns.lock().unwrap() = vec![where_am_i()].into();
    client.prompt("two", &[Say::Yes]);
    assert!(new.holds("here.txt").unwrap().trim_end().ends_with("/new"));
    client.prompt("three", &[]);
    let asked = last_asked(&old);
    assert_eq!(asked.matches("opened in another folder").count(), 1);
    assert!(asked.contains("Rules of the new one."), "{asked}");
}

/// Each project's tool servers start only where the user trusts them.
#[test]
fn the_tool_servers_are_those_trusted_in_the_new_folder() {
    let (old, new) = projects();
    // It notes that it was started, and is no MCP server.
    let server = |rig: &Rig, name: &str| {
        let ran = rig.path(&format!("{name}.ran")).display().to_string();
        json!({"command": "sh", "args": ["-c", format!("echo ran >> '{ran}'; exit 1")]})
    };
    let servers = json!({"firstborn": server(&old, "firstborn")});
    old.put(".mcp.json", &json!({"mcpServers": servers}).to_string());
    let servers = json!({"theirs": server(&new, "theirs"), "other": server(&new, "other")});
    new.put(".mcp.json", &json!({"mcpServers": servers}).to_string());
    old.job(&old.command(&[]), &["mcp", "trust", "firstborn"]);
    new.job(&new.command(&[]), &["mcp", "trust", "theirs"]);

    let (mut server, app) = serve_with(&old, &["--approve-all"]);
    wait_for("the first server", || old.holds("firstborn.ran").is_some());
    app.new_session(None).unwrap();
    wait_for("the session", || app.state().session_id.is_some());
    let session = app.state().session_id.unwrap();
    app.attach(session, 0).unwrap();
    say(&old, &app, "begin", vec![]);
    assert!(last_asked(&old).contains("firstborn"));
    app.move_session(session, "../new".into()).unwrap();
    until_noted(&app, "this chat works in");
    wait_for("the trusted one", || new.holds("theirs.ran").is_some());
    say(&old, &app, "go on", vec![]);
    assert!(new.holds("other.ran").is_none(), "it was never trusted");
    let asked = last_asked(&old);
    assert!(!asked.contains("firstborn"), "{asked}");
    server.kill().unwrap();
    server.wait().unwrap();
}
