//! `/move`: a chat goes on in another folder (what the conversation is told of
//! it is [`teumi_core::moving`]'s).
//!
//! Within one project, which is a git repository with all its work trees,
//! everything goes along. Another project gets nothing that was allowed for
//! the old one: the chat starts there as a new one would, with that folder's
//! agents and the tool servers the user trusted for it.

use crate::hub::SessionHandle;
use crate::ServerState;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use teumi_core::folder::SessionFolder;
use teumi_core::moving::{same_folder, same_project};
use teumi_core::{fsguard, Engine, SessionEvent, SessionId};
use teumi_protocol::{CommandWire, Payload};

/// Work trees that a bare `/move` names.
const NAMED_TREES: usize = 8;

/// Gives the template engine the agents and tool servers of another project's
/// folder (set by `teumi serve`).
#[derive(Clone)]
pub struct FolderOpener(pub Arc<OpenFolder>);

pub type OpenFolder = dyn Fn(&Engine, &Path) -> anyhow::Result<Engine> + Send + Sync;

impl std::fmt::Debug for FolderOpener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FolderOpener")
    }
}

/// A folder made ready for a session.
pub struct Opened {
    pub dir: PathBuf,
    /// It is of another project than the server's folder.
    pub elsewhere: bool,
    /// Its commands and skills, when it is not the server's folder.
    pub commands: Option<Vec<CommandWire>>,
    /// The template engine with what belongs to the folder's project.
    pub engine: Engine,
}

/// What did not go along to another project, for the user to read.
#[derive(Default)]
pub struct Left {
    pub allowed: bool,
    pub secrets: Vec<String>,
    pub persona: Option<String>,
}

/// Reads `dir` and starts its project's tool servers in the background, unless
/// the session `stays` in the project it has them of.
fn open(state: &ServerState, dir: PathBuf, stays: Option<Engine>) -> Result<Opened, String> {
    let template = state.hub.template().ok_or("the server is still starting")?;
    let home_again = same_folder(&dir, &state.working_dir);
    let elsewhere = !home_again && !same_project(&dir, &state.working_dir);
    let engine = match (stays, elsewhere) {
        (Some(engine), _) => engine,
        (None, true) => state
            .hub
            .open_folder(&template, &dir)
            .map_err(|e| format!("{} was not opened: {e:#}", dir.display()))?,
        (None, false) => template,
    };
    let commands =
        (!home_again).then(|| crate::workspace::command_rows(&dir, &engine.config.skills));
    Ok(Opened {
        // As the server spells it.
        dir: match home_again {
            true => state.working_dir.clone(),
            false => dir,
        },
        elsewhere,
        commands,
        engine,
    })
}

/// The folder session `id` was moved to, when it is there and not the one the
/// server would open it in anyway.
pub(crate) fn moved_to(state: &ServerState, id: SessionId) -> Option<Opened> {
    let saved = state.store.saved_folder(id).filter(|saved| saved.moved)?;
    let dir = PathBuf::from(saved.path);
    if !dir.is_dir() {
        tracing::warn!(session = %id, folder = %dir.display(), "the chat's folder is gone; it goes on in the server's");
        return None;
    }
    match open(state, dir, None) {
        Ok(opened) => Some(opened),
        Err(error) => {
            tracing::warn!(session = %id, %error, "the chat goes on in the server's folder");
            None
        }
    }
}

/// Where a session's task work trees are made: its own folder in another
/// project, the server's otherwise.
pub(crate) fn checkout_of(state: &ServerState, session: Option<SessionId>) -> PathBuf {
    let dir = crate::dispatch::session_dir(state, session);
    match same_project(&dir, &state.working_dir) {
        true => state.working_dir.clone(),
        false => dir,
    }
}

/// The checkout that the task of session `id` is merged in.
pub(crate) fn task_checkout(state: &ServerState, id: SessionId) -> PathBuf {
    let tree = state.tasks.get(&id).map(|record| record.worktree);
    let other = tree.filter(|tree| !same_project(tree, &state.working_dir));
    // `<checkout>/.teumi/worktrees/<task>`.
    let checkout = other.and_then(|tree| tree.ancestors().nth(3).map(PathBuf::from));
    checkout.unwrap_or_else(|| state.working_dir.clone())
}

/// The handle of a task's session, in its work tree.
pub(crate) fn task_session(
    state: &ServerState,
    id: SessionId,
    tree: PathBuf,
) -> Arc<SessionHandle> {
    if tree.is_dir() && !same_project(&tree, &state.working_dir) {
        match open(state, tree.clone(), None) {
            Ok(opened) => return state.hub.ensure_session_moved(id, opened),
            Err(error) => tracing::warn!(session = %id, %error, "no agents of its project"),
        }
    }
    state.hub.ensure_session_in(id, Some(id), Some(tree))
}

