//! Per-file diffs for the files a `bash` call changed.
//!
//! `edit` and `write` carry their change in their arguments, so a client can
//! draw it. A shell command (`sed -i`, a formatter, a codegen step) has no
//! such record, so the tool takes a cheap snapshot of the git working tree
//! before the command and compares after it. The result is a short list of
//! `- ` / `+ ` rows (the shape of `ToolEvent.changes`, with a bare path row
//! heading each file) that rides the outcome's `meta` under `changes`.
//!
//! Cheap by construction: nothing runs outside a git working tree or for a
//! command that cannot write; every git call has a deadline; only files git
//! reports as changed are looked at; content is kept only for files up to
//! [`MAX_FILE_BYTES`] and [`MAX_SNAPSHOT_BYTES`] in all; the output is capped
//! in files and rows. Any failure yields no rows, never an error.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Longest a single git call may run.
const GIT_DEADLINE: Duration = Duration::from_millis(1500);
/// Longest the whole after-the-command comparison may take.
const COMPARE_BUDGET: Duration = Duration::from_millis(2500);
/// Content is kept (and diffed) only for files up to this size.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Total content bytes a snapshot keeps.
pub const MAX_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024;
/// More changed paths than this in the tree: not a workspace worth watching.
const MAX_STATUS_ENTRIES: usize = 500;
/// Files whose diff is shown; the rest fold into one row.
pub const MAX_FILES_SHOWN: usize = 4;
/// Rows one file shows, its path row included.
pub const MAX_ROWS_PER_FILE: usize = 8;
/// Rows in all.
pub const MAX_ROWS: usize = 24;
/// A shown line is cut to this many characters.
const MAX_LINE_CHARS: usize = 160;
/// Largest middle (lines before x lines after) the line diff aligns exactly.
const MAX_ALIGN_CELLS: usize = 250_000;

/// What one path looked like at a moment.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileState {
    /// Absent (not there, or not a regular file).
    exists: bool,
    len: u64,
    mtime: Option<std::time::SystemTime>,
    /// The bytes, when the file is small enough to keep.
    content: Option<Vec<u8>>,
}

impl FileState {
    fn absent() -> Self {
        Self {
            exists: false,
            len: 0,
            mtime: None,
            content: None,
        }
    }

    /// Reads `root/rel`, keeping its bytes while `budget` allows.
    fn read(root: &Path, rel: &str, budget: &mut usize) -> Self {
        let path = root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Self::absent();
        };
        if !meta.is_file() {
            return Self::absent();
        }
        let len = meta.len();
        let content = if len <= MAX_FILE_BYTES && (len as usize) <= *budget {
            std::fs::read(&path).ok().inspect(|bytes| {
                *budget = budget.saturating_sub(bytes.len());
            })
        } else {
            None
        };
        Self {
            exists: true,
            len,
            mtime: meta.modified().ok(),
            content,
        }
    }

    /// The same bytes (or, for a file too large to keep, the same size and
    /// time).
    fn same_as(&self, other: &Self) -> bool {
        if self.exists != other.exists {
            return false;
        }
        match (&self.content, &other.content) {
            (Some(a), Some(b)) => a == b,
            _ => self.len == other.len && self.mtime == other.mtime,
        }
    }
}

/// The git working tree's state before a command ran.
pub struct Snapshot {
    root: PathBuf,
    /// Paths git reported changed (modified, staged, untracked) and what
    /// they held.
    before: BTreeMap<String, FileState>,
}

impl Snapshot {
    /// Snapshots `dir`'s working tree ahead of `command`. `None` when the
    /// command cannot write, `dir` is not a git working tree, git is slow
    /// or missing, or the tree has too many changes to watch.
    pub async fn take(dir: &Path, command: &str) -> Option<Self> {
        if looks_read_only(command) {
            return None;
        }
        let dir = dir.to_path_buf();
        tokio::task::spawn_blocking(move || Self::take_blocking(&dir))
            .await
            .ok()
            .flatten()
    }

