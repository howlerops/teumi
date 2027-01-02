//! The commands a user allowed for good, per project
//! (`~/.teumi/allowed-commands.json`). What an entry covers is
//! [`teumi_types::remember`]'s business; this is the file.
//!
//! The file lives with the user, not in the project: a repository cannot
//! bring its own list. It is read at every question, so sessions and
//! processes agree without telling each other.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use teumi_types::remember;

/// Name of the file under the data directory.
const FILE: &str = "allowed-commands.json";

/// Where the lists are kept; the default keeps none and allows nothing.
#[derive(Clone, Debug, Default)]
pub struct RememberedCommands {
    file: Option<PathBuf>,
}

/// Project folder -> entries.
type Lists = BTreeMap<String, Vec<String>>;

impl RememberedCommands {
    /// The lists of the user whose home directory this is.
    pub fn of_home(home: &Path) -> Self {
        Self {
            file: Some(crate::brand::data_dir(home).join(FILE)),
        }
    }

    /// Whether answers can be kept at all.
    pub fn is_kept(&self) -> bool {
        self.file.is_some()
    }

    /// The entries of the project `dir` belongs to, in the order they were
    /// added.
    pub fn list(&self, dir: &Path) -> Vec<String> {
        let Some(file) = &self.file else {
            return Vec::new();
        };
        match read(file) {
            Ok(mut lists) => lists.remove(&project_key(dir)).unwrap_or_default(),
            Err(error) => {
                // Unreadable means nothing is allowed, never everything.
                tracing::warn!(%error, "the allowed commands were not read");
                Vec::new()
            }
        }
    }

    /// Whether `command` may run in `dir` without asking.
    pub fn allows(&self, dir: &Path, command: &str) -> bool {
        self.file.is_some() && remember::allows(&self.list(dir), command)
    }

    /// Keep what `command` needs to run from now on; returns the project's
    /// entries. An error when nothing of it can be kept.
    pub fn remember(&self, dir: &Path, command: &str) -> Result<Vec<String>, String> {
        let mut entries = self.list(dir);
        let new = remember::offer(&entries, command)
            .ok_or("this command cannot be allowed for good; allow it once")?;
        entries.extend(new);
        self.set(dir, entries.clone())?;
        Ok(entries)
    }

    /// Take entries away; returns what is left.
    pub fn forget(&self, dir: &Path, entry: &str) -> Result<Vec<String>, String> {
        let mut entries = self.list(dir);
        entries.retain(|have| have != entry);
        self.set(dir, entries.clone())?;
        Ok(entries)
    }

    fn set(&self, dir: &Path, entries: Vec<String>) -> Result<(), String> {
        let file = self
            .file
            .as_deref()
            .ok_or("allowed commands are not kept here")?;
        let fail = |e: std::io::Error| format!("cannot save {}: {e}", file.display());
        // A file that does not parse is the user's to repair, not to lose.
        let mut lists = read(file)?;
        if entries.is_empty() {
            lists.remove(&project_key(dir));
        } else {
            lists.insert(project_key(dir), entries);
        }
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        let text = serde_json::to_string_pretty(&lists).map_err(|e| e.to_string())?;
        let temp = file.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&temp, text + "\n").map_err(fail)?;
        std::fs::rename(&temp, file).map_err(fail)
    }
}

fn read(file: &Path) -> Result<Lists, String> {
    match std::fs::read_to_string(file) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|e| format!("{} is damaged: {e}", file.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Lists::new()),
        Err(e) => Err(format!("cannot read {}: {e}", file.display())),
    }
}

/// What a project's entries are filed under: its git repository's main work
/// tree (so the worktrees of tasks and delegates share them), else the
/// folder itself.
pub(crate) fn project_key(dir: &Path) -> String {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let root = dir
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .map(|root| main_work_tree(root).unwrap_or_else(|| root.to_path_buf()));
    root.unwrap_or(dir).to_string_lossy().into_owned()
}