/// What the user typed after `/move`, as an existing folder.
fn target(typed: &str, from: &Path, before: Option<&str>) -> Result<PathBuf, String> {
    let quoted = |q: char| typed.strip_prefix(q).and_then(|t| t.strip_suffix(q));
    let typed = quoted('"').or_else(|| quoted('\'')).unwrap_or(typed);
    let home = || dirs::home_dir().ok_or("there is no home folder here".to_string());
    let path = match typed {
        "-" => PathBuf::from(before.ok_or("this chat was in no other folder before")?),
        "~" => home()?,
        _ => match typed.strip_prefix("~/") {
            Some(rest) => home()?.join(rest),
            None => from.join(typed),
        },
    };
    match std::fs::canonicalize(&path) {
        Ok(found) if found.is_dir() => Ok(found),
        Ok(_) => Err(format!("{} is a file, not a folder", path.display())),
        Err(_) => Err(format!("there is no folder {}", path.display())),
    }
}

/// Moves the session, or says where it is when `typed` is empty. Nothing has
/// changed after an error.
pub async fn move_session(
    state: &Arc<ServerState>,
    id: SessionId,
    typed: &str,
) -> Result<Payload, String> {
    let handle = crate::side::known(state, id).await?;
    let from = handle.working_dir();
    let log = state.store.load(id).await.map_err(|e| e.to_string())?;
    let before = teumi_core::folder::before(&log).map(String::from);
    let typed = typed.trim();
    let answer = |folder: &Path, text: String| Payload::SessionMoved {
        session_id: id,
        folder: folder.display().to_string(),
        text,
    };
    if typed.is_empty() {
        let text = whereabouts(&from, before.as_deref()).await;
        return Ok(answer(&from, text));
    }

    // No run may start (and none may be active) until this is done.
    let fence = handle.fence_for_rewind().map_err(|_| {
        "the agent is at work here; stop it or let it finish, then move".to_string()
    })?;
    handle.no_subtasks()?;
    handle.no_helpers()?;
    if let Some(text) = teumi_core::handoff::run_refusal(id, &log) {
        return Err(text);
    }
    let (at_work, asked, old) = (Arc::clone(state), typed.to_string(), from.clone());
    let wake = handle.wake_wire().is_some();
    let engine = handle.engine_cell().clone();
    // Opening starts tasks, and the folder may be on a slow drive.
    let runtime = tokio::runtime::Handle::current();
    let looked = fsguard::run_within(&from, fsguard::CHECK_LIMIT, move || {
        let _runtime = runtime.enter();
        let dir = target(&asked, &old, before.as_deref())?;
        if same_folder(&dir, &old) {
            return Err(format!("this chat works in {} already", old.display()));
        }
        let leaves = !same_project(&dir, &old);
        if leaves && wake {
            return Err(
                "a loop or a schedule runs here, and another project is not what it was set \
                 for: take it off first (/loop off or /schedule off), then move"
                    .to_string(),
            );
        }
        let opened = open(&at_work, dir, (!leaves).then_some(engine))?;
        let event = teumi_core::moving::event(id, &old, &opened.dir, true);
        Ok((opened, event, leaves))
    });
    let (opened, mut event, leaves) = looked.await.map_err(|stalled| stalled.to_string())??;
    let left = match leaves {
        true => handle.left_behind(&opened),
        false => Left::default(),
    };
    let mut said = told(&opened.dir, leaves, &left);
    if let SessionEvent::Moved { text, .. } = &mut event {
        text.clone_from(&said);
    }

    // The log first: whatever fails after it, the next run finds the
    // conversation and the folder at odds and says so.
    if !log.is_empty() {
        let kept = state.store.append(id, &event).await;
        kept.map_err(|e| format!("not moved: {e}"))?;
    }
    // Where it opens by itself: its task's work tree, or the server's folder.
    let own = state.tasks.get(&id).map(|record| record.worktree);
    let own = own.unwrap_or_else(|| state.working_dir.clone());
    let folder = SessionFolder {
        path: opened.dir.display().to_string(),
        moved: !same_folder(&opened.dir, &own),
    };
    let saved = state.store.save_folder(id, folder);
    handle.settle_in(&opened, leaves);
    if !leaves {
        teumi_core::first_read::moved(id, &opened.dir);
    }
    handle.refresh_context().await;
    // Who sees that it moved can go on.
    drop(fence);
    crate::rewind::show_again(state, &handle).await?;
    handle.refresh_workspace_detached();

    if let Err(error) = saved {
        said.push_str(&format!("; it opens in the old folder next time ({error})"));
    }
    Ok(answer(&opened.dir, said))
}