    fn take_blocking(dir: &Path) -> Option<Self> {
        let root = git_root(dir)?;
        let entries = status_entries(&root)?;
        let mut budget = MAX_SNAPSHOT_BYTES;
        let before = entries
            .into_iter()
            .map(|e| {
                let state = FileState::read(&root, &e.path, &mut budget);
                (e.path, state)
            })
            .collect();
        Some(Self { root, before })
    }

    /// The rows for what changed since the snapshot (empty when nothing
    /// did, or when git could not say).
    pub async fn rows(self) -> Vec<String> {
        tokio::task::spawn_blocking(move || self.rows_blocking())
            .await
            .unwrap_or_default()
    }

    fn rows_blocking(self) -> Vec<String> {
        let started = Instant::now();
        let Some(after) = status_entries(&self.root) else {
            return Vec::new();
        };
        let untracked: BTreeSet<&str> = after
            .iter()
            .filter(|e| e.untracked)
            .map(|e| e.path.as_str())
            .collect();
        let mut candidates: BTreeSet<&str> = self.before.keys().map(String::as_str).collect();
        candidates.extend(after.iter().map(|e| e.path.as_str()));

        let mut budget = MAX_SNAPSHOT_BYTES;
        let mut changed: Vec<FileChange> = Vec::new();
        for path in candidates {
            if started.elapsed() > COMPARE_BUDGET {
                break;
            }
            let now = FileState::read(&self.root, path, &mut budget);
            let was = match self.before.get(path) {
                Some(state) => state.clone(),
                // Clean before the command: its old content is in git. An
                // untracked file was not there at all.
                None if untracked.contains(path) => FileState::absent(),
                None => head_state(&self.root, path).unwrap_or_else(FileState::absent),
            };
            if was.same_as(&now) {
                continue;
            }
            changed.push(FileChange {
                path: path.to_string(),
                was,
                now,
            });
        }
        render(&changed)
    }
}

/// One file's before and after.
struct FileChange {
    path: String,
    was: FileState,
    now: FileState,
}

/// `changes` rows for a set of changed files, capped in files and rows.
fn render(changed: &[FileChange]) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for file in changed.iter().take(MAX_FILES_SHOWN) {
        rows.extend(file_rows(file));
    }
    if changed.len() > MAX_FILES_SHOWN {
        rows.push(format!(
            "\u{2026} {} more files changed",
            changed.len() - MAX_FILES_SHOWN
        ));
    }
    cap_rows(rows, MAX_ROWS)
}

fn cap_rows(mut rows: Vec<String>, max: usize) -> Vec<String> {
    if rows.len() > max {
        let more = rows.len() - (max - 1);
        rows.truncate(max - 1);
        rows.push(format!("\u{2026} {more} more lines"));
    }
    rows
}

fn file_rows(file: &FileChange) -> Vec<String> {
    let note = match (file.was.exists, file.now.exists) {
        (false, true) => " (new file)",
        (true, false) => " (deleted)",
        _ => "",
    };
    let (Some(a), Some(b)) = (content_or_empty(&file.was), content_or_empty(&file.now)) else {
        return vec![format!("{}{note} (too large to diff)", file.path)];
    };
    if is_binary(&a) || is_binary(&b) {
        return vec![format!("{}{note} (binary)", file.path)];
    }
    let (a, b) = (String::from_utf8_lossy(&a), String::from_utf8_lossy(&b));
    let body = line_diff(&a, &b);
    let mut rows = vec![format!("{}{note}", file.path)];
    rows.extend(cap_rows(body, MAX_ROWS_PER_FILE - 1));
    rows
}

/// A state's bytes; an absent file is empty; a file too large to keep is
/// `None`.
fn content_or_empty(state: &FileState) -> Option<Vec<u8>> {
    if !state.exists {
        return Some(Vec::new());
    }
    state.content.clone()
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|b| *b == 0)
}

fn shown(prefix: &str, line: &str) -> String {
    let line = line.trim_end_matches('\r').replace('\t', "    ");
    let mut out = String::from(prefix);
    if line.chars().count() > MAX_LINE_CHARS {
        out.extend(line.chars().take(MAX_LINE_CHARS));
        out.push('\u{2026}');
    } else {
        out.push_str(&line);
    }
    out
}

