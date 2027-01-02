//! Mistakes that come back (`lessons`), in the real program with a scripted
//! model: over ACP, in the apps, and with a sub-agent.

#![cfg(unix)]

mod acp_rig;

use acp_rig::app::{on_screen, serve, wait_for};
use acp_rig::*;
use serde_json::{json, Value};
use teumi_mobile_core::view::PendingApprovalView;
use teumi_mobile_core::RemoteClient;
use teumi_protocol::Decision;

const LESSON: &str =
    "In this project run `make check`, not `make test`: there is no such script or target.";
const ARGS: [&str; 2] = ["--no-mcp", "--approve-all"];

fn bash(command: &str) -> (&'static str, Value) {
    ("bash", json!({"command": command}))
}

/// A project whose tests run with `make check`, and a model that always tries
/// `make test` first.
fn rig(config: &str) -> Rig {
    let rig = Rig::new(&[]);
    rig.put("Makefile", "check:\n\t@echo 3 passed\n");
    let config = format!("{config}\n[pair]\nenabled = false\n");
    rig.put("../home/.config/teumi/config.toml", &config);
    rig
}

fn plan(rig: &Rig, turns: &[Value]) {
    rig.turns.lock().unwrap().extend(turns.iter().cloned());
}

fn mistake(rig: &Rig) {
    let turns = ["make test", "make check"].map(|command| calls(&[bash(command)]));
    plan(rig, &turns);
}

/// One chat in which the mistake comes up: the questions that were asked.
fn chat(rig: &Rig, says: &[Say]) -> Vec<Value> {
    mistake(rig);
    let (asked, stop) = rig.client(&ARGS).prompt("run the tests", says);
    assert_eq!(stop, json!("end_turn"));
    asked
}

fn memory(rig: &Rig) -> String {
    rig.job(&rig.command(&[]), &["memory", "list"])
}

/// What the last chat told the model before the first message.
fn system(rig: &Rig) -> String {
    let asked = rig.asked.lock().unwrap();
    asked.last().unwrap()["messages"][0]["content"].to_string()
}

#[test]
fn the_third_chat_asks_and_the_next_one_knows() {
    let rig = rig("");
    assert_eq!(chat(&rig, &[]).len(), 0);
    assert_eq!(chat(&rig, &[]).len(), 0);
    assert!(
        memory(&rig).contains("make test: failed in 2 chats, make check works"),
        "{}",
        memory(&rig)
    );
    let requests = rig.asked.lock().unwrap().len();
    let asked = chat(&rig, &[Yes]);
    assert_eq!(asked.len(), 1);
    // As a change to what steers the agent, which goes before a person.
    assert_eq!(
        marker(&asked[0])["file"],
        "what Teumi remembers of this project"
    );
    assert_eq!(marker(&asked[0])["timeoutMs"], 120_000);
    let call = &asked[0]["params"]["toolCall"];
    assert_eq!(call["content"][0]["newText"], format!("{LESSON}\n"));
    assert!(call["title"]
        .as_str()
        .unwrap()
        .starts_with("Remember for the next chats"));
    // No model was asked about it, and the running chat did not hear of it.
    assert_eq!(rig.asked.lock().unwrap().len(), requests + 3);
    assert!(!system(&rig).contains(LESSON));
    assert!(memory(&rig).contains("run make check, not make test"));

    assert_eq!(chat(&rig, &[]).len(), 0, "asked once");
    let told = serde_json::to_string(LESSON).unwrap();
    assert!(
        system(&rig).contains(told.trim_matches('"')),
        "{}",
        system(&rig)
    );
}

/// The run that works writes a cache that is in the project's git: no edit.
#[test]
fn a_mistake_in_how_the_tests_are_started_counts_too() {
    let rig = rig("");
    rig.put("src/shop.py", "ONE = 1\n");
    rig.put("tests/__init__.py", "");
    let test = "import unittest, shop\nopen('last.txt', 'a').write('x')\n\n\n\
                class T(unittest.TestCase):\n    def test(self):\n        \
                self.assertEqual(shop.ONE, 1)\n";
    rig.put("tests/test_shop.py", test);
    rig.put("last.txt", "");
    let git = |args: &[&str]| {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
        let done = git.args(args).current_dir(rig.path("")).output().unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "one"]);
    for n in 1..=3 {
        let ways = ["python3 -m unittest", "PYTHONPATH=src python3 -m unittest"];
        plan(&rig, &ways.map(|command| calls(&[bash(command)])));
        let (asked, _) = rig.client(&ARGS).prompt("run the tests", &[Yes]);
        let told = rig.told_model();
        assert_eq!(asked.len(), usize::from(n == 3), "chat {n}: {told}");
    }
    let fix = "run PYTHONPATH=src python3 -m unittest, not python3 -m unittest";
    assert!(memory(&rig).contains(fix), "{}", memory(&rig));
}

