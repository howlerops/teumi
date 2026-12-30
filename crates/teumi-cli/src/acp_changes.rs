//! What a step printed and what it changed, for an ACP client.
//!
//! A client reads nothing about a step after its end, so both go out with the
//! end. What a file held before comes from the checkpoints that the engine
//! saves for `rewind`; what it holds now is read when the tool is done, before
//! the next one starts. A step that changed many files tells the text of the
//! first and the names of all.

use crate::acp_steps::Steps;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::time::Duration;
use teumi_core::{b64, fsguard, SessionEvent, ToolActivity};

/// Files longer than this are not shown as a change.
const FILE_MAX: usize = 512 * 1024;
/// The most a change says of one file, before or after, and all changes of a
/// step together.
const CHANGE_MAX: usize = 96 * 1024;
const STEP_MAX: usize = 256 * 1024;
/// At most this many files per step are told with their text.
const FILES_MAX: usize = 20;
/// The key in the `_meta` of a step's end for the names of all files it
/// changed ([`Names`]), where `content` does not tell every one.
pub const FILES: &str = "com.howlerops.teumi/files";
/// At most this many are named; the rest are counted. That many names are
/// about 100 KB.
const NAMES_MAX: usize = 2000;
/// Unchanged lines around a change.
const CONTEXT: usize = 3;
/// A result's text: this much of its start and of its end.
const HEAD_MAX: usize = 16 * 1024;
const TAIL_MAX: usize = 48 * 1024;
/// How long the files of one step may take to read.
const READ_LIMIT: Duration = Duration::from_secs(2);

/// One file before and after a step. `None` = there was, or is, no such file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileChange {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl FileChange {
    /// As an ACP `diff`: the changed lines with a few around them, and keys
    /// taken out first. `None` when nothing is left to show.
    pub fn told(&self, steps: &Steps) -> Option<Value> {
        let clean = |text: &String| steps.clean(text);
        let (before, after) = (self.before.as_ref().map(clean), self.after.as_ref());
        let after = after.map(clean).unwrap_or_default();
        if before.as_ref() == Some(&after) {
            return None;
        }
        let (old, new) = match &before {
            Some(before) => changed_part(before, &after),
            None => ("", after.as_str()),
        };
        if old.len().max(new.len()) > CHANGE_MAX {
            return None;
        }
        let mut told = json!({"type": "diff", "path": self.path, "newText": new});
        // Left out for a file that is new.
        if before.is_some() {
            told["oldText"] = json!(old);
        }
        Some(told)
    }
}

/// The lines from the first to the last that differ, with [`CONTEXT`].
fn changed_part<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str) {
    let a: Vec<&str> = old.split_inclusive('\n').collect();
    let b: Vec<&str> = new.split_inclusive('\n').collect();
    let same = |(x, y): &(&&str, &&str)| x == y;
    let start = a.iter().zip(&b).take_while(same).count();
    let room = a.len().min(b.len()) - start;
    let end = a.iter().rev().zip(b.iter().rev()).take(room);
    let end = end.take_while(same).count().saturating_sub(CONTEXT);
    let start = start.saturating_sub(CONTEXT);
    let cut = |text: &'a str, lines: &[&str]| {
        let from: usize = lines[..start].iter().map(|l| l.len()).sum();
        let less: usize = lines[lines.len() - end..].iter().map(|l| l.len()).sum();
        &text[from..text.len() - less]
    };
    (cut(old, &a), cut(new, &b))
}

/// The file that a file tool's call names.
fn named(name: &str, args: &Value) -> Option<String> {
    matches!(name, "write" | "edit" | "edit_lines")
        .then(|| args.get("path")?.as_str().map(str::to_string))
        .flatten()
}

