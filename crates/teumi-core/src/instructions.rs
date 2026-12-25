//! `/init` and `/learn`: the two commands whose run may write the files that
//! steer the agent. Everything else that tries is refused by the file tools
//! (`AGENTS.md`, `CLAUDE.md`, `.teumi/`), because a run that can change its
//! own instructions can be talked into it by anything it reads.
//!
//! The permission belongs to one run the user started by typing the command,
//! covers only that command's files, and each write is asked about, whatever
//! the approval mode, the rules or an earlier "allow all" say.
//!
//! Where a client shows such questions to a person
//! (`EngineConfig::ask_for_instructions`, set by `teumi acp`), any run may ask
//! to write `AGENTS.md` and `CLAUDE.md`. Then the person's yes to the very
//! change is the guard ([`OneWrite`]): the file tool runs once without leave,
//! which does all of its checks and hands over what it would write, the user
//! is asked about that, and a yes lets through those bytes, once. A shell
//! command is another matter: see [`crate::instruction_guard`].

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use crate::instruction_guard::{By, Change, Guard, Seen};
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
        self.writes.target(&self.dir, &self.dir, raw)
    }
}

impl Writes {
    /// The file that `raw` names, if it is one of these in `dir` (links
    /// resolved). `spelled` is the same folder as the run knows it.
    fn target(self, dir: &Path, spelled: &Path, raw: &str) -> Option<PathBuf> {
        let path = Path::new(raw);
        let inside = if path.is_absolute() {
            let in_dir = path.strip_prefix(dir);
            in_dir.or_else(|_| path.strip_prefix(spelled)).ok()?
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
        let fits = match self {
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
        let mut target = dir.to_path_buf();
        for name in names {
            target.push(name);
            if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
                return None;
            }
        }
        Some(target)
    }
}

/// What a call would write to an instruction file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposedWrite {
    /// The file, links resolved.
    pub path: PathBuf,
    /// The same as seen from the folder the run works in.
    pub file: String,
    /// What it holds now. `None`: there is no such file.
    pub before: Option<String>,
    /// `None`: it would be deleted.
    pub after: Option<String>,
    /// Who made the change, when it was no file tool. It is put back already,
    /// and a yes makes it again ([`crate::instruction_guard`]).
    pub by: Option<By>,
}

impl ProposedWrite {
    /// `change` as the user can be asked about it. `Err`: why they cannot.
    pub(crate) fn of(change: &Change, guard: &Guard, dir: &Path) -> Result<Self, String> {
        let text = |seen: &Seen| match seen {
            Seen::Nothing => Ok(None),
            Seen::File(bytes) => match String::from_utf8(bytes.clone()) {
                Ok(text) => Ok(Some(text)),
                Err(_) => Err("it is no text".to_string()),
            },
            // As git shows it: the path that it leads to.
            Seen::Link(to) => Ok(Some(to.display().to_string())),
            Seen::Odd => Err("it is no file, or a very long one".to_string()),
        };
        if let Seen::Link(to) = &change.after {
            if !guard.leads_to_another(&change.path, to) {
                return Err("it became a link to a file that is not guarded".to_string());
            }
        }
        let (before, after) = (text(&change.before)?, text(&change.after)?);
        let old = before.as_deref().unwrap_or("");
        if let Some(odd) = hidden_character(old, after.as_deref().unwrap_or("")) {
            return Err(format!(
                "the change has the character U+{:04X}, which does not show",
                odd as u32
            ));
        }
        let inside = dir.canonicalize().ok();
        let file = inside.and_then(|dir| Some(change.path.strip_prefix(dir).ok()?.to_path_buf()));
        Ok(Self {
            path: change.path.clone(),
            file: file.as_ref().unwrap_or(&change.path).display().to_string(),
            before,
            after,
            by: Some(change.by),
        })
    }
}

enum Stage {
    /// The tool runs to see what it would write.
    Trying(Option<ProposedWrite>),
    /// The user said yes to this.
    Allowed(ProposedWrite),
}

struct Call {
    id: u64,
    path: PathBuf,
    file: String,
    stage: Stage,
}

/// The one such call of each session: a call that asks runs alone.
static CALLS: Mutex<(u64, BTreeMap<SessionId, Call>)> = Mutex::new((0, BTreeMap::new()));

fn calls() -> MutexGuard<'static, (u64, BTreeMap<SessionId, Call>)> {
    CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The instruction file that a call of a file tool in `dir` would write.
pub(crate) fn target(dir: &Path, tool: &str, args: &Value) -> Option<PathBuf> {
    let raw = matches!(tool, "write" | "edit" | "edit_lines")
        .then(|| args.get("path")?.as_str())
        .flatten()?;
    // Most calls are about other files: the disk is asked only for these.
    let name = Path::new(raw).file_name()?;
    if name != "AGENTS.md" && name != "CLAUDE.md" {
        return None;
    }
    Writes::Memory.target(&dir.canonicalize().ok()?, dir, raw)
}

/// One call that may write one instruction file once the user said yes to
/// what it writes. It ends when this drops.
#[must_use = "dropping it ends the permission"]
pub(crate) struct OneWrite {
    session: SessionId,
    id: u64,
}

impl OneWrite {
    pub(crate) fn begin(session: SessionId, dir: &Path, path: PathBuf) -> Self {
        let inside = dir.canonicalize().ok();
        let file = inside.and_then(|dir| Some(path.strip_prefix(dir).ok()?.to_path_buf()));
        let file = file.as_ref().unwrap_or(&path).display().to_string();
        let mut calls = calls();
        calls.0 += 1;
        let id = calls.0;
        let stage = Stage::Trying(None);
        let call = Call {
            id,
            path,
            file,
            stage,
        };
        calls.1.insert(session, call);
        Self { session, id }
    }