#[test]
fn a_no_keeps_nothing_and_is_not_asked_again() {
    let rig = rig("");
    (0..2).for_each(|_| drop(chat(&rig, &[])));
    assert_eq!(chat(&rig, &[No]).len(), 1);
    assert_eq!(chat(&rig, &[]).len(), 0);
    assert!(memory(&rig).starts_with("no memory for this workspace yet"));
}

#[test]
fn a_run_that_is_stopped_at_the_question_has_not_answered_it() {
    let rig = rig("");
    (0..2).for_each(|_| drop(chat(&rig, &[])));
    mistake(&rig);
    let (asked, stop) = rig.client(&ARGS).prompt("run the tests", &[Stop]);
    assert_eq!((asked.len(), stop), (1, json!("cancelled")));
    assert!(!memory(&rig).contains("run make check"));
    assert_eq!(chat(&rig, &[Yes]).len(), 1, "asked again");
    assert!(memory(&rig).contains("run make check"));
}

#[test]
fn a_client_without_a_person_is_not_asked_and_saves_nothing() {
    let rig = rig("");
    for _ in 0..4 {
        mistake(&rig);
        let mut client = rig.start(&ARGS, json!({}), None);
        let (asked, _) = client.prompt("run the tests", &[]);
        assert_eq!(asked.len(), 0);
    }
    let told = memory(&rig);
    assert!(
        told.contains("failed in 4 chats") && !told.contains("run make check"),
        "{told}"
    );
}

#[test]
fn it_can_be_switched_off() {
    let rig = rig("lessons = false");
    (0..4).for_each(|_| assert_eq!(chat(&rig, &[]).len(), 0));
    assert!(!memory(&rig).contains("make"), "{}", memory(&rig));
}

#[test]
fn what_a_sub_agent_runs_into_counts_for_its_chat() {
    let rig = rig("");
    for n in 1..=3 {
        plan(
            &rig,
            &[
                calls(&[("delegate", json!({"task": "run the tests"}))]),
                calls(&[bash("make test")]),
                calls(&[bash("make check")]),
            ],
        );
        let (asked, _) = rig.client(&ARGS).prompt("have the tests run", &[Yes]);
        assert_eq!(
            asked.len(),
            usize::from(n == 3),
            "chat {n}: {}",
            rig.told_model()
        );
    }
    assert!(memory(&rig).contains("run make check, not make test"));
    // The next one knows: it is given none of the other facts.
    plan(
        &rig,
        &[calls(&[("delegate", json!({"task": "run the tests"}))])],
    );
    rig.client(&ARGS).prompt("have the tests run", &[]);
    let asked = rig.asked.lock().unwrap();
    let child = &asked[asked.len() - 2]["messages"][0]["content"];
    assert!(child.as_str().unwrap().contains(LESSON), "{child}");
}

/// A message in a new chat of the app, up to the question.
fn until_asked(rig: &Rig, app: &RemoteClient) -> PendingApprovalView {
    mistake(rig);
    app.submit(None, "run the tests").unwrap();
    wait_for("the question", || app.state().pending_approval.is_some());
    app.state().pending_approval.unwrap()
}

fn end(app: &RemoteClient) {
    wait_for("the end", || {
        let state = app.state();
        !state.running && state.pending_approval.is_none()
    });
}

#[test]
fn the_apps_ask_with_a_yes_and_a_no_whatever_was_allowed() {
    let rig = rig("");
    (0..2).for_each(|_| drop(chat(&rig, &[])));
    let (mut server, app) = serve(&rig);
    let asked = until_asked(&rig, &app);
    assert_eq!(asked.tool, teumi_core::lessons::ASK);
    let start = "In this project run `make check`, not `make test`";
    assert!(
        asked.args_summary.starts_with(start),
        "{}",
        asked.args_summary
    );
    assert_eq!(asked.arguments["lesson"], LESSON);
    assert_eq!(asked.options.len(), 2);

    // Words in its place go on with the chat, and answer nothing.
    app.steer("one more thing").unwrap();
    app.approve(&asked.request_id, Decision::Deny).unwrap();
    end(&app);
    wait_for("the words", || on_screen(&app.state(), "one more thing"));
    assert!(!memory(&rig).contains("run make check"));

    // The next chat with it asks again. An "allow all" is a yes to this alone.
    let _ = server.kill();
    let _ = server.wait();
    let (mut server, app) = serve(&rig);
    let asked = until_asked(&rig, &app);
    app.approve(&asked.request_id, Decision::AllowAll).unwrap();
    end(&app);
    assert!(memory(&rig).contains("run make check, not make test"));
    let _ = server.kill();
    let _ = server.wait();
}
