//! Git worktree steps shared by `delegate` (`isolate`), the `merge_worktree`
//! tool and team mode ([`crate::team`]): create an isolated worktree under
//! `.teumi/worktrees/`, commit its work, and merge that commit into the main
//! checkout with a merge commit. The git steps live here once; the tool layer
//! keeps its own path checks and wording.

use crate::brand;
use crate::hooks::scrub_tokio_command;
use crate::instances::FileLock;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A `git` command rooted at `dir` with provider credentials removed from
/// its environment (every git spawn of this module goes through here).
fn git(dir: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    scrub_tokio_command(&mut cmd);
    cmd.current_dir(dir);
    cmd
}

/// Where the worktree `id` lives: `<main>/.teumi/worktrees/<id>`, or the
/// pre-rename `<main>/.modron/worktrees/<id>` when only that one exists (a
/// worktree made by an older version stays reachable by its id).
pub fn path_for(main: &Path, id: &str) -> PathBuf {
    brand::project_path(main, Path::new("worktrees").join(id))
}

/// Where in the worktree at `tree` the work of a session in `dir` goes on. A
/// worktree holds the whole repository: a session in its folder `app` means
/// `app/src` when it says `src`. The top of the tree, when `dir` is the top
/// itself, the folder is not in the commit, or `tree` is no worktree.
pub fn folder_in(tree: &Path, dir: &Path) -> PathBuf {
    let inside = || {
        if !tree.join(".git").is_file() {
            return None;
        }
        let root = dir.ancestors().find(|dir| dir.join(".git").exists())?;
        let folder = dir.strip_prefix(root).ok()?;
        let there = tree.join(folder);
        (!folder.as_os_str().is_empty() && there.is_dir()).then_some(there)
    };
    inside().unwrap_or_else(|| tree.to_path_buf())
}

/// Every work tree of the repository `dir` is in, the main one first. None
/// outside a repository, or without git.
pub async fn list(dir: &Path) -> Vec<PathBuf> {
    let mut git = git(dir);
    git.args(["worktree", "list", "--porcelain"])
        .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(3), git.output()).await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|tree| tree.is_dir())
        .collect()
}

/// The directories that can hold worktrees of `main`: `.teumi/worktrees`
/// (where new ones go) and the pre-rename `.modron/worktrees`.
pub fn worktree_roots(main: &Path) -> [PathBuf; 2] {
    brand::project_dirs(main).map(|dir| dir.join("worktrees"))
}

// When git adds or removes a worktree or deletes a branch, it reads the files
// of every other worktree of the repository, and gives up when one of them is
// only half written: `failed to read .git/worktrees/<id>/commondir`. Agents and
// windows that make worktrees at the same moment run into that. So Teumi's own
// commands of this kind take turns, and a command that met a git started by
// someone else (the user, another agent) is run again.

/// How long such a command waits for its turn. After that it runs anyway: the
/// turn only avoids a failure, it protects nothing.
const TURN_WAIT: Duration = Duration::from_secs(30);

/// How often a command that met a half-written worktree is run again, and the
/// pause before each time.
const READ_AGAIN: usize = 20;
const READ_PAUSE: Duration = Duration::from_millis(50);

/// Whether git failed on a worktree that another git is still writing. Git
/// translates the sentence, not the name of the file.
fn half_written(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("commondir")
}

/// The file whose lock is the turn, next to the worktrees' own files: one for
/// the repository, whichever of its worktrees `said` (git's answer to
/// `rev-parse --git-common-dir` in `dir`) is about.
fn turn_file(dir: &Path, said: &std::process::Output) -> Option<PathBuf> {
    let common = String::from_utf8_lossy(&said.stdout).trim().to_string();
    (said.status.success() && !common.is_empty())
        .then(|| dir.join(common).join("teumi-worktrees.lock"))
}

const COMMON_DIR: [&str; 2] = ["rev-parse", "--git-common-dir"];

fn wait_for_turn(file: &Path) -> Option<FileLock> {
    let first = FileLock::try_take(file);
    // Not there: it cannot be made, so there is nothing to wait for.
    if first.is_some() || !file.exists() {
        return first;
    }
    FileLock::take(file, TURN_WAIT)
}

async fn turn(dir: &Path) -> Option<FileLock> {
    let said = git(dir).args(COMMON_DIR).output().await.ok()?;
    let file = turn_file(dir, &said)?;
    tokio::task::spawn_blocking(move || wait_for_turn(&file))
        .await
        .ok()?
}