/// What the user reads of a move.
fn told(dir: &Path, leaves: bool, left: &Left) -> String {
    let mut text = teumi_view::moved_note(&dir.display().to_string());
    if let Some(branch) = teumi_core::moving::branch(dir) {
        text.push_str(&format!(", on branch {branch}"));
    }
    if !leaves {
        return text;
    }
    let mut stayed = Vec::new();
    if left.allowed {
        stayed.push("what you had allowed in this chat".to_string());
    }
    if !left.secrets.is_empty() {
        stayed.push(format!("its secrets ({})", left.secrets.join(", ")));
    }
    if let Some(persona) = &left.persona {
        stayed.push(format!("the agent {persona}"));
    }
    if !stayed.is_empty() {
        text.push_str(&format!(
            ". It is another project, so this stays behind: {}",
            stayed.join(", ")
        ));
    }
    text
}

/// Where the chat is and where it could go.
async fn whereabouts(dir: &Path, before: Option<&str>) -> String {
    let mut text = format!("this chat works in {}", dir.display());
    if let Some(branch) = teumi_core::moving::branch(dir) {
        text.push_str(&format!(" on branch {branch}"));
    }
    text.push_str(". /move <folder> moves it");
    if let Some(before) = before {
        text.push_str(&format!("; /move - goes back to {before}"));
    }
    let others: Vec<String> = teumi_core::worktree::list(dir)
        .await
        .into_iter()
        .filter(|tree| !dir.starts_with(tree) && !same_folder(tree, dir))
        .map(|tree| tree.display().to_string())
        .collect();
    if !others.is_empty() {
        let more = match others.len().saturating_sub(NAMED_TREES) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        let named = others[..others.len().min(NAMED_TREES)].join(", ");
        text.push_str(&format!(
            ". Other checkouts of this repository: {named}{more}"
        ));
    }
    text
}

impl SessionHandle {
    /// What a move to `opened`, another project, would take from the session.
    fn left_behind(&self, opened: &Opened) -> Left {
        let config = self.engine_cell().config.clone();
        let (mode, _) = config.mode_and_phase();
        let (own, first) = (&config.approvals, &opened.engine.config.approvals);
        let allows = |rule: &teumi_core::permissions::Rule| {
            rule.effect == teumi_core::permissions::RuleEffect::Allow
        };
        let off = teumi_core::SandboxPolicy::Off;
        Left {
            allowed: self.has_allowed()
                || first.mode.stricter(mode) != mode
                || own.allow.iter().any(|tool| !first.allow.contains(tool))
                || first.deny.iter().any(|tool| !own.deny.contains(tool))
                || (own.rules.rules().iter())
                    .any(|rule| allows(rule) && !first.rules.rules().contains(rule))
                || (config.sandbox == off && opened.engine.config.sandbox != off),
            secrets: self.secrets().names(),
            persona: self.persona_name(),
        }
    }

    /// Works in `opened` from now on. With `leaves`, that is another project
    /// than before: what the user allowed in this chat stays behind.
    fn settle_in(&self, opened: &Opened, leaves: bool) {
        if leaves {
            self.drop_persona();
        }
        let mut engine = self.engine_cell();
        opened.furnish(&mut engine, leaves);
        if leaves {
            start_over(&mut engine.config, &opened.engine.config);
            self.forget_allowed();
            self.secrets().leave_behind();
        }
        drop(engine);
        self.set_place(opened);
    }
}

impl Opened {
    /// Puts a session's engine into the folder; `project`: also give it what
    /// belongs to the folder's project.
    pub(crate) fn furnish(&self, engine: &mut Engine, project: bool) {
        let config = &mut engine.config;
        config.working_dir = self.dir.clone();
        if !project {
            return;
        }
        engine.tools = Arc::clone(&self.engine.tools);
        config.personas = self.engine.config.personas.clone();
        if let Some(style) = config.style.take() {
            // The old project's own style is not there.
            let home = config.skills.home();
            config.style =
                teumi_core::output_styles::resolve_styles(&self.dir, home).remove(&style.name);
        }
    }
}

/// Takes back what was loosened since the session started as `start` says;
/// what was tightened stays.
fn start_over(config: &mut teumi_core::EngineConfig, start: &teumi_core::EngineConfig) {
    use teumi_core::permissions::{RuleEffect, RuleSet};
    let (mode, phase) = config.mode_and_phase();
    let (own, first) = (&mut config.approvals, &start.approvals);
    if first.mode.stricter(mode) != mode {
        own.mode = first.mode;
        own.mode_defaulted = first.mode_defaulted;
        config.live.set_mode(first.mode, phase);
    }
    own.allow.clone_from(&first.allow);
    for tool in &first.deny {
        if !own.deny.contains(tool) {
            own.deny.push(tool.clone());
        }
    }
    let mut rules = first.rules.rules().to_vec();
    for rule in own.rules.rules() {
        if rule.effect != RuleEffect::Allow && !rules.contains(rule) {
            rules.push(rule.clone());
        }
    }
    own.rules = RuleSet::new(rules);
    if config.sandbox == teumi_core::SandboxPolicy::Off {
        config.sandbox = start.sandbox;
    }
}
