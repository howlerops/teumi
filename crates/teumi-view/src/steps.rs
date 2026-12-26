//! What a turn did, in plain words: one step per tool call (`Read
//! src/a.rs`), a finished group as one line (`5 steps, 1 failed: 2
//! commands, 2 files read`) and the files it changed with their counts.

use crate::{approval_summary, tool_duration, ToolEvent};
use serde::{Deserialize, Serialize};

/// A file a call changed, and by how many lines.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub added: u32,
    pub removed: u32,
}

/// The kinds of step [`steps_line`] counts, in the order it names them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Command,
    Read,
    Search,
    Changed,
    Web,
    Helper,
    Other,
}

fn kind(name: &str) -> Kind {
    match name {
        "bash" => Kind::Command,
        "read" | "read_minified" => Kind::Read,
        "grep" | "glob" | "explore" | "memory_search" | "tool_search" => Kind::Search,
        "edit" | "edit_lines" | "write" | "replace" => Kind::Changed,
        "webfetch" | "web_search" => Kind::Web,
        "delegate" | "task" => Kind::Helper,
        _ => Kind::Other,
    }
}

/// The step's verb while it runs and once it is over, for the tools whose
/// name says less than a word does.
fn verbs(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "bash" => ("Running", "Ran"),
        "read" | "read_minified" => ("Reading", "Read"),
        "grep" => ("Searching for", "Searched for"),
        "glob" => ("Looking for", "Looked for"),
        "explore" => ("Exploring", "Explored"),
        "edit" | "edit_lines" | "replace" => ("Changing", "Changed"),
        "write" => ("Writing", "Wrote"),
        "webfetch" => ("Opening", "Opened"),
        "web_search" => ("Searching the web for", "Searched the web for"),
        "memory_search" => ("Looking in memory for", "Looked in memory for"),
        "delegate" | "task" => ("Handing over", "Handed over"),
        "skill" => ("Loading the skill", "Loaded the skill"),
        "plan" => ("Writing the plan", "Updated the plan"),
        "diagnostics" => ("Checking", "Checked"),
        "remember" => ("Remembering", "Remembered"),
        _ => return None,
    })
}

/// The verb of a call that reported an error, where that means nothing was
/// done. A command that failed did run.
fn tried(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" | "read_minified" => "read",
        "edit" | "edit_lines" | "replace" => "change",
        "write" => "write",
        "webfetch" => "open",
        _ => return None,
    })
}

/// Whether the user said no to the call, which is no failure of it.
fn refused(event: &ToolEvent) -> bool {
    event.is_error
        && event
            .output
            .iter()
            .any(|line| line.contains("denied by the user"))
}

/// The most of a call [`step_title`] shows. A longer one ends with how many
/// characters are left out.
const STEP_TITLE_MAX: usize = 200;

/// A call in one line, before and after it runs: the command itself, `Read
/// src/a.rs`, `Search for foo in src`. For a client that draws its own steps
/// and questions (ACP). A tool Teumi has no words for shows its name and
/// every argument, since the line may be all that a question shows.
pub fn step_title(name: &str, args: &serde_json::Value) -> String {
    let verb = match name {
        "bash" => "",
        "read" | "read_minified" => "Read",
        "grep" => "Search for",
        "glob" => "Look for",
        "explore" => "Explore",
        "edit" | "edit_lines" | "replace" => "Change",
        "write" => "Write",
        "webfetch" => "Open",
        "web_search" => "Search the web for",
        "memory_search" => "Look in memory for",
        "delegate" => "Hand over",
        "skill" => "Load the skill",
        "plan" => return "Update the plan".into(),
        _ => {
            let name = name.strip_prefix("mcp__").unwrap_or(name);
            let name = name.replace("__", " ");
            let none = args.is_null() || args.as_object().is_some_and(|a| a.is_empty());
            return match none {
                true => name,
                false => format!("{name} {}", approval_summary("", args, STEP_TITLE_MAX)),
            };
        }
    };
    let what = match name {
        "bash" | "write" | "edit" | "edit_lines" | "replace" => {
            let mut args = args.clone();
            // The other line breaks of a command would read as `?`.
            if let Some(serde_json::Value::String(command)) = args.get_mut("command") {
                *command = command.trim().replace('\n', " \u{21b5} ");
            }
            approval_summary(name, &args, STEP_TITLE_MAX)
        }
        _ => teumi_types::tool_title(name, args)
            .map(|title| crate::sanitize_display(&title))
            .unwrap_or_default(),
    };
    format!("{verb} {what}").trim().to_string()
}