/// The change that a call of a file tool makes to a file that holds `before`.
/// `None` for any other tool, and for a call that would fail.
fn change_by(name: &str, args: &Value, cwd: &Path, before: Option<String>) -> Option<FileChange> {
    let path = cwd.join(named(name, args)?);
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let number = |key: &str| usize::try_from(args.get(key)?.as_u64()?).ok();
    let after = match name {
        "write" => text("content")?.to_string(),
        "edit" => {
            let (held, old, new) = (before.as_ref()?, text("old_string")?, text("new_string")?);
            if old.is_empty() || !held.contains(old) {
                return None;
            }
            match args.get("replace_all").and_then(Value::as_bool) {
                Some(true) => held.replace(old, new),
                _ => held.replacen(old, new, 1),
            }
        }
        _ => {
            let held = before.as_ref()?;
            let lines: Vec<&str> = held.split_inclusive('\n').collect();
            let (start, end) = (number("start_line")?, number("end_line")?);
            if start == 0 || end < start || end > lines.len() {
                return None;
            }
            let mut new = text("new_text")?.to_string();
            if !new.is_empty() && !new.ends_with('\n') && lines[end - 1].ends_with('\n') {
                new.push('\n');
            }
            [&lines[..start - 1].concat(), &new, &lines[end..].concat()]
                .map(String::as_str)
                .concat()
        }
    };
    Some(FileChange {
        path,
        before,
        after: Some(after),
    })
}

/// [`change_by`] on the file as it is now, for the question about the call.
pub fn change_ahead(name: &str, args: &Value, cwd: &Path) -> Option<FileChange> {
    let path = cwd.join(named(name, args)?);
    let before = read_now(vec![path], cwd).pop()?.1.ok()?;
    change_by(name, args, cwd, before)
}

/// [`change_by`] of a call in the log. `before` is what the files held before
/// each call of its turn, whichever that was: the right one is the first that
/// the call fits, and that leads to what the file held next. It and those
/// ahead of it are used up.
pub fn change_then(
    name: &str,
    args: &Value,
    cwd: &Path,
    before: &mut Vec<(&str, Option<String>)>,
) -> Option<FileChange> {
    let path = named(name, args)?;
    let of_file = |at: usize| before[at].0 == path;
    let held: Vec<usize> = (0..before.len()).filter(|at| of_file(*at)).collect();
    let (nth, change) = held.iter().enumerate().find_map(|(nth, at)| {
        let change = change_by(name, args, cwd, before[*at].1.clone())?;
        let next = held.get(nth + 1).map(|next| &before[*next].1);
        next.is_none_or(|next| *next == change.after)
            .then_some((nth, change))
    })?;
    let mut n = 0;
    before.retain(|(p, _)| {
        n += usize::from(*p == path);
        *p != path || n > nth + 1
    });
    Some(change)
}

/// What a checkpoint says a file held, and `None` when it does not know or the
/// file is no text.
pub fn held_before(event: &SessionEvent) -> Option<(&str, Option<String>)> {
    match event {
        SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured: false,
            ..
        } => {
            let before = match prior_content_b64 {
                Some(coded) => Some(String::from_utf8(b64::decode(coded).ok()?).ok()?),
                None => None,
            };
            Some((path, before))
        }
        _ => None,
    }
}

/// What each of `paths` holds: `Ok(None)` where there is no file, `Err` where
/// it is too long or no text. A file outside of `cwd` is not read: a model may
/// name one that its tool would refuse. What does not answer in time is
/// missing, with all that come after it.
fn read_now(paths: Vec<PathBuf>, cwd: &Path) -> Vec<(PathBuf, Result<Option<String>, ()>)> {
    // A stuck drive must not hold up the run: the thread is left behind.
    if paths.is_empty() || paths.iter().any(|p| fsguard::stalled_at(p).is_some()) {
        return Vec::new();
    }
    let (send, receive) = mpsc::channel();
    let cwd = cwd.to_path_buf();
    let text_of = |path: &Path, cwd: &Path| {
        let real = match path.canonicalize() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            real => real?,
        };
        let meta = real.metadata()?;
        if !real.starts_with(cwd) || !meta.is_file() || meta.len() > FILE_MAX as u64 {
            return Err(ErrorKind::Other.into());
        }
        std::fs::read_to_string(&real).map(Some)
    };
    let read = move || {
        let Ok(cwd) = cwd.canonicalize() else { return };
        for path in paths {
            let text = text_of(&path, &cwd).map_err(|_: std::io::Error| ());
            if send.send((path, text)).is_err() {
                return;
            }
        }
    };
    if std::thread::Builder::new().spawn(read).is_err() {
        return Vec::new();
    }
    let until = std::time::Instant::now() + READ_LIMIT;
    let left = || until.saturating_duration_since(std::time::Instant::now());
    let wait = || std::iter::from_fn(|| receive.recv_timeout(left()).ok()).collect();
    tokio::task::block_in_place(wait)
}

