//! What counts as stuck, call by call.

use super::*;
use serde_json::json;

const WAIT: Kind = Kind::Wait { long: false };
const LONG: Kind = Kind::Wait { long: true };

fn step(watch: &mut Watch, kind: Kind, command: &str, result: &str) -> Option<Advice> {
    let call = ToolCall {
        id: "c".into(),
        name: "bash".into(),
        arguments: json!({ "command": command }),
    };
    watch.turn([(&call, &ToolOutcome::ok(result), kind)])
}

fn look(watch: &mut Watch, command: &str, result: &str) -> Option<Advice> {
    step(watch, Kind::Look, command, result)
}

fn change(watch: &mut Watch, command: &str) -> Option<Advice> {
    step(watch, Kind::Change, command, "done")
}

fn same(advice: Option<Advice>) -> bool {
    matches!(advice, Some(Advice::Ask(Finding::SameCall(_))))
}

#[test]
fn the_third_same_call_is_asked_about_and_the_sixth_stops_the_run() {
    let mut watch = Watch::default();
    assert_eq!(look(&mut watch, "cargo test", "1 failed"), None);
    assert_eq!(look(&mut watch, "cargo test", "1 failed"), None);
    let named = Finding::SameCall("bash `cargo test`".into());
    let asked = look(&mut watch, "cargo test", "1 failed");
    assert_eq!(asked, Some(Advice::Ask(named.clone())));
    assert_eq!(look(&mut watch, "cargo test", "1 failed"), None);
    assert_eq!(look(&mut watch, "cargo test", "1 failed"), None);
    let still = look(&mut watch, "cargo test", "1 failed");
    assert_eq!(still, Some(Advice::Pause(named)));
}

#[test]
fn times_and_the_order_of_lines_do_not_make_a_result_new() {
    let mut watch = Watch::default();
    let runs = [
        "a ok\nb ok\nfinished in 0.53s at 10:22:01, full output: /tmp/x-1.log",
        "b ok\na ok\nfinished in 1.20s at 10:22:09, full output: /tmp/x-2.log",
        "a ok\nb ok\nfinished in 611 ms at 10:22:15, full output: /tmp/x-3.log",
    ];
    assert_eq!(look(&mut watch, "make test", runs[0]), None);
    assert_eq!(look(&mut watch, "make test", runs[1]), None);
    assert!(same(look(&mut watch, "make test", runs[2])));
    let thread = |n: u32| steady(&format!("thread 'main' ({n}) panicked at src/a.rs:1:2"));
    assert_eq!(thread(4711), thread(4712));
    assert_eq!(steady("real\t0m1.532s"), steady("real\t0m0.9s"));
    // What a test says is a result.
    assert_ne!(steady("3 passed"), steady("4 passed"));
    assert_ne!(steady("src/a.rs:10:22"), steady("src/a.rs:10:23"));
}

#[test]
fn a_test_run_again_after_each_edit_is_no_circle() {
    let mut watch = Watch::default();
    for n in 0..50 {
        assert_eq!(change(&mut watch, &format!("sed -i s/{n}/x/ a.rs")), None);
        assert_eq!(look(&mut watch, "cargo test", "1 failed"), None);
    }
}

#[test]
fn an_edit_put_back_and_forth_is_a_circle() {
    let mut watch = Watch::default();
    let mut turns = 0;
    let advice = loop {
        turns += 1;
        assert!(turns < 20, "never noticed");
        let advice = match turns % 4 {
            1 => change(&mut watch, "there"),
            3 => change(&mut watch, "back"),
            _ => look(&mut watch, "cargo test", "1 failed"),
        };
        if advice.is_some() {
            break advice;
        }
    };
    assert!(same(advice));
    // There, back, and all of it once more.
    assert_eq!(turns, 8);
}

#[test]
fn looking_at_the_same_thing_between_new_ones_is_fine() {
    let mut watch = Watch::default();
    for n in 0..40 {
        assert_eq!(look(&mut watch, "cat plan.md", "the plan"), None);
        let file = format!("cat src/{n}.rs");
        assert_eq!(look(&mut watch, &file, &format!("file {n}")), None);
    }
}

#[test]
fn many_steps_without_news_are_asked_about_however_different_the_calls() {
    let mut watch = Watch::default();
    look(&mut watch, "grep -r a0", "no matches");
    for n in 1..EMPTY_TURNS {
        assert_eq!(
            look(&mut watch, &format!("grep -r a{n}"), "no matches"),
            None
        );
    }
    let advice = look(&mut watch, "grep -r last", "no matches");
    assert_eq!(advice, Some(Advice::Ask(Finding::NothingNew)));
}

#[test]
fn going_back_over_files_once_is_fine() {
    let mut watch = Watch::default();
    for round in 0..2 {
        for n in 0..(EMPTY_TURNS - 1) {
            let (file, text) = (format!("cat {n}.rs"), format!("file {n}"));
            assert_eq!(look(&mut watch, &file, &text), None, "round {round}, {n}");
        }
    }
    // The history was cut in between: reading it all again counts from zero.
    watch.forget_results();
    for n in 0..60 {
        let (file, text) = (format!("cat {n}.rs"), format!("file {n}"));
        assert_eq!(look(&mut watch, &file, &text), None);
    }
}

