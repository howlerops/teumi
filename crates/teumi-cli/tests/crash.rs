//! Teumi is killed (SIGKILL, so nothing is cleaned up) in the middle of a
//! turn, and a new process goes on with the session. What must hold wherever
//! the kill lands: the log opens, the user's words and every finished step are
//! there, the model is told which step was cut off, the next request is one
//! that a provider accepts, and nothing runs a second time by itself.

#![cfg(unix)]

mod acp_rig;

use acp_rig::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Sends a prompt without waiting for its end.
fn begin(client: &mut Client, text: &str) {
    let prompt = json!([{"type": "text", "text": text}]);
    let params = json!({"sessionId": client.session, "prompt": prompt});
    client.send(json!({"jsonrpc": "2.0", "id": 900, "method": "session/prompt", "params": params}));
}

fn wait_until(what: &str, holds: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !holds() {
        assert!(Instant::now() < end, "never came: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Kills `client`'s process and opens its session in a new one.
fn after_a_crash(rig: &Rig, mut client: Client, args: &[&str]) -> Client {
    client.child.kill().unwrap();
    client.child.wait().unwrap();
    let session = client.session.clone();
    drop(client);
    let mut client = rig.client(args);
    let load = json!({"sessionId": session, "cwd": rig.path(""), "mcpServers": []});
    let answer = client.request("session/load", load);
    assert!(answer["result"].is_object(), "{answer}");
    client.session = session;
    client
}

/// The messages of the last request, checked for what providers refuse: a
/// call without its result, or a result without its call.
fn last_request(rig: &Rig) -> Vec<Value> {
    let asked = rig.asked.lock().unwrap();
    let messages = asked.last().unwrap()["messages"].as_array().unwrap();
    let mut open: Vec<&Value> = Vec::new();
    for message in messages {
        if message["role"] == "tool" {
            let of = open.iter().position(|id| **id == message["tool_call_id"]);
            open.remove(of.unwrap_or_else(|| panic!("a result without its call: {message}")));
            continue;
        }
        assert!(open.is_empty(), "calls without a result: {open:?}");
        let calls = message["tool_calls"].as_array().into_iter().flatten();
        open.extend(calls.map(|call| &call["id"]));
    }
    assert!(open.is_empty(), "calls without a result: {open:?}");
    messages.clone()
}

fn has(messages: &[Value], text: &str) -> bool {
    messages.iter().any(|m| m.to_string().contains(text))
}

const YOLO: [&str; 1] = ["--approve-all"];

#[test]
fn killed_during_a_command_the_finished_steps_stay_and_nothing_runs_again() {
    let long = "echo started >> ran.txt; sleep 10; echo ended >> ran.txt";
    let rig = Rig::new(&[
        calls(&[
            write("first.txt", "one"),
            ("bash", json!({"command": "echo step-one-output"})),
        ]),
        calls(&[
            ("bash", json!({"command": "echo saved-by-then"})),
            ("bash", json!({"command": long})),
            write("last.txt", "never"),
        ]),
    ]);
    let mut client = rig.client(&YOLO);
    begin(&mut client, "move the pears");
    wait_until("the command", || rig.holds("ran.txt").is_some());

    let mut client = after_a_crash(&rig, client, &YOLO);
    // Opening the session starts nothing.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(rig.asked.lock().unwrap().len(), 2);
    client.prompt("go on with plums", &[]);
    let messages = last_request(&rig);
    let expected = [
        "move the pears",
        "step-one-output",
        "saved-by-then",
        "It may have done some or all of its work",
        "It changed nothing",
        "go on with plums",
    ];
    for text in expected {
        assert!(has(&messages, text), "{text} is gone: {messages:#?}");
    }
    assert_eq!(rig.holds("last.txt"), None);
    assert_eq!(rig.holds("ran.txt").unwrap(), "started\n");
    assert_eq!(rig.holds("first.txt").unwrap(), "one");
}

#[test]
fn a_command_that_outlived_the_crash_is_named_with_how_to_stop_it() {
    let rig = Rig::new(&[calls(&[(
        "bash",
        json!({"command": "echo $$ > pid.txt; sleep 30; echo ended > ran.txt"}),
    )])]);
    let noted = || {
        let sessions = rig.dir.path().join("home/.teumi/sessions");
        let files = std::fs::read_dir(sessions).into_iter().flatten().flatten();
        let mut texts = files.filter_map(|file| std::fs::read_to_string(file.path()).ok());
        texts.any(|text| text.contains("command_started"))
    };
    let mut client = rig.client(&YOLO);
    begin(&mut client, "start the pears");
    wait_until("the note of the command", noted);

    let mut client = after_a_crash(&rig, client, &YOLO);
    client.prompt("go on with plums", &[]);
    let messages = last_request(&rig);
    let pid = rig.holds("pid.txt").unwrap();
    let pid = pid.trim();
    let stop = format!("kill -- -{pid}");
    assert!(
        has(&messages, "from before still running]"),
        "{messages:#?}"
    );
    assert!(has(&messages, &stop), "{messages:#?}");
    // It says so once.
    client.prompt("and the figs", &[]);
    let told = last_request(&rig);
    let told = told.iter().filter(|m| m.to_string().contains(&stop));
    assert_eq!(told.count(), 1);

    let stopped = std::process::Command::new("sh")
        .args(["-c", &stop])
        .status();
    assert!(stopped.unwrap().success(), "it did still run");
    assert_eq!(rig.holds("ran.txt"), None);
}

#[test]
fn killed_while_a_question_waits_nothing_is_done_without_an_answer() {
    let rig = Rig::new(&[calls(&[write("asked.txt", "never")])]);
    let ask = ["--approval-mode", "ask"];
    let mut client = rig.client(&ask);
    begin(&mut client, "write the pears down");
    while client.next()["method"] != "session/request_permission" {}

    let mut client = after_a_crash(&rig, client, &ask);
    let (asked, stop) = client.prompt("go on with plums", &[]);
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(stop, "end_turn");
    let messages = last_request(&rig);
    assert!(has(&messages, "write the pears down") && has(&messages, "go on with plums"));
    assert!(
        has(&messages, "This call was cut off before"),
        "{messages:#?}"
    );
    assert_eq!(rig.holds("asked.txt"), None);
}

#[test]
fn killed_again_and_again_a_session_still_opens() {
    let hang = |n: u32| {
        let command = format!("echo {n} >> ran.txt; sleep 10");
        calls(&[("bash", json!({ "command": command }))])
    };
    let rig = Rig::new(&[hang(1), hang(2), hang(3)]);
    let mut client = rig.client(&YOLO);
    for n in 1..=3 {
        begin(&mut client, &format!("message {n}"));
        wait_until("the command", || {
            rig.holds("ran.txt")
                .is_some_and(|ran| ran.lines().count() == n)
        });
        client = after_a_crash(&rig, client, &YOLO);
    }
    client.prompt("the last message", &[]);
    let messages = last_request(&rig);
    for text in ["message 1", "message 2", "message 3", "the last message"] {
        assert!(has(&messages, text), "{text} is gone: {messages:#?}");
    }
    assert_eq!(rig.holds("ran.txt").unwrap(), "1\n2\n3\n");
}
