//! What a `bash` command changed on disk, as diff rows.
//!
//! `edit` and `write` show what they changed; a shell command that writes
//! files (`sed -i`, `perl -pi`, a script, `git apply`) did not. Before the
//! command runs, [`Snapshot::take`] keeps the files the command names and,
//! in a git work tree, the paths `git status` already lists together with
//! what they held (within a byte budget). After it, [`Snapshot::changes`]
//! diffs every named file that changed, every path that became dirty
//! (against `HEAD`, which equals what was on disk while the path was clean)
//! and every already-dirty path whose content moved (against the kept
//! copy), so only what the command did is shown. An already-dirty path
//! whose content was too much to keep is named without its lines.
//!
//! The section goes into the bash result above its `exit code` line:
//!
//! ```text
//! files changed by this command:
//! src/a.rs:12 (+1 -1)
//! - old line
//! + new line
//! ```
//!
//! Clients split it off into the tool block's change rows
//! (`teumi_view::fill_tool_output`).

use teumi_core::git_head::{git_dir, Head};
use teumi_core::line_diff::diff_lines;
use teumi_core::rewind::{Before, PriorFile};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The line that starts the section (`teumi_view::BASH_CHANGES_MARKER`).
pub const MARKER: &str = "files changed by this command:";

/// Files larger than this are reported as changed, without a diff.
const MAX_FILE_BYTES: u64 = 512 * 1024;
/// At most this many files named in a command are kept beforehand.
const MAX_NAMED: usize = 32;
/// At most this many changed files are diffed; the rest are counted.
const MAX_FILES: usize = 8;
/// Diff rows per file, and for the whole section.
const MAX_ROWS_PER_FILE: usize = 16;
const MAX_ROWS: usize = 40;
/// `git` gets this long to answer; past it the git half is skipped.
const GIT_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the look at the tree before a command, and the one after it, may
/// take before the section is left out. Every step in it has its own limit;
/// this one is for a drive that does not answer.
pub const LOOK_LIMIT: Duration = Duration::from_secs(10);
/// The whole after-the-command comparison stops reading files past this; the
/// rest are named without what they held.
const COMPARE_BUDGET: Duration = Duration::from_millis(2500);
/// What the files of one command held is kept up to this, in all: it goes into
/// the session's log. The rest are named without it.
const MAX_KEPT_BYTES: usize = 16 * 1024 * 1024;
/// How many files are asked of git at a time.
const GIT_AT_ONCE: usize = 8;
/// Content kept, in all, for paths that were already dirty.
const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
/// A shown line is cut to this many characters.
const MAX_LINE_CHARS: usize = 160;

/// What an already-dirty path held before the command.
enum Kept {
    /// Its content; `None` when there was no such file.
    Content(Option<Vec<u8>>),
    /// Over the byte budget: its size and time say whether it changed.
    Stamp(Stamp),
}

type Stamp = Option<(u64, Option<std::time::SystemTime>)>;

/// The state of the work tree before a command.
pub struct Snapshot {
    working_dir: PathBuf,
    /// Files the command names: (path, content before; `None` = absent).
    named: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// The git work tree's root and the paths dirty before the command,
    /// with what each held.
    git: Option<(PathBuf, HashMap<String, Kept>)>,
    /// A tree too big for two `git status` runs: only the time the command
    /// started, and the root; see [`Snapshot::changes_since`].
    since: Option<(PathBuf, std::time::SystemTime)>,
    /// The commit checked out before the command.
    head: Option<Head>,
}

/// What a command changed.
#[derive(Default)]
pub struct Changes {
    /// The section for the bash result, `None` when nothing changed.
    pub section: Option<String>,
    /// Every changed file (absolute) with what it held before, for
    /// `/rewind`: also those the command committed, which the section leaves
    /// to git.
    pub files: Vec<PriorFile>,
}

/// A git index larger than this (about 20,000 files) marks a tree where two
/// `git status` runs cost 200 ms or more.
const BIG_INDEX_BYTES: u64 = 1_600_000;

impl Snapshot {
    /// Keep what [`Self::changes`] compares against. Cheap for a command
    /// that only reads: no git call, and only the files it names.
    pub fn take(command: &str, working_dir: &Path) -> Self {
        Self::take_with(command, working_dir, BIG_INDEX_BYTES)
    }

    /// [`Self::take`] with the index size above which a tree counts as big.
    fn take_with(command: &str, working_dir: &Path, big_index_bytes: u64) -> Self {
        // Resolved, so a named path and git's (always resolved) root agree
        // on one spelling per file (macOS `/var` vs `/private/var`).
        let resolved = working_dir.canonicalize();
        let working_dir = resolved.as_deref().unwrap_or(working_dir);
        let mut named = Vec::new();
        let mut seen = HashSet::new();
        for word in command_words(command) {
            if named.len() >= MAX_NAMED {
                break;
            }
            let path = working_dir.join(&word);
            if !seen.insert(path.clone()) || path.is_dir() {
                continue;
            }
            // Only paths inside the working dir, existing or not.
            let Some(parent) = path.parent() else {
                continue;
            };
            if !parent.is_dir() || !inside(working_dir, &path) {
                continue;
            }
            let before = read_small(&path);
            named.push((path, before));
        }
        let root = if read_only(command) {
            None
        } else {
            git_root(working_dir)
        };
        // A big tree is not scanned before the command: the files it
        // touched are found afterwards by modification time.
        let since = root
            .as_ref()
            .filter(|root| index_bytes(root) > big_index_bytes)
            .map(|root| (root.clone(), std::time::SystemTime::now()));
        let git = if since.is_some() {
            None
        } else {
            root.and_then(|root| {
                let dirty = git_dirty(&root)?;
                let mut budget = MAX_SNAPSHOT_BYTES;
                let kept = dirty
                    .into_iter()
                    .map(|rel| {
                        let kept = keep(&root.join(&rel), &mut budget);
                        (rel, kept)
                    })
                    .collect();
                Some((root, kept))
            })
        };
        let head = git
            .as_ref()
            .map(|(root, _)| root)
            .or(since.as_ref().map(|(root, _)| root))
            .and_then(|root| Head::read(root));
        Self {
            working_dir: working_dir.to_path_buf(),
            named,
            git,
            since,
            head,
        }
    }

