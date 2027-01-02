//! What a run changed on disk, taken together: each file as it stood when the
//! run began (its first checkpoint) against what it holds at the end. A step
//! that a later one took back leaves nothing here.
//!
//! For whoever reads the conversation; the model never gets it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use teumi_types::{ChangedFile, SessionEvent};

use crate::engine::{prior_state, resolve_inside, PriorState};
use crate::line_diff::{diff_lines, Hunk};
use crate::secrets::SessionSecrets;

/// Files named; past it the steps still name them.
const MAX_FILES: usize = 100;
/// Files with their lines, and the diff rows of one and of all.
const MAX_DIFFS: usize = 20;
const MAX_FILE_ROWS: usize = 40;
const MAX_ROWS: usize = 200;
/// A longer line is cut.
const MAX_LINE_CHARS: usize = 240;
/// Lines that did not change, shown on each side of ones that did.
const AROUND: usize = 1;

/// What the run whose log is `events` changed below `working_dir`, in the
/// order it first touched each file. Reads the files.
pub(crate) fn of_run(
    events: &[SessionEvent],
    working_dir: &Path,
    secrets: &SessionSecrets,
) -> Vec<ChangedFile> {
    let Ok(base) = std::fs::canonicalize(working_dir) else {
        return Vec::new();
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut out: Vec<ChangedFile> = Vec::new();
    let mut rows_left = MAX_ROWS;
    for event in events {
        let SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured,
            ..
        } = event
        else {
            continue;
        };
        let Some(file) = resolve_inside(&base, path).filter(|file| !seen.contains(file)) else {
            continue;
        };
        if out.len() == MAX_FILES {
            break;
        }
        let shown = file.strip_prefix(&base).unwrap_or(&file);
        let mut changed = ChangedFile {
            path: shown.to_string_lossy().replace('\\', "/"),
            ..ChangedFile::default()
        };
        let before = match (prior_content_b64, uncaptured) {
            (_, true) => PriorState::Uncaptured,
            (Some(content), _) => PriorState::Captured(content.clone()),
            (None, _) => PriorState::Absent,
        };
        let after = prior_state(&file);
        seen.push(file);
        changed.same = before == after && before != PriorState::Uncaptured;
        if !changed.same && out.iter().filter(|f| !f.diff.is_empty()).count() < MAX_DIFFS {
            if let (Some(old), Some(new)) = (text(&before, secrets), text(&after, secrets)) {
                fill(&mut changed, &old, &new, &mut rows_left);
            }
        }
        out.push(changed);
    }
    out
}

/// A file's text; `None` when it is not known or no text.
fn text(state: &PriorState, secrets: &SessionSecrets) -> Option<String> {
    let bytes = match state {
        PriorState::Absent => Vec::new(),
        PriorState::Captured(content) => crate::b64::decode(content).ok()?,
        PriorState::Uncaptured => return None,
    };
    let text = String::from_utf8(bytes)
        .ok()
        .filter(|t| !t.contains('\0'))?;
    // Before a line is cut, so that no half of a secret is left.
    Some(secrets.clean_text(&text).unwrap_or(text))
}

/// What a file held at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// There was no such file.
    Absent,
    Text(String),
    /// Not known, or no text.
    Unknown,
}

/// A file that the log has checkpoints of, and all it held on the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStory {
    /// Below the working folder, with `/`.
    pub path: String,
    /// Where its checkpoints stand in the log.
    pub at: Vec<usize>,
    /// What it held before each of them, and last what it holds now: the
    /// change that checkpoint `n` was made for is from `held[n]` to
    /// `held[n + 1]`.
    pub held: Vec<Held>,
}

/// Every file below `working_dir` that `events` tell a change of, in the
/// order of its first one. Reads the files as they are now.
pub fn stories(
    events: &[SessionEvent],
    working_dir: &Path,
    secrets: &SessionSecrets,
) -> Vec<FileStory> {
    let Ok(base) = std::fs::canonicalize(working_dir) else {
        return Vec::new();
    };
    let held = |state: PriorState| match text(&state, secrets) {
        None => Held::Unknown,
        Some(_) if state == PriorState::Absent => Held::Absent,
        Some(text) => Held::Text(text),
    };
    let mut known: HashMap<PathBuf, usize> = HashMap::new();
    // One file can be named in several ways; each is resolved once.
    let mut resolved: HashMap<&str, Option<PathBuf>> = HashMap::new();
    let mut out: Vec<FileStory> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    let here = crate::moving::written_here(events, working_dir);
    for (at, event) in events.iter().enumerate() {
        // A file of a folder the chat left is none of this one.
        if here.as_ref().is_some_and(|here| !here[at]) {
            continue;
        }
        let SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured,
            ..
        } = event
        else {
            continue;
        };
        let file = resolved
            .entry(path)
            .or_insert_with(|| resolve_inside(&base, path));
        let Some(file) = file.clone() else {
            continue;
        };
        let nth = *known.entry(file).or_insert_with_key(|file| {
            let shown = file.strip_prefix(&base).unwrap_or(file);
            out.push(FileStory {
                path: shown.to_string_lossy().replace('\\', "/"),
                at: Vec::new(),
                held: Vec::new(),
            });
            files.push(file.clone());
            out.len() - 1
        });
        let before = match (prior_content_b64, uncaptured) {
            (_, true) => PriorState::Uncaptured,
            (Some(content), _) => PriorState::Captured(content.clone()),
            (None, _) => PriorState::Absent,
        };
        out[nth].at.push(at);
        out[nth].held.push(held(before));
    }
    for (story, file) in out.iter_mut().zip(&files) {
        story.held.push(held(prior_state(file)));
    }
    out
}

