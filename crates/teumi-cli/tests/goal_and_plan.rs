//! Goals and the review of a plan in the real program, with a scripted model:
//! in a one-off job and in an editor (ACP), over `/compact` and a new start.

#![cfg(unix)]

mod acp_rig;

use acp_rig::*;
use serde_json::{json, Value};

const MOCK: [&str; 3] = ["--provider", "mock", "--approve-all"];

struct Scripted(Rig);

impl Scripted {
    fn new(script: Value) -> Self {
        let rig = Rig::new(&[]);
        rig.put("../script.json", &format!("{script:#}"));
        Self(rig)
    }

    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut command = self.0.command(args);
        command.env("TEUMI_MOCK_SCRIPT", self.0.path("../script.json"));
        command
    }

    fn client(&self) -> Client {
        let asks = json!({"_meta": {MARKER: true}});
        self.0.connect(self.command(&MOCK), asks)
    }

    /// The same session in a program that has just started: what it tells of it.
    fn opened_again(&self, client: Client) -> (Client, Vec<Value>) {
        let session = client.session.clone();
        drop(client);
        let mut client = self.client();
        let load = json!({"sessionId": session, "cwd": self.0.path(""), "mcpServers": []});
        client.send(json!({"jsonrpc": "2.0", "id": 90, "method": "session/load", "params": load}));
        let mut told = Vec::new();
        while told.last().is_none_or(|m: &Value| m["id"] != 90) {
            told.push(client.next());
        }
        client.session = session;
        (client, told)
    }
}

fn write(path: &str) -> Value {
    json!({"calls": [{"tool": "write", "args": {"path": path, "content": "x"}}]})
}

fn run(prompt: &str, turns: &[Value]) -> Value {
    json!({"prompt": prompt, "turns": turns})
}

fn says(text: &str) -> Value {
    json!({ "text": text })
}

/// A model that stops early, claims too early, and is right in the end.
fn two_files() -> Value {
    let look = |ok: &str| {
        let args = json!({"command": "test -f b.txt"});
        json!({"calls": [{"tool": "bash", "args": args, "expect": [ok]}]})
    };
    let missing = "VERDICT: NEEDS_FIX\n- there is no b.txt. Seen: test -f b.txt fails";
    json!({
        "summary": "TASK: two files. OPEN ITEMS: b.txt.",
        "runs": [
            run("both files exist", &[write("a.txt"), says("I made a.txt.")]),
            run("Goal not reported as met:", &[
                json!({"calls": [{"tool": "read", "args": {"path": "a.txt"}}]}),
                says("Both are there.\n\nGOAL COMPLETE"),
            ]),
            run("Both are there.\n\nIs the goal met?", &[look("exit code: 1"), says(missing)]),
            run("Goal check: not met yet.", &[write("b.txt"), says("Now both are.\n\nGOAL COMPLETE")]),
            run("Now both are.\n\nIs the goal met?", &[look("exit code: 0"), says("VERDICT: PASS")]),
        ]
    })
}

const MET: &str = "Goal met: a reviewer who had not seen the work checked it.";

#[test]
fn a_job_with_a_goal_goes_on_until_the_reviewer_agrees() {
    for args in [
        vec!["--goal", "both files exist", "Set it up: both files exist"],
        vec!["/goal both files exist"],
    ] {
        let script = Scripted::new(two_files());
        let out = script
            .0
            .job(&script.command(&[]), &[&MOCK, &args[..]].concat());
        assert!(out.starts_with("Now both are.\n"), "{out}");
        assert!(!out.contains("GOAL COMPLETE"), "{out}");
        assert!(script.0.holds("a.txt").is_some() && script.0.holds("b.txt").is_some());
    }
}

#[test]
fn an_editor_gets_one_answer_for_a_goal() {
    let script = Scripted::new(two_files());
    let mut client = script.client();
    let (_, stop) = client.prompt("/goal both files exist", &[]);
    assert_eq!(stop, "end_turn");
    let all = said(&client.others);
    assert!(all.starts_with("I made a.txt."), "{all}");
    assert!(
        all.ends_with(&format!("Now both are.\n\n\n{MET}")),
        "{all:?}"
    );
    assert!(!all.contains("GOAL COMPLETE"), "{all}");
    assert!(script.0.holds("b.txt").is_some());

    let (mut client, told) = script.opened_again(client);
    let again = said(&told);
    assert!(again.contains("Now both are."), "{again}");
    assert!(!again.contains("GOAL COMPLETE"), "{again}");
    client.prompt("/goal", &[]);
    assert!(said(&client.others).starts_with("No goal is set."));
}

/// The goal is the session's: it holds until it is met or taken off.
#[test]
fn a_goal_that_waits_for_the_user_is_kept() {
    let script = Scripted::new(json!({
        "summary": "TASK: put it live. OPEN ITEMS: the password.",
        "runs": [
            run("/goal it is live", &[says("I can't sign in.\n\nGOAL BLOCKED: the password")]),
            run("it is hunter3", &[write("live.txt"), says("It is live.\n\nGOAL COMPLETE")]),
            run("What is left?", &[says("The password.")]),
        ]
    }));
    let mut client = script.client();
    client.prompt("/goal it is live", &[]);
    let all = said(&client.others);
    assert!(all.starts_with("I can't sign in.\n\nI need you for this: the password"));
    assert!(all.contains("The goal stays set"), "{all}");
    client.prompt("/compact", &[]);
    let (mut client, _) = script.opened_again(client);
    client.prompt("/goal", &[]);
    assert_eq!(
        said(&client.others),
        "The goal: it is live\n\n/goal off ends it."
    );
    client.prompt("What is left?", &[]);
    assert_eq!(said(&client.others), "The password.");
    client.prompt("it is hunter3", &[]);
    assert!(said(&client.others).ends_with(MET));

    client.prompt("/goal it is live", &[]);
    client.prompt("/goal off", &[]);
    assert_eq!(said(&client.others), "The goal is off.");
    client.prompt("it is hunter3", &[]);
    assert!(!said(&client.others).contains(MET));
}