    /// What the command changed.
    pub fn changes(self) -> Changes {
        let mut files: Vec<FileChange> = Vec::new();
        let mut done: HashSet<PathBuf> = HashSet::new();
        for (path, before) in &self.named {
            let after = read_small(path);
            if *before != after {
                done.insert(path.clone());
                files.push(FileChange {
                    path: path.clone(),
                    before: before.clone(),
                    after,
                    known: true,
                });
            }
        }
        if let Some((root, dirty_before)) = &self.git {
            if let Some(dirty_after) = git_dirty(root) {
                // A clean path held what was checked out before the command,
                // which may since have checked out something else.
                let moved = Head::read(root) != self.head;
                let clean_at = match (&self.head, moved) {
                    (_, false) => Some("HEAD"),
                    (Some(head), true) => head.commit.as_deref(),
                    (None, true) => None,
                };
                // Newly dirty paths, paths dirty before whose content moved
                // and paths that were put back (clean now).
                let candidates: BTreeSet<&String> =
                    dirty_after.iter().chain(dirty_before.keys()).collect();
                let commit = clean_at.unwrap_or("HEAD");
                let clean = candidates.iter().map(|rel| rel.as_str());
                let clean: Vec<&str> = clean
                    .filter(|rel| !dirty_before.contains_key(*rel))
                    .filter(|rel| !done.contains(&root.join(rel)))
                    .collect();
                let mut held = git_contents(root, commit, &clean);
                for rel in candidates {
                    let path = root.join(rel);
                    if done.contains(&path) || !inside(&self.working_dir, &path) {
                        continue;
                    }
                    let (before, known) = match dirty_before.get(rel) {
                        Some(Kept::Content(content)) => (content.clone(), true),
                        Some(Kept::Stamp(was)) => {
                            if *was != stamp(&path) {
                                files.push(FileChange::unread(path));
                            }
                            continue;
                        }
                        None => match held.remove(rel.as_str()) {
                            Some(content) => (content, clean_at.is_some()),
                            // It was clean and is not: it changed, and there
                            // was no time to say from what.
                            None => {
                                files.push(FileChange::unread(path));
                                continue;
                            }
                        },
                    };
                    let after = read_small(&path);
                    if before != after {
                        files.push(FileChange {
                            path,
                            before,
                            after,
                            known,
                        });
                    }
                }
            }
        }
        if let Some((root, started)) = &self.since {
            for change in changes_since(root, *started, &self.working_dir, &done) {
                files.push(change);
            }
        }
        let mut prior: Vec<PriorFile> = files.iter().map(FileChange::prior).collect();
        prior.extend(self.committed(&files));
        let mut room = MAX_KEPT_BYTES;
        for file in &mut prior {
            if let Before::Content(bytes) = &file.before {
                match room.checked_sub(bytes.len()) {
                    Some(left) => room = left,
                    None => file.before = Before::Unknown,
                }
            }
        }
        if files.is_empty() {
            return Changes {
                section: None,
                files: prior,
            };
        }
        let mut out = vec![MARKER.to_string()];
        let mut rows_left = MAX_ROWS;
        let total = files.len();
        for file in files.iter().take(MAX_FILES) {
            let rel = file
                .path
                .strip_prefix(&self.working_dir)
                .unwrap_or(&file.path)
                .display()
                .to_string();
            out.extend(file.rows(&rel, &mut rows_left));
        }
        if total > MAX_FILES {
            out.push(format!("... {} more files changed", total - MAX_FILES));
        }
        Changes {
            section: Some(out.join("\n")),
            files: prior,
        }
    }
}

/// At most this many files are kept for `/rewind` when a command moved the
/// branch (a pull can bring thousands).
const MAX_COMMITTED: usize = 200;

impl Snapshot {
    /// Files the command changed and committed, or that came with a pull, a
    /// merge or a reset: clean before and after, so `git status` never lists
    /// them. Switching to another branch is not an edit and is left to git.
    fn committed(&self, seen: &[FileChange]) -> Vec<PriorFile> {
        let (Some((root, dirty_before)), Some(head)) = (&self.git, &self.head) else {
            return Vec::new();
        };
        let Some(now) = Head::read(root).filter(|now| now.at == head.at && now != head) else {
            return Vec::new();
        };
        let (Some(old), Some(new)) = (&head.commit, &now.commit) else {
            return Vec::new();
        };
        let Some(names) = git(
            root,
            &["diff", "--name-only", "--no-renames", "-z", old, new],
        ) else {
            return Vec::new();
        };
        let started = Instant::now();
        let mut out = Vec::new();
        for rel in names.split(|b| *b == 0).filter(|rel| !rel.is_empty()) {
            if out.len() >= MAX_COMMITTED || started.elapsed() > COMPARE_BUDGET {
                break;
            }
            let rel = String::from_utf8_lossy(rel);
            let path = root.join(rel.as_ref());
            if dirty_before.contains_key(rel.as_ref())
                || seen.iter().any(|file| file.path == path)
                || !inside(&self.working_dir, &path)
            {
                continue;
            }
            let before = git_content(root, old, &rel);
            if before != read_small(&path) {
                let change = FileChange {
                    path,
                    before,
                    after: None,
                    known: true,
                };
                out.push(change.prior());
            }
        }
        out
    }
}