#[test]
fn waiting_is_asked_about_once_and_never_stops_a_run() {
    // A sleep between the looks makes each of them a first one.
    let mut watch = Watch::default();
    look(&mut watch, "gh pr checks", "pending");
    let mut asked = Vec::new();
    for n in 1..(WAITS * 5) {
        asked.extend(step(&mut watch, LONG, "sleep 30", "").map(|advice| (n, advice)));
        assert_eq!(look(&mut watch, "gh pr checks", "pending"), None);
    }
    // The first sleep gave a result of its own.
    let once = (WAITS + 1, Advice::Ask(Finding::LongWait));
    assert_eq!(asked, [once]);

    // So are quick looks at a command that runs in the background.
    let mut watch = Watch::default();
    let looks = (0..WAITS * 5).filter_map(|_| step(&mut watch, WAIT, "tail bg.log", "building"));
    assert_eq!(looks.count(), 1);
}

#[test]
fn a_background_command_that_ends_makes_the_next_look_a_first_one() {
    let mut watch = Watch::default();
    for _ in 0..30 {
        look(&mut watch, "ls out", "empty");
        assert_eq!(look(&mut watch, "ls out", "empty"), None);
        watch.told();
    }
}

#[test]
fn an_agent_that_got_going_again_is_asked_before_it_is_stopped() {
    let circle = |watch: &mut Watch| {
        change(watch, "try the same");
        (0..6).find_map(|_| look(watch, "cargo test", "1 failed"))
    };
    let mut watch = Watch::default();
    assert!(matches!(circle(&mut watch), Some(Advice::Ask(_))));
    // One new step between two circles is the same trouble.
    change(&mut watch, "one more");
    assert!(matches!(circle(&mut watch), Some(Advice::Pause(_))));

    let mut watch = Watch::default();
    circle(&mut watch);
    for n in 0..RECOVERED {
        change(&mut watch, &format!("work {n}"));
    }
    assert!(matches!(circle(&mut watch), Some(Advice::Ask(_))));
}

#[test]
fn the_same_call_twice_in_a_turn_is_one_look() {
    let mut watch = Watch::default();
    let call = ToolCall {
        id: "c".into(),
        name: "read".into(),
        arguments: json!({"path": "a"}),
    };
    let result = ToolOutcome::ok("text");
    let turn = [(&call, &result, Kind::Look); 3];
    assert_eq!(watch.turn(turn), None);
    assert_eq!(watch.turn(turn), None);
    assert!(same(watch.turn(turn)));
    assert_eq!(watch.turn([]), None);
}

#[test]
fn a_command_waits_by_its_words() {
    for command in [
        "sleep 30; tail x",
        "gh pr checks 1 --watch",
        "kubectl wait pod",
    ] {
        assert!(waits(command), "{command}");
    }
    for command in ["cargo test", "cat asleep.txt", "ls watchers"] {
        assert!(!waits(command), "{command}");
    }
}

#[test]
fn a_long_command_is_named_by_its_start() {
    let call = ToolCall {
        id: "c".into(),
        name: "bash".into(),
        arguments: json!({"command": format!("echo\n  {}", "\u{e9}".repeat(300))}),
    };
    let shown = shown(&call);
    assert!(shown.starts_with("bash `echo \u{e9}"), "{shown}");
    assert!(shown.ends_with("...`") && shown.chars().count() < 140);
}

/// What the check would have said in sessions that are saved, for a look at
/// its limits against real work. Reads only, and asks no model:
/// `TEUMI_SESSIONS=~/.teumi/sessions cargo test -p teumi-core --lib
/// saved_sessions -- --ignored --nocapture`
#[test]
#[ignore = "reads the sessions in TEUMI_SESSIONS"]
fn saved_sessions() {
    use crate::{Role, SessionEvent};
    let dir = std::env::var("TEUMI_SESSIONS").expect("TEUMI_SESSIONS names a folder");
    let (mut runs, mut found) = (0, 0);
    for file in std::fs::read_dir(dir).unwrap().flatten() {
        let path = file.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let mut watch = Watch::default();
        let (mut calls, mut results, mut turn) = (Vec::new(), Vec::new(), 0);
        for line in text.lines() {
            match serde_json::from_str(line) {
                Ok(SessionEvent::Task { .. }) => {
                    (watch, turn, runs) = (Watch::default(), 0, runs + 1);
                }
                Ok(SessionEvent::Compaction { .. }) => watch.forget_results(),
                Ok(SessionEvent::Message { message, .. }) => match message.role {
                    Role::Assistant => {
                        (calls, turn) = (message.tool_calls, turn + 1);
                        results.clear();
                    }
                    Role::User => watch.told(),
                    _ => {}
                },
                Ok(SessionEvent::ToolResult { outcome, .. }) => {
                    results.push(outcome);
                    if results.len() != calls.len() {
                        continue;
                    }
                    let seen = calls.iter().zip(&results);
                    let nobody = crate::SessionId::nil();
                    let seen = seen.map(|(c, r)| (c, r, crate::engine::kind_of(nobody, c, r)));
                    if let Some(advice) = watch.turn(seen) {
                        found += 1;
                        println!("{} step {turn}: {advice:?}", path.display());
                    }
                }
                _ => {}
            }
        }
    }
    println!("{found} in {runs} runs");
}
