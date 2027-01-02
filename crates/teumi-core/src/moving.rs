//! A chat that goes on in another folder: the user moved it (`/move`), or it
//! was opened in another one.
//!
//! The conversation is full of paths, and each means the folder it was
//! written in. So the model is told where it is now, once, by a
//! [`SessionEvent::Moved`] in the log, and everything that reads the log's
//! paths goes by [`crate::folder`].

use crate::{folder, fsguard, git_head::Head, remembered, Engine, Result, SessionEvent, SessionId};
use std::path::{Path, PathBuf};

/// Background commands named in the note, and characters of each.
const NAMED_JOBS: usize = 4;
const JOB_CHARS: usize = 80;

/// Whether two paths are one folder.
pub fn same_folder(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Whether both folders are of one project: the same git repository, whichever
/// work tree of it, or the same folder. What the user allowed in one of them
/// holds in the other.
pub fn same_project(a: &Path, b: &Path) -> bool {
    remembered::project_key(a) == remembered::project_key(b)
}

/// The branch checked out at `dir`, if any.
pub fn branch(dir: &Path) -> Option<String> {
    let root = dir.ancestors().find(|dir| dir.join(".git").exists())?;
    let at = Head::read(root)?.at;
    Some(at.strip_prefix("ref: refs/heads/")?.trim().to_string())
}

/// The move of `session` from `from` to `to`, with what the model is told.
/// Reads both folders.
pub fn event(session: SessionId, from: &Path, to: &Path, by_user: bool) -> SessionEvent {
    let who = match by_user {
        true => "The user moved this chat to another folder",
        false => "This chat was opened in another folder than before",
    };
    let on = branch(to).map_or_else(String::new, |branch| format!(" (branch {branch})"));
    let mut note = format!(
        "[{who}. You work in {to}{on} now; before this you worked in {from}. Commands and \
         relative paths start from the new folder, and a path from earlier in this conversation \
         means the old one. What you read, changed or tested so far was there: a file here can \
         differ or be missing, so read it here before you rely on it or edit it, and look whether \
         your plan still fits. Leave the old folder alone unless the user asks for something \
         there.",
        to = to.display(),
        from = from.display(),
    );
    note.push_str(match same_project(from, to) {
        true => " Both are checkouts of the same repository.",
        false => {
            " It is another project: the instructions, skills, agents and tool servers in force \
             are those of the new folder."
        }
    });
    let running = crate::jobs::running(session);
    if !running.is_empty() {
        let name = |job: &teumi_types::BackgroundJob| {
            let command: String = job.command.chars().take(JOB_CHARS).collect();
            format!("{} `{command}`", job.id)
        };
        let named: Vec<String> = running.iter().take(NAMED_JOBS).map(name).collect();
        note.push_str(&format!(
            " Still running in the background, in the old folder: {}{}.",
            named.join(", "),
            match running.len() - named.len() {
                0 => String::new(),
                more => format!(" and {more} more"),
            }
        ));
    }
    note.push(']');
    SessionEvent::Moved {
        from: from.display().to_string(),
        to: to.display().to_string(),
        text: String::new(),
        note,
    }
}

/// What stands in a summary's place beside it, when the chat moved in the part
/// that was summed up.
pub(crate) fn after_summary(older: &[SessionEvent]) -> String {
    let moved = older.iter().rev().find_map(|event| match event {
        SessionEvent::Moved { from, to, .. } => Some((from, to)),
        _ => None,
    });
    moved.map_or_else(String::new, |(from, to)| {
        format!(
            "\n\n[This chat moved: it works in {to}. Paths from before the move are of {from}.]"
        )
    })
}

/// Which events of a whole log were written in `working_dir`; `None` when all
/// were, because the chat never moved.
pub(crate) fn written_here(events: &[SessionEvent], working_dir: &Path) -> Option<Vec<bool>> {
    let folders = folder::of_events(events)?;
    let mut known: Vec<(&str, bool)> = Vec::new();
    let here = |folder| match known.iter().find(|(name, _)| *name == folder) {
        Some((_, here)) => *here,
        None => {
            let here = same_folder(Path::new(folder), working_dir);
            known.push((folder, here));
            here
        }
    };
    Some(folders.into_iter().map(here).collect())
}

/// The log without the file changes made in another folder than `working_dir`:
/// their paths would name files here.
pub fn changes_here<'a>(
    events: &'a [SessionEvent],
    working_dir: &Path,
) -> std::borrow::Cow<'a, [SessionEvent]> {
    let Some(here) = written_here(events, working_dir) else {
        return events.into();
    };
    let keep = |(event, here): &(&SessionEvent, &bool)| {
        **here || !matches!(event, SessionEvent::Checkpoint { .. })
    };
    let kept = events.iter().zip(&here).filter(keep);
    kept.map(|(event, _)| event.clone()).collect()
}

