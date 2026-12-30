//! Which change to look at: the working tree, a branch, a commit, a range or
//! a pull request, as `/review` and `/diff` take it.

use crate::engine::{git_stdout, working_diff};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Bound on one `git` or `gh` call that may use the network.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(60);

/// A change, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// What it is, for a heading: `working tree`, `pull request 12: title`.
    pub title: String,
    /// What its author says about it (a commit's or pull request's text).
    pub about: String,
    pub diff: String,
    /// The diff was longer than asked for; the end is missing.
    pub cut: bool,
    /// The commit it leads to, when the files on disk are not that commit's.
    pub head: Option<String>,
}

/// What a target text means.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Uncommitted work, or the current branch when there is none.
    Current,
    /// A pull request, and the `owner/repo` its address names.
    Pull(u32, Option<String>),
    /// `a..b` or `a...b`.
    Range(String),
    /// A branch, a tag or a commit.
    Rev(String),
}

fn parse(target: &str) -> Result<Target, String> {
    let target = target.trim();
    if target.is_empty() {
        return Ok(Target::Current);
    }
    if let Some((repo, number)) = target
        .strip_prefix("https://github.com/")
        .and_then(|rest| rest.split_once("/pull/"))
    {
        let number: String = number.chars().take_while(char::is_ascii_digit).collect();
        let number = number.parse().map_err(|_| "no pull request number in it")?;
        return Ok(Target::Pull(number, Some(repo.to_string())));
    }
    let number = target.strip_prefix('#').unwrap_or(target);
    // A short number is a pull request; a commit has at least seven digits.
    if number.len() < 7 {
        if let Ok(number) = number.parse() {
            return Ok(Target::Pull(number, None));
        }
    }
    if target.starts_with('-') || target.contains(char::is_whitespace) {
        return Err(format!(
            "`{target}` is no pull request, branch, commit or range"
        ));
    }
    Ok(if target.contains("..") {
        Target::Range(target.to_string())
    } else {
        Target::Rev(target.to_string())
    })
}

/// Split what the user typed after a command into a target and a note:
/// `topic mind the locking`. Words that name no change are all note.
pub async fn split_target(dir: &Path, typed: &str) -> (String, String) {
    let typed = typed.trim();
    let (first, rest) = typed.split_once(char::is_whitespace).unwrap_or((typed, ""));
    let named = match parse(first) {
        // A single word that git does not know is a mistyped target.
        Ok(Target::Rev(rev)) => rest.is_empty() || commit(dir, &rev).await.is_some(),
        Ok(Target::Current) | Err(_) => false,
        Ok(_) => true,
    };
    match named {
        true => (first.to_string(), rest.trim().to_string()),
        false => (String::new(), typed.to_string()),
    }
}

/// Read the change `target` names in the repository at `dir`, up to about
/// `cap` bytes of diff.
pub async fn read(dir: &Path, target: &str, cap: usize) -> Result<Change, String> {
    if line(dir, &["rev-parse", "--git-dir"]).await.is_none() {
        return Err("this folder is not a git repository".to_string());
    }
    let mut change = match parse(target)? {
        Target::Current => current(dir, cap).await?,
        Target::Pull(number, repo) => pull(dir, number, repo.as_deref(), cap).await?,
        Target::Range(range) => {
            let (_, head) = range.rsplit_once("..").unwrap_or(("", ""));
            let head = if head.is_empty() { "HEAD" } else { head };
            let head = commit(dir, head).await.ok_or_else(|| unknown(&range))?;
            let diff = diff(dir, &range, cap)
                .await
                .ok_or_else(|| unknown(&range))?;
            Change {
                title: range,
                diff,
                head: Some(head),
                ..Change::default()
            }
        }
        Target::Rev(rev) => {
            let head = commit(dir, &rev).await.ok_or_else(|| unknown(&rev))?;
            if is_branch(dir, &rev).await {
                branch(dir, &rev, head, cap).await?
            } else {
                one_commit(dir, head, cap).await?
            }
        }
    };
    if change.diff.trim().is_empty() {
        return Err(format!("{}: no changes", change.title));
    }
    if change.diff.len() > cap {
        let mut end = cap;
        while !change.diff.is_char_boundary(end) {
            end -= 1;
        }
        // Whole lines only.
        end = change.diff[..end].rfind('\n').map_or(end, |at| at + 1);
        change.diff.truncate(end);
        change.cut = true;
    }
    Ok(change)
}

