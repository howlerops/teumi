//! What a turn did, in plain words: one step per tool call (`Read
//! src/a.rs`), a finished group as one line (`5 steps, 1 failed: 2
//! commands, 2 files read`) and the files it changed with their counts.

use crate::diff::{diff_row_text, diff_rows, DiffKind, DiffRow};
use crate::{approval_summary, tool_duration, ToolEvent, TranscriptEntry};
use serde::{Deserialize, Serialize};
use teumi_types::ChangedFile;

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
pub fn refused(event: &ToolEvent) -> bool {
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
        crate::SAVE_LESSON => "Remember for the next chats:",
        crate::USE_SCREEN => {
            let what = approval_summary(name, args, STEP_TITLE_MAX);
            return format!("See and use this computer's screen, {what}");
        }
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
        // A sweep names its files without counting their lines.
        Kind::Changed if event.files.iter().any(|f| f.added + f.removed > 0) => {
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

/// The files a conversation (or a part of it) changed, each once, in the
/// order they came: by a turn's own account ([`TranscriptEntry::Changes`])
/// where there is one, else step by step.
pub fn files_of<'a>(entries: impl IntoIterator<Item = &'a TranscriptEntry>) -> Vec<FileChange> {
    let mut out: Vec<FileChange> = Vec::new();
    let mut turn: Vec<FileChange> = Vec::new();
    for entry in entries {
        match entry {
            TranscriptEntry::ToolSummary { events, .. } => add(&mut turn, files_changed(events)),
            TranscriptEntry::Changes { files } => {
                for file in files {
                    let known = turn.iter().position(|c| same_file(&c.path, &file.path));
                    match known {
                        Some(at) if file.same => {
                            turn.remove(at);
                        }
                        // Not known by its text: the steps know more.
                        Some(_) if file.added + file.removed == 0 => {}
                        Some(at) => {
                            turn[at].added = file.added;
                            turn[at].removed = file.removed;
                        }
                        None if file.same => {}
                        None => turn.push(FileChange {
                            path: file.path.clone(),
                            added: file.added,
                            removed: file.removed,
                        }),
                    }
                }
                add(&mut out, std::mem::take(&mut turn));
            }
            _ => {}
        }
    }
    add(&mut out, turn);
    out
}

fn add(files: &mut Vec<FileChange>, more: Vec<FileChange>) {
    for change in more {
        match files.iter_mut().find(|f| same_file(&f.path, &change.path)) {
            Some(have) => {
                have.added += change.added;
                have.removed += change.removed;
            }
            None => files.push(change),
        }
    }
}

/// Whether two names stand for one file: a tool call may have the whole path
/// where the turn's account has the one from the session's folder on.
pub fn same_file(a: &str, b: &str) -> bool {
    let plain = |path: &str| {
        let path = path.replace('\\', "/");
        path.strip_prefix("./").map(str::to_string).unwrap_or(path)
    };
    let (a, b) = (plain(a), plain(b));
    let whole = |long: &str, short: &str| {
        let rest = long.strip_suffix(short);
        rest.is_some_and(|rest| {
            rest.ends_with('/') && (rest.starts_with('/') || rest.contains(':'))
        })
    };
    a == b || whole(&a, &b) || whole(&b, &a)
}

/// Files named at the end of a turn, and what stands before the first and the
/// others.
pub const CLOSING_FILES: usize = 6;
pub const CHANGED_LEAD: &str = "Changed  ";
pub const CHANGED_INDENT: &str = "         ";
/// Diff rows that all files of a turn get at its end, and the least one gets.
pub const CLOSING_ROWS: usize = 16;
const CLOSING_LEAST: usize = 3;

/// What `file` changed, for the end of its turn: at most its share of
/// [`CLOSING_ROWS`] when `files` have lines to show, and how many rows more
/// there are.
pub fn closing_diff(file: &ChangedFile, files: usize) -> (Vec<DiffRow>, usize) {
    let whole = format!("diff --git a/x b/x\n{}", file.diff);
    let mut rows = diff_rows(&whole);
    // The file has a row of its own, and the line numbers say where.
    rows.retain(|row| !matches!(row.kind, DiffKind::File | DiffKind::Hunk));
    let share = (CLOSING_ROWS / files.max(1)).max(CLOSING_LEAST);
    // One row more is no reason to cut. Lines that stay go first.
    if rows.len() > share + 1 {
        rows.retain(|row| row.kind != DiffKind::Context);
    }
    if rows.len() > share + 1 {
        rows.truncate(share);
    }
    let shown = |kind| rows.iter().filter(|row| row.kind == kind).count();
    let changed = (file.added + file.removed) as usize;
    let hidden = changed.saturating_sub(shown(DiffKind::Added) + shown(DiffKind::Removed));
    (rows, hidden)
}

/// The end of a turn as lines of text: each file it changed with its counts,
/// and under it what changed.
pub fn closing_lines(files: &[ChangedFile]) -> Vec<(DiffKind, String)> {
    let files: Vec<&ChangedFile> = files.iter().filter(|file| !file.same).collect();
    let shown = files.len().min(CLOSING_FILES);
    let mut out = Vec::new();
    for (n, file) in files[..shown].iter().enumerate() {
        let lead = if n == 0 { CHANGED_LEAD } else { CHANGED_INDENT };
        let mut counts = String::new();
        if file.added > 0 {
            counts.push_str(&format!("  +{}", file.added));
        }
        if file.removed > 0 {
            counts.push_str(&format!("  \u{2212}{}", file.removed));
        }
        out.push((DiffKind::File, format!("{lead}{}{counts}", file.path)));
        let (rows, hidden) = closing_diff(file, shown);
        out.extend(rows.iter().map(|row| (row.kind, diff_row_text(row))));
        if hidden > 0 {
            out.push((DiffKind::Info, format!("      {}", closing_more(hidden))));
        }
    }
    if files.len() > shown {
        let more = format!("{CHANGED_INDENT}and {} more", files.len() - shown);
        out.push((DiffKind::Info, more));
    }
    out
}

/// The row under a file whose lines were not all shown.
pub fn closing_more(hidden: usize) -> String {
    let lines = if hidden == 1 { "line" } else { "lines" };
    format!("\u{2026} {hidden} more changed {lines}")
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

/// How many files a bash result's change section counts without a name: its
/// last line, `... 110 more files changed`.
pub(crate) fn section_more(section: &[&str]) -> u32 {
    let more = |line: &&str| {
        let count = line.trim_end().strip_suffix(" more files changed")?;
        count.strip_prefix("... ")?.parse().ok()
    };
    section.iter().rev().find_map(more).unwrap_or(0)
}

/// The files a `replace` result names (`src/a.rs (3)`, and after the first
/// ones `255 more file(s): b.rs (1), c.rs (2)`), and how many more its first
/// line counts. A long result is cut, so there may be some. It counts places
/// and not lines, so the files come without line counts.
pub(crate) fn replaced_files(content: &str) -> (Vec<FileChange>, u32) {
    let mut lines = content.lines();
    let total = lines.next().and_then(|line| {
        let rest = line.strip_prefix("replaced ")?;
        let (_, rest) = rest.split_once(" occurrence(s) in ")?;
        rest.split_once(" file(s)")?.0.parse::<usize>().ok()
    });
    let Some(total) = total else {
        return (Vec::new(), 0);
    };
    let named = |text: &str| {
        let (path, count) = text.strip_suffix(')')?.rsplit_once(" (")?;
        count.parse::<u32>().ok()?;
        Some(path.to_string())
    };
    let mut paths: Vec<String> = Vec::new();
    for line in lines.filter(|line| !line.starts_with("- ") && !line.starts_with("+ ")) {
        match line.split_once(" more file(s): ") {
            Some((_, rest)) => paths.extend(rest.split(", ").filter_map(named)),
            None => paths.extend(named(line)),
        }
    }
    paths.truncate(total);
    let more = u32::try_from(total - paths.len()).unwrap_or(u32::MAX);
    let files = paths.into_iter().map(|path| FileChange {
        path,
        ..FileChange::default()
    });
    (files.collect(), more)
}

/// A bash call's whole command, where its title is only the start of it.
pub fn whole_command(name: &str, args: &serde_json::Value) -> Option<String> {
    let command = args.get("command")?.as_str()?.trim();
    let cut = name == "bash" && teumi_types::tool_title(name, args).as_deref() != Some(command);
    (cut && !command.is_empty()).then(|| command.to_string())
}

/// The names of the helpers a `delegate` call starts, in its order.
pub fn helpers(name: &str, args: &serde_json::Value) -> Vec<String> {
    if name != "delegate" {
        return Vec::new();
    }
    let text = |item: &serde_json::Value, key: &str| {
        let words = item.get(key)?.as_str()?.trim();
        let line: Vec<&str> = words.lines().next()?.split_whitespace().collect();
        (!line.is_empty()).then(|| line.join(" "))
    };
    let named = |item| text(item, "description").or_else(|| text(item, "task"));
    match args.get("tasks").and_then(|tasks| tasks.as_array()) {
        Some(tasks) => tasks.iter().filter_map(named).collect(),
        None => named(args).into_iter().collect(),
    }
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

    fn changed(path: &str, added: u32, removed: u32, diff: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            added,
            removed,
            diff: diff.into(),
            same: false,
        }
    }

    #[test]
    fn a_turns_own_account_wins_over_its_steps() {
        let step = |path: &str, added, removed| ToolEvent {
            files: vec![FileChange {
                path: path.into(),
                added,
                removed,
            }],
            ..event("edit", path)
        };
        let steps = |events| TranscriptEntry::ToolSummary {
            line: String::new(),
            events,
        };
        let entries = [
            steps(vec![step("/w/src/a.rs", 2, 0), step("b.rs", 1, 1)]),
            steps(vec![step("./src/a.rs", 1, 2), step("img.png", 5, 0)]),
            TranscriptEntry::Changes {
                files: vec![
                    changed("src/a.rs", 1, 0, ""),
                    ChangedFile {
                        same: true,
                        ..changed("b.rs", 0, 0, "")
                    },
                    changed("img.png", 0, 0, ""),
                    changed("c.rs", 4, 0, ""),
                ],
            },
            // The next turn, from before there was such an account.
            steps(vec![step("src/a.rs", 1, 1)]),
        ];
        let told: Vec<_> = files_of(&entries[..3])
            .into_iter()
            .map(|f| (f.path, f.added, f.removed))
            .collect();
        let want = |name: &str, added, removed| (name.to_string(), added, removed);
        assert_eq!(files_of(&entries)[0].added, 2, "both turns");
        assert_eq!(
            told,
            [
                want("/w/src/a.rs", 1, 0),
                want("img.png", 5, 0),
                want("c.rs", 4, 0)
            ]
        );
    }

    #[test]
    fn a_turn_ends_with_the_lines_it_changed_and_counts_the_rest() {
        let long: String = (1..=30).map(|n| format!("+line {n}\n")).collect();
        let files = [
            changed("a.rs", 1, 1, "@@ -4,2 +4,2 @@\n keep\n-old\n+new\n"),
            changed("long.rs", 30, 0, &format!("@@ -0,0 +1,30 @@\n{long}")),
            ChangedFile {
                same: true,
                ..changed("same.rs", 0, 0, "")
            },
        ];
        let lines: Vec<String> = closing_lines(&files).into_iter().map(|(_, l)| l).collect();
        assert_eq!(lines[0], "Changed  a.rs  +1  \u{2212}1");
        assert_eq!(lines[1..4], ["    4  keep", "    5 -old", "    5 +new"]);
        assert_eq!(lines[4], "         long.rs  +30");
        assert_eq!(lines[5], "    1 +line 1");
        assert_eq!(lines.len(), 5 + CLOSING_ROWS / 2 + 1);
        assert_eq!(
            lines.last().unwrap(),
            "      \u{2026} 22 more changed lines"
        );
        // With little room, what stayed goes before what changed.
        let (rows, hidden) = closing_diff(&files[0], 16);
        assert_eq!((rows.len(), hidden), (3, 0));
        let around = "@@ -1,5 +1,5 @@\n a\n b\n-c\n+C\n d\n e\n";
        let (rows, hidden) = closing_diff(&changed("b.rs", 1, 1, around), 16);
        assert_eq!((rows.len(), hidden), (2, 0));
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
    fn a_sweep_names_its_files_and_counts_the_ones_it_left_out() {
        let report = "replaced 7 occurrence(s) in 5 file(s) under src\n\
            a.rs (3)\na.rs:12\n- old (1)\n+ new (1)\n\
            a.rs: ... (1 more occurrence(s) not shown)\n\
            4 more file(s): b (x).rs (1), c.rs (2)\n1 file(s) skipped (binary)";
        let (files, more) = replaced_files(report);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!((paths, more), (vec!["a.rs", "b (x).rs", "c.rs"], 2));
        assert_eq!(
            replaced_files("dry run: would replace 1 occurrence(s) in 1 file(s)\na.rs (1)").0,
            []
        );
        assert_eq!(
            section_more(&["a.rs:1 (+1 -0)", "+ x", "... 110 more files changed"]),
            110
        );
        assert_eq!(section_more(&["+ ... 110 more files changed"]), 0);
    }

    #[test]
    fn a_command_is_kept_whole_only_where_its_title_is_cut() {
        let whole = |command: &str| whole_command("bash", &json!({"command": command}));
        assert_eq!(whole(" cargo test "), None);
        assert_eq!(whole("cd a\nmake").as_deref(), Some("cd a\nmake"));
        assert!(whole(&"a".repeat(81)).is_some());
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