impl Engine {
    /// Tells the conversation where it is when it thinks of another folder:
    /// it was opened elsewhere, its folder is gone, or the user rewound it to
    /// before a move. `events` is the whole log. Returns what was added to it.
    pub async fn tell_folder(
        &self,
        session: SessionId,
        events: &[SessionEvent],
    ) -> Result<Option<SessionEvent>> {
        if self.config.subagent_depth > 0 {
            return Ok(None);
        }
        let saved = || self.store.saved_folder(session).map(|folder| folder.path);
        let Some(told) = folder::told(events).map(String::from).or_else(saved) else {
            return Ok(None);
        };
        let (from, to) = (PathBuf::from(told), self.config.working_dir.clone());
        if from == to {
            return Ok(None);
        }
        let look = fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
            (!same_folder(&from, &to)).then(|| event(session, &from, &to, false))
        });
        let Ok(Some(event)) = look.await else {
            return Ok(None);
        };
        self.store.append(session, &event).await?;
        Ok(Some(event))
    }

    /// Keeps with the session where it works now. A failure costs only that.
    pub(crate) fn keep_folder(&self, session: SessionId) {
        if self.config.subagent_depth > 0 {
            return;
        }
        let path = self.config.working_dir.display().to_string();
        let saved = self.store.saved_folder(session);
        if saved.is_some_and(|saved| saved.path == path) {
            return;
        }
        // Somewhere else than where the user moved it to: it follows whoever
        // opens it again.
        let folder = folder::SessionFolder { path, moved: false };
        if let Err(error) = self.store.save_folder(session, folder) {
            tracing::warn!(session = %session, %error, "the folder is not kept with the session");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{EngineConfig, SessionStore};
    use std::sync::Arc;

    fn checkpoint(path: &str) -> SessionEvent {
        SessionEvent::Checkpoint {
            path: path.into(),
            prior_content_b64: None,
            event_index: 0,
            uncaptured: false,
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[test]
    fn the_note_says_where_and_whether_it_is_the_same_repository() {
        let (repo, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "a"]);
        let tree = other.path().join("tree");
        let to = tree.display().to_string();
        git(repo.path(), &["worktree", "add", "-q", "-b", "fix", &to]);

        let id = uuid::Uuid::new_v4();
        let said = |from: &Path, to: &Path| match event(id, from, to, true) {
            SessionEvent::Moved { note, .. } => note,
            _ => unreachable!(),
        };
        let note = said(repo.path(), &tree);
        assert!(note.contains("(branch fix)"), "{note}");
        assert!(note.contains("same repository"), "{note}");
        assert!(same_project(repo.path(), &tree));

        let note = said(&tree, other.path());
        assert!(note.contains("another project"), "{note}");
        assert!(!same_project(&tree, other.path()));
    }

    #[test]
    fn changes_made_elsewhere_are_left_out() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let log = vec![
            checkpoint("one"),
            event(uuid::Uuid::new_v4(), a.path(), b.path(), true),
            checkpoint("two"),
        ];
        let paths = |dir: &Path| -> Vec<String> {
            let kept = changes_here(&log, dir).into_owned();
            let path = |event| match event {
                SessionEvent::Checkpoint { path, .. } => Some(path),
                _ => None,
            };
            kept.into_iter().filter_map(path).collect()
        };
        assert_eq!(paths(b.path()), ["two"]);
        assert_eq!(paths(a.path()), ["one"]);
        assert_eq!(changes_here(&log[..1], b.path()).len(), 1);
    }

    #[test]
    fn a_summary_says_which_folder_its_paths_are_of() {
        let (a, b) = (Path::new("/one"), Path::new("/two"));
        let moved = event(uuid::Uuid::new_v4(), a, b, true);
        let said = after_summary(&[checkpoint("x"), moved, checkpoint("y")]);
        assert!(said.contains("works in /two"), "{said}");
        assert!(said.contains("are of /one"), "{said}");
        assert_eq!(after_summary(&[checkpoint("x")]), "");
    }

    /// Opened in another folder, the model hears of it once, and a run that
    /// stays where it was adds nothing.
    #[tokio::test]
    async fn a_chat_opened_elsewhere_is_told_once() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Arc::new(InMemoryStore::default());
        let replies = ["one", "two", "three"];
        let provider = replies
            .iter()
            .fold(MockProvider::new(), |p, text| p.then_text(*text));
        let provider = Arc::new(provider);
        let engine = |dir: &Path| {
            let config = EngineConfig {
                working_dir: dir.to_path_buf(),
                ..EngineConfig::default()
            };
            let mock: Arc<dyn crate::ModelProvider> = provider.clone();
            Engine {
                selector: Arc::new(StaticSelector::new("mock-model", "mock")),
                providers: [("mock".to_string(), mock)].into(),
                tools: Arc::new(crate::ToolRegistry::new()),
                store: store.clone(),
                config,
            }
        };
        let id = engine(a.path()).run_task("first").await.unwrap().session_id;
        assert_eq!(
            store.saved_folder(id).unwrap().path,
            a.path().display().to_string()
        );
        engine(b.path())
            .run_task_resuming(id, "second")
            .await
            .unwrap();
        engine(b.path())
            .run_task_resuming(id, "third")
            .await
            .unwrap();
        let log = store.load(id).await.unwrap();
        let moves = log
            .iter()
            .filter(|e| matches!(e, SessionEvent::Moved { .. }))
            .count();
        assert_eq!(moves, 1);
        let asked = provider.requests();
        let heard = |n: usize| {
            let told = |m: &&crate::Message| m.content.contains("opened in another folder");
            asked[n].messages.iter().filter(told).count()
        };
        assert_eq!((heard(0), heard(1), heard(2)), (0, 1, 1));
    }
}