/// Counts what changed and writes it as the hunks of a unified diff.
fn fill(file: &mut ChangedFile, old: &str, new: &str, rows_left: &mut usize) {
    let hunks = diff_lines(old, new);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    file.added = count(hunks.iter().map(|h| h.added.len()).sum());
    file.removed = count(hunks.iter().map(|h| h.removed.len()).sum());
    let lines: Vec<&str> = new.lines().collect();
    let mut room = MAX_FILE_ROWS.min(*rows_left);
    // How far the old file's line numbers are behind the new one's.
    let mut ahead = 0i64;
    let mut rest = hunks.as_slice();
    while let Some(first) = rest.first() {
        // Changes whose surroundings touch stand in one hunk.
        let near =
            |pair: &[Hunk]| pair[1].line - (pair[0].line + pair[0].added.len()) <= 2 * AROUND;
        let many = 1 + rest.windows(2).take_while(|pair| near(pair)).count();
        let (group, later) = rest.split_at(many);
        rest = later;
        let from = first.line.saturating_sub(AROUND).max(1);
        let mut body: Vec<String> = Vec::new();
        let mut at = from;
        let keep = |body: &mut Vec<String>, from: usize, to: usize| {
            let end = to.min(lines.len() + 1);
            body.extend((from..end).map(|n| row(' ', lines[n - 1])));
        };
        let grown = |h: &Hunk| h.added.len() as i64 - h.removed.len() as i64;
        for hunk in group {
            keep(&mut body, at, hunk.line);
            body.extend(hunk.removed.iter().map(|line| row('-', line)));
            body.extend(hunk.added.iter().map(|line| row('+', line)));
            at = hunk.line + hunk.added.len();
        }
        keep(&mut body, at, at + AROUND);
        body.truncate(room);
        if body.is_empty() {
            break;
        }
        let side = |sign: char| body.iter().filter(|row| !row.starts_with(sign)).count();
        file.diff.push_str(&format!(
            "@@ -{},{} +{from},{} @@\n",
            from as i64 - ahead,
            side('+'),
            side('-')
        ));
        for row in &body {
            file.diff.push_str(row);
            file.diff.push('\n');
        }
        room -= body.len();
        *rows_left -= body.len();
        ahead += group.iter().map(grown).sum::<i64>();
    }
}

fn row(sign: char, line: &str) -> String {
    let mut out = String::from(sign);
    out.extend(line.chars().take(MAX_LINE_CHARS));
    if line.chars().nth(MAX_LINE_CHARS).is_some() {
        out.push('\u{2026}');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkpoint(path: &str, before: Option<&str>) -> SessionEvent {
        SessionEvent::Checkpoint {
            path: path.into(),
            prior_content_b64: before.map(|text| crate::b64::encode(text.as_bytes())),
            event_index: 0,
            uncaptured: false,
        }
    }

    #[test]
    fn a_file_is_compared_with_how_the_run_found_it() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write(
            "a.js",
            "one\nTWO\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\nten\n",
        );
        write("new.js", "hello\n");
        write("back.js", "as it was\n");
        let absolute = dir.path().join("a.js");
        let events = [
            checkpoint(
                "a.js",
                Some("one\ntwo\n2b\nthree\nfour\nfive\nsix\nseven\neight\nnine\n"),
            ),
            checkpoint("new.js", None),
            // A later step's copy of the same file, by its other name.
            checkpoint(&absolute.to_string_lossy(), Some("something in between\n")),
            checkpoint("back.js", Some("as it was\n")),
            checkpoint("gone.js", Some("bye\n")),
        ];
        let files = of_run(&events, dir.path(), &SessionSecrets::default());
        let told: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.added, f.removed, f.same))
            .collect();
        assert_eq!(
            told,
            [
                ("a.js", 3, 3, false),
                ("new.js", 1, 0, false),
                ("back.js", 0, 0, true),
                ("gone.js", 0, 1, false),
            ]
        );
        assert_eq!(
            files[0].diff,
            "@@ -1,4 +1,3 @@\n one\n-two\n-2b\n+TWO\n three\n\
             @@ -8,3 +7,4 @@\n seven\n-eight\n+EIGHT\n nine\n+ten\n"
        );
        assert_eq!(files[1].diff, "@@ -1,0 +1,1 @@\n+hello\n");
        assert_eq!(files[3].diff, "@@ -1,1 +1,0 @@\n-bye\n");
    }

    #[test]
    fn a_long_change_is_cut_but_counted_and_a_secret_is_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let long: String = (0..500).map(|n| format!("line {n}\n")).collect();
        std::fs::write(dir.path().join("a.txt"), &long).unwrap();
        std::fs::write(dir.path().join("b.env"), "T=hunter2-hunter2\n").unwrap();
        std::fs::write(dir.path().join("c.bin"), [0u8, 159, 1]).unwrap();
        let secrets = SessionSecrets::default();
        secrets.set("TOKEN", "hunter2-hunter2").unwrap();
        let events = ["a.txt", "b.env", "c.bin"].map(|path| checkpoint(path, None));
        let files = of_run(&events, dir.path(), &secrets);
        assert_eq!(files[0].added, 500);
        assert_eq!(files[0].diff.lines().count(), 1 + MAX_FILE_ROWS);
        assert!(files[1].diff.ends_with("+T=[secret TOKEN]\n"), "{files:?}");
        assert!(files[2].diff.is_empty() && !files[2].same);
    }
}