/// The files that a step changed, each once: its path as the engine has it, and
/// whether there was no such file before.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Names {
    files: Vec<(String, bool)>,
    known: HashSet<String>,
}

impl Names {
    pub fn add(&mut self, event: &SessionEvent) {
        let SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured,
            ..
        } = event
        else {
            return;
        };
        if self.known.insert(path.clone()) {
            let new = prior_content_b64.is_none() && !uncaptured;
            self.files.push((path.clone(), new));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The step's `_meta` when only `told` of the files are in its `content`:
    /// the paths from the session's folder, and how many are left out.
    pub fn meta(&self, told: usize, steps: &Steps) -> Option<Value> {
        if self.files.len() <= told {
            return None;
        }
        let entry = |(path, new): &(String, bool)| {
            let own = Path::new(path).strip_prefix(&steps.cwd);
            let own = own.map_or(path.clone(), |own| own.to_string_lossy().into_owned());
            let mut entry = json!({"path": steps.clean(&own)});
            if *new {
                entry["new"] = json!(true);
            }
            entry
        };
        let files: Vec<Value> = self.files.iter().take(NAMES_MAX).map(entry).collect();
        let more = self.files.len() - files.len();
        Some(json!({FILES: {"files": files, "more": more}}))
    }
}

/// What came of a call: the files it changed with their text, and the names of
/// all of them.
#[derive(Debug, Clone, Default)]
pub struct Changed {
    pub texts: Vec<FileChange>,
    pub names: Names,
}

/// A call that is running, and what the files it changes held before.
struct Open {
    call_id: Option<String>,
    name: String,
    /// The file it names, when it is a file tool's.
    path: Option<String>,
    before: Vec<(String, Option<String>)>,
    names: Names,
}

/// Follows the engine's tool calls and checkpoints. All of it is told by the
/// engine as it happens.
#[derive(Default)]
pub struct Changes(Mutex<Vec<Open>>);

impl Changes {
    fn open(&self) -> std::sync::MutexGuard<'_, Vec<Open>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new run: what an aborted one left open is over.
    pub fn clear(&self) {
        self.open().clear();
    }

    /// A file is about to change, or a command just changed it. It belongs to
    /// the call that names it; a command that changes files runs alone.
    pub fn checkpoint(&self, event: &SessionEvent) {
        let SessionEvent::Checkpoint { path, .. } = event else {
            return;
        };
        let mut open = self.open();
        let by_name = open.iter().rposition(|c| c.path.as_deref() == Some(path));
        let at = by_name.or_else(|| open.iter().rposition(|c| c.path.is_none()));
        let Some(call) = at.map(|at| &mut open[at]) else {
            return;
        };
        // A file tool names its one file itself, and it may yet fail.
        if call.path.is_none() {
            call.names.add(event);
        }
        let Some((path, before)) = held_before(event) else {
            return;
        };
        let known = call.before.iter().any(|(p, _)| p == path);
        if !known && call.before.len() < FILES_MAX {
            call.before.push((path.to_string(), before));
        }
    }