/// The size of `root`'s git index, 0 when it cannot be found.
fn index_bytes(root: &Path) -> u64 {
    git_dir(root)
        .and_then(|dir| std::fs::metadata(dir.join("index")).ok())
        .map_or(0, |m| m.len())
}

/// Files a command touched in a big work tree, found by modification time:
/// one parallel walk (honouring `.gitignore`) lists the files modified at or
/// after `started`; each is compared with `HEAD`. A tracked file deleted in
/// a directory whose entries changed is found with one pathspec-limited
/// `git ls-files --deleted`. A file that was already dirty before the
/// command shows its whole difference from `HEAD`.
fn changes_since(
    root: &Path,
    started: std::time::SystemTime,
    working_dir: &Path,
    done: &HashSet<PathBuf>,
) -> Vec<FileChange> {
    use std::sync::Mutex;
    // A little before the start, so a clock tick cannot hide a write.
    let since = started
        .checked_sub(Duration::from_millis(20))
        .unwrap_or(started);
    let touched: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let dirs: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mounts = root
        .canonicalize()
        .map(|root| teumi_core::fsguard::network_mounts_below(&root))
        .unwrap_or_default();
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .require_git(false)
        .threads(
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4),
        )
        .filter_entry(move |entry| {
            entry.file_name() != ".git" && !mounts.iter().any(|m| m == entry.path())
        });
    builder.build_parallel().run(|| {
        Box::new(|entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            let Ok(meta) = entry.metadata() else {
                return ignore::WalkState::Continue;
            };
            if meta.modified().is_ok_and(|m| m >= since) {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned();
                if meta.is_dir() {
                    dirs.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(rel);
                } else if meta.is_file() {
                    touched
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(rel);
                }
            }
            ignore::WalkState::Continue
        })
    });
    let mut touched = touched.into_inner().unwrap_or_default();
    let dirs = dirs.into_inner().unwrap_or_default();
    // Tracked files that vanished from a directory that changed.
    if !dirs.is_empty() && dirs.len() <= 20 {
        // `:(glob)dir/*`: the entries directly in `dir`, so git stats only
        // those and not the whole index.
        let specs: Vec<String> = dirs
            .iter()
            .map(|d| {
                if d.is_empty() {
                    ":(glob)*".to_string()
                } else {
                    format!(":(glob){d}/*")
                }
            })
            .collect();
        let mut args = vec!["ls-files", "--deleted", "-z", "--"];
        args.extend(specs.iter().map(String::as_str));
        if let Some(out) = git(root, &args) {
            touched.extend(
                out.split(|b| *b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| String::from_utf8_lossy(p).into_owned()),
            );
        }
    }
    touched.sort();
    touched.dedup();
    let mut changes = Vec::new();
    let mut made = Made::default();
    touched.retain(|rel| !made.by_a_tool(root, rel) || git_content(root, "HEAD", rel).is_some());
    touched.retain(|rel| {
        let path = root.join(rel);
        !done.contains(&path) && inside(working_dir, &path)
    });
    let asked: Vec<&str> = touched.iter().map(String::as_str).collect();
    let mut held = git_contents(root, "HEAD", &asked);
    for rel in &touched {
        let path = root.join(rel);
        let Some(before) = held.remove(rel.as_str()) else {
            changes.push(FileChange::unread(path));
            continue;
        };
        let after = read_small(&path);
        if before != after {
            changes.push(FileChange {
                path,
                before,
                after,
                // It may have had changes of its own before the command.
                known: false,
            });
        }
    }
    changes
}

struct FileChange {
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    /// `before` is what the file held right before the command.
    known: bool,
}

impl FileChange {
    /// One that changed, with no word on how.
    fn unread(path: PathBuf) -> Self {
        Self {
            path,
            before: None,
            after: None,
            known: false,
        }
    }

    /// The change as `/rewind` needs it.
    fn prior(&self) -> PriorFile {
        let before = match &self.before {
            _ if !self.known => Before::Unknown,
            None => Before::Absent,
            // Only the start of it was read.
            Some(bytes) if bytes.len() as u64 >= MAX_FILE_BYTES => Before::Unknown,
            Some(bytes) => Before::Content(bytes.clone()),
        };
        PriorFile {
            path: self.path.clone(),
            before,
        }
    }