/// Whether the call went wrong: an error, or a command's nonzero exit.
pub fn step_failed(event: &ToolEvent) -> bool {
    event.is_error || event.exit.is_some_and(|code| code != 0)
}

/// The step as a verb and what it acts on: `("Running", "npm test")`. An
/// unknown tool is its own name and title.
pub fn step_words(event: &ToolEvent) -> (String, String) {
    let what = event.title.clone().unwrap_or_default();
    let Some((now, over)) = verbs(&event.name) else {
        let name = event.name.strip_prefix("mcp__").unwrap_or(&event.name);
        return (name.replace("__", " "), what);
    };
    let what = if what.is_empty() {
        match kind(&event.name) {
            Kind::Command => "a command".into(),
            Kind::Read | Kind::Changed => "a file".into(),
            _ => what,
        }
    } else {
        what
    };
    // Words that say it was done would be wrong for a call that did nothing.
    let verb = match (event.done, event.is_error, tried(&event.name)) {
        (false, ..) => now.to_string(),
        (true, true, Some(verb)) if refused(event) => format!("Didn't {verb}"),
        (true, true, Some(verb)) => format!("Couldn't {verb}"),
        _ => over.to_string(),
    };
    (verb, what)
}

/// What came of a finished step, in two or three words: `4 matches`, `9
/// lines`, `exit 1`, `+3 -2`, or how long it took.
pub fn step_result(event: &ToolEvent) -> String {
    if !event.done {
        return String::new();
    }
    if let Some(code) = event.exit.filter(|code| *code != 0) {
        return format!("exit {code}");
    }
    if event.is_error {
        // Its words say it already (`Couldn't change src/a.rs`).
        return match tried(&event.name) {
            Some(_) => String::new(),
            None => "didn't work".into(),
        };
    }
    let count = |n: u32, one: &str, many: &str| match n {
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    };
    match kind(&event.name) {
        Kind::Changed if !event.files.is_empty() => {
            let (added, removed) = event
                .files
                .iter()
                .fold((0, 0), |(a, r), f| (a + f.added, r + f.removed));
            format!("+{added} \u{2212}{removed}")
        }
        Kind::Read if event.output_lines > 0 => count(event.output_lines, "line", "lines"),
        Kind::Search if event.output_lines > 0 => count(event.output_lines, "match", "matches"),
        Kind::Search => "nothing found".into(),
        _ => event
            .ms
            .filter(|ms| *ms >= 100)
            .map(tool_duration)
            .unwrap_or_default(),
    }
}

/// A group of steps as one line in three parts: `5 steps`, `, 1 failed` (or
/// nothing) and `: 2 commands, 2 files read`. What failed stands before the
/// rest, so a narrow window doesn't cut it off.
pub fn steps_line(events: &[&ToolEvent]) -> [String; 3] {
    let mut counts: std::collections::BTreeMap<Kind, usize> = Default::default();
    for event in events.iter().filter(|event| !refused(event)) {
        // A file that wasn't read or changed is none of those.
        let nothing = event.is_error && tried(&event.name).is_some();
        if !nothing {
            *counts.entry(kind(&event.name)).or_default() += 1;
        }
    }
    let mut parts: Vec<String> = counts
        .into_iter()
        .map(|(kind, n)| {
            let one = n == 1;
            match kind {
                Kind::Command if one => "1 command".into(),
                Kind::Command => format!("{n} commands"),
                Kind::Read if one => "1 file read".into(),
                Kind::Read => format!("{n} files read"),
                Kind::Search if one => "1 search".into(),
                Kind::Search => format!("{n} searches"),
                Kind::Changed => format!("{n} changed"),
                Kind::Web if one => "1 page".into(),
                Kind::Web => format!("{n} pages"),
                Kind::Helper if one => "1 helper".into(),
                Kind::Helper => format!("{n} helpers"),
                Kind::Other => format!("{n} other"),
            }
        })
        .collect();
    let no = events.iter().filter(|event| refused(event)).count();
    let failed = events.iter().filter(|event| step_failed(event)).count() - no;
    match no {
        0 => {}
        1 if events.len() == 1 => parts.push("you said no".into()),
        n => parts.push(format!("you said no to {n}")),
    }
    let steps = match events.len() {
        1 => "1 step".to_string(),
        n => format!("{n} steps"),
    };
    let failed = match failed {
        0 => String::new(),
        n => format!(", {n} failed"),
    };
    let rest = match parts.is_empty() {
        true => String::new(),
        false => format!(": {}", parts.join(", ")),
    };
    [steps, failed, rest]
}

