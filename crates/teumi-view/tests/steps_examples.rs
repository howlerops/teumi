//! The examples that Teumi and Laelaps both have to pass
//! (`steps-examples.json`, the same file in both repositories).

use std::borrow::Cow;

use serde_json::Value;
use teumi_view::filekinds::{hunks_of, sort_files, FileIn, FileKind, Shared, Sorted};
use teumi_view::steps::FileChange;
use teumi_view::worksteps::{
    cut_steps, Call, CallKind, CallState, Item, NameFrom, Point, PointState, Step, StepState,
    TurnEnd,
};

fn examples() -> Value {
    serde_json::from_str(include_str!("steps-examples.json")).expect("the examples are JSON")
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn state(status: &str) -> CallState {
    match status {
        "completed" => CallState::Ok,
        "failed" => CallState::Failed,
        "in_progress" => CallState::Going,
        other => panic!("a new status: {other}"),
    }
}

fn point(value: &Value) -> Point<'_> {
    let state = match text(&value[1]) {
        "completed" => PointState::Done,
        "in_progress" => PointState::Active,
        "pending" => PointState::Next,
        other => panic!("a new status: {other}"),
    };
    Point {
        text: text(&value[0]),
        state,
    }
}

/// The files each line of a log changed: the first by its name, the others
/// made up.
fn files_of(line: &Value) -> Vec<FileChange> {
    let count = line[4].as_u64().unwrap_or(0);
    let path = |n| match n {
        0 => text(&line[2]).to_string(),
        n => format!("{}.{n}", text(&line[2])),
    };
    let file = |n| FileChange {
        path: path(n),
        added: 1,
        removed: 1,
    };
    (0..count).map(file).collect()
}

fn item<'a>(line: &'a Value, id: &'a str, files: &'a [FileChange]) -> Item<'a> {
    let call = |kind, what: &'a Value, status: &Value| {
        Item::Call(Call {
            id,
            kind,
            what: Cow::from(text(what)),
            state: state(text(status)),
            files,
            more: 0,
        })
    };
    match text(&line[0]) {
        "say" => Item::Say(text(&line[1])),
        "plan" => Item::Plan(list(&line[1]).iter().map(point).collect()),
        "helper" => call(CallKind::Helper, &line[1], &line[2]),
        "tool" => {
            let kind = match text(&line[1]) {
                "search" => CallKind::Search,
                "read" => CallKind::Read,
                "fetch" => CallKind::Fetch,
                "edit" => CallKind::Change,
                "execute" => CallKind::Run,
                _ => CallKind::Other,
            };
            call(kind, &line[2], &line[3])
        }
        other => panic!("a new line: {other}"),
    }
}

fn check_step(step: &Step, want: &Value, name: &str) {
    let from = match step.from {
        NameFrom::Plan => "plan",
        NameFrom::Words => "words",
        NameFrom::Did => "did",
    };
    let state = match step.state {
        StepState::Working => "working",
        StepState::Done => "done",
        StepState::Failed => "failed",
        StepState::Stopped => "stopped",
        StepState::Next => "next",
    };
    let told = [step.name.as_str(), from, step.why.as_str(), state];
    let wanted = ["name", "from", "why", "state"].map(|key| text(&want[key]));
    assert_eq!(told, wanted, "{name}");
    // What an example leaves out is nothing.
    assert_eq!(step.looked_line(), text(&want["looked"]), "{name}");
    let count = |key: &str| want[key].as_u64().unwrap_or(0) as usize;
    assert_eq!(step.count, count("changed"), "{name}");
    assert_eq!(step.helpers.len(), count("helpers"), "{name}");
    let ran: Vec<&str> = list(&want["ran"]).iter().map(text).collect();
    assert_eq!(step.ran_lines(), ran, "{name}");
    if want.get("notFixed").is_some() {
        assert_eq!(step.not_fixed(), count("notFixed"), "{name}");
    }
}