    fn rows(&self, rel: &str, rows_left: &mut usize) -> Vec<String> {
        let text = |bytes: &Option<Vec<u8>>| {
            bytes
                .as_ref()
                .filter(|b| !b.contains(&0))
                .and_then(|b| std::str::from_utf8(b).ok().map(str::to_string))
        };
        match (&self.before, &self.after) {
            (Some(_), None) => return vec![format!("{rel} (deleted)")],
            // Only an unread one has neither.
            (None, None) => return vec![format!("{rel} (changed)")],
            _ => {}
        }
        let too_big =
            |b: &Option<Vec<u8>>| b.as_ref().is_some_and(|b| b.len() as u64 >= MAX_FILE_BYTES);
        if too_big(&self.before) || too_big(&self.after) {
            return vec![format!("{rel} (changed; too large to diff)")];
        }
        let (old, new) = match (self.before.is_none(), text(&self.before), text(&self.after)) {
            (true, _, Some(new)) => (String::new(), new),
            (false, Some(old), Some(new)) => (old, new),
            _ => return vec![format!("{rel} (binary file changed)")],
        };
        let hunks = diff_lines(&old, &new);
        let added: usize = hunks.iter().map(|h| h.added.len()).sum();
        let removed: usize = hunks.iter().map(|h| h.removed.len()).sum();
        let label = if self.before.is_none() {
            " new file"
        } else {
            ""
        };
        let mut out = Vec::new();
        let mut used = 0;
        for (i, hunk) in hunks.iter().enumerate() {
            let head = if i == 0 {
                format!("{rel}:{} (+{added} -{removed}{label})", hunk.line)
            } else {
                format!("{rel}:{}", hunk.line)
            };
            out.push(head);
            let rows = hunk
                .removed
                .iter()
                .map(|l| shown("- ", l))
                .chain(hunk.added.iter().map(|l| shown("+ ", l)));
            for row in rows {
                if used >= MAX_ROWS_PER_FILE || *rows_left == 0 {
                    let shown = out
                        .iter()
                        .filter(|r| r.starts_with("- ") || r.starts_with("+ "))
                        .count();
                    let more = (added + removed).saturating_sub(shown);
                    if more > 0 {
                        out.push(format!("... {more} more changed lines"));
                    }
                    return out;
                }
                out.push(row);
                used += 1;
                *rows_left -= 1;
            }
        }
        out
    }
}

