//! Which commit a work tree has checked out, read without starting git.

use std::path::{Path, PathBuf};

/// The commit a work tree has checked out, read without starting git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    /// `.git/HEAD`: `ref: refs/heads/x`, or a commit.
    pub at: String,
    /// The commit; `None` on a branch without one, or when the repository
    /// keeps its branches in a way this does not read.
    pub commit: Option<String>,
}

impl Head {
    pub fn read(root: &Path) -> Option<Self> {
        let dir = git_dir(root)?;
        let at = std::fs::read_to_string(dir.join("HEAD")).ok()?;
        let at = at.trim().to_string();
        let commit = match at.strip_prefix("ref:") {
            None => Some(at.clone()),
            Some(name) => {
                // A linked work tree keeps its branches in the main one's.
                let common = std::fs::read_to_string(dir.join("commondir"))
                    .map(|common| dir.join(common.trim()))
                    .unwrap_or(dir);
                let name = name.trim();
                match std::fs::read_to_string(common.join(name)) {
                    Ok(commit) => Some(commit.trim().to_string()),
                    // `<commit> <name>` per line.
                    Err(_) => std::fs::read_to_string(common.join("packed-refs"))
                        .ok()
                        .and_then(|refs| {
                            refs.lines()
                                .filter_map(|line| line.split_once(' '))
                                .find(|(_, packed)| *packed == name)
                                .map(|(commit, _)| commit.to_string())
                        }),
                }
            }
        };
        Some(Self { at, commit })
    }
}

/// Where git keeps the state of the work tree at `root`.
pub fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    // A linked work tree or a submodule: `.git` holds `gitdir: <path>`.
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let target = text.trim().strip_prefix("gitdir:")?;
    Some(root.join(target.trim()))
}