/// `- ` / `+ ` rows for the lines that differ: removed rows, then added rows,
/// per changed stretch. Equal lines are not shown.
pub fn line_diff(old: &str, new: &str) -> Vec<String> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let am = &a[prefix..a.len() - suffix];
    let bm = &b[prefix..b.len() - suffix];

    // Which middle lines are kept, by longest common subsequence, while the
    // middle is small enough to align; otherwise all of it changed.
    let (keep_a, keep_b) = if am.len().saturating_mul(bm.len()) <= MAX_ALIGN_CELLS {
        lcs_keep(am, bm)
    } else {
        (vec![false; am.len()], vec![false; bm.len()])
    };

    let mut rows = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < am.len() || j < bm.len() {
        // A stretch of lines on either side that are not kept.
        while i < am.len() && !keep_a[i] {
            rows.push(shown("- ", am[i]));
            i += 1;
        }
        while j < bm.len() && !keep_b[j] {
            rows.push(shown("+ ", bm[j]));
            j += 1;
        }
        // Past a kept pair.
        if i < am.len() && j < bm.len() && keep_a[i] && keep_b[j] {
            i += 1;
            j += 1;
        }
    }
    rows
}

/// For each line of `a` and `b`, whether it is in their longest common
/// subsequence.
fn lcs_keep(a: &[&str], b: &[&str]) -> (Vec<bool>, Vec<bool>) {
    let (n, m) = (a.len(), b.len());
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if a[i] == b[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let (mut keep_a, mut keep_b) = (vec![false; n], vec![false; m]);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            keep_a[i] = true;
            keep_b[j] = true;
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    (keep_a, keep_b)
}

/// A command that, by its first words, cannot write: no git work for it.
/// Conservative: anything with a redirect, a substitution or an unknown
/// command counts as possibly writing.
pub fn looks_read_only(command: &str) -> bool {
    const READ_ONLY: [&str; 24] = [
        "ls", "cat", "head", "tail", "wc", "pwd", "echo", "printf", "grep", "rg", "find", "which",
        "whoami", "date", "env", "stat", "file", "du", "df", "tree", "diff", "cmp", "true",
        "sleep",
    ];
    const GIT_READ_ONLY: [&str; 9] = [
        "status",
        "log",
        "diff",
        "show",
        "rev-parse",
        "ls-files",
        "blame",
        "grep",
        "branch",
    ];
    if command.contains('>') || command.contains('`') || command.contains("$(") {
        return false;
    }
    let mut any = false;
    for segment in command.split([';', '|', '&', '\n']) {
        let mut words = segment.split_whitespace();
        let Some(first) = words.next() else {
            continue;
        };
        any = true;
        let ok = if first == "git" {
            words
                .find(|w| !w.starts_with('-'))
                .is_some_and(|sub| GIT_READ_ONLY.contains(&sub))
        } else {
            READ_ONLY.contains(&first)
                // `find ... -delete` / `-exec` write.
                && !(segment.contains("-delete") || segment.contains("-exec"))
        };
        if !ok {
            return false;
        }
    }
    any
}

/// A path git reported changed.
#[derive(Debug, PartialEq, Eq)]
struct StatusEntry {
    path: String,
    untracked: bool,
}

/// Parses `git status --porcelain=v1 -z` (renames carry a second path).
fn parse_status(raw: &[u8]) -> Vec<StatusEntry> {
    let text = String::from_utf8_lossy(raw);
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let mut out = Vec::new();
    while let Some(field) = fields.next() {
        let (Some(code), Some(path)) = (field.get(..2), field.get(3..)) else {
            continue;
        };
        if code.contains('R') || code.contains('C') {
            // The original path follows as its own field.
            fields.next();
        }
        out.push(StatusEntry {
            path: path.to_string(),
            untracked: code == "??",
        });
    }
    out
}

/// Runs `git args` in `dir` with a deadline; the stdout on success.
fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new("git")
        .args(["-c", "core.quotepath=off"])
        .args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout on a thread so a full pipe cannot stall the child.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stdout, &mut buf).ok()?;
        Some(buf)
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().ok().flatten();
                return if status.success() { out } else { None };
            }
            Ok(None) if started.elapsed() < GIT_DEADLINE => {
                std::thread::sleep(Duration::from_millis(3));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn git_root(dir: &Path) -> Option<PathBuf> {
    let out = git(dir, &["rev-parse", "--show-toplevel"])?;
    let text = String::from_utf8(out).ok()?;
    let root = text.trim_end_matches(['\n', '\r']);
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// The changed paths of the tree at `root`, `None` when git failed or the
/// tree has too many changes to be worth watching.
fn status_entries(root: &Path) -> Option<Vec<StatusEntry>> {
    let raw = git(root, &["status", "--porcelain=v1", "-z", "-uall"])?;
    let entries = parse_status(&raw);
    (entries.len() <= MAX_STATUS_ENTRIES).then_some(entries)
}

/// `path` as of HEAD; `None` when HEAD does not have it.
fn head_state(root: &Path, path: &str) -> Option<FileState> {
    let spec = format!("HEAD:{path}");
    let bytes = git(root, &["show", &spec])?;
    let len = bytes.len() as u64;
    Some(FileState {
        exists: true,
        len,
        mtime: None,
        content: (len <= MAX_FILE_BYTES).then_some(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
            .args(args)
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }

    /// A repository with one committed file per `(name, content)`.
    fn repo(files: &[(&str, &str)]) -> TempDir {
        let dir = tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        run_git(dir.path(), &["add", "."]);
        run_git(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    #[tokio::test]
    async fn a_command_that_rewrites_a_tracked_file_yields_a_per_file_diff() {
        let dir = repo(&[("a.js", "let a = 1;\nlet b = 2;\n"), ("b.js", "same\n")]);
        let snap = Snapshot::take(dir.path(), "sed -i s/a/c/ a.js")
            .await
            .unwrap();
        std::fs::write(dir.path().join("a.js"), "let c = 1;\nlet b = 2;\n").unwrap();
        let rows = snap.rows().await;
        assert_eq!(rows, vec!["a.js", "- let a = 1;", "+ let c = 1;"]);
    }

    #[tokio::test]
    async fn only_what_the_command_changed_is_shown_for_an_already_dirty_file() {
        let dir = repo(&[("a.txt", "one\ntwo\nthree\n")]);
        // The user's own edit, before the command.
        std::fs::write(dir.path().join("a.txt"), "ONE\ntwo\nthree\n").unwrap();
        let snap = Snapshot::take(dir.path(), "make fmt").await.unwrap();
        std::fs::write(dir.path().join("a.txt"), "ONE\ntwo\nTHREE\n").unwrap();
        let rows = snap.rows().await;
        assert_eq!(rows, vec!["a.txt", "- three", "+ THREE"]);
    }

    #[tokio::test]
    async fn new_and_deleted_files_are_marked() {
        let dir = repo(&[("gone.txt", "bye\n")]);
        let snap = Snapshot::take(dir.path(), "mv gone.txt new.txt")
            .await
            .unwrap();
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
        std::fs::write(dir.path().join("new.txt"), "hello\n").unwrap();
        let rows = snap.rows().await;
        assert!(rows.contains(&"gone.txt (deleted)".to_string()), "{rows:?}");
        assert!(rows.contains(&"- bye".to_string()), "{rows:?}");
        assert!(rows.contains(&"new.txt (new file)".to_string()), "{rows:?}");
        assert!(rows.contains(&"+ hello".to_string()), "{rows:?}");
    }

    #[tokio::test]
    async fn a_command_that_changes_nothing_yields_no_rows() {
        let dir = repo(&[("a.txt", "x\n")]);
        let snap = Snapshot::take(dir.path(), "cargo build").await.unwrap();
        // A touch that leaves the bytes alone.
        std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        assert!(snap.rows().await.is_empty());
    }

    #[tokio::test]
    async fn read_only_commands_and_non_repositories_take_no_snapshot() {
        let dir = repo(&[("a.txt", "x\n")]);
        assert!(Snapshot::take(dir.path(), "ls -la && git status")
            .await
            .is_none());
        let plain = tempdir().unwrap();
        assert!(Snapshot::take(plain.path(), "touch a").await.is_none());
    }

    #[tokio::test]
    async fn many_changed_files_are_capped_and_the_rest_folded() {
        let names: Vec<String> = (0..7).map(|i| format!("f{i}.txt")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "old\n")).collect();
        let dir = repo(&files);
        let snap = Snapshot::take(dir.path(), "sh gen.sh").await.unwrap();
        for name in &names {
            std::fs::write(dir.path().join(name), "new\n").unwrap();
        }
        let rows = snap.rows().await;
        assert!(rows.len() <= MAX_ROWS, "{rows:?}");
        assert_eq!(
            rows.iter().filter(|r| r.ends_with(".txt")).count(),
            MAX_FILES_SHOWN
        );
        assert_eq!(rows.last().unwrap(), "\u{2026} 3 more files changed");
    }

    #[tokio::test]
    async fn a_large_or_binary_file_is_named_not_diffed() {
        let dir = repo(&[("big.txt", "a\n"), ("img.bin", "a\n")]);
        let snap = Snapshot::take(dir.path(), "sh gen.sh").await.unwrap();
        let big = "line\n".repeat((MAX_FILE_BYTES as usize / 5) + 10);
        std::fs::write(dir.path().join("big.txt"), big).unwrap();
        std::fs::write(dir.path().join("img.bin"), [0u8, 1, 2, 3]).unwrap();
        let rows = snap.rows().await;
        assert!(
            rows.contains(&"big.txt (too large to diff)".to_string()),
            "{rows:?}"
        );
        assert!(rows.contains(&"img.bin (binary)".to_string()), "{rows:?}");
    }

    #[test]
    fn line_diff_shows_only_changed_lines_and_aligns_moved_blocks() {
        let rows = line_diff("a\nb\nc\nd\n", "a\nB\nc\nd\ne\n");
        assert_eq!(rows, vec!["- b", "+ B", "+ e"]);
        assert!(line_diff("x\ny\n", "x\ny\n").is_empty());
    }

    #[test]
    fn line_diff_of_a_huge_middle_falls_back_to_remove_all_add_all() {
        let old: String = (0..800).map(|i| format!("o{i}\n")).collect();
        let new: String = (0..800).map(|i| format!("n{i}\n")).collect();
        let rows = line_diff(&old, &new);
        assert_eq!(rows.len(), 1600);
        assert!(rows[0].starts_with("- ") && rows[1599].starts_with("+ "));
    }

    #[test]
    fn rows_are_capped_per_file_and_in_total_with_a_fold_row() {
        let old: String = (0..40).map(|i| format!("old {i}\n")).collect();
        let change = FileChange {
            path: "p.txt".into(),
            was: FileState {
                exists: true,
                len: old.len() as u64,
                mtime: None,
                content: Some(old.into_bytes()),
            },
            now: FileState::absent(),
        };
        let rows = file_rows(&change);
        assert_eq!(rows.len(), MAX_ROWS_PER_FILE);
        assert_eq!(rows[0], "p.txt (deleted)");
        assert_eq!(rows.last().unwrap(), "\u{2026} 34 more lines");
        let long = cap_rows((0..100).map(|i| i.to_string()).collect(), MAX_ROWS);
        assert_eq!(long.len(), MAX_ROWS);
    }

    #[test]
    fn long_lines_are_cut() {
        let rows = line_diff("", &"x".repeat(500));
        assert_eq!(rows[0].chars().count(), 2 + MAX_LINE_CHARS + 1);
    }

    #[test]
    fn read_only_commands_are_recognized_conservatively() {
        for yes in [
            "ls -la",
            "cat a | grep b",
            "git status",
            "git log --oneline",
            "pwd; ls",
        ] {
            assert!(looks_read_only(yes), "{yes}");
        }
        for no in [
            "sed -i s/a/b/ f",
            "echo hi > f",
            "cargo build",
            "git checkout x",
            "find . -delete",
            "ls $(rm x)",
            "",
            "ls && rm x",
        ] {
            assert!(!looks_read_only(no), "{no}");
        }
    }

    #[test]
    fn porcelain_parsing_handles_renames_and_untracked() {
        let raw = b" M a.txt\0R  new.txt\0old.txt\0?? u.txt\0";
        let entries = parse_status(raw);
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "new.txt", "u.txt"]);
        assert!(entries[2].untracked && !entries[0].untracked);
    }
}
