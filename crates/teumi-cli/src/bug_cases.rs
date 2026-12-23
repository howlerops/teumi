//! Review cases out of a repository's own history, for `teumi eval review`:
//! each is a commit that brought a bug in, found from the commit that fixed
//! it. The lines a fix takes out are blamed on the commit they came from; that
//! commit is the change to review, those lines are where the bug is.

use anyhow::{bail, Context};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::{Command, Stdio};

/// Commits looked through for fixes, the newest first.
const LOOKED_THROUGH: &str = "3000";
/// A fix that takes out more is a rewrite, not a fix of one thing.
const MAX_FIXED_LINES: usize = 40;
const MAX_FIXED_FILES: usize = 6;
/// Changed lines of a commit worth giving to a reviewer.
const MAX_CHANGE_LINES: usize = 1500;
/// How far a finding may be from the bug's lines and still mean it.
const NEAR: u32 = 10;
/// Files named for a person.
const PLACES: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BugCase {
    /// The commit that brought the bug in.
    pub commit: String,
    /// The commit that fixed it, and its subject.
    pub fix: String,
    pub subject: String,
    /// The bug's lines, as `commit` has them.
    pub lines: BTreeMap<String, Vec<u32>>,
}

impl BugCase {
    /// Whether a finding at `path:line` is about the bug.
    pub fn is_at(&self, path: &str, line: Option<u32>) -> bool {
        let Some(line) = line else { return false };
        let path = path.trim_start_matches("./");
        self.lines
            .get(path)
            .is_some_and(|lines| lines.iter().any(|bug| bug.abs_diff(line) <= NEAR))
    }

    /// The bug's places for a person: `src/a.rs:12`.
    pub fn places(&self) -> String {
        let shown = self.lines.iter().take(PLACES);
        let mut out: Vec<String> = shown
            .map(|(path, lines)| format!("{path}:{}", lines[0]))
            .collect();
        if self.lines.len() > PLACES {
            out.push(format!("{} more", self.lines.len() - PLACES));
        }
        out.join(", ")
    }
}

/// Up to `most` cases of the repository at `dir`, the newest fixes first.
pub fn find(dir: &Path, most: usize) -> anyhow::Result<Vec<BugCase>> {
    let log = git(
        dir,
        &[
            "log",
            "--no-merges",
            "-n",
            LOOKED_THROUGH,
            "--format=%H%x09%s",
        ],
    )
    .context("reading the history")?;
    let (mut cases, mut seen) = (Vec::new(), HashSet::new());
    for line in log.lines() {
        if cases.len() == most {
            break;
        }
        let Some((fix, subject)) = line.split_once('\t').filter(|(_, s)| says_fix(s)) else {
            continue;
        };
        // The first commit has nothing before it; that is no reason to stop.
        let Ok(Some((commit, lines))) = brought_in_by(dir, fix) else {
            continue;
        };
        if seen.insert(commit.clone()) {
            cases.push(BugCase {
                commit,
                fix: fix.to_string(),
                subject: subject.to_string(),
                lines,
            });
        }
    }
    Ok(cases)
}

fn says_fix(subject: &str) -> bool {
    subject
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "fix" | "fixes" | "fixed" | "bug" | "bugfix" | "hotfix" | "regression"
            )
        })
}

/// Files whose lines say what a program does.
fn is_code(path: &str) -> bool {
    let test = path
        .split('/')
        .any(|part| matches!(part, "test" | "tests" | "spec" | "__tests__" | "fixtures"));
    let ext = path.rsplit_once('.').map_or("", |(_, ext)| ext);
    let prose = matches!(
        ext,
        "" | "md" | "txt" | "lock" | "json" | "yml" | "yaml" | "toml" | "svg" | "css" | "snap"
    );
    !test && !prose && !path.contains(".test.") && !path.contains("_test.")
}

type Lines = BTreeMap<String, Vec<u32>>;