/// The files `events` changed, each once, in the order they came.
pub fn files_changed<'a>(events: impl IntoIterator<Item = &'a ToolEvent>) -> Vec<FileChange> {
    let mut out: Vec<FileChange> = Vec::new();
    for change in events
        .into_iter()
        .filter(|e| !e.is_error)
        .flat_map(|e| &e.files)
    {
        match out.iter_mut().find(|have| have.path == change.path) {
            Some(have) => {
                have.added += change.added;
                have.removed += change.removed;
            }
            None => out.push(change.clone()),
        }
    }
    out
}

/// How many lines a change adds and removes. A line that only moved past
/// others counts once on each side; lines that stay are not counted.
fn lines_changed(old: &str, new: &str) -> (u32, u32) {
    let (old, new): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
    let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old, new) = (&old[start..old.len() - end], &new[start..new.len() - end]);
    // The longest run of lines both have, in order. A huge change is not
    // worth the time: there all lines between its ends count.
    let mut kept = 0;
    if old.len().saturating_mul(new.len()) <= 250_000 {
        let mut row = vec![0usize; new.len() + 1];
        for a in old {
            let mut before = 0;
            for (n, b) in new.iter().enumerate() {
                let here = if a == b {
                    before + 1
                } else {
                    row[n].max(row[n + 1])
                };
                before = std::mem::replace(&mut row[n + 1], here);
            }
        }
        kept = row[new.len()];
    }
    ((new.len() - kept) as u32, (old.len() - kept) as u32)
}

/// What an `edit`, `edit_lines` or `write` call changes, from its arguments.
pub fn call_change(tool: &str, args: &serde_json::Value) -> Option<FileChange> {
    let field = |name: &str| args.get(name).and_then(|v| v.as_str());
    let path = field("path").or_else(|| field("file_path"))?.to_string();
    let (added, removed) = match tool {
        "edit" => lines_changed(field("old_string")?, field("new_string")?),
        "edit_lines" => {
            let start = args.get("start_line").and_then(|v| v.as_u64())?;
            let end = args
                .get("end_line")
                .and_then(|v| v.as_u64())
                .unwrap_or(start);
            let added = field("new_text").unwrap_or_default().lines().count();
            (added as u32, (end.saturating_sub(start) + 1) as u32)
        }
        "write" => (
            field("content").unwrap_or_default().lines().count() as u32,
            0,
        ),
        _ => return None,
    };
    Some(FileChange {
        path,
        added,
        removed,
    })
}

