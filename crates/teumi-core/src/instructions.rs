//! `/init` and `/learn`: the two commands whose run may write the files that
//! steer the agent. Everything else that tries is refused by the file tools
//! (`AGENTS.md`, `CLAUDE.md`, `.teumi/`), because a run that can change its
//! own instructions can be talked into it by anything it reads.
//!
//! The permission belongs to one run the user started by typing the command,
//! covers only that command's files, and each write is asked about, whatever
//! the approval mode, the rules or an earlier "allow all" say.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use crate::SessionId;

/// What a run may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Writes {
    /// `/init`: `AGENTS.md` and `CLAUDE.md`.
    Memory,
    /// `/learn`: files of a skill in `.teumi/skills/<name>/`.
    Skills,
}

impl Writes {
    pub(crate) fn of_command(word: &str) -> Option<Self> {
        match word {
            "init" => Some(Self::Memory),
            "learn" => Some(Self::Skills),
            _ => None,
        }
    }
}

struct Grant {
    id: u64,
    writes: Writes,
    /// Links resolved.
    dir: PathBuf,
}

/// The runs that hold the permission. Process-wide and keyed by session, like
/// the background commands: tools see a copy of the engine.
static OPEN: Mutex<(u64, BTreeMap<SessionId, Grant>)> = Mutex::new((0, BTreeMap::new()));

fn open_grants() -> MutexGuard<'static, (u64, BTreeMap<SessionId, Grant>)> {
    OPEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The permission of one run; it ends when this drops.
#[must_use = "dropping it ends the permission"]
pub struct InstructionWrites {
    session: SessionId,
    id: u64,
}

impl InstructionWrites {
    pub(crate) fn open(session: SessionId, writes: Writes, dir: &Path) -> Option<Self> {
        let dir = dir.canonicalize().ok()?;
        let mut open = open_grants();
        open.0 += 1;
        let id = open.0;
        open.1.insert(session, Grant { id, writes, dir });
        Some(Self { session, id })
    }
}

impl Drop for InstructionWrites {
    fn drop(&mut self) {
        let mut open = open_grants();
        if open.1.get(&self.session).is_some_and(|g| g.id == self.id) {
            open.1.remove(&self.session);
        }
    }
}

/// Where a write to `raw` lands, when the session's run may do it. The file
/// tools compare it with the path they resolved themselves.
pub fn may_write(session: Option<SessionId>, raw: &str) -> Option<PathBuf> {
    let open = open_grants();
    open.1.get(&session?)?.covers(raw)
}

/// Whether this call is such a write, which the user is always asked about.
/// Exactly the calls that [`may_write`] lets through.
pub fn asks_first(session: Option<SessionId>, tool: &str, args: &Value) -> bool {
    matches!(tool, "write" | "edit" | "edit_lines")
        && args
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|raw| may_write(session, raw).is_some())
}

impl Grant {
    fn covers(&self, raw: &str) -> Option<PathBuf> {
        let path = Path::new(raw);
        let inside = if path.is_absolute() {
            path.strip_prefix(&self.dir).ok()?
        } else {
            path
        };
        let mut names = Vec::new();
        for part in inside.components() {
            match part {
                Component::Normal(name) => names.push(name.to_str()?),
                Component::CurDir => {}
                _ => return None,
            }
        }
        let fits = match self.writes {
            Writes::Memory => {
                matches!(names.last(), Some(&("AGENTS.md" | "CLAUDE.md")))
                    && !names.iter().any(|name| name.starts_with(['.', '~']))
            }
            Writes::Skills => {
                matches!(names.as_slice(), [".teumi", "skills", _, _, ..])
                    && !names[2..].iter().any(|name| name.starts_with('.'))
            }
        };
        if !fits {
            return None;
        }
        // No link on the way: the path that is asked about is the file that
        // is written.
        let mut target = self.dir.clone();
        for name in names {
            target.push(name);
            if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
                return None;
            }
        }
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_grant_covers_its_own_files_for_its_own_run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".teumi/skills")).unwrap();
        let session = SessionId::new_v4();
        let may = |raw: &str| may_write(Some(session), raw).is_some();
        assert!(!may("AGENTS.md"), "nothing is open");

        let init = InstructionWrites::open(session, Writes::Memory, dir.path()).unwrap();
        assert!(may("AGENTS.md") && may("./app/CLAUDE.md"));
        assert!(may(root.join("AGENTS.md").to_str().unwrap()));
        for other in [
            "src/main.rs",
            ".teumi/skills/a/SKILL.md",
            ".git/AGENTS.md",
            "~/AGENTS.md",
            "../AGENTS.md",
            "/etc/AGENTS.md",
            "agents.md",
        ] {
            assert!(!may(other), "{other}");
        }
        assert!(may_write(Some(SessionId::new_v4()), "AGENTS.md").is_none());
        let asks = |tool: &str| asks_first(Some(session), tool, &json!({"path": "AGENTS.md"}));
        assert!(asks("write") && asks("edit") && asks("edit_lines"));
        assert!(!asks("read") && !asks("replace"));

        // A later run of the session replaces it; the old guard ends nothing.
        let learn = InstructionWrites::open(session, Writes::Skills, dir.path()).unwrap();
        drop(init);
        assert!(may(".teumi/skills/deploy/SKILL.md"));
        assert!(!may("AGENTS.md") && !may(".teumi/config.toml") && !may(".teumi/skills/x.md"));
        drop(learn);
        assert!(!may(".teumi/skills/deploy/SKILL.md"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".teumi")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".teumi/skills")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("x"), dir.path().join("AGENTS.md")).unwrap();
        let session = SessionId::new_v4();
        for (writes, raw) in [
            (Writes::Skills, ".teumi/skills/a/SKILL.md"),
            (Writes::Memory, "AGENTS.md"),
        ] {
            let _open = InstructionWrites::open(session, writes, dir.path()).unwrap();
            assert_eq!(may_write(Some(session), raw), None, "{raw}");
        }
    }
}