fn plan(steps: &[&str]) -> Value {
    let item = |text: &&str| json!({"text": text, "done_criteria": format!("{text}: seen")});
    let items: Vec<Value> = steps.iter().map(item).collect();
    json!({"calls": [{"tool": "plan", "args": {"op": "set", "items": items}}]})
}

/// The steps in the last plan that a client was told of.
fn shown(messages: &[Value]) -> Vec<String> {
    let updates = messages.iter().map(|m| &m["params"]["update"]);
    let mut plans = updates.filter(|u| u["sessionUpdate"] == "plan");
    let entries = plans.next_back().and_then(|u| u["entries"].as_array());
    let text = |entry: &Value| entry["content"].as_str().unwrap().to_string();
    entries.into_iter().flatten().map(text).collect()
}

fn holds(steps: &[String], step: &str) -> bool {
    steps.iter().any(|text| text.contains(step))
}

/// The updated plan is the one that is kept, shown again and built.
#[test]
fn a_reviewed_plan_is_the_one_that_is_built() {
    let found = "VERDICT: NEEDS_FIX\n- step 2: a broken line stops it. Change: skip and report";
    let script = Scripted::new(json!({
        "summary": "TASK: import the list. OPEN ITEMS: all of it.",
        "runs": [
            run("import the list", &[
                plan(&["add the table", "write the import", "add the page", "test it"]),
                says("That is the plan."),
            ]),
            run("What is wrong with this plan?", &[
                json!({"calls": [{"tool": "glob", "args": {"pattern": "*.rs"}}]}),
                says(found),
            ]),
            run("Plan review:", &[
                plan(&["add the table", "import, report broken lines", "add the page", "test it"]),
                says("The plan now reports broken lines."),
            ]),
            run("go ahead", &[write("table.txt"), says("The table is in.\nThe rest is open.")]),
        ]
    }));
    let mut client = script.client();
    let mode = |client: &mut Client, mode: &str| {
        let params = json!({"sessionId": client.session, "modeId": mode});
        let answer = client.request("session/set_mode", params);
        assert!(answer["result"].is_object(), "{answer}");
    };
    mode(&mut client, "plan");
    client.prompt("import the list", &[]);
    let all = said(&client.others);
    assert!(all.ends_with("The plan now reports broken lines."), "{all}");
    assert!(holds(&shown(&client.others), "report broken lines"));

    client.prompt("/compact", &[]);
    let (mut client, told) = script.opened_again(client);
    assert!(holds(&shown(&told), "report broken lines"), "{told:?}");
    mode(&mut client, "bypassPermissions");
    client.prompt("go ahead", &[]);
    assert!(script.0.holds("table.txt").is_some());
    let all = said(&client.others);
    assert!(all.starts_with("The table is in."), "{all}");
}

#[test]
fn a_simple_plan_goes_without_a_review_and_the_setting_decides() {
    let script = |steps: &[&str]| {
        Scripted::new(json!({"runs": [
            run("do it", &[plan(steps), write("a.txt"), says("It is done.")]),
            run("What is wrong with this plan?", &[says("VERDICT: NEEDS_FIX\n- step 1: vague")]),
            run("Plan review:", &[plan(&["clear", "b", "c", "d"]), says("The plan is clear now.")]),
        ]}))
    };
    let config = |script: &Scripted, setting: &str| {
        let text = format!("[pair]\nenabled = false\n[review]\nplan = \"{setting}\"\n");
        script.0.put("../home/.config/teumi/config.toml", &text);
    };
    let reviewed = |script: &Scripted, args: &[&str]| {
        let out = script.0.job(&script.command(&[]), &[&MOCK, args].concat());
        out.starts_with("The plan is clear now.")
    };
    let (small, big) = (["a"], ["a", "b", "c", "d"]);
    assert!(!reviewed(&script(&small), &["do it"]));
    assert!(reviewed(&script(&big), &["do it"]));
    for (setting, steps, expected) in [("always", &small[..], true), ("off", &big[..], false)] {
        let script = script(steps);
        config(&script, setting);
        assert_eq!(reviewed(&script, &["do it"]), expected, "{setting}");
    }
    // The environment goes over the config, and a word it doesn't know counts for nothing.
    for (word, expected) in [("off", false), ("ALWAYS", true), ("maybe", true)] {
        let script = script(&big);
        config(&script, "auto");
        let mut command = script.command(&[]);
        command.env("TEUMI_PLAN_REVIEW", word);
        let out = script.0.job(&command, &[&MOCK, &["do it"][..]].concat());
        assert_eq!(
            out.starts_with("The plan is clear now."),
            expected,
            "{word}"
        );
    }
    // By hand it needs no setting, but a plan.
    let script = script(&small);
    let mut client = script.client();
    client.prompt("/review plan", &[]);
    assert!(said(&client.others).starts_with("There is no plan to review yet."));
    client.prompt("do it", &[]);
    client.prompt("/review plan", &[]);
    assert_eq!(said(&client.others), "The plan is clear now.");
    assert!(holds(&shown(&client.others), "clear"));
}
