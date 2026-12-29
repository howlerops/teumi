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
    watch.compacted();
    for n in 0..60 {
        let (file, text) = (format!("cat {n}.rs"), format!("file {n}"));
        assert_eq!(look(&mut watch, &file, &text), None);
    }
}

/// Shorten the history, then read the same three files, `rounds` times.
fn reread(watch: &mut Watch, rounds: usize) -> Vec<Advice> {
    let mut said = Vec::new();
    for _ in 0..rounds {
        for n in 0..3 {
            said.extend(look(watch, &format!("cat {n}.rs"), &format!("file {n}")));
        }
        watch.compacted();
    }
    said
}

#[test]
fn reading_the_same_after_each_compaction_is_a_circle() {
    let said = reread(&mut Watch::default(), 7);
    let same = Finding::SameGround;
    assert_eq!(said, [Advice::Ask(same.clone()), Advice::Pause(same)]);
}

#[test]
fn a_run_that_gets_somewhere_between_compactions_is_fine() {
    let mut watch = Watch::default();
    for n in 0..30 {
        assert_eq!(reread(&mut watch, 2), []);
        match n % 2 {
            0 => change(&mut watch, &format!("edit {n}")),
            _ => look(&mut watch, &format!("cat new{n}.rs"), &format!("new {n}")),
        };
    }
    // So is one that waits for long.
    for _ in 0..30 {
        assert_eq!(reread(&mut watch, 1), []);
        assert_eq!(step(&mut watch, LONG, "sleep 60", ""), None);
    }
}

#[test]
fn a_part_of_what_it_read_is_nothing_new() {
    let mut watch = Watch::default();
    let file: Vec<String> = (0..100).map(|n| format!("line {n}")).collect();
    look(&mut watch, "cat a.rs", &file.join("\n"));
    let mut parts = (1..60).map(|n| {
        look(
            &mut watch,
            &format!("head -{n} a.rs"),
            &file[..n].join("\n"),
        )
    });
    let nothing = Some(Advice::Ask(Finding::NothingNew));
    assert_eq!(
        parts.position(|advice| advice == nothing),
        Some(EMPTY_TURNS as usize - 1)
    );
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
    let once = (WAITS, Advice::Ask(Finding::LongWait));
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

/// What the check would have said in the lead's runs that are saved below a
/// folder, for a look at its limits against real work. Reads only, and asks no
/// model:
/// `TEUMI_SESSIONS=~/.teumi/sessions cargo test -p teumi-core --lib
/// saved_sessions -- --ignored --nocapture`
///
/// A run did not hear the question then, so one that would have been stopped
/// is one that went on in circles without it. Looks at a background command
/// count as any other here: that it still ran is not in the log.
#[test]
#[ignore = "reads the sessions in TEUMI_SESSIONS"]
fn saved_sessions() {
    let mut folders = vec![std::path::PathBuf::from(
        std::env::var("TEUMI_SESSIONS").expect("TEUMI_SESSIONS names a folder"),
    )];
    let (mut runs, mut asked, mut stopped) = (0, 0, 0);
    while let Some(folder) = folders.pop() {
        for file in std::fs::read_dir(folder).unwrap().flatten() {
            let path = file.path();
            // Not into links, which could lead round in circles.
            if file.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "jsonl") && !is_sub_agent(&path) {
                for said in replay(&std::fs::read_to_string(&path).unwrap_or_default()) {
                    runs += 1;
                    asked += u32::from(!said.is_empty());
                    let stop = |(_, advice): &(u32, Advice)| matches!(advice, Advice::Pause(_));
                    stopped += u32::from(said.iter().any(stop));
                    for (step, advice) in said {
                        println!("{} step {step}: {advice:?}", path.display());
                    }
                }
            }
        }
    }
    println!("{runs} runs: {asked} asked, {stopped} of them stuck again soon after");
}

fn is_sub_agent(log: &std::path::Path) -> bool {
    let meta = std::fs::read_to_string(log.with_extension("meta.json")).unwrap_or_default();
    let meta: serde_json::Value = serde_json::from_str(&meta).unwrap_or_default();
    !meta["agent_of"].is_null()
}

/// For each run of a session log, the steps at which the check speaks.
fn replay(log: &str) -> Vec<Vec<(u32, Advice)>> {
    use crate::{Role, SessionEvent};
    let mut runs: Vec<Vec<(u32, Advice)>> = Vec::new();
    let mut watch = Watch::default();
    let (mut calls, mut results, mut step) = (Vec::new(), Vec::new(), 0);
    for line in log.lines() {
        match serde_json::from_str(line) {
            Ok(SessionEvent::Task { .. }) => {
                (watch, step) = (Watch::default(), 0);
                runs.push(Vec::new());
            }
            Ok(SessionEvent::Compaction { .. }) => watch.compacted(),
            Ok(SessionEvent::Message { message, .. }) => match message.role {
                Role::Assistant => {
                    (calls, step) = (message.tool_calls, step + 1);
                    results.clear();
                }
                _ if message.content.starts_with(teumi_types::JOB_NOTICE_PREFIX) => watch.told(),
                _ => {}
            },
            Ok(SessionEvent::ToolResult { outcome, .. }) => {
                results.push(outcome);
                if results.len() == calls.len() {
                    let nobody = crate::SessionId::nil();
                    let seen = calls.iter().zip(&results);
                    let seen = seen.map(|(c, r)| (c, r, crate::engine::kind_of(nobody, c, r)));
                    let advice = watch.turn(seen).map(|advice| (step, advice));
                    if let Some(run) = runs.last_mut() {
                        run.extend(advice);
                    }
                }
            }
            _ => {}
        }
    }
    runs
}

#[test]
fn a_saved_log_plays_as_the_run_did() {
    use crate::{Message, SessionEvent};
    let mut log = Vec::new();
    let task = |text: &str| SessionEvent::Task {
        text: text.into(),
        attachments: Vec::new(),
    };
    let step = |log: &mut Vec<SessionEvent>, command: &str| {
        let mut message = Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({ "command": command }),
        }];
        log.push(SessionEvent::Message {
            parent_id: None,
            message,
        });
        log.push(SessionEvent::ToolResult {
            call_id: "c".into(),
            outcome: ToolOutcome::ok("1 failed"),
        });
    };
    log.push(task("one"));
    (0..6).for_each(|_| step(&mut log, "cargo test"));
    log.push(task("two"));
    (0..2).for_each(|_| step(&mut log, "cargo test"));
    let lines = log.iter().map(|e| serde_json::to_string(e).unwrap());
    let runs = replay(&lines.collect::<Vec<_>>().join("\n"));
    let steps = |run: &Vec<(u32, Advice)>| run.iter().map(|(n, _)| *n).collect::<Vec<_>>();
    assert_eq!(
        runs.iter().map(steps).collect::<Vec<_>>(),
        [vec![3, 6], vec![]]
    );
}