    /// Follows a call; at its end, the files it changed.
    pub fn follow(&self, activity: &ToolActivity, cwd: &Path) -> Changed {
        match activity {
            ToolActivity::Start {
                name,
                call_id,
                arguments,
            } => {
                let path = arguments.as_ref().and_then(|args| named(name, args));
                self.open().push(Open {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    path,
                    before: Vec::new(),
                    names: Names::default(),
                });
                Changed::default()
            }
            ToolActivity::Done {
                name,
                call_id,
                is_error,
                ..
            } => {
                let ended = {
                    let mut open = self.open();
                    let at = open
                        .iter()
                        .position(|c| c.call_id == *call_id && c.name == *name);
                    at.map(|at| open.remove(at))
                };
                let Some(Open {
                    before, mut names, ..
                }) = ended
                else {
                    return Changed::default();
                };
                // A command that failed has changed what it changed; a sweep
                // that failed has not begun.
                if *is_error && name == "replace" {
                    names = Names::default();
                }
                let paths = before.iter().map(|(path, _)| cwd.join(path)).collect();
                let now = read_now(paths, cwd);
                let both = before.into_iter().zip(now);
                let texts = both.filter_map(|((_, before), (path, after))| {
                    let after = after.ok()?;
                    (before != after).then_some(FileChange {
                        path,
                        before,
                        after,
                    })
                });
                Changed {
                    texts: texts.collect(),
                    names,
                }
            }
            _ => Changed::default(),
        }
    }
}

/// The `content` of a step that has ended, or `None` when there is nothing to
/// it that the title does not say.
pub fn content(
    steps: &Steps,
    name: &str,
    is_error: bool,
    output: Option<&str>,
    changes: &[FileChange],
) -> Option<Value> {
    let mut room = STEP_MAX;
    let mut content: Vec<Value> = Vec::new();
    for change in changes.iter().filter_map(|c| c.told(steps)) {
        let size = |field: &str| change[field].as_str().map_or(0, str::len);
        if let Some(left) = room.checked_sub(size("oldText") + size("newText")) {
            room = left;
            content.push(change);
        }
    }
    let all_told = content.len() == changes.len() && !content.is_empty();
    // What was read is the file, and what was edited is the change.
    // A plan is told as a plan.
    let quiet = matches!(name, "read" | "read_minified" | "plan")
        || (matches!(name, "write" | "edit" | "edit_lines" | "replace") && !content.is_empty());
    if let Some(output) = output.filter(|_| is_error || !quiet) {
        let text = printed(steps, name, output, all_told);
        if !text.trim().is_empty() {
            content.push(json!({"type": "content", "content": {"type": "text", "text": text}}));
        }
    }
    (!content.is_empty()).then_some(Value::Array(content))
}

/// A result as text for a person: without what a terminal would act on, the
/// good exit code, and the list of changed files when those are told as such.
fn printed(steps: &Steps, name: &str, output: &str, changes_told: bool) -> String {
    let clean = steps.clean(output);
    let text = teumi_view::terminal_text(&clean);
    let mut lines: Vec<&str> = text.trim_end().split('\n').collect();
    if name == "bash" {
        let last = lines
            .last()
            .filter(|l| l.starts_with("exit code: "))
            .copied();
        if last.is_some() {
            lines.pop();
        }
        if changes_told {
            let marker = teumi_view::BASH_CHANGES_MARKER;
            if let Some(at) = lines.iter().rposition(|l| *l == marker) {
                lines.truncate(at);
            }
        }
        lines.extend(last.filter(|l| *l != "exit code: 0"));
    }
    both_ends(&lines.join("\n"))
}

/// A long text without its middle.
fn both_ends(text: &str) -> String {
    if text.len() <= HEAD_MAX + TAIL_MAX {
        return text.to_string();
    }
    let up = |mut at: usize| {
        while !text.is_char_boundary(at) {
            at += 1;
        }
        at
    };
    let (head, tail) = (up(HEAD_MAX), up(text.len() - TAIL_MAX));
    let left_out = text[head..tail].chars().count();
    format!(
        "{}\n[{left_out} characters left out]\n{}",
        &text[..head],
        &text[tail..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(before: Option<&str>, after: Option<&str>) -> FileChange {
        FileChange {
            path: "/w/a".into(),
            before: before.map(str::to_string),
            after: after.map(str::to_string),
        }
    }

    #[test]
    fn a_change_is_told_with_the_lines_around_it() {
        let steps = Steps::default();
        let old: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let new = old.replace("10\n", "ten\n");
        let told = change(Some(&old), Some(&new)).told(&steps).unwrap();
        assert_eq!(told["oldText"], "7\n8\n9\n10\n11\n12\n13\n");
        assert_eq!(told["newText"], "7\n8\n9\nten\n11\n12\n13\n");
        // Lines that repeat: the same start and end must not overlap.
        let told = change(Some("a\na\n"), Some("a\na\na\n")).told(&steps);
        assert_eq!(told.unwrap()["newText"], "a\na\na\n");
        let told = change(None, Some("x\n")).told(&steps).unwrap();
        assert_eq!(
            (told.get("oldText"), &told["newText"]),
            (None, &json!("x\n"))
        );
        let told = change(Some("x\n"), None).told(&steps).unwrap();
        assert_eq!(
            (&told["oldText"], &told["newText"]),
            (&json!("x\n"), &json!(""))
        );
        assert!(change(Some("x"), Some("x")).told(&steps).is_none());
        let long = "a\n".repeat(CHANGE_MAX);
        assert!(change(None, Some(&long)).told(&steps).is_none());
    }

    #[test]
    fn a_call_makes_the_change_its_tool_would() {
        let by = |name: &str, args: Value, before: &str| {
            change_by(name, &args, Path::new("/w"), Some(before.to_string()))
                .map(|c| c.after.unwrap())
        };
        let edit = json!({"path": "a", "old_string": "x", "new_string": "y"});
        assert_eq!(by("edit", edit.clone(), "a x").as_deref(), Some("a y"));
        assert_eq!(by("edit", edit, "a"), None);
        let all = json!({"path": "a", "old_string": "x", "new_string": "y", "replace_all": true});
        assert_eq!(by("edit", all, "x x").as_deref(), Some("y y"));
        let lines = json!({"path": "a", "start_line": 2, "end_line": 2, "new_text": "B"});
        let got = by("edit_lines", lines.clone(), "a\nb\nc\n");
        assert_eq!(got.as_deref(), Some("a\nB\nc\n"));
        assert_eq!(
            by("edit_lines", lines.clone(), "a\nb").as_deref(),
            Some("a\nB")
        );
        assert_eq!(by("edit_lines", lines, "a\n"), None);
        assert_eq!(by("bash", json!({"path": "a"}), "a"), None);
    }

    /// The log has the checkpoints of a turn before its results, and does not
    /// say which call each belongs to.
    #[test]
    fn a_call_in_the_log_finds_what_its_file_held() {
        let held = |text: &str| Some(text.to_string());
        // An edit, a command, a write, all of the same file.
        let mut before = vec![
            ("a", held("1")),
            ("b", None),
            ("a", held("2")),
            ("a", held("3")),
        ];
        let edit = json!({"path": "a", "old_string": "1", "new_string": "2"});
        let write = json!({"path": "a", "content": "4"});
        let mut then = |name: &str, args: &Value| {
            let change = change_then(name, args, Path::new("/w"), &mut before);
            change.map(|c| (c.before, c.after))
        };
        assert_eq!(then("edit", &edit), Some((held("1"), held("2"))));
        assert_eq!(then("write", &write), Some((held("3"), held("4"))));
        assert_eq!(then("write", &write), None);
        let other = json!({"path": "b", "content": "4"});
        assert_eq!(then("write", &other), Some((None, held("4"))));
    }

    #[test]
    fn a_result_is_told_without_keys_and_escapes() {
        let steps = Steps::default();
        steps.secrets.set("DEPLOY", "hunter2-hunter2").unwrap();
        let key = format!("sk-ant-{}", "FAKE0fake1".repeat(4));
        let marker = teumi_view::BASH_CHANGES_MARKER;
        let output =
            format!("\u{1b}[31mred\u{1b}[0m {key} hunter2-hunter2\n{marker}\na:1\nexit code: 0");
        let told = |error, output: &str, changes: &[FileChange]| {
            content(&steps, "bash", error, Some(output), changes)
        };
        let text = "red [hidden key] [secret DEPLOY]";
        let new = change(None, Some(&key));
        let got = told(false, &output, &[new]).unwrap();
        assert_eq!(got[0]["newText"], "[hidden key]");
        assert_eq!(got[1]["content"]["text"], text);
        // A change that could not be shown stays in the text.
        let got = told(false, &output, &[]).unwrap();
        assert_eq!(got[0]["content"]["text"], format!("{text}\n{marker}\na:1"));
        let got = told(true, "no such file\nexit code: 2", &[]).unwrap();
        assert_eq!(got[0]["content"]["text"], "no such file\nexit code: 2");
        assert!(told(false, "exit code: 0", &[]).is_none());
        assert!(content(&steps, "read", false, Some("text"), &[]).is_none());
        assert!(content(&steps, "read", true, Some("no file"), &[]).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_outside_the_folder_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(dir.path().join("mine"), "private").unwrap();
        std::fs::write(cwd.join("a"), "old").unwrap();
        let ahead = |path: &str| {
            let args = json!({"path": path, "content": "new"});
            change_ahead("write", &args, &cwd).map(|c| c.before)
        };
        assert_eq!(ahead("a"), Some(Some("old".into())));
        assert_eq!(ahead("b"), Some(None));
        assert_eq!(ahead("../mine"), None);
        assert_eq!(ahead(dir.path().join("mine").to_str().unwrap()), None);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../mine", cwd.join("link")).unwrap();
            assert_eq!(ahead("link"), None);
        }
    }

    #[test]
    fn every_file_of_a_big_step_is_named() {
        let steps = Steps {
            cwd: "/w".into(),
            ..Steps::default()
        };
        let named = |count: usize| {
            let mut names = Names::default();
            for n in 0..count {
                let event = SessionEvent::Checkpoint {
                    path: format!("/w/crates/teumi-core/src/a_module/file_{n}.rs"),
                    prior_content_b64: (n > 0).then(String::new),
                    event_index: 0,
                    uncaptured: false,
                };
                // Twice is once.
                names.add(&event);
                names.add(&event);
            }
            names
        };
        assert_eq!(named(20).meta(20, &steps), None);
        let told = named(300).meta(20, &steps).unwrap();
        let list = &told[FILES];
        let path = |n| format!("crates/teumi-core/src/a_module/file_{n}.rs");
        assert_eq!(list["files"][0], json!({"path": path(0), "new": true}));
        assert_eq!(list["files"][299], json!({"path": path(299)}));
        assert_eq!(list["more"], 0);
        assert!(told.to_string().len() < 20 * 1024);
        let told = named(5000).meta(20, &steps).unwrap();
        assert_eq!(told[FILES]["files"].as_array().unwrap().len(), NAMES_MAX);
        assert_eq!(told[FILES]["more"], 5000 - NAMES_MAX);
        assert!(told.to_string().len() < 128 * 1024);
    }

    #[test]
    fn many_changes_leave_the_list_in_the_text() {
        let steps = Steps::default();
        let long = "a\n".repeat(CHANGE_MAX / 2);
        let changes = [(); 4].map(|()| change(None, Some(&long)));
        let marker = teumi_view::BASH_CHANGES_MARKER;
        let output = format!("{marker}\na:1\nexit code: 0");
        let got = content(&steps, "bash", false, Some(&output), &changes).unwrap();
        assert_eq!(got.as_array().unwrap().len(), 3);
        assert_eq!(got[2]["content"]["text"], format!("{marker}\na:1"));
    }

    #[test]
    fn a_long_result_keeps_its_start_and_its_end() {
        let text = format!("first {} last", "\u{e4}".repeat(HEAD_MAX + TAIL_MAX));
        let short = both_ends(&text);
        assert!(short.len() < HEAD_MAX + TAIL_MAX + 64);
        assert!(short.starts_with("first ") && short.ends_with(" last"));
        assert!(
            short.contains(" characters left out]\n"),
            "{}",
            &short[..40]
        );
    }
}