#[test]
fn a_turn_is_cut_into_the_steps_both_apps_show() {
    let examples = examples();
    let cases = list(&examples["steps"]);
    assert!(cases.len() >= 6);
    for case in cases {
        let name = text(&case["name"]);
        let log = list(&case["log"]);
        let files: Vec<Vec<FileChange>> = log.iter().map(files_of).collect();
        let ids: Vec<String> = (0..log.len()).map(|n| n.to_string()).collect();
        let lines = log.iter().zip(&ids).zip(&files);
        let items: Vec<Item> = lines.map(|((l, id), f)| item(l, id, f)).collect();
        let end = match (case["running"].as_bool(), text(&case["ends"])) {
            (Some(true), _) => TurnEnd::Running,
            (_, "error") => TurnEnd::Failed,
            (_, "stopped") => TurnEnd::Stopped,
            _ => TurnEnd::Done,
        };
        let steps = cut_steps(&items, end);
        let want = list(&case["want"]);
        assert_eq!(steps.len(), want.len(), "{name}");
        for (step, want) in steps.iter().zip(want) {
            check_step(step, want, name);
        }
    }
}

struct Edit<'a> {
    path: String,
    old: String,
    new: String,
    value: &'a Value,
}

fn joined(lines: &Value) -> String {
    let lines: Vec<&str> = list(lines).iter().map(text).collect();
    lines.join("\n")
}

fn edit<'a>(value: &'a Value, path: String) -> Edit<'a> {
    Edit {
        path,
        old: joined(&value["old"]),
        new: joined(&value["new"]),
        value,
    }
}

#[test]
fn files_are_sorted_as_both_apps_show_them() {
    let examples = examples();
    let cases = list(&examples["files"]);
    assert!(cases.len() >= 2);
    for case in cases {
        let name = text(&case["name"]);
        let repeat = &case["repeat"];
        let count = repeat["count"].as_u64().unwrap_or(0);
        let many = |n: u64| text(&repeat["path"]).replace("{n}", &n.to_string());
        let mut edits: Vec<Edit> = (1..=count).map(|n| edit(repeat, many(n))).collect();
        let own = list(&case["edits"]);
        edits.extend(own.iter().map(|e| edit(e, text(&e["path"]).into())));
        let files: Vec<FileIn> = edits
            .iter()
            .map(|edit| FileIn {
                path: &edit.path,
                hunks: hunks_of(&edit.old, &edit.new),
                from: edit.value["from"].as_str(),
                deleted: edit.value["deleted"].as_bool().unwrap_or(false),
            })
            .collect();
        let sorted = sort_files(&files);
        check_kinds(&files, &sorted, &case["want"], name);
        let shared = Shared::new(&sorted.swaps);
        for (edit, file) in edits.iter().zip(&files) {
            let Some(want) = edit.value.get("left") else {
                continue;
            };
            let left: Vec<_> = file
                .hunks
                .iter()
                .filter_map(|h| shared.without(h))
                .collect();
            let side = |key: &str| list(&want[key]).iter().map(text).collect::<Vec<_>>();
            assert_eq!(left.len(), 1, "{name}");
            assert_eq!((&left[0].old, &left[0].new), (&side("old"), &side("new")));
        }
    }
}

fn check_kinds(files: &[FileIn], sorted: &Sorted, want: &Value, name: &str) {
    let of = |kind: FileKind| -> Vec<&str> {
        let kinds = files.iter().zip(&sorted.kinds);
        kinds
            .filter(|(_, k)| **k == kind)
            .map(|(f, _)| f.path)
            .collect()
    };
    let first = files.iter().zip(&sorted.first).filter(|(_, first)| **first);
    let first: Vec<&str> = first.map(|(file, _)| file.path).collect();
    for (key, told) in [
        ("read", of(FileKind::Read)),
        ("same", of(FileKind::Same)),
        ("moved", of(FileKind::Moved)),
        ("generated", of(FileKind::Generated)),
        ("first", first),
    ] {
        // A number, or the files by name.
        match want[key].as_u64() {
            Some(count) => assert_eq!(told.len() as u64, count, "{key}: {name}"),
            None => {
                let paths: Vec<&str> = list(&want[key]).iter().map(text).collect();
                assert_eq!(told, paths, "{key}: {name}");
            }
        }
    }
}