/// Run `git <args>` in its turn, and again while it meets a half-written
/// worktree. Git reads the others before it changes anything itself.
async fn in_turn(main: &Path, args: &[&OsStr]) -> Result<(), String> {
    let _turn = turn(main).await;
    let mut out = git_output(main, args).await?;
    for _ in 0..READ_AGAIN {
        if out.status.success() || !half_written(&out.stderr) {
            break;
        }
        tokio::time::sleep(READ_PAUSE).await;
        out = git_output(main, args).await?;
    }
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

async fn git_output(dir: &Path, args: &[&OsStr]) -> Result<std::process::Output, String> {
    let out = git(dir).args(args).output().await;
    out.map_err(|e| e.to_string())
}

/// Run `git worktree add <args>`, which writes every file of the project. Git
/// writes them one by one unless told otherwise; `checkout.workers=0` has it
/// use every core (it still writes a small project alone). A number the user
/// set in their own git config stands.
async fn add(main: &Path, args: &[&OsStr]) -> Result<(), String> {
    let set = git_output(main, &["config", "--get", WORKERS].map(OsStr::new)).await;
    let all_cores = format!("{WORKERS}=0");
    let mut command: Vec<&OsStr> = Vec::new();
    if !set.is_ok_and(|out| out.status.success()) {
        command.extend(["-c", &all_cores].map(OsStr::new));
    }
    command.extend(["worktree", "add"].map(OsStr::new));
    command.extend(args);
    in_turn(main, &command).await
}

/// How many processes write the files of a checkout (git's own setting).
const WORKERS: &str = "checkout.workers";

/// Create a worktree of `main`'s HEAD at `path`. The error is git's stderr (or
/// the spawn error).
pub async fn create(main: &Path, path: &Path) -> Result<(), String> {
    add(main, &[path.as_ref()]).await
}

/// Create a worktree of commit `at` at `path`, on no branch.
pub async fn create_detached(main: &Path, path: &Path, at: &str) -> Result<(), String> {
    let quiet = ["--detach", "--quiet"].map(OsStr::new);
    add(main, &[&quiet[..], &[path.as_ref(), at.as_ref()]].concat()).await
}

/// Force-remove a worktree. Best effort: a worktree that cannot be removed is
/// left in place (it is reported where it is).
pub async fn remove(main: &Path, path: &Path) {
    let remove = ["worktree", "remove", "--force"].map(OsStr::new);
    let _ = in_turn(main, &[&remove[..], &[path.as_ref()]].concat()).await;
}

/// Commit whatever is uncommitted in `worktree` (when there is anything) and
/// return its HEAD sha.
pub async fn commit_all(worktree: &Path) -> Result<String, String> {
    let status = git(worktree)
        .args(["status", "--porcelain"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !String::from_utf8_lossy(&status.stdout).trim().is_empty() {
        let add = git(worktree)
            .args(["add", "-A"])
            .output()
            .await
            .map_err(|e| e.to_string())?;
        if !add.status.success() {
            return Err("cannot stage worktree changes".into());
        }
        let commit = git(worktree)
            .args(["commit", "-qm", "delegate work"])
            .output()
            .await
            .map_err(|e| e.to_string())?;
        if !commit.status.success()
            && !String::from_utf8_lossy(&commit.stdout).contains("nothing to commit")
        {
            return Err("cannot commit worktree changes".into());
        }
    }
    let head = git(worktree)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !head.status.success() {
        return Err("worktree has no commits".into());
    }
    Ok(String::from_utf8_lossy(&head.stdout).trim().to_string())
}

/// How long a merge waits for another session's merge into the same checkout.
const MERGE_WAIT: Duration = Duration::from_secs(60);

/// Take the turn to merge into the checkout at `main`, held until the result
/// is dropped. Sessions in other windows merge into the same checkout, and a
/// merge that fails is aborted: without the turn, that abort could end
/// another session's merge. Refused when a merge is already open there (the
/// user's own, or one an agent started with git), for the same reason.
pub async fn begin_merge(main: &Path) -> Result<FileLock, String> {
    let out = git(main)
        .args(["rev-parse", "--absolute-git-dir"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let git_dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let lock_file = git_dir.join("teumi-merge.lock");
    let turn = tokio::task::spawn_blocking(move || FileLock::take(&lock_file, MERGE_WAIT))
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("another session is still merging into {}", main.display()))?;
    if git_dir.join("MERGE_HEAD").exists() {
        return Err(format!(
            "a merge is already open in {}; finish or abort it first",
            main.display()
        ));
    }
    Ok(turn)
}

/// The result of merging one worktree commit into the main checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged,
    /// The merge did not apply and was aborted; git's report is attached.
    Conflict(String),
}

/// Merge commit `sha` into the checkout at `main` with a merge commit
/// (`--no-ff`). A merge that does not apply is aborted and reported as
/// [`MergeOutcome::Conflict`]; the agent never force-resolves.
pub async fn merge_into(main: &Path, sha: &str, message: &str) -> Result<MergeOutcome, String> {
    let _turn = begin_merge(main).await?;
    let merge = git(main)
        .args(["merge", "--no-ff", "-m", message, sha])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if merge.status.success() {
        return Ok(MergeOutcome::Merged);
    }
    let _ = git(main).args(["merge", "--abort"]).output().await;
    Ok(MergeOutcome::Conflict(
        String::from_utf8_lossy(&merge.stdout).trim().to_string(),
    ))
}

/// Files one merge records for `/rewind`; a larger one is git's to undo.
const MAX_MERGED_FILES: usize = 200;

/// What the files a merge commit (the checkout's `HEAD`) changed held before
/// it. Merging leaves local changes alone (git refuses otherwise), so that is
/// their content at the first parent.
pub async fn files_before_merge(main: &Path) -> Vec<crate::rewind::PriorFile> {
    use crate::rewind::{Before, PriorFile};
    let run = |args: Vec<String>| async move {
        let out = git(main).args(&args).output().await.ok()?;
        out.status.success().then_some(out.stdout)
    };
    let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let Some(root) = run(args(&["rev-parse", "--show-toplevel"])).await else {
        return Vec::new();
    };
    let root = std::path::PathBuf::from(String::from_utf8_lossy(&root).trim());
    let Some(changed) = run(args(&[
        "diff",
        "--name-status",
        "--no-renames",
        "-z",
        "HEAD^1",
        "HEAD",
    ]))
    .await
    else {
        return Vec::new();
    };
    let changed = String::from_utf8_lossy(&changed).into_owned();
    let fields: Vec<&str> = changed.split('\0').filter(|f| !f.is_empty()).collect();
    let mut files = Vec::new();
    for [status, path] in fields.as_chunks().0.iter().take(MAX_MERGED_FILES) {
        let before = if *status == "A" {
            Before::Absent
        } else {
            let spec = format!("HEAD^1:{path}");
            match run(args(&["cat-file", "--filters", &spec])).await {
                Some(bytes) => Before::Content(bytes),
                None => Before::Unknown,
            }
        };
        files.push(PriorFile {
            path: root.join(path),
            before,
        });
    }
    files
}

/// One file a three-way merge could not combine: what each side did, in a
/// line each (see [`merge_three_way`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictFile {
    pub path: String,
    /// Conflicting regions (0 for a binary file or a modify/delete clash).
    pub hunks: usize,
    /// Our side (the checkout the merge ran in), first region.
    pub ours: String,
    /// Their side (the merged commit), first region.
    pub theirs: String,
}

/// What [`merge_three_way`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreeWay {
    /// The commit brought nothing new.
    UpToDate,
    /// Merged with a merge commit; `files` files changed.
    Merged { files: usize },
    /// Some files conflicted. The merge was aborted: nothing in the checkout
    /// changed, and the commit is untouched for the caller to resolve.
    Conflict(Vec<ConflictFile>),
    /// Git refused before merging (for example local changes that the merge
    /// would overwrite). Nothing changed.
    Refused(String),
}

/// Three-way merge of commit `sha` into the checkout at `main` (a merge
/// commit, `--no-ff`). A merge that conflicts is inspected, then aborted:
/// the result lists each conflicting file with a summary of both sides, and
/// nothing in `main` is overwritten.
pub async fn merge_three_way(main: &Path, sha: &str, message: &str) -> Result<ThreeWay, String> {
    let _turn = match begin_merge(main).await {
        Ok(turn) => turn,
        Err(reason) => return Ok(ThreeWay::Refused(reason)),
    };
    let merge = git(main)
        .args(["merge", "--no-ff", "-m", message, sha])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if merge.status.success() {
        let said = String::from_utf8_lossy(&merge.stdout);
        if said.contains("Already up to date") {
            return Ok(ThreeWay::UpToDate);
        }
        let changed = git(main)
            .args(["diff", "--name-only", "HEAD^1", "HEAD"])
            .output()
            .await
            .map_err(|e| e.to_string())?;
        let files = String::from_utf8_lossy(&changed.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count();
        return Ok(ThreeWay::Merged { files });
    }
    let unmerged = git(main)
        .args(["diff", "--name-only", "--diff-filter=U"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let paths: Vec<String> = String::from_utf8_lossy(&unmerged.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let mut conflicts = Vec::new();
    for path in &paths {
        conflicts.push(conflict_summary(main, path).await);
    }
    let said = format!(
        "{} {}",
        String::from_utf8_lossy(&merge.stdout).trim(),
        String::from_utf8_lossy(&merge.stderr).trim()
    );
    // Always leave the checkout as it was.
    let _ = git(main).args(["merge", "--abort"]).output().await;
    if conflicts.is_empty() {
        return Ok(ThreeWay::Refused(said.trim().to_string()));
    }
    Ok(ThreeWay::Conflict(conflicts))
}

/// A line of at most `max` characters for a conflict side.
fn side_line(lines: &[&str], first: usize, max: usize) -> String {
    let text: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(3)
        .collect();
    let mut line = format!(
        "L{}-{}: {}",
        first,
        first + lines.len().saturating_sub(1),
        if text.is_empty() {
            "(empty)".to_string()
        } else {
            text.join(" / ")
        }
    );
    if line.chars().count() > max {
        line = line.chars().take(max.saturating_sub(3)).collect::<String>() + "...";
    }
    line
}

/// Summarizes one unmerged file from its conflict markers (or from the
/// index stages when it has none: binary files and modify/delete clashes).
async fn conflict_summary(main: &Path, path: &str) -> ConflictFile {
    let text = tokio::fs::read_to_string(main.join(path))
        .await
        .unwrap_or_default();
    let mut hunks = 0usize;
    let mut first: Option<(usize, Vec<&str>, Vec<&str>)> = None;
    let mut side = 0u8; // 0 outside, 1 ours, 2 theirs
    let mut cur: (usize, Vec<&str>, Vec<&str>) = (0, Vec::new(), Vec::new());
    for (n, line) in text.lines().enumerate() {
        if line.starts_with("<<<<<<< ") {
            hunks += 1;
            side = 1;
            cur = (n + 2, Vec::new(), Vec::new());
        } else if line.starts_with("=======") && side == 1 {
            side = 2;
        } else if line.starts_with(">>>>>>> ") && side == 2 {
            side = 0;
            if first.is_none() {
                first = Some(std::mem::take(&mut cur));
            }
        } else if side == 1 {
            cur.1.push(line);
        } else if side == 2 {
            cur.2.push(line);
        }
    }
    if let Some((start, ours, theirs)) = first {
        return ConflictFile {
            path: path.to_string(),
            hunks,
            ours: side_line(&ours, start, 110),
            theirs: side_line(&theirs, start, 110),
        };
    }
    // No markers: read the index stages (1 base, 2 ours, 3 theirs).
    let stages = git(main)
        .args(["ls-files", "-u", "--", path])
        .output()
        .await
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let has = |stage: &str| {
        stages
            .lines()
            .any(|l| l.split_whitespace().nth(2) == Some(stage))
    };
    let (ours, theirs) = match (has("2"), has("3")) {
        (false, true) => ("deleted here", "changed in the item"),
        (true, false) => ("changed here", "deleted in the item"),
        _ => ("binary or whole-file change", "binary or whole-file change"),
    };
    ConflictFile {
        path: path.to_string(),
        hunks: 0,
        ours: ours.to_string(),
        theirs: theirs.to_string(),
    }
}

/// `git diff --no-color base head` in `dir`, cut at `cap` bytes. `None` when
/// git cannot produce it.
pub async fn diff(dir: &Path, base: &str, head: &str, cap: usize) -> Option<String> {
    let out = git(dir)
        .args(["diff", "--no-color", base, head])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.len() <= cap {
        return Some(text.into_owned());
    }
    let mut cut = cap;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    Some(format!("{}\n[diff truncated]", &text[..cut]))
}

/// HEAD's sha in `dir`, or `None` when there is no commit (or no git).
pub async fn head_sha(dir: &Path) -> Option<String> {
    let out = git(dir).args(["rev-parse", "HEAD"]).output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ---------------------------------------------------------------------------
// Team workspaces (team mode, see [`crate::team`]).
//
// A team run owns, under `<main>/.teumi/worktrees/`:
//   - `team-<id>`            the integration worktree, on branch `team/<id>`
//   - `team-<id>-<label>`    one worktree per work item, detached
//   - `team-<id>.marker`     a file holding the pid of the run that owns them
// `<id>` is 8 hex digits. Delegate `isolate` worktrees are `<8 hex>` names and
// the user's own worktrees live elsewhere; neither matches a team name, and
// the sweep below touches only names with a marker whose pid is gone.
// ---------------------------------------------------------------------------

/// Prefix of every team workspace name (directory, item and marker).
pub const TEAM_PREFIX: &str = "team-";

/// The branch a team works on: `team/<id>`.
pub fn team_branch(id: &str) -> String {
    format!("team/{id}")
}

fn worktrees_root(main: &Path) -> PathBuf {
    brand::project_dir(main).join("worktrees")
}

/// Team `id`'s integration worktree.
pub fn team_dir(main: &Path, id: &str) -> PathBuf {
    worktrees_root(main).join(format!("{TEAM_PREFIX}{id}"))
}

/// The worktree of item `label` (for example `1.2`) of team `id`.
pub fn item_dir(main: &Path, id: &str, label: &str) -> PathBuf {
    worktrees_root(main).join(format!("{TEAM_PREFIX}{id}-{label}"))
}

fn marker_path(main: &Path, id: &str) -> PathBuf {
    worktrees_root(main).join(format!("{TEAM_PREFIX}{id}.marker"))
}

/// Team ids are the 8 hex digits of a fresh uuid.
fn valid_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// [`in_turn`] for a synchronous caller (the team guard's `Drop`).
fn git_sync(dir: &Path, args: &[&str]) -> bool {
    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        crate::hooks::scrub_std_command(&mut cmd);
        cmd.current_dir(dir).args(args).output().ok()
    };
    let file = run(&COMMON_DIR).and_then(|said| turn_file(dir, &said));
    let _turn = file.and_then(|file| wait_for_turn(&file));
    let mut out = run(args);
    for _ in 0..READ_AGAIN {
        match &out {
            Some(out) if !out.status.success() && half_written(&out.stderr) => {}
            _ => break,
        }
        std::thread::sleep(READ_PAUSE);
        out = run(args);
    }
    out.is_some_and(|out| out.status.success())
}

/// Have git forget the worktrees whose folder is gone.
pub fn prune(main: &Path) {
    let _ = git_sync(main, &["worktree", "prune"]);
}

/// Create a worktree at `path` on a new branch `branch` that starts at `at`.
pub async fn create_on_branch(
    main: &Path,
    path: &Path,
    branch: &str,
    at: &str,
) -> Result<(), String> {
    // Two steps, each of which can be run again: `worktree add -b` makes the
    // branch before it reads the other worktrees, and would then find its own.
    in_turn(main, &["branch", branch, at].map(OsStr::new)).await?;
    let added = add(main, &[path.as_ref(), branch.as_ref()]).await;
    if added.is_err() {
        let _ = in_turn(main, &["branch", "-D", branch].map(OsStr::new)).await;
    }
    added
}

/// True when `main` has uncommitted changes to tracked files. Untracked files
/// do not count: a team leaves none of its own in the checkout.
pub async fn is_dirty(main: &Path) -> Result<bool, String> {
    let out = git(main)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Fast-forward the checkout at `main` to `branch`. Refused (an error with
/// git's report) when the checkout's branch has moved or cannot fast-forward.
pub async fn fast_forward(main: &Path, branch: &str) -> Result<(), String> {
    let _turn = begin_merge(main).await?;
    let out = git(main)
        .args(["merge", "--ff-only", "--no-edit", branch])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let _ = git(main).args(["merge", "--abort"]).output().await;
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Record that this process owns team `id` (the sweep reads the pid).
pub fn write_marker(main: &Path, id: &str) -> Result<(), String> {
    std::fs::create_dir_all(worktrees_root(main)).map_err(|e| e.to_string())?;
    std::fs::write(marker_path(main, id), std::process::id().to_string()).map_err(|e| e.to_string())
}

/// Remove one worktree directory: git's removal, then the directory itself.
fn remove_dir(main: &Path, path: &Path) {
    let _ = git_sync(
        main,
        &["worktree", "remove", "--force", &path.to_string_lossy()],
    );
    if path.exists() {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Everything team `id` left: its worktrees (integration and items), its
/// branch and its marker. Synchronous, so the team guard can run it from
/// `Drop` when the run is dropped mid-flight.
pub fn remove_team(main: &Path, id: &str) {
    if !valid_id(id) {
        return;
    }
    remove_team_dirs(main, id);
    let _ = git_sync(main, &["branch", "-D", &team_branch(id)]);
    let _ = std::fs::remove_file(marker_path(main, id));
}

/// Every worktree directory of team `id` (its integration and item
/// worktrees), pruned. The branch and the marker are left to the caller.
fn remove_team_dirs(main: &Path, id: &str) {
    let prefix = format!("{TEAM_PREFIX}{id}");
    if let Ok(entries) = std::fs::read_dir(worktrees_root(main)) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let mine = name == prefix || name.starts_with(&format!("{prefix}-"));
            if mine && entry.path().is_dir() {
                remove_dir(main, &entry.path());
            }
        }
    }
    prune(main);
}

/// Remove team `id`'s integration worktree and its marker, keeping the branch
/// and any item worktree kept on purpose (a run that did not land).
pub fn remove_work(main: &Path, id: &str) {
    if !valid_id(id) {
        return;
    }
    remove_dir(main, &team_dir(main, id));
    prune(main);
    let _ = std::fs::remove_file(marker_path(main, id));
}

/// Whether process `pid` has exited. Errors on the side of "still running":
/// a pid that cannot be signalled is treated as live, so its team is kept.
#[cfg(unix)]
fn pid_gone(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only tests for the process; it sends nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// No portable liveness test here: the owner is treated as alive, so the
/// sweep removes nothing on these platforms (conservative, never destructive).
#[cfg(not(unix))]
fn pid_gone(_pid: u32) -> bool {
    false
}

/// Remove the leftovers of team runs whose owning process is gone: a marker
/// whose pid has exited takes its `team-<id>` worktrees and the marker with
/// it. The team branch is kept: a killed run never landed, so it may hold work
/// the user wants (`git branch --list 'team/*'` shows it). A marker of a live
/// process, and anything without a marker, is left alone. Returns the ids
/// whose worktrees were removed.
pub fn sweep_stale(main: &Path) -> Vec<String> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(worktrees_root(main)) else {
        return removed;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name
            .strip_prefix(TEAM_PREFIX)
            .and_then(|rest| rest.strip_suffix(".marker"))
        else {
            continue;
        };
        if !valid_id(id) {
            continue;
        }
        let owner = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        match owner {
            Some(pid) if pid_gone(pid) => {}
            _ => continue,
        }
        remove_team_dirs(main, id);
        let _ = std::fs::remove_file(marker_path(main, id));
        removed.push(id.to_string());
    }
    removed
}

/// Owns one team run's workspace. Dropping it while armed (the run was
/// interrupted, or it failed before landing) removes everything the team
/// created. A finished run disarms it after it has removed or kept its state.
pub struct TeamGuard {
    main: PathBuf,
    id: String,
    armed: bool,
}

impl TeamGuard {
    pub fn new(main: &Path, id: &str) -> Self {
        Self {
            main: main.to_path_buf(),
            id: id.to_string(),
            armed: true,
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TeamGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_team(&self.main, &self.id);
        }
    }
}

#[cfg(test)]
mod team_tests {
    use super::*;

    fn git_run(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git_run(dir.path(), &["init", "-q"]);
        git_run(dir.path(), &["config", "user.email", "wt@test.invalid"]);
        git_run(dir.path(), &["config", "user.name", "wt test"]);
        std::fs::write(dir.path().join("README.md"), "base\n").unwrap();
        git_run(dir.path(), &["add", "-A"]);
        git_run(dir.path(), &["commit", "-qm", "init"]);
        dir
    }

    /// Sessions in several windows merge their worktrees into one checkout at
    /// the same moment: every merge lands, and no worktree but its own moves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn worktrees_of_many_sessions_merge_at_once() {
        let main = repo();
        let root = main.path().to_path_buf();
        let runs = (0..6).map(|n| {
            let root = root.clone();
            tokio::spawn(async move {
                let path = path_for(&root, &crate::subagent::new_worktree_id());
                create(&root, &path).await.unwrap();
                std::fs::write(path.join(format!("f{n}.txt")), "x\n").unwrap();
                let sha = commit_all(&path).await.unwrap();
                let out = merge_into(&root, &sha, &format!("merge {n}")).await;
                assert_eq!(out.unwrap(), MergeOutcome::Merged, "session {n}");
                assert_eq!(head_sha(&path).await.unwrap(), sha);
            })
        });
        for run in runs.collect::<Vec<_>>() {
            run.await.unwrap();
        }
        for n in 0..6 {
            assert!(root.join(format!("f{n}.txt")).is_file(), "f{n}.txt landed");
        }
    }

    /// What another git leaves for a moment while it adds a worktree: the file
    /// is there and still empty.
    fn half_written_worktree(main: &Path) -> PathBuf {
        let dir = main.join(".git/worktrees/half");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("locked"), "initializing").unwrap();
        std::fs::write(dir.join("gitdir"), "/nowhere/half/.git\n").unwrap();
        std::fs::write(dir.join("HEAD"), git_run(main, &["rev-parse", "HEAD"])).unwrap();
        std::fs::write(dir.join("commondir"), "").unwrap();
        dir
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_someone_else_is_adding_does_not_stop_ours() {
        let main = repo();
        let root = main.path();
        let spare = path_for(root, "0badcafe");
        create(root, &spare).await.unwrap();
        let (ours, mine, read) = ["a", "b", "c"].map(|id| path_for(root, id)).into();
        for step in 0..5 {
            let half = half_written_worktree(root);
            let other = std::thread::spawn(move || {
                std::thread::sleep(READ_PAUSE * 4);
                std::fs::write(half.join("commondir"), "../..\n").unwrap();
            });
            match step {
                0 => create(root, &ours).await.unwrap(),
                1 => create_on_branch(root, &mine, "team/x", "HEAD")
                    .await
                    .unwrap(),
                2 => create_detached(root, &read, "HEAD").await.unwrap(),
                3 => remove(root, &spare).await,
                _ => assert!(git_sync(root, &["branch", "-D", "0badcafe"])),
            }
            other.join().unwrap();
        }
        for path in [&ours, &mine, &read] {
            assert!(path.join("README.md").is_file(), "{}", path.display());
        }
        assert!(!spare.exists());
        assert_eq!(git_run(&mine, &["branch", "--show-current"]), "team/x");
        assert_eq!(git_run(&read, &["branch", "--show-current"]), "");
    }

    #[tokio::test]
    async fn a_worktree_that_stays_half_written_is_named() {
        let main = repo();
        half_written_worktree(main.path());
        let path = path_for(main.path(), "abcd1234");
        let said = create_on_branch(main.path(), &path, "team/x", "HEAD").await;
        assert!(said.unwrap_err().contains("worktrees/half/commondir"));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn an_open_merge_in_the_checkout_is_left_alone() {
        let main = repo();
        let root = main.path();
        let path = path_for(root, "abcd1234");
        create(root, &path).await.unwrap();
        std::fs::write(path.join("README.md"), "theirs\n").unwrap();
        let sha = commit_all(&path).await.unwrap();
        std::fs::write(root.join("README.md"), "ours\n").unwrap();
        git_run(root, &["commit", "-qam", "ours"]);
        // The user is halfway through resolving a merge.
        assert!(!git_sync(root, &["merge", "--no-ff", &sha]));
        std::fs::write(root.join("README.md"), "resolved by hand\n").unwrap();

        assert!(merge_into(root, &sha, "m").await.is_err());
        assert!(fast_forward(root, "HEAD").await.is_err());
        assert!(matches!(
            merge_three_way(root, &sha, "m").await,
            Ok(ThreeWay::Refused(_))
        ));
        assert!(root.join(".git/MERGE_HEAD").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("README.md")).unwrap(),
            "resolved by hand\n"
        );
    }

    fn branches(dir: &Path) -> String {
        git_run(dir, &["branch", "--list", "team/*"])
    }

    /// A team `id` with its integration worktree and one item worktree.
    /// `owner` is the pid written to its marker (`None`: no marker).
    async fn make_team(main: &Path, id: &str, owner: Option<String>) {
        let work = team_dir(main, id);
        create_on_branch(main, &work, &team_branch(id), "HEAD")
            .await
            .unwrap();
        create(&work, &item_dir(main, id, "1.1")).await.unwrap();
        if let Some(pid) = owner {
            std::fs::create_dir_all(worktrees_root(main)).unwrap();
            std::fs::write(marker_path(main, id), pid).unwrap();
        }
    }

    #[tokio::test]
    async fn sweep_removes_only_dead_team_leftovers() {
        let main = repo();
        let root = main.path();
        // Dead run: its marker names a pid that cannot exist.
        make_team(root, "deadbeef", Some("2147483647".into())).await;
        // Live run: its marker names this process.
        make_team(root, "cafe0001", Some(std::process::id().to_string())).await;
        // Team-looking directory with no marker: not a team of ours to remove.
        create(root, &team_dir(root, "0badf00d")).await.unwrap();
        // A delegate isolate worktree and a user worktree.
        let delegate = path_for(root, "abcd1234");
        create(root, &delegate).await.unwrap();
        let user = tempfile::tempdir().unwrap();
        let user_wt = user.path().join("mine");
        create(root, &user_wt).await.unwrap();

        assert_eq!(sweep_stale(root), vec!["deadbeef".to_string()]);

        assert!(!team_dir(root, "deadbeef").exists());
        assert!(!item_dir(root, "deadbeef", "1.1").exists());
        assert!(!marker_path(root, "deadbeef").exists());
        let kept = branches(root);
        assert!(kept.contains("team/cafe0001"), "live team kept: {kept}");
        assert!(
            kept.contains("team/deadbeef"),
            "a dead run's unlanded branch is kept: {kept}"
        );
        assert!(team_dir(root, "cafe0001").exists());
        assert!(item_dir(root, "cafe0001", "1.1").exists());
        assert!(team_dir(root, "0badf00d").exists(), "no marker, no removal");
        assert!(delegate.exists(), "delegate isolate worktree untouched");
        assert!(user_wt.exists(), "user worktree untouched");
    }

    #[tokio::test]
    async fn guard_removes_an_armed_team_and_keeps_a_disarmed_one() {
        let main = repo();
        let root = main.path();
        make_team(root, "aaaa1111", None).await;
        make_team(root, "bbbb2222", None).await;
        {
            let _armed = TeamGuard::new(root, "aaaa1111");
        }
        let mut kept = TeamGuard::new(root, "bbbb2222");
        kept.disarm();
        drop(kept);
        assert!(!team_dir(root, "aaaa1111").exists());
        assert!(!item_dir(root, "aaaa1111", "1.1").exists());
        assert!(!branches(root).contains("team/aaaa1111"));
        assert!(team_dir(root, "bbbb2222").exists(), "disarmed guard keeps");
        assert!(branches(root).contains("team/bbbb2222"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_is_worked_in_where_the_session_stands() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, tree) = (dir.path().join("repo"), dir.path().join("tree"));
        for folder in ["repo/.git", "repo/app/new", "tree/app"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        assert_eq!(folder_in(&tree, &repo.join("app")), tree, "no worktree");
        std::fs::write(tree.join(".git"), "gitdir: x").unwrap();
        assert_eq!(folder_in(&tree, &repo.join("app")), tree.join("app"));
        assert_eq!(folder_in(&tree, &repo), tree);
        assert_eq!(folder_in(&tree, &repo.join("app/new")), tree, "not in it");
        assert_eq!(folder_in(&tree, dir.path()), tree, "no repository");
    }

    /// Git tells a hook the settings it runs under, so the hook can say how
    /// many workers write the files.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_uses_every_core_unless_the_user_chose_a_number() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| assert!(git_sync(&repo, args), "git {args:?}");
        git(&["init", "-q"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "--no-verify",
            "-m",
            "first",
        ]);
        let (hooks, said) = (repo.join(".git/hooks"), dir.path().join("said"));
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        let script = format!(
            "#!/bin/sh\ngit config --get {WORKERS} >'{}'\n",
            said.display()
        );
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let workers = || std::fs::read_to_string(&said).unwrap().trim().to_string();

        create(&repo, &dir.path().join("one")).await.unwrap();
        assert_eq!(workers(), "0");
        git(&["config", WORKERS, "3"]);
        create_detached(&repo, &dir.path().join("two"), "HEAD")
            .await
            .unwrap();
        assert_eq!(workers(), "3");
    }
}