    /// What the tool would have written, once it ran.
    pub(crate) fn proposed(&self) -> Option<ProposedWrite> {
        match &calls().1.get(&self.session)?.stage {
            Stage::Trying(proposed) => proposed.clone(),
            Stage::Allowed(_) => None,
        }
    }

    /// The user said yes to `write`.
    pub(crate) fn allow(&self, write: ProposedWrite) {
        let after = write.after.clone().unwrap_or_default();
        crate::instruction_guard::approve(&write.path, Seen::File(after.into()));
        if let Some(call) = calls().1.get_mut(&self.session) {
            if call.id == self.id {
                call.stage = Stage::Allowed(write);
            }
        }
    }
}

impl Drop for OneWrite {
    fn drop(&mut self) {
        let mut calls = calls();
        if calls.1.get(&self.session).is_some_and(|c| c.id == self.id) {
            calls.1.remove(&self.session);
        }
    }
}

/// Whether the session's call is one that the user is asked about, for this
/// file. The tool may go on up to [`may_write_now`], and no further.
pub fn is_asked_about(session: Option<SessionId>, path: &Path) -> bool {
    let calls = calls();
    session.is_some_and(|session| calls.1.get(&session).is_some_and(|c| c.path == path))
}

/// The last word before the tool writes `after` over `before`: `Err` is what
/// the tool answers instead of writing.
pub fn may_write_now(
    session: Option<SessionId>,
    path: &Path,
    before: Option<&str>,
    after: &str,
) -> Result<(), String> {
    let mut calls = calls();
    let call = session.and_then(|session| calls.1.get_mut(&session));
    let Some(call) = call.filter(|call| call.path == path) else {
        return Err(format!("{} is write-protected", path.display()));
    };
    match &mut call.stage {
        Stage::Trying(proposed) => {
            if let Some(odd) = hidden_character(before.unwrap_or(""), after) {
                return Err(format!(
                    "`{}` steers the agent, and the user could not see all of this change: it \
                     has the character U+{:04X}, which does not show. Write it without",
                    call.file, odd as u32
                ));
            }
            *proposed = Some(ProposedWrite {
                path: path.to_path_buf(),
                file: call.file.clone(),
                before: before.map(str::to_string),
                after: Some(after.to_string()),
                by: None,
            });
            Err(format!("`{}` waits for the user's answer", call.file))
        }
        Stage::Allowed(write)
            if write.before.as_deref() == before && write.after.as_deref() == Some(after) =>
        {
            Ok(())
        }
        Stage::Allowed(_) => Err(format!(
            "`{}` changed while the user was asked, so nothing was written. Read it again",
            call.file
        )),
    }
}

/// A character that a change brings along and that no screen shows, or that
/// turns the text around it: a person cannot say yes to what they cannot see.
fn hidden_character(before: &str, after: &str) -> Option<char> {
    let hidden = |c: &char| match c {
        '\n' | '\r' | '\t' => false,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{feff}' => true,
        '\u{200b}' | '\u{200c}' | '\u{200e}' | '\u{200f}' => true,
        '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => true,
        '\u{e0000}'..='\u{e0fff}' => true,
        c => c.is_control(),
    };
    let count = |text: &str, c: char| text.chars().filter(|x| *x == c).count();
    let mut found = after.chars().filter(hidden);
    found.find(|c| count(after, *c) > count(before, *c))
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

    #[test]
    fn a_yes_lets_through_the_bytes_it_was_given_for() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let session = SessionId::new_v4();
        let of = |raw: &str| target(dir.path(), "write", &json!({"path": raw}));
        let path = of("sub/AGENTS.md").unwrap();
        assert_eq!(path, root.join("sub/AGENTS.md"));
        assert_eq!(of(path.to_str().unwrap()), Some(path.clone()));
        for other in ["a.md", ".git/AGENTS.md", ".teumi/AGENTS.md", "../AGENTS.md"] {
            assert_eq!(of(other), None, "{other}");
        }
        assert_eq!(
            target(dir.path(), "replace", &json!({"path": "AGENTS.md"})),
            None
        );

        let now = |before, after| may_write_now(Some(session), &path, before, after);
        assert!(now(None, "a").is_err(), "no call");
        let write = OneWrite::begin(session, dir.path(), path.clone());
        assert!(is_asked_about(Some(session), &path));
        assert!(!is_asked_about(Some(session), &root.join("AGENTS.md")));
        assert!(!is_asked_about(Some(SessionId::new_v4()), &path));
        assert!(now(None, "a").is_err(), "nobody was asked");
        let proposed = write.proposed().unwrap();
        assert_eq!(
            (proposed.file.as_str(), &proposed.before),
            ("sub/AGENTS.md", &None)
        );
        write.allow(proposed);
        assert_eq!(now(None, "a"), Ok(()));
        assert!(now(None, "b").is_err(), "another text");
        assert!(now(Some("x"), "a").is_err(), "the file changed");
        drop(write);
        assert!(now(None, "a").is_err(), "the call is over");
    }

    #[test]
    fn a_change_nobody_can_see_is_not_asked_about() {
        assert_eq!(hidden_character("", "a\u{202e}b"), Some('\u{202e}'));
        assert_eq!(hidden_character("", "a\u{e0041}"), Some('\u{e0041}'));
        assert_eq!(hidden_character("", "a\u{1b}[8m"), Some('\u{1b}'));
        // It was there before.
        assert_eq!(hidden_character("\u{feff}a", "\u{feff}b"), None);
        let family = "\u{1f468}\u{200d}\u{1f469} \u{2764}\u{fe0f} \u{e4}\r\n\t";
        assert_eq!(hidden_character("", family), None);
    }
}