async fn current(dir: &Path, cap: usize) -> Result<Change, String> {
    let work = working_diff(dir, cap).await.unwrap_or_default();
    if !work.trim().is_empty() {
        return Ok(Change {
            title: "uncommitted changes".to_string(),
            diff: work,
            ..Change::default()
        });
    }
    let name = line(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .unwrap_or_default();
    let head = commit(dir, "HEAD").await.ok_or("no commits yet")?;
    let mut change = branch(dir, &name, head, cap).await?;
    // The files on disk are this commit's.
    change.head = None;
    Ok(change)
}

async fn branch(dir: &Path, name: &str, head: String, cap: usize) -> Result<Change, String> {
    let base = base_branch(dir)
        .await
        .ok_or("cannot tell what the branch started from; name a range, like main...HEAD")?;
    let diff = diff(dir, &format!("{base}...{head}"), cap)
        .await
        .ok_or_else(|| format!("{name} and {base} have no commit in common"))?;
    Ok(Change {
        title: format!("{name} against {base}"),
        about: text(
            dir,
            &[
                "log",
                "--reverse",
                "--format=- %s",
                &format!("{base}..{head}"),
            ],
        )
        .await,
        diff,
        head: Some(head),
        ..Change::default()
    })
}

async fn one_commit(dir: &Path, head: String, cap: usize) -> Result<Change, String> {
    let show = [
        "show",
        "--format=",
        "--no-color",
        "--no-ext-diff",
        "-m",
        "--first-parent",
        &head,
    ];
    let diff = git_stdout(dir, &show, cap)
        .await
        .ok_or_else(|| unknown(&head))?;
    Ok(Change {
        title: line(dir, &["log", "-1", "--format=commit %h: %s", &head])
            .await
            .unwrap_or_default(),
        about: text(dir, &["log", "-1", "--format=%b", &head]).await,
        diff: String::from_utf8_lossy(&diff).into_owned(),
        head: Some(head),
        ..Change::default()
    })
}

async fn pull(dir: &Path, number: u32, repo: Option<&str>, cap: usize) -> Result<Change, String> {
    let origin = line(dir, &["remote", "get-url", "origin"])
        .await
        .ok_or("this repository has no remote `origin` to get a pull request from")?;
    if let Some(repo) = repo {
        let here = origin.trim_end_matches(".git").to_ascii_lowercase();
        if !here.ends_with(&repo.to_ascii_lowercase()) {
            return Err(format!(
                "that pull request belongs to {repo}; open Teumi in a clone of it"
            ));
        }
    }
    let head = fetch(dir, &format!("pull/{number}/head"))
        .await
        .map_err(|e| format!("cannot get pull request {number}: {e}"))?;
    // Its text and its base branch, when the GitHub CLI can tell.
    let said = run(tokio::process::Command::new("gh")
        .args(["pr", "view", &number.to_string()])
        .args(["--json", "title,body,baseRefName"])
        .current_dir(dir))
    .await
    .ok()
    .and_then(|out| serde_json::from_str::<serde_json::Value>(&out).ok())
    .unwrap_or_default();
    let field = |name: &str| said[name].as_str().unwrap_or_default().to_string();
    let base = match field("baseRefName").as_str() {
        "" => base_branch(dir)
            .await
            .ok_or("cannot tell which branch the pull request is for")?,
        base => fetch(dir, base).await.map_err(|e| e.to_string())?,
    };
    let diff = diff(dir, &format!("{base}...{head}"), cap)
        .await
        .ok_or("cannot compare the pull request with its base branch")?;
    let title = match field("title") {
        title if title.is_empty() => format!("pull request {number}"),
        title => format!("pull request {number}: {title}"),
    };
    Ok(Change {
        title,
        about: field("body"),
        diff,
        head: Some(head),
        ..Change::default()
    })
}

/// A checkout of a commit in a temporary folder, for reading; it leaves with
/// this value.
pub struct Checkout {
    repo: PathBuf,
    path: PathBuf,
}

impl Checkout {
    pub async fn of(repo: &Path, sha: &str) -> Result<Self, String> {
        let name = format!("teumi-review-{}", uuid::Uuid::new_v4().simple());
        let path = std::env::temp_dir().join(name);
        crate::worktree::create_detached(repo, &path, sha).await?;
        Ok(Self {
            repo: repo.to_path_buf(),
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
        // Without its folder git forgets the worktree by itself in time.
        let repo = self.repo.clone();
        std::thread::spawn(move || crate::worktree::prune(&repo));
    }
}

fn unknown(what: &str) -> String {
    format!("git knows no branch, commit or range `{what}` here")
}

/// What git shows as changed below `dir` against its last commit, as paths
/// from `dir`: a folder that git does not know yet is one, with a `/` at its
/// end. Empty where there is no repository.
pub async fn uncommitted(dir: &Path) -> Vec<String> {
    let args = ["status", "--porcelain", "-z", "--no-renames", "--", "."];
    let prefix = line(dir, &["rev-parse", "--show-prefix"]).await;
    let status = run(git(dir).arg("--no-optional-locks").args(args)).await;
    let (prefix, status) = (prefix.unwrap_or_default(), status.unwrap_or_default());
    status
        .split('\0')
        .filter_map(|entry| Some(entry.get(3..)?.strip_prefix(prefix.trim())?.to_string()))
        .filter(|path| !path.is_empty())
        .collect()
}

fn git(dir: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command.current_dir(dir);
    command
}

/// Run to the end within [`NETWORK_TIMEOUT`], never asking for a password.
async fn run(command: &mut tokio::process::Command) -> Result<String, String> {
    let command = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(NETWORK_TIMEOUT, command.output())
        .await
        .map_err(|_| "it took too long".to_string())?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let said = String::from_utf8_lossy(&out.stderr);
        let last = said.trim().lines().last().unwrap_or("it failed");
        Err(last.to_string())
    }
}

/// Fetch `what` from `origin` without touching a branch; the commit.
async fn fetch(dir: &Path, what: &str) -> Result<String, String> {
    if what.starts_with('-') {
        return Err(unknown(what));
    }
    run(git(dir).args(["fetch", "--quiet", "--no-tags", "origin", what])).await?;
    commit(dir, "FETCH_HEAD").await.ok_or_else(|| unknown(what))
}

/// The branch that others start from, as git names it.
async fn base_branch(dir: &Path) -> Option<String> {
    let head = [
        "symbolic-ref",
        "--quiet",
        "--short",
        "refs/remotes/origin/HEAD",
    ];
    if let Some(name) = line(dir, &head).await {
        return Some(name);
    }
    for name in ["origin/main", "origin/master", "main", "master"] {
        if commit(dir, name).await.is_some() {
            return Some(name.to_string());
        }
    }
    None
}

async fn is_branch(dir: &Path, name: &str) -> bool {
    for kind in ["heads", "remotes"] {
        let full = format!("refs/{kind}/{name}");
        if line(dir, &["show-ref", "--verify", &full]).await.is_some() {
            return true;
        }
    }
    false
}

async fn commit(dir: &Path, rev: &str) -> Option<String> {
    let rev = format!("{rev}^{{commit}}");
    line(
        dir,
        &["rev-parse", "--verify", "-q", "--end-of-options", &rev],
    )
    .await
}

async fn diff(dir: &Path, range: &str, cap: usize) -> Option<String> {
    let args = ["diff", "--no-color", "--no-ext-diff", range, "--"];
    let out = git_stdout(dir, &args, cap).await?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

async fn text(dir: &Path, args: &[&str]) -> String {
    let out = git_stdout(dir, args, 8 * 1024).await.unwrap_or_default();
    String::from_utf8_lossy(&out).trim().to_string()
}

/// The first line git prints; `None` when it fails or says nothing.
async fn line(dir: &Path, args: &[&str]) -> Option<String> {
    let said = text(dir, args).await;
    said.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) -> String {
        let out = std::process::Command::new("sh")
            .args(["-ec", script])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "{script}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn a_target_is_a_pull_request_a_range_or_a_revision() {
        assert_eq!(parse(" "), Ok(Target::Current));
        for text in ["12", "#12"] {
            assert_eq!(parse(text), Ok(Target::Pull(12, None)));
        }
        assert_eq!(
            parse("https://github.com/a/b/pull/12/files"),
            Ok(Target::Pull(12, Some("a/b".into())))
        );
        assert_eq!(parse("1234567"), Ok(Target::Rev("1234567".into())));
        assert_eq!(parse("a...b"), Ok(Target::Range("a...b".into())));
        assert!(parse("--output=x").is_err() && parse("the last commit").is_err());
    }

    #[tokio::test]
    async fn every_kind_of_change_is_read_and_the_working_tree_stays_as_it_is() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("work");
        std::fs::create_dir(&dir).unwrap();
        sh(
            root.path(),
            "git init -q --bare -b main hub.git; git init -q -b main work",
        );
        sh(
            &dir,
            "echo one > a; git add a; git commit -qm first; git remote add origin ../hub.git; \
             git push -q origin main; git switch -qc topic; echo two >> a; git commit -qam 'add two'; \
             git push -q origin topic:refs/pull/7/head; git switch -q main",
        );
        let read = |target: &'static str| super::read(&dir, target, 10_000);

        assert!(read("").await.unwrap_err().ends_with("no changes"));
        std::fs::write(dir.join("new"), "fresh\n").unwrap();
        let work = read("").await.unwrap();
        assert!(work.diff.contains("+fresh") && work.head.is_none());

        let topic = read("topic").await.unwrap();
        assert_eq!(topic.title, "topic against origin/main");
        assert_eq!(topic.about, "- add two");
        assert!(topic.diff.contains("+two") && !topic.diff.contains("fresh"));
        let sha = topic.head.clone().unwrap();

        let one = super::read(&dir, &sha, 10_000).await.unwrap();
        assert!(one.title.ends_with(": add two") && one.diff == topic.diff);
        assert_eq!(read("main...topic").await.unwrap().diff, topic.diff);
        // The first commit has nothing before it.
        assert!(read("main").await.is_err());
        assert!(read("nope").await.unwrap_err().contains("`nope`"));

        let split = |typed: &'static str| split_target(&dir, typed);
        let parts = |target: &str, note: &str| (target.to_string(), note.to_string());
        assert_eq!(split("topic mind it").await, parts("topic", "mind it"));
        assert_eq!(split("the error paths").await, parts("", "the error paths"));
        assert_eq!(split("tpoic").await, parts("tpoic", ""));
        assert_eq!(split("#7 all").await, parts("#7", "all"));

        // A pull request comes from the remote; no branch appears for it.
        sh(&dir, "git branch -qD topic");
        let pull = read("#7").await.unwrap();
        assert_eq!(pull.head.as_deref(), Some(sha.as_str()));
        assert!(pull.title.starts_with("pull request 7"));
        assert_eq!(sh(&dir, "git branch --format='%(refname:short)'"), "main");
        assert!(read("https://github.com/a/b/pull/7")
            .await
            .unwrap_err()
            .contains("belongs to a/b"));
        let short = super::read(&dir, "#7", 60).await.unwrap();
        assert!(short.cut && short.diff.len() <= 60 && short.diff.ends_with('\n'));

        let checkout = Checkout::of(&dir, &sha).await.unwrap();
        let path = checkout.path().to_path_buf();
        assert_eq!(
            std::fs::read_to_string(path.join("a")).unwrap(),
            "one\ntwo\n"
        );
        drop(checkout);
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(dir.join("a")).unwrap(), "one\n");
    }
}