/// Words of a command that could be file paths: split on whitespace and
/// shell punctuation, quotes removed, options and variables dropped.
fn command_words(command: &str) -> Vec<String> {
    command
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`')
        })
        .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
        .filter(|w| {
            !w.is_empty()
                && !w.starts_with('-')
                && !w.contains('$')
                && !w.contains('*')
                && !w.contains('=')
                && w.len() < 256
        })
        .map(str::to_string)
        .collect()
}

/// A command whose every step only reads, or only runs a build or test tool
/// that writes to ignored output directories: no git call is needed.
fn read_only(command: &str) -> bool {
    const READERS: &[&str] = &[
        "ls", "cat", "head", "tail", "grep", "rg", "wc", "pwd", "which", "file", "stat", "du",
        "df", "tree", "echo", "printf", "true", "false", "test", "[", "date", "env", "whoami",
        "uname", "sort", "uniq", "cut", "diff", "less", "more", "nl", "basename", "dirname",
        "realpath", "readlink",
    ];
    const GIT_READERS: &[&str] = &[
        "status",
        "log",
        "diff",
        "show",
        "rev-parse",
        "ls-files",
        "blame",
        "grep",
        "branch",
        "remote",
        "describe",
        "shortlog",
    ];
    // Any redirect other than to /dev/null or between descriptors writes.
    let command = command
        .replace("2>&1", "")
        .replace("2>/dev/null", "")
        .replace(">/dev/null", "")
        .replace("> /dev/null", "");
    if command.contains('>') || command.contains("tee ") {
        return false;
    }
    command
        .split(['\n', ';', '|', '&'])
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .all(|step| {
            let mut words = step.split_whitespace();
            let first = words.next().unwrap_or("");
            if first == "git" {
                let sub = words.find(|w| !w.starts_with('-')).unwrap_or("");
                GIT_READERS.contains(&sub)
            } else if first == "cd" {
                true
            } else if let Some(runner) = no_source_writes(first, words) {
                runner
            } else if first == "find" {
                !step.contains("-delete") && !step.contains("-exec")
            } else {
                READERS.contains(&first)
            }
        })
}

/// Build, test and lint runners write to ignored output directories
/// (`target/`, `__pycache__/`, `node_modules/.cache`), not to source files:
/// a change report for them costs two `git status` runs and shows nothing.
/// `Some(true)` for such a step, `Some(false)` for a runner flag that does
/// write (`jest -u`, `cargo fmt`), `None` for an unrelated program.
fn no_source_writes<'a>(first: &str, mut words: impl Iterator<Item = &'a str>) -> Option<bool> {
    let rest: Vec<&str> = words.by_ref().collect();
    let sub = rest
        .iter()
        .find(|w| !w.starts_with('-') && !w.starts_with('+'));
    let updates = rest.iter().any(|w| {
        matches!(
            *w,
            "-u" | "--update" | "--updateSnapshot" | "--fix" | "--write"
        )
    });
    match first {
        "cargo" => Some(
            !updates
                && matches!(
                    sub.copied(),
                    Some(
                        "build"
                            | "check"
                            | "test"
                            | "clippy"
                            | "doc"
                            | "bench"
                            | "tree"
                            | "metadata"
                            | "version"
                    )
                ),
        ),
        "go" => Some(matches!(
            sub.copied(),
            Some("build" | "test" | "vet" | "list" | "version")
        )),
        "pytest" | "py.test" | "jest" | "vitest" => Some(!updates),
        "npm" | "pnpm" | "yarn" => Some(!updates && matches!(sub.copied(), Some("test" | "t"))),
        "tsc" => Some(rest.contains(&"--noEmit")),
        _ => None,
    }
}

fn inside(root: &Path, path: &Path) -> bool {
    let normalize = |p: &Path| {
        p.canonicalize().unwrap_or_else(|_| {
            p.parent()
                .and_then(|parent| parent.canonicalize().ok())
                .and_then(|parent| p.file_name().map(|name| parent.join(name)))
                .unwrap_or_else(|| p.to_path_buf())
        })
    };
    normalize(path).starts_with(normalize(root))
}

/// A diff row: `prefix` plus the line, cut at [`MAX_LINE_CHARS`].
fn shown(prefix: &str, line: &str) -> String {
    let mut out = String::from(prefix);
    if line.chars().count() > MAX_LINE_CHARS {
        out.extend(line.chars().take(MAX_LINE_CHARS));
        out.push('\u{2026}');
    } else {
        out.push_str(line);
    }
    out
}

/// What to remember of `path` before a command: its content while the
/// shared `budget` lasts.
fn keep(path: &Path, budget: &mut usize) -> Kept {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            let content = (size.min(MAX_FILE_BYTES as usize) <= *budget).then(|| read_small(path));
            match content.flatten() {
                Some(content) => {
                    *budget = budget.saturating_sub(content.len());
                    Kept::Content(Some(content))
                }
                None => Kept::Stamp(stamp(path)),
            }
        }
        // Absent (or not a regular file): nothing to keep, nothing to fear.
        _ => Kept::Content(None),
    }
}

/// A file's size and when it was written; `None` when there is none.
fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// A regular file's bytes; `None` when absent. A file past the diff limit
/// keeps only its first bytes plus one, so a change is still seen as one
/// by size or content and reported without a diff.
fn read_small(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() >= MAX_FILE_BYTES {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_FILE_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        // Length and modified time stand in for the rest.
        let stamp = format!("{}:{:?}", meta.len(), meta.modified().ok());
        bytes.extend(stamp.into_bytes());
        return Some(bytes);
    }
    std::fs::read(path).ok()
}

/// Runs `git -C dir args`, returning stdout when it exits 0 in time.
///
/// The caller blocks on the pipe (no polling sleep, which cost up to 5 ms
/// per call); a watchdog thread kills `git` if it outlives [`GIT_TIMEOUT`].
#[cfg(unix)]
fn git_fed(dir: &Path, args: &[&str], input: Vec<u8>) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::sync::mpsc;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(feed(&input))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    fed(&mut child, input);
    let pid = child.id() as i32;
    let (done, waiting) = mpsc::channel::<()>();
    let reaped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog = {
        let reaped = std::sync::Arc::clone(&reaped);
        std::thread::spawn(move || {
            if waiting.recv_timeout(GIT_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout)
                && !reaped.load(std::sync::atomic::Ordering::SeqCst)
            {
                // SAFETY: signalling a pid we spawned that the parent has
                // not reaped yet (`reaped` is set the moment it is), so the
                // pid cannot belong to anything else.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        })
    };
    let mut out = Vec::new();
    let read = child.stdout.take()?.read_to_end(&mut out);
    let status = child.wait();
    reaped.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = done.send(());
    let _ = watchdog.join();
    (read.is_ok() && status.ok()?.success()).then_some(out)
}

#[cfg(not(unix))]
fn git_fed(dir: &Path, args: &[&str], input: Vec<u8>) -> Option<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(feed(&input))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    fed(&mut child, input);
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).ok().map(|_| out)
    });
    let deadline = std::time::Instant::now() + GIT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().ok()??;
                return status.success().then_some(out);
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    git_fed(dir, args, Vec::new())
}

/// Where `git` reads from when it is given `input`.
fn feed(input: &[u8]) -> Stdio {
    match input {
        [] => Stdio::null(),
        _ => Stdio::piped(),
    }
}

/// Writes `input` beside the reading of what `git` answers: neither waits for
/// the other.
fn fed(child: &mut std::process::Child, input: Vec<u8>) {
    use std::io::Write;
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
}

/// The work tree's root: the nearest ancestor of `dir` holding `.git` (a
/// directory, or the file a linked work tree and a submodule have). Found by
/// walking up in process, which saves a `git rev-parse` spawn.
fn git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Paths (relative to the root) that `git status` lists: modified, added,
/// deleted or untracked. Renames list both sides. An untracked file that a
/// tool made for itself is left out, see [`Made`].
fn git_dirty(root: &Path) -> Option<HashSet<String>> {
    // Not into network drives mounted inside the tree.
    let excludes = teumi_core::fsguard::git_excludes(root);
    let mut args = vec![
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--no-renames",
        "--",
    ];
    args.extend(excludes.iter().map(String::as_str));
    let out = git(root, &args)?;
    let mut paths = HashSet::new();
    let mut made = Made::default();
    let mut entries = out.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        let entry = String::from_utf8_lossy(entry);
        let (code, path) = (entry.get(..2).unwrap_or(""), entry.get(3..).unwrap_or(""));
        if code == "??" && made.by_a_tool(root, path) {
            continue;
        }
        paths.insert(path.to_string());
        // A rename's source follows as its own field.
        if code.starts_with('R') || code.starts_with('C') {
            if let Some(source) = entries.next() {
                paths.insert(String::from_utf8_lossy(source).to_string());
            }
        }
    }
    Some(paths)
}

/// Tells the files that a build, a package manager or a test runner made for
/// itself from those somebody wrote. A repository that is new has no
/// `.gitignore` yet, and one `cargo build` would bury what was changed.
#[derive(Default)]
struct Made {
    /// The directories looked at so far.
    seen: HashMap<PathBuf, bool>,
}

impl Made {
    /// Directories only a tool writes, by name.
    const NAMES: [&'static str; 2] = ["node_modules", "__pycache__"];
    /// What a tool puts at the top of a directory of its own: the tag that
    /// cargo, pytest, mypy and ruff write, and a Python environment's settings.
    const MARKS: [&'static str; 2] = ["CACHEDIR.TAG", "pyvenv.cfg"];

    /// `rel` is a file below `root` that git does not know.
    fn by_a_tool(&mut self, root: &Path, rel: &str) -> bool {
        let above = Path::new(rel).ancestors().skip(1);
        above.filter(|dir| dir.file_name().is_some()).any(|dir| {
            if let Some(known) = self.seen.get(dir) {
                return *known;
            }
            let named = Self::NAMES.iter().any(|name| dir.ends_with(name));
            let marked = |mark: &&str| root.join(dir).join(mark).is_file();
            let made = named || Self::MARKS.iter().any(marked);
            self.seen.insert(dir.to_path_buf(), made);
            made
        })
    }
}

/// A path's content at `commit`, as a checkout would write it; `None` when
/// the commit does not have it.
fn git_content(root: &Path, commit: &str, rel: &str) -> Option<Vec<u8>> {
    let spec = format!("{commit}:{rel}");
    git(root, &["cat-file", "--filters", &spec]).map(first_of)
}

/// The same shape as [`read_small`] for a large file, so that it compares as
/// changed rather than equal.
fn first_of(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() as u64 >= MAX_FILE_BYTES {
        bytes.truncate(MAX_FILE_BYTES as usize);
        bytes.extend(b"head".iter());
    }
    bytes
}

/// [`git_content`] of many files. Those that git gives back as it has them are
/// asked for in one go; for the rest, several at a time, as long as
/// [`COMPARE_BUDGET`] lasts. One that is not here was not asked for.
fn git_contents<'a>(
    root: &Path,
    commit: &str,
    rels: &[&'a str],
) -> HashMap<&'a str, Option<Vec<u8>>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let started = Instant::now();
    let mut out = match rels.len() {
        0..=2 => HashMap::new(),
        _ => plain_contents(root, commit, rels),
    };
    let rels: Vec<&str> = rels
        .iter()
        .copied()
        .filter(|rel| !out.contains_key(rel))
        .collect();
    let next = AtomicUsize::new(0);
    let ask = || {
        let mut out = Vec::new();
        while started.elapsed() < COMPARE_BUDGET {
            let Some(rel) = rels.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            out.push((*rel, git_content(root, commit, rel)));
        }
        out
    };
    if rels.len() <= 2 {
        out.extend(ask());
        return out;
    }
    std::thread::scope(|scope| {
        let ask = &ask;
        let asked: Vec<_> = (0..rels.len().min(GIT_AT_ONCE))
            .map(|_| scope.spawn(ask))
            .collect();
        let answers = asked.into_iter().filter_map(|asks| asks.join().ok());
        out.extend(answers.flatten());
    });
    out
}

/// The files of `rels` that stand in a checkout just as git has them, from one
/// `git cat-file`. Its batch can't say how long a file is that a filter or
/// another line ending makes longer, so those are not among them.
fn plain_contents<'a>(
    root: &Path,
    commit: &str,
    rels: &[&'a str],
) -> HashMap<&'a str, Option<Vec<u8>>> {
    const CHANGES: [&str; 5] = ["text", "eol", "filter", "ident", "working-tree-encoding"];
    let mut out = HashMap::new();
    let set = |name: &str| git(root, &["config", "--get", name]).unwrap_or_default();
    let is = |name: &str, value: &str| {
        String::from_utf8_lossy(&set(name))
            .trim()
            .eq_ignore_ascii_case(value)
    };
    if is("core.autocrlf", "true") || is("core.eol", "crlf") {
        return out;
    }
    let names: Vec<u8> = rels.iter().flat_map(|rel| rel.bytes().chain([0])).collect();
    let args = [&["check-attr", "-z", "--stdin"], &CHANGES[..]].concat();
    let Some(told) = git_fed(root, &args, names) else {
        return out;
    };
    // `path`, `attribute`, `value`, each closed by a zero.
    let told: Vec<&[u8]> = told.split(|byte| *byte == 0).collect();
    let changed: HashSet<&[u8]> = told
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|part| part[2] != b"unspecified" && part[2] != b"unset")
        .map(|part| part[0])
        .collect();
    let plain = |rel: &&&str| !changed.contains(rel.as_bytes()) && !rel.contains('\n');
    let plain: Vec<&str> = rels.iter().filter(plain).copied().collect();
    if plain.is_empty() {
        return out;
    }
    let specs: String = plain
        .iter()
        .map(|rel| format!("{commit}:{rel}\n"))
        .collect();
    let args = ["cat-file", "--batch=%(objecttype) %(objectsize)"];
    let answer = git_fed(root, &args, specs.into_bytes()).unwrap_or_default();
    let mut rest = answer.as_slice();
    for rel in plain {
        // `blob 12`, the bytes and a line break; or that it is missing.
        let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let head = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        let Some(size) = head
            .strip_prefix("blob ")
            .and_then(|size| size.parse().ok())
        else {
            if head.ends_with(" missing") {
                out.insert(rel, None);
                continue;
            }
            break;
        };
        let Some((bytes, after)) = rest.split_at_checked(size) else {
            break;
        };
        out.insert(rel, Some(first_of(bytes.to_vec())));
        rest = after.get(1..).unwrap_or_default();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_git_checks_out_in_another_form_compare_in_that_form() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let files = "printf '*.win eol=crlf\\n' > .gitattributes; \
                     for n in 1 2 3; do printf 'a\\n' > $n.txt; printf 'a\\r\\n' > $n.win; done; \
                     printf 'b' > 'a name.txt'";
        git_tree(&root, files);
        let rels = ["1.txt", "2.win", "a name.txt", "none.txt", "3.txt", "1.win"];
        let held = git_contents(&root, "HEAD", &rels);
        let text = |rel: &str| {
            let bytes = held[rel].clone();
            bytes.map(|bytes| String::from_utf8(bytes).unwrap())
        };
        assert_eq!(text("1.txt").as_deref(), Some("a\n"));
        assert_eq!(text("3.txt").as_deref(), Some("a\n"));
        assert_eq!(text("a name.txt").as_deref(), Some("b"));
        assert_eq!(text("none.txt"), None);
        assert_eq!(text("2.win").as_deref(), Some("a\r\n"));
        assert_eq!(text("1.win").as_deref(), Some("a\r\n"));
        let plain = plain_contents(&root, "HEAD", &rels);
        assert_eq!(
            plain.len(),
            4,
            "only the two others are asked for one by one"
        );
    }

    #[test]
    fn a_dirty_file_too_big_to_keep_is_named_when_a_command_changes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let mut budget = 2;
        let Kept::Stamp(was) = keep(&path, &mut budget) else {
            panic!("there was no room for it");
        };
        assert_eq!(was, stamp(&path));
        std::fs::write(&path, "three").unwrap();
        assert_ne!(was, stamp(&path));
        assert!(matches!(keep(&path, &mut 5), Kept::Content(Some(_))));
    }

    #[test]
    fn a_command_that_changes_hundreds_of_files_names_every_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git_tree(&root, "for n in $(seq 1 300); do echo old > f$n.txt; done");
        let command = "for f in *.txt; do echo new > $f; done; echo x > more.md";
        let snap = Snapshot::take(command, &root);
        run(&root, command);
        let changes = snap.changes();
        assert_eq!(changes.files.len(), 301);
        let held = |name: &str| {
            let of = changes.files.iter().find(|f| f.path.ends_with(name));
            of.map(|file| &file.before)
        };
        assert!(matches!(held("more.md"), Some(Before::Absent)));
        // On a busy machine the time may run out, but no name is lost.
        assert!(matches!(
            held("f1.txt"),
            Some(Before::Content(_) | Before::Unknown)
        ));
        let section = changes.section.unwrap();
        assert!(section.ends_with("... 293 more files changed"), "{section}");
    }

    fn run(dir: &Path, command: &str) {
        let status = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "{command}");
    }

    #[test]
    fn a_sed_edit_to_a_named_file_shows_its_diff() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let command = "sed -i.bak 's/two/TWO/' a.txt";
        let snap = Snapshot::take(command, dir.path());
        run(dir.path(), command);
        let section = snap.changes().section.expect("a change");
        assert_eq!(
            section,
            "files changed by this command:\na.txt:2 (+1 -1)\n- two\n+ TWO"
        );
    }

    #[test]
    fn nothing_changed_is_no_section() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let snap = Snapshot::take("cat a.txt", dir.path());
        run(dir.path(), "cat a.txt");
        assert_eq!(snap.changes().section, None);
    }

    fn git_tree(root: &Path, setup: &str) {
        run(
            root,
            &format!(
                "git init -q && git config user.email t@t && git config user.name t \
                 && {setup} && git add -A && git commit -qm init"
            ),
        );
    }

    #[test]
    fn what_a_build_leaves_in_a_repo_without_a_gitignore_is_not_a_change() {
        let build = "mkdir -p target/debug pkg/node_modules/a app/__pycache__ mine/target\n\
             printf x > target/CACHEDIR.TAG\n\
             printf x > target/debug/app\n\
             printf x > pkg/node_modules/a/index.js\n\
             printf x > app/__pycache__/a.pyc\n\
             printf x > mine/target/kept.txt\n\
             printf 'b\\n' > vendored/node_modules/b.js\n\
             printf 'B\\n' > src.txt\n";
        // The tree looked at before and after, and the one found by time.
        for big in [BIG_INDEX_BYTES, 0] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            git_tree(
                root,
                "mkdir -p vendored/node_modules && echo a > src.txt \
                 && echo a > vendored/node_modules/b.js",
            );
            std::fs::write(root.join("build.sh"), build).unwrap();
            let snap = Snapshot::take_with("sh build.sh", root, big);
            run(root, "sh build.sh");
            let resolved = root.canonicalize().unwrap();
            let mut files: Vec<String> = snap
                .changes()
                .files
                .iter()
                .map(|f| {
                    f.path
                        .strip_prefix(&resolved)
                        .unwrap()
                        .display()
                        .to_string()
                })
                .collect();
            files.retain(|path| path != "build.sh");
            files.sort();
            // A directory that is only called `target` is somebody's, and a
            // file that git knows is a change wherever it is.
            assert_eq!(
                files,
                [
                    "mine/target/kept.txt",
                    "src.txt",
                    "vendored/node_modules/b.js"
                ]
            );
        }
    }

    #[test]
    fn a_script_that_writes_unnamed_files_in_a_git_tree_shows_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_tree(root, "printf 'a\\nb\\n' > f.txt");
        std::fs::write(
            root.join("w.sh"),
            "printf 'a\\nB\\n' > f.txt\necho hi > new.txt\n",
        )
        .unwrap();
        let snap = Snapshot::take("sh w.sh", root);
        run(root, "sh w.sh");
        let section = snap.changes().section.expect("changes");
        assert!(section.contains("f.txt:2 (+1 -1)\n- b\n+ B"), "{section}");
        assert!(
            section.contains("new.txt:1 (+1 -0 new file)\n+ hi"),
            "{section}"
        );
        assert!(!section.contains("w.sh"), "{section}");
    }

    #[test]
    fn an_already_dirty_unnamed_path_shows_only_what_the_command_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_tree(root, "printf 'a\\nb\\nc\\n' > f.txt && echo x > g.txt");
        // The user's own edit, before the command: a -> A.
        std::fs::write(root.join("f.txt"), "A\nb\nc\n").unwrap();
        std::fs::write(root.join("w.sh"), "printf 'A\\nb\\nC\\n' > f.txt\n").unwrap();
        let snap = Snapshot::take("sh w.sh", root);
        run(root, "sh w.sh");
        let section = snap.changes().section.expect("the command's own change");
        assert!(section.contains("f.txt:3 (+1 -1)\n- c\n+ C"), "{section}");
        assert!(!section.contains("- a"), "{section}");
        assert!(!section.contains("g.txt"), "{section}");
    }

    #[test]
    fn an_already_dirty_path_the_command_leaves_alone_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_tree(root, "echo a > f.txt");
        std::fs::write(root.join("f.txt"), "b\n").unwrap();
        std::fs::write(root.join("w.sh"), "echo hi > /dev/null\n").unwrap();
        let snap = Snapshot::take("sh w.sh", root);
        run(root, "sh w.sh");
        assert_eq!(snap.changes().section, None);
    }

    #[test]
    fn a_long_changed_line_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        let command = "printf '%0300d\\n' 7 > a.txt";
        let snap = Snapshot::take(command, dir.path());
        run(dir.path(), command);
        let section = snap.changes().section.unwrap();
        let row = section.lines().find(|l| l.starts_with("+ ")).unwrap();
        assert_eq!(row.chars().count(), 2 + MAX_LINE_CHARS + 1, "{row}");
        assert!(row.ends_with('\u{2026}'));
    }

    #[test]
    fn deleted_and_binary_files_are_named_without_rows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gone.txt"), "x\n").unwrap();
        std::fs::write(dir.path().join("b.bin"), [0u8, 1, 2]).unwrap();
        let command = "rm gone.txt && printf '\\000\\003' > b.bin";
        let snap = Snapshot::take(command, dir.path());
        run(dir.path(), command);
        let section = snap.changes().section.unwrap();
        assert!(section.contains("gone.txt (deleted)"), "{section}");
        assert!(section.contains("b.bin (binary file changed)"), "{section}");
    }

    #[test]
    fn long_changes_fold_into_a_count() {
        let dir = tempfile::tempdir().unwrap();
        let old: String = (0..100).map(|i| format!("l{i}\n")).collect();
        std::fs::write(dir.path().join("a.txt"), &old).unwrap();
        let command = "sed -i.bak 's/^l/L/' a.txt";
        let snap = Snapshot::take(command, dir.path());
        run(dir.path(), command);
        let section = snap.changes().section.unwrap();
        let rows = section
            .lines()
            .filter(|l| l.starts_with("- ") || l.starts_with("+ "))
            .count();
        assert_eq!(rows, MAX_ROWS_PER_FILE);
        assert!(section.ends_with("... 184 more changed lines"), "{section}");
    }

    #[test]
    fn a_big_tree_finds_touched_files_by_modification_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git_tree(
            &root,
            "printf 'a\\nb\\n' > f.txt && printf 'keep\\n' > k.txt && printf 'gone\\n' > d.txt \
             && mkdir sub && printf 's\\n' > sub/s.txt",
        );
        std::fs::write(
            root.join("w.sh"),
            "printf 'a\\nB\\n' > f.txt\necho hi > new.txt\nrm d.txt\n",
        )
        .unwrap();
        // Threshold 0: any index counts as big, so the mtime path runs.
        let snap = Snapshot::take_with("sh w.sh", &root, 0);
        assert!(snap.since.is_some() && snap.git.is_none());
        std::thread::sleep(Duration::from_millis(30));
        run(&root, "sh w.sh");
        let section = snap.changes().section.expect("changes");
        assert!(section.contains("f.txt:2 (+1 -1)\n- b\n+ B"), "{section}");
        assert!(
            section.contains("new.txt:1 (+1 -0 new file)\n+ hi"),
            "{section}"
        );
        assert!(section.contains("d.txt (deleted)"), "{section}");
        assert!(
            !section.contains("k.txt") && !section.contains("sub/s.txt"),
            "{section}"
        );
    }

    #[test]
    fn a_big_tree_with_nothing_touched_reports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git_tree(&root, "printf 'a\\n' > f.txt");
        let snap = Snapshot::take_with("sh -c true", &root, 0);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(snap.changes().section, None);
    }

    #[test]
    fn the_index_size_decides_what_a_big_tree_is() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git_tree(&root, "printf 'a\\n' > f.txt");
        let bytes = index_bytes(&root);
        assert!(bytes > 0 && bytes < BIG_INDEX_BYTES, "{bytes}");
        assert_eq!(index_bytes(dir.path().join("nope").as_path()), 0);
        assert!(Snapshot::take("sh -c true", &root).since.is_none());
    }

    #[test]
    fn build_and_test_runners_skip_git_unless_they_rewrite_files() {
        for command in [
            "cargo test",
            "cargo test --workspace -- --nocapture",
            "cd app && cargo clippy --all-targets",
            "cargo +nightly build --release",
            "go test ./...",
            "pytest -q",
            "npm test",
            "jest --ci",
            "tsc --noEmit",
            "cargo check && go vet ./...",
        ] {
            assert!(read_only(command), "{command} writes only ignored output");
        }
        for command in [
            "cargo fmt",
            "cargo fix",
            "jest -u",
            "vitest --update",
            "tsc",
            "npm install",
            "go generate ./...",
            "cargo test && ./deploy.sh",
        ] {
            assert!(!read_only(command), "{command} may write sources");
        }
    }

    #[test]
    fn read_only_commands_skip_git() {
        assert!(read_only("ls -la && git status && cat a | grep x"));
        assert!(read_only("cat a 2>&1 >/dev/null; echo hi"));
        assert!(!read_only("cargo fmt"));
        assert!(!read_only("cargo test --fix"));
        assert!(!read_only("./run-tests.sh"));
        assert!(!read_only("echo hi > a.txt"));
        assert!(!read_only("sed -i s/a/b/ f"));
        assert!(!read_only("git checkout main"));
        assert!(!read_only("find . -name '*.o' -delete"));
    }
}