/// The commit most of the lines come from that `fix` takes out.
fn brought_in_by(dir: &Path, fix: &str) -> anyhow::Result<Option<(String, Lines)>> {
    let before = format!("{fix}^");
    let diff = git(
        dir,
        &[
            "diff",
            "-w",
            "--unified=0",
            "--no-renames",
            "--no-color",
            &before,
            fix,
        ],
    )?;
    let taken = taken_out(&diff);
    let count: usize = taken.iter().map(|(_, _, count)| *count as usize).sum();
    let files: HashSet<&str> = taken.iter().map(|(path, ..)| path.as_str()).collect();
    if count == 0 || count > MAX_FIXED_LINES || files.len() > MAX_FIXED_FILES {
        return Ok(None);
    }
    let mut by: BTreeMap<String, Lines> = BTreeMap::new();
    for (path, start, count) in &taken {
        let range = format!("{start},+{count}");
        let blame = git(
            dir,
            &[
                "blame",
                "-w",
                "--porcelain",
                "-L",
                &range,
                &before,
                "--",
                path,
            ],
        )?;
        for (commit, file, line) in blamed(&blame) {
            let lines = by.entry(commit).or_default().entry(file).or_default();
            lines.push(line);
        }
    }
    let size = |lines: &Lines| lines.values().map(Vec::len).sum::<usize>();
    let Some((commit, lines)) = by.iter().max_by_key(|(_, lines)| size(lines)) else {
        return Ok(None);
    };
    // Lines of many commits: none of them is the one that brought it in.
    if size(lines) * 2 < by.values().map(size).sum() {
        return Ok(None);
    }
    // A merge or the first commit is no change to review.
    let parents = git(dir, &["log", "-1", "--format=%P", commit])?;
    if parents.split_whitespace().count() != 1 {
        return Ok(None);
    }
    let size = git(dir, &["diff", "--numstat", &format!("{commit}^"), commit])?;
    let changed: usize = size
        .lines()
        .flat_map(|line| line.split('\t').take(2))
        .filter_map(|n| n.parse::<usize>().ok())
        .sum();
    Ok((changed <= MAX_CHANGE_LINES).then(|| (commit.clone(), lines.clone())))
}

/// `(path, first line, how many)` of what a zero-context diff removes from
/// code.
fn taken_out(diff: &str) -> Vec<(String, u32, u32)> {
    let mut out = Vec::new();
    let mut path = "";
    for line in diff.lines() {
        if let Some(old) = line.strip_prefix("--- ") {
            path = old.strip_prefix("a/").unwrap_or_default();
        } else if let Some(hunk) = line.strip_prefix("@@ -") {
            let old = hunk.split_whitespace().next().unwrap_or_default();
            let (start, count) = old.split_once(',').unwrap_or((old, "1"));
            if let (Ok(start), Ok(count)) = (start.parse(), count.parse()) {
                if count > 0 && is_code(path) {
                    out.push((path.to_string(), start, count));
                }
            }
        }
    }
    out
}

/// `(commit, file, line)` as the commit has them, from `git blame
/// --porcelain`; lines that say nothing (a brace, a blank) are left out.
fn blamed(porcelain: &str) -> Vec<(String, String, u32)> {
    let (mut out, mut names) = (Vec::new(), BTreeMap::new());
    let mut at: Option<(String, u32)> = None;
    for line in porcelain.lines() {
        if let Some(text) = line.strip_prefix('\t') {
            if let Some((commit, number)) = at.take() {
                if text.chars().filter(|c| c.is_alphanumeric()).count() > 2 {
                    let file: Option<&String> = names.get(&commit);
                    out.extend(file.map(|file| (commit, file.clone(), number)));
                }
            }
        } else if at.is_none() {
            let mut words = line.split(' ');
            let commit = words.next().unwrap_or_default().to_string();
            let number = words.next().and_then(|n| n.parse().ok());
            at = number.map(|number| (commit, number));
        } else if let (Some(name), Some((commit, _))) = (line.strip_prefix("filename "), &at) {
            names.insert(commit.clone(), name.to_string());
        }
    }
    out
}

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git")
        .args(["-c", "core.quotePath=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A repository whose second commit brings a bug in and whose fourth
    /// takes it out.
    pub(crate) fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let commit = |file: &str, text: &str, subject: &str| {
            std::fs::write(dir.path().join(file), text).unwrap();
            git(dir.path(), &["add", "-A"]).unwrap();
            let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
            let args = [&who[..], &["commit", "-qm", subject]].concat();
            git(dir.path(), &args).unwrap();
        };
        git(dir.path(), &["init", "-q", "-b", "main"]).unwrap();
        commit("a.rs", "fn a() {}\n", "Start");
        let bug = "fn a() {}\n\nfn last(v: &[u8]) -> u8 {\n    v[v.len()]\n}\n";
        commit("a.rs", bug, "Add last");
        commit("notes.md", "todo\n", "Fix the notes");
        let fixed = bug.replace("v[v.len()]", "v[v.len() - 1]");
        commit("a.rs", &format!("// more\n{fixed}"), "Fix last: off by one");
        commit("b.rs", "fn b() {}\n", "Prefix things");
        dir
    }

    #[test]
    fn a_fix_leads_to_the_commit_with_the_bug() {
        let dir = repo();
        let cases = find(dir.path(), 5).unwrap();
        assert_eq!(cases.len(), 1, "{cases:?}");
        let case = &cases[0];
        let subject = git(dir.path(), &["log", "-1", "--format=%s", &case.commit]).unwrap();
        assert_eq!(subject.trim(), "Add last");
        assert_eq!(case.subject, "Fix last: off by one");
        assert_eq!(case.places(), "a.rs:4");
        assert!(case.is_at("./a.rs", Some(8)));
        assert!(!case.is_at("a.rs", Some(40)));
        assert!(!case.is_at("a.rs", None));
        assert!(!case.is_at("b.rs", Some(4)));
    }
}