/// The folder of the main work tree that `dir` is in its own of: a run in a
/// linked work tree learns for the project, not for a folder that goes.
pub(crate) fn main_folder(dir: &Path) -> PathBuf {
    let Ok(real) = std::fs::canonicalize(dir) else {
        return dir.to_path_buf();
    };
    let root = real.ancestors().find(|a| a.join(".git").exists());
    let main =
        root.and_then(|root| Some(main_work_tree(root)?.join(real.strip_prefix(root).ok()?)));
    main.unwrap_or(real)
}

/// The main work tree of the linked work tree at `root`. Git itself must
/// know the link: `.git/worktrees/<name>/gitdir` names `root` back. A
/// `.git` file is part of whatever a project unpacks, so it alone must not
/// lend a folder another project's allowed commands.
fn main_work_tree(root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(root.join(".git")).ok()?;
    let own = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    let own = std::fs::canonicalize(own).ok()?;
    let worktrees = own.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    let back = std::fs::read_to_string(own.join("gitdir")).ok()?;
    if std::fs::canonicalize(back.trim()).ok()? != std::fs::canonicalize(root.join(".git")).ok()? {
        return None;
    }
    let git = worktrees.parent()?;
    (git.file_name()? == ".git").then(|| git.parent().map(Path::to_path_buf))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_belong_to_one_project_and_survive_the_process() {
        let home = tempfile::tempdir().unwrap();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let lists = RememberedCommands::of_home(home.path());
        assert!(!lists.allows(a.path(), "cargo test"));
        let entries = lists.remember(a.path(), "cargo test -p core").unwrap();
        assert_eq!(entries, ["cargo test"]);
        let again = RememberedCommands::of_home(home.path());
        assert!(again.allows(a.path(), "cargo test 2>&1 | tail -3"));
        assert!(!again.allows(b.path(), "cargo test"));
        assert!(!again.allows(a.path(), "cargo publish"));

        assert!(lists.remember(a.path(), "sudo ls").is_err());
        assert_eq!(
            lists.remember(a.path(), "git status").unwrap(),
            ["cargo test", "git status"]
        );
        assert_eq!(
            lists.forget(a.path(), "cargo test").unwrap(),
            ["git status"]
        );
        assert!(!again.allows(a.path(), "cargo test"));
        assert!(lists.forget(a.path(), "git status").unwrap().is_empty());
        let text = std::fs::read_to_string(crate::brand::data_dir(home.path()).join(FILE));
        assert_eq!(text.unwrap(), "{}\n");
    }

    #[test]
    fn a_damaged_file_allows_nothing_and_is_not_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let file = crate::brand::data_dir(home.path()).join(FILE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{oops").unwrap();
        let lists = RememberedCommands::of_home(home.path());
        assert!(!lists.allows(home.path(), "ls"));
        assert!(lists
            .remember(home.path(), "ls")
            .unwrap_err()
            .contains("damaged"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{oops");
        // The default keeps nothing.
        let none = RememberedCommands::default();
        assert!(!none.is_kept() && none.remember(home.path(), "ls").is_err());
    }

    #[test]
    fn a_linked_work_tree_shares_its_repositorys_entries_and_a_forged_one_does_not() {
        let (home, repo, other) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["worktree", "add", "-q", "wt"]);
        let lists = RememberedCommands::of_home(home.path());
        lists.remember(repo.path(), "make check").unwrap();
        let tree = repo.path().join("wt");
        assert!(lists.allows(&tree, "make check"));
        std::fs::create_dir(tree.join("sub")).unwrap();
        assert!(lists.allows(&tree.join("sub"), "make check"));

        // A folder whose `.git` file points at that work tree is not it.
        std::fs::copy(tree.join(".git"), other.path().join(".git")).unwrap();
        assert!(!lists.allows(other.path(), "make check"));
    }
}