/// The files a bash result's change section names, by its `path:line (+1
/// -1)` headers.
pub(crate) fn section_changes(section: &[&str]) -> Vec<FileChange> {
    section
        .iter()
        .filter(|line| !line.starts_with("- ") && !line.starts_with("+ "))
        .filter_map(|line| {
            let (head, counts) = line.trim_end().strip_suffix(')')?.rsplit_once(" (+")?;
            let (added, removed) = counts.split_once(" -")?;
            let path = match head.rsplit_once(':') {
                Some((path, at)) if at.bytes().all(|b| b.is_ascii_digit()) => path,
                _ => head,
            };
            Some(FileChange {
                path: path.to_string(),
                added: added.parse().ok()?,
                removed: removed.parse().ok()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(name: &str, title: &str) -> ToolEvent {
        ToolEvent {
            name: name.into(),
            title: Some(title.into()),
            done: true,
            ..ToolEvent::default()
        }
    }

    #[test]
    fn a_step_reads_as_a_sentence_while_it_runs_and_after() {
        let mut run = event("bash", "npm test");
        assert_eq!(step_words(&run), ("Ran".into(), "npm test".into()));
        run.done = false;
        assert_eq!(step_words(&run), ("Running".into(), "npm test".into()));
        assert_eq!(step_words(&event("mcp__github__list", "")).0, "github list");
    }

    #[test]
    fn a_title_says_what_a_call_does_whether_it_ran_or_not() {
        for (name, args, want) in [
            (
                "bash",
                json!({"command": "cargo test -p a"}),
                "cargo test -p a",
            ),
            (
                "bash",
                json!({"command": "cd a\nmake\n"}),
                "cd a \u{21b5} make",
            ),
            ("read", json!({"path": "src/a.rs"}), "Read src/a.rs"),
            (
                "write",
                json!({"path": "a.md", "content": "x"}),
                "Write a.md",
            ),
            (
                "grep",
                json!({"pattern": "foo", "path": "src"}),
                "Search for foo in src",
            ),
            ("plan", json!({"items": []}), "Update the plan"),
            ("verify", json!({}), "verify"),
            (
                "mcp__notes__add",
                json!({"text": "hi", "to": "all"}),
                "notes add {\"text\":\"hi\",\"to\":\"all\"}",
            ),
        ] {
            assert_eq!(step_title(name, &args), want);
        }
        // What does not fit is counted, and nothing can reorder the line.
        let long = step_title("bash", &json!({"command": "a".repeat(250)}));
        assert!(long.ends_with("a [+50 chars]"), "{long}");
        let turned = step_title("bash", &json!({"command": "ls \u{202e}x"}));
        assert_eq!(turned, "ls ?x");
    }

    #[test]
    fn a_step_says_what_came_of_it() {
        let mut read = event("read", "a.js");
        read.output_lines = 9;
        assert_eq!(step_result(&read), "9 lines");
        let mut run = event("bash", "npm test");
        run.ms = Some(2_100);
        assert_eq!(step_result(&run), "2.1s");
        run.exit = Some(1);
        assert_eq!(step_result(&run), "exit 1");
        assert!(step_failed(&run));
        assert_eq!(step_result(&event("grep", "x")), "nothing found");
    }

    #[test]
    fn a_group_is_one_line_in_plain_words() {
        let mut events = vec![
            event("bash", "a"),
            event("bash", "b"),
            event("read", "c"),
            event("read", "d"),
            event("edit", "e"),
        ];
        for (event, ms) in events.iter_mut().zip([600, 700, 0, 0, 0]) {
            event.ms = Some(ms);
        }
        let line = |events: &[ToolEvent]| steps_line(&events.iter().collect::<Vec<_>>()).concat();
        // No time: that of the steps alone reads as the turn's.
        assert_eq!(
            line(&events),
            "5 steps: 2 commands, 2 files read, 1 changed"
        );
        events[0].exit = Some(1);
        assert_eq!(line(&events[..1]), "1 step, 1 failed: 1 command");
        // What was not read or changed is only counted as failed.
        events[2].is_error = true;
        events[4].is_error = true;
        assert_eq!(line(&events), "5 steps, 3 failed: 2 commands, 1 file read");
        assert_eq!(line(&events[4..]), "1 step, 1 failed");
    }

    #[test]
    fn a_call_that_did_nothing_does_not_say_it_did() {
        let mut edit = event("edit", "a.js");
        edit.is_error = true;
        assert_eq!(step_words(&edit).0, "Couldn't change");
        edit.output = vec!["denied by the user".into()];
        assert_eq!(step_words(&edit).0, "Didn't change");
        // A command that failed did run.
        let mut run = event("bash", "npm test");
        run.is_error = true;
        assert_eq!(step_words(&run).0, "Ran");
    }

    #[test]
    fn lines_that_stay_are_not_counted_as_changed() {
        // Two lines move past one that stays.
        assert_eq!(lines_changed("a\nb\nc", "c\nb\na"), (2, 2));
        assert_eq!(
            lines_changed("push\ncheck\nfilter", "filter\ncheck\npush"),
            (2, 2)
        );
        assert_eq!(lines_changed("a\nb\nc", "a\nc"), (0, 1));
        assert_eq!(lines_changed("", "a\nb"), (2, 0));
        assert_eq!(lines_changed("same", "same"), (0, 0));
        // Too much to compare line by line.
        let (old, new) = ("a\n".repeat(900), "b\n".repeat(901));
        assert_eq!(lines_changed(&old, &new), (901, 900));
    }

    #[test]
    fn changes_are_counted_once_per_file() {
        let edit = json!({"path": "a.js", "old_string": "a\nb\nc", "new_string": "a\nx\ny\nc"});
        let change = call_change("edit", &edit).expect("a change");
        assert_eq!((change.added, change.removed), (2, 1));
        let lines = json!({"path": "b.js", "start_line": 3, "end_line": 5, "new_text": "z"});
        assert_eq!(
            call_change("edit_lines", &lines).map(|c| (c.added, c.removed)),
            Some((1, 3))
        );
        assert_eq!(call_change("bash", &json!({"path": "x"})), None);
        let event = ToolEvent {
            files: vec![change.clone(), change],
            ..ToolEvent::default()
        };
        let files = files_changed([&event]);
        assert_eq!((files.len(), files[0].added, files[0].removed), (1, 4, 2));
    }

    #[test]
    fn a_bash_section_names_its_files() {
        let files = section_changes(&[
            "src/a.rs:12 (+1 -1)",
            "- old (+9 -9)",
            "+ new",
            "b.js (+2 -0)",
        ]);
        assert_eq!(files.len(), 2);
        assert_eq!((files[0].path.as_str(), files[1].added), ("src/a.rs", 2));
    }
}
