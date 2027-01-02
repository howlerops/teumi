//! Going back in a session: its files, its conversation, or both.
//!
//! The session log stays append-only. [`rewind_to`] (the app's `/rewind`,
//! `teumi rewind --turn`) and [`rewind_last_checkpoint`] (plain `teumi
//! rewind`, which undoes the last tool call that changed files) record a
//! [`SessionEvent::Rewound`], so the log becomes a tree whose left branches
//! stay reachable (see [`teumi_types::branch`]).

use crate::engine::{prior_state, resolve_inside, PriorState};
use crate::{b64, fsguard, SessionEvent, SessionId, SessionStore};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A file a finished step changed, with what it held before
/// ([`crate::Engine::record_prior_files`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorFile {
    /// Absolute, or relative to the working dir.
    pub path: PathBuf,
    pub before: Before,
}

/// What a file held before a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Before {
    /// It did not exist.
    Absent,
    Content(Vec<u8>),
    /// It changed, and what it held is not known.
    Unknown,
}

/// A place the user can go back to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindPoint {
    /// What [`rewind_to`] takes.
    pub at: u64,
    /// The prompt: the conversation goes on from just before it. For a
    /// branch, the last prompt in it, else the one it came after.
    pub text: String,
    /// The user turn (1-based), as `/fork` counts them; 0 for a branch.
    pub turn: u32,
    /// How many prompts a branch the conversation left holds; `None` for a
    /// turn of the conversation.
    pub branch: Option<u32>,
    /// Files that differ now from how they stood then.
    pub files: u32,
}

/// For every place in the log (and its end), how many files stood otherwise
/// there than they do on disk now.
fn changed_since(events: &[SessionEvent], working_dir: &Path) -> Vec<u32> {
    let here = crate::moving::written_here(events, working_dir);
    let mut now: BTreeMap<&str, PriorState> = BTreeMap::new();
    // Files that differ, seen from the place reached so far.
    let mut differ: BTreeSet<&str> = BTreeSet::new();
    let mut out = vec![0u32; events.len() + 1];
    for (i, event) in events.iter().enumerate().rev() {
        if let SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured,
            ..
        } = event
        {
            // A change in a folder the chat left says nothing of this one.
            if here.as_ref().is_some_and(|here| !here[i]) {
                out[i] = u32::try_from(differ.len()).unwrap_or(u32::MAX);
                continue;
            }
            let now = now.entry(path).or_insert_with(|| {
                resolve_inside(working_dir, path)
                    .map_or(PriorState::Uncaptured, |target| prior_state(&target))
            });
            let same = !uncaptured
                && match (now, prior_content_b64) {
                    (PriorState::Absent, None) => true,
                    (PriorState::Captured(now), Some(then)) => now == then,
                    _ => false,
                };
            if same {
                differ.remove(path.as_str());
            } else {
                differ.insert(path);
            }
        }
        out[i] = u32::try_from(differ.len()).unwrap_or(u32::MAX);
    }
    out
}

/// Every place to go back to: the conversation's prompts, newest first, then
/// the branches earlier rewinds left, newest first.
/// Reads the files the log names, to say how many differ.
pub fn rewind_points(events: &[SessionEvent], working_dir: &Path) -> Vec<RewindPoint> {
    let changed = changed_since(events, working_dir);
    let live = teumi_types::branch::live_flags(events);
    let mut points = Vec::new();
    let mut turn = 0;
    for (i, event) in events.iter().enumerate() {
        let SessionEvent::Task { text, .. } = event else {
            continue;
        };
        if live.as_ref().is_some_and(|on| !on[i]) {
            continue;
        }
        turn += 1;
        if !is_typed(text) {
            continue;
        }
        points.push(RewindPoint {
            at: i as u64,
            text: teumi_types::typed_task(text).to_string(),
            turn,
            branch: None,
            files: changed[i],
        });
    }
    points.reverse();
    for left in teumi_types::branch::left_branches(events) {
        let prompts: Vec<&str> = left
            .events
            .iter()
            .filter_map(|&i| match &events[i] {
                SessionEvent::Task { text, .. } if is_typed(text) => {
                    Some(teumi_types::typed_task(text))
                }
                _ => None,
            })
            .collect();
        // `teumi rewind` leaves a change and no prompt.
        let first = left.events.first().copied().unwrap_or_default();
        let earlier = || {
            events[..first].iter().rev().find_map(|event| match event {
                SessionEvent::Task { text, .. } if is_typed(text) => {
                    Some(teumi_types::typed_task(text))
                }
                _ => None,
            })
        };
        let Some(last) = prompts.last().copied().or_else(earlier) else {
            continue;
        };
        points.push(RewindPoint {
            at: left.at,
            text: last.to_string(),
            turn: 0,
            branch: Some(u32::try_from(prompts.len()).unwrap_or(u32::MAX)),
            files: changed
                [usize::try_from(left.at).map_or(events.len(), |at| at.min(events.len()))],
        });
    }
    points
}

/// Whether a run's first message is the user's: a run Teumi started itself
/// (a background command ended, a retry) opens with a bracketed note.
fn is_typed(task: &str) -> bool {
    !(task.starts_with(teumi_types::JOB_NOTICE_PREFIX)
        || task.starts_with(teumi_types::RETRY_PREFIX))
}

/// What to put back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RewindScope {
    pub conversation: bool,
    pub files: bool,
}

/// What [`rewind_to`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rewind {
    /// The prompt the conversation is back before (it is the user's to send
    /// again or change); `None` for files only, or for a branch.
    pub prompt: Option<String>,
    /// Files put back.
    pub files: Vec<String>,
    /// Files that changed since then and stay as they are, with the reason.
    pub kept: Vec<String>,
}

/// One file to put back.
struct Restore {
    path: String,
    target: PathBuf,
    /// `None` deletes the file.
    content: Option<Vec<u8>>,
    /// What it holds now, base64; `None` when it does not exist.
    now: Option<String>,
}

/// Go back to just before event `at` of the log (an `at` of
/// [`rewind_points`]): the conversation, the files, or both.
///
/// Files go back to what the first checkpoint from `at` on recorded, and
/// what they hold now is recorded first, so this can be undone the same way.
/// A file whose earlier or present content was not kept is left alone and
/// named. When a file cannot be written, the ones before it are put back as
/// they were and nothing is rewound.
///
/// The caller makes sure that no run is writing to the session.
pub async fn rewind_to(
    store: &dyn SessionStore,
    session_id: SessionId,
    working_dir: &Path,
    at: u64,
    scope: RewindScope,
) -> crate::Result<Rewind> {
    let events = store.load(session_id).await?;
    go_back(store, session_id, working_dir, &events, at, scope, None).await
}

/// [`rewind_to`] in the session's log `events`; with `only`, no other file
/// than those is put back.
async fn go_back(
    store: &dyn SessionStore,
    session_id: SessionId,
    working_dir: &Path,
    events: &[SessionEvent],
    at: u64,
    scope: RewindScope,
    only: Option<BTreeSet<String>>,
) -> crate::Result<Rewind> {
    let refuse = |text: String| crate::Error::Session(text);
    let index = usize::try_from(at)
        .ok()
        .filter(|at| *at < events.len())
        .ok_or_else(|| refuse("that place is not in this session; open the list again".into()))?;
    if !scope.conversation && !scope.files {
        return Err(refuse("choose the conversation, the files, or both".into()));
    }
    if let Some(text) = crate::handoff::run_refusal(session_id, events) {
        return Err(refuse(text));
    }

    // The files may be on a drive that does not answer: that must cost
    // neither the caller's thread nor the session.
    let stalled = |e: fsguard::Stalled| refuse(format!("nothing was rewound: {e}"));
    let wanted = |event: &&SessionEvent| match (event, &only) {
        (SessionEvent::Checkpoint { path, .. }, Some(only)) => only.contains(path),
        _ => true,
    };
    let log = events.to_vec();
    let dir = working_dir.to_path_buf();
    let (since, elsewhere) = fsguard::run_within(working_dir, fsguard::READ_LIMIT, move || {
        changed_elsewhere(log, index, &dir)
    })
    .await
    .map_err(stalled)?;
    let since: Vec<SessionEvent> = since.iter().filter(wanted).cloned().collect();
    let dir = working_dir.to_path_buf();
    let (restores, mut kept) = fsguard::run_within(working_dir, fsguard::READ_LIMIT, move || {
        plan_restores(&since, &dir)
    })
    .await
    .map_err(stalled)??;
    kept.extend(elsewhere);
    let changed: Vec<String> = restores.iter().map(|r| r.path.clone()).collect();
    let mut out = Rewind {
        prompt: match &events[index] {
            SessionEvent::Task { text, .. } if scope.conversation => {
                Some(teumi_types::typed_task(text).to_string())
            }
            _ => None,
        },
        files: Vec::new(),
        kept,
    };
    if scope.files {
        if restores.is_empty() && !scope.conversation {
            return Err(refuse(match out.kept.as_slice() {
                [] => "no file has changed since then".into(),
                kept => format!("nothing could be put back: {}", kept.join("; ")),
            }));
        }
        let event_index = store.event_count(session_id).await? + restores.len() as u64;
        let backups: Vec<SessionEvent> = restores
            .iter()
            .map(|r| SessionEvent::Checkpoint {
                path: r.path.clone(),
                prior_content_b64: r.now.clone(),
                event_index,
                uncaptured: false,
            })
            .collect();
        if !backups.is_empty() {
            store.append_batch(session_id, &backups).await?;
        }
        fsguard::run_within(working_dir, fsguard::WRITE_LIMIT, move || {
            write_all(&restores)
        })
        .await
        .map_err(|e| refuse(format!("the files may be only partly put back: {e}")))??;
        out.files = changed.clone();
    }
    let note = model_note(&events[index], scope, &changed, &out.kept);
    store
        .append(
            session_id,
            &SessionEvent::Rewound {
                at: scope.conversation.then_some(at),
                files: out.files.clone(),
                note,
            },
        )
        .await?;
    Ok(out)
}

/// The log from `index` on without the changes made in a folder the chat has
/// left since, and a line for each file of those: nothing is written there.
fn changed_elsewhere(
    mut log: Vec<SessionEvent>,
    index: usize,
    working_dir: &Path,
) -> (Vec<SessionEvent>, Vec<String>) {
    let mut files = BTreeSet::new();
    if let (Some(here), Some(folders)) = (
        crate::moving::written_here(&log, working_dir),
        crate::folder::of_events(&log),
    ) {
        let mut at = 0..;
        for (i, event) in log.iter().enumerate().skip(index) {
            if let (false, SessionEvent::Checkpoint { path, .. }) = (here[i], event) {
                files.insert(format!("{path} (in {}, which this chat left)", folders[i]));
            }
        }
        log.retain(|event| {
            let i = at.next().unwrap_or_default();
            i < index || here[i] || !matches!(event, SessionEvent::Checkpoint { .. })
        });
    }
    (log.split_off(index), files.into_iter().collect())
}

/// The files that differ from how they stood before `since`, and those that
/// changed but cannot go back.
fn plan_restores(
    since: &[SessionEvent],
    working_dir: &Path,
) -> crate::Result<(Vec<Restore>, Vec<String>)> {
    // The first checkpoint of a file says what it held then. One file can be
    // recorded under two spellings, so files are told apart by location.
    let mut first: BTreeMap<PathBuf, (&str, Option<&str>, bool)> = BTreeMap::new();
    let mut kept = Vec::new();
    for event in since {
        let SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured,
            ..
        } = event
        else {
            continue;
        };
        let Some(target) = resolve_inside(working_dir, path) else {
            let line = format!("{path} (outside the project folder)");
            if !kept.contains(&line) {
                kept.push(line);
            }
            continue;
        };
        first.entry(target).or_insert((
            path.as_str(),
            prior_content_b64.as_deref(),
            *uncaptured && prior_content_b64.is_none(),
        ));
    }
    let mut restores = Vec::new();
    for (target, (path, before, unknown)) in first {
        if unknown {
            kept.push(format!("{path} (its earlier content was not kept)"));
            continue;
        }
        let now = match prior_state(&target) {
            PriorState::Absent => None,
            PriorState::Captured(now) => Some(now),
            PriorState::Uncaptured => {
                kept.push(format!("{path} (what it holds now cannot be kept)"));
                continue;
            }
        };
        if now.as_deref() == before {
            continue;
        }
        let content = match before {
            None => None,
            Some(encoded) => Some(b64::decode(encoded).map_err(|e| {
                crate::Error::Session(format!("checkpoint content undecodable: {e}"))
            })?),
        };
        restores.push(Restore {
            path: path.to_string(),
            target,
            content,
            now,
        });
    }
    Ok((restores, kept))
}

/// The files the last prompt's run changed, as text: path, what it held
/// before, and what it holds now (`None`: it is gone).
pub(crate) fn changed_since_last_prompt(
    events: &[SessionEvent],
    working_dir: &Path,
) -> Vec<(String, String, Option<String>)> {
    let prompt = |event: &SessionEvent| matches!(event, SessionEvent::Task { .. });
    let start = events.iter().rposition(prompt).unwrap_or(0);
    let since = crate::moving::changes_here(&events[start..], working_dir);
    let Ok((changed, _)) = plan_restores(&since, working_dir) else {
        return Vec::new();
    };
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    changed
        .into_iter()
        .map(|file| {
            let now = file.now.and_then(|now| b64::decode(&now).ok()).map(text);
            (file.path, file.content.map(text).unwrap_or_default(), now)
        })
        .collect()
}

/// Write every file, or none: a failure puts back the ones already written.
fn write_all(restores: &[Restore]) -> crate::Result<()> {
    for (done, restore) in restores.iter().enumerate() {
        let Err(e) = put(&restore.target, restore.content.as_deref()) else {
            continue;
        };
        for earlier in &restores[..done] {
            let now = earlier.now.as_deref().and_then(|now| b64::decode(now).ok());
            if let Err(e) = put(&earlier.target, now.as_deref()) {
                tracing::warn!(path = %earlier.path, error = %e, "cannot undo a failed rewind");
            }
        }
        return Err(crate::Error::Session(format!(
            "cannot put {} back: {e}; nothing was rewound",
            restore.path
        )));
    }
    Ok(())
}

/// Give the file this content; `None` deletes it.
fn put(target: &Path, content: Option<&[u8]>) -> std::io::Result<()> {
    match content {
        Some(bytes) => {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, bytes)
        }
        None => match std::fs::remove_file(target) {
            // Gone already is what was asked for.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// What the model has to know: where the files and the conversation it sees
/// no longer match.
fn model_note(
    event: &SessionEvent,
    scope: RewindScope,
    changed: &[String],
    kept: &[String],
) -> String {
    const NAMED: usize = 30;
    let list = |files: &[String]| {
        let mut names = files[..files.len().min(NAMED)].join(", ");
        if files.len() > NAMED {
            names.push_str(&format!(" and {} more", files.len() - NAMED));
        }
        names
    };
    match (scope.conversation, scope.files) {
        (true, false) if changed.len() + kept.len() > 0 => {
            let mut all = changed.to_vec();
            all.extend_from_slice(kept);
            format!(
                "[The user rewound the conversation to this point but kept the files. These \
                 files hold later changes you no longer see: {}. Read them before you rely on \
                 or edit them.]",
                list(&all)
            )
        }
        (false, _) => {
            let place = match event {
                SessionEvent::Task { text, .. } => {
                    let line = teumi_types::typed_task(text).lines().next().unwrap_or("");
                    let short: String = line.chars().take(80).collect();
                    format!("before the message \"{short}\"")
                }
                _ => "at an earlier point".to_string(),
            };
            let mut note = format!(
                "[The user put these files back to how they were {place}: {}. Read them again \
                 before you rely on or edit them.",
                list(changed)
            );
            if !kept.is_empty() {
                note.push_str(&format!(" Not put back: {}.", list(kept)));
            }
            note.push(']');
            note
        }
        (true, true) if !kept.is_empty() => format!(
            "[The user rewound to this point, with the files. These could not be put back and \
             hold later changes: {}.]",
            list(kept)
        ),
        _ => String::new(),
    }
}

/// What [`rewind_last_checkpoint`] changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindOutcome {
    /// Files put back (as recorded in the checkpoints), deleted ones
    /// included.
    pub restored: Vec<String>,
    /// The ones among them that were deleted: the undone call made them.
    pub deleted: Vec<String>,
    /// Files that stay as they are, with the reason.
    pub kept: Vec<String>,
    /// How many events of the conversation were left.
    pub abandoned_events: usize,
}

/// Undo the last tool call that changed files, or the last ones when several
/// ran side by side: put back every file they changed (delete the ones they
/// made), and go on from before them. Done again, it undoes the change before
/// that one. What the files hold now is kept, as [`rewind_to`] does.
///
/// `left` are the parts of the log that earlier releases took back; they
/// noted them beside the log.
pub async fn rewind_last_checkpoint(
    store: &dyn SessionStore,
    session_id: SessionId,
    working_dir: &Path,
    left: &[(u64, u64)],
) -> crate::Result<RewindOutcome> {
    let events = store.load(session_id).await?;
    let live = teumi_types::branch::live_flags(&events);
    let on: Vec<usize> = (0..events.len())
        .filter(|&i| live.as_ref().is_none_or(|live| live[i]))
        .filter(|&i| {
            !left
                .iter()
                .any(|&(from, to)| (from..to).contains(&(i as u64)))
        })
        .collect();
    let is_change = |i: usize| matches!(events[i], SessionEvent::Checkpoint { .. });
    let Some(last) = on.iter().rposition(|&i| is_change(i)) else {
        return Err(crate::Error::Session(format!(
            "session {session_id} has no checkpoints — nothing to rewind; \
             checkpoints are captured when a tool changes files"
        )));
    };
    // Calls side by side record their files before any of them has a result.
    let beside = on[..=last].iter().rev().take_while(|&&i| {
        matches!(
            events[i],
            SessionEvent::Checkpoint { .. }
                | SessionEvent::ToolStarted { .. }
                | SessionEvent::CommandStarted { .. }
        )
    });
    let group: Vec<usize> = beside.copied().filter(|&i| is_change(i)).collect();
    let mut files = BTreeMap::new();
    for &i in &group {
        let SessionEvent::Checkpoint {
            path,
            prior_content_b64,
            uncaptured,
            ..
        } = &events[i]
        else {
            continue;
        };
        // D8: an uncaptured original is neither restorable nor known to be new.
        // Refuse before touching the disk so nothing is lost.
        if *uncaptured && prior_content_b64.is_none() {
            return Err(crate::Error::Session(format!(
                "cannot rewind {path}: the original was not captured (too large or \
                 unreadable); restore it from git"
            )));
        }
        // The oldest says what the file held before all of them.
        files.insert(path.clone(), prior_content_b64.is_none());
    }
    let first = group.last().copied().unwrap_or(on[last]);
    let here = crate::moving::written_here(&events, working_dir);
    if here.is_some_and(|here| !here[first]) {
        let folder = crate::folder::of_events(&events).map_or("", |folders| folders[first]);
        return Err(crate::Error::Session(format!(
            "the last change was made in {folder}, which this chat left; move it there first"
        )));
    }
    let at = call_of(&events, &on, first).unwrap_or(first);
    let there = |path: &str| resolve_inside(working_dir, path).is_some_and(|file| file.exists());
    let deleted: Vec<String> = files
        .iter()
        .filter(|(path, made)| **made && there(path))
        .map(|(path, _)| path.clone())
        .collect();
    let scope = RewindScope {
        conversation: true,
        files: true,
    };
    let only = files.into_keys().collect();
    let done = go_back(
        store,
        session_id,
        working_dir,
        &events,
        at as u64,
        scope,
        Some(only),
    )
    .await?;
    Ok(RewindOutcome {
        deleted: deleted
            .into_iter()
            .filter(|path| done.files.contains(path))
            .collect(),
        restored: done.files,
        kept: done.kept,
        abandoned_events: on.iter().filter(|&&i| i >= at).count(),
    })
}

/// The answer that asked for the change at `change`, when nothing it changed
/// before has to stay known: the conversation goes on from before it, and not
/// from the middle of its calls. `on` are the events of the conversation.
fn call_of(events: &[SessionEvent], on: &[usize], change: usize) -> Option<usize> {
    let mut answered = BTreeSet::new();
    for &i in on.iter().rev().skip_while(|&&i| i >= change) {
        match &events[i] {
            SessionEvent::ToolResult { call_id, .. } => {
                answered.insert(call_id);
            }
            SessionEvent::Message { message, .. } => {
                let open = |call: &crate::ToolCall| !answered.contains(&call.id);
                return message.tool_calls.iter().any(open).then_some(i);
            }
            SessionEvent::Checkpoint { .. } | SessionEvent::Task { .. } => return None,
            _ => {}
        }
    }
    None
}

/// Where a fork at user turn `turn` cuts a session log (Program V4). A user
/// turn is one `Task` event, the row the transcript shows as the task echo.
/// `turn` is 1-based; `None` is the tip (every event). Returns the cut (the
/// number of leading events the fork copies) and the number of user turns
/// those events hold. Cutting at turn `n` keeps everything up to the start
/// of turn `n + 1`, so the turn's answer and its tool activity come along.
/// Pure: the caller decides where the copy goes.
pub fn fork_cut(events: &[SessionEvent], turn: Option<u32>) -> crate::Result<(usize, u32)> {
    let starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, SessionEvent::Task { .. }))
        .map(|(i, _)| i)
        .collect();
    let total = starts.len() as u32;
    let Some(n) = turn else {
        return Ok((events.len(), total));
    };
    if n == 0 {
        return Err(crate::Error::Session(
            "turns are numbered from 1; /fork 0 is not a turn".into(),
        ));
    }
    if n > total {
        return Err(crate::Error::Session(if total == 0 {
            "the session has no user turns to fork at".into()
        } else {
            format!("turn {n} is out of range; the session has {total} user turns (1 to {total})")
        }));
    }
    // Turn n+1 starts at starts[n]; for the last turn the cut is the tip.
    let cut = starts.get(n as usize).copied().unwrap_or(events.len());
    Ok((cut, n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::InMemoryStore;
    use crate::ToolOutcome;

    fn checkpoint(path: &str, prior: Option<&[u8]>, event_index: u64) -> SessionEvent {
        SessionEvent::Checkpoint {
            path: path.to_string(),
            prior_content_b64: prior.map(b64::encode),
            event_index,
            uncaptured: false,
        }
    }

    fn uncaptured_checkpoint(path: &str, event_index: u64) -> SessionEvent {
        SessionEvent::Checkpoint {
            path: path.to_string(),
            prior_content_b64: None,
            event_index,
            uncaptured: true,
        }
    }

    /// D8: an uncaptured original (too large or unreadable) must never be
    /// deleted or overwritten by rewind. Rewind refuses and touches nothing.
    #[tokio::test]
    async fn uncaptured_checkpoint_refuses_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.bin");
        std::fs::write(&file, b"agent-mutated bytes").unwrap();

        let store = InMemoryStore::default();
        let meta = store.create_session("t").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        store
            .append(meta.id, &uncaptured_checkpoint("big.bin", 1))
            .await
            .unwrap();

        let err = rewind_last_checkpoint(&store, meta.id, dir.path(), &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not captured"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("big.bin"),
            "error must name the file: {err}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"agent-mutated bytes");
    }

    /// Old session logs predate the `uncaptured` field: they must still
    /// parse, and a `None` checkpoint without the field keeps its original
    /// meaning (the file was new, so rewind deletes it).
    #[test]
    fn old_format_checkpoint_parses_and_means_absent() {
        let raw =
            r#"{"type":"checkpoint","path":"new.txt","prior_content_b64":null,"event_index":7}"#;
        let event: SessionEvent = serde_json::from_str(raw).expect("old log line must parse");
        match event {
            SessionEvent::Checkpoint {
                path,
                prior_content_b64,
                event_index,
                uncaptured,
            } => {
                assert_eq!(path, "new.txt");
                assert_eq!(prior_content_b64, None);
                assert_eq!(event_index, 7);
                assert!(!uncaptured, "absent default must not read as uncaptured");
            }
            other => panic!("expected checkpoint, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn restores_prior_content_and_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cfg.txt");
        std::fs::write(&file, b"original").unwrap();

        let store = InMemoryStore::default();
        let meta = store.create_session("t").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        // event 1 = the ToolResult that mutated the file
        store
            .append(
                meta.id,
                &SessionEvent::ToolResult {
                    call_id: "c".into(),
                    outcome: ToolOutcome::ok("x"),
                },
            )
            .await
            .unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: crate::Message::user("more history after the fact"),
                },
            )
            .await
            .unwrap();

        // Rewind to before event 1: file must be restored to "original".
        // (Insert the checkpoint retroactively for the test by appending and
        // rewinding to it — the engine writes checkpoints before mutation.)
        store
            .append(meta.id, &checkpoint("cfg.txt", Some(b"original"), 1))
            .await
            .unwrap();
        std::fs::write(&file, b"mutated by the agent").unwrap();

        let outcome = rewind_last_checkpoint(&store, meta.id, dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(outcome.restored, ["cfg.txt"]);
        assert!(outcome.deleted.is_empty());
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
    }

    #[tokio::test]
    async fn deletes_files_that_were_new_and_counts_abandoned() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("created.txt");
        std::fs::write(&file, b"agent-made").unwrap();

        let store = InMemoryStore::default();
        let meta = store.create_session("t").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        // checkpoint at index 1 (before the tool result), tool result at 1,
        // then 3 more events after — all abandoned on rewind.
        store
            .append(meta.id, &checkpoint("created.txt", None, 1))
            .await
            .unwrap();
        for _ in 0..4 {
            store
                .append(
                    meta.id,
                    &SessionEvent::ToolResult {
                        call_id: "c".into(),
                        outcome: ToolOutcome::ok("x"),
                    },
                )
                .await
                .unwrap();
        }

        let outcome = rewind_last_checkpoint(&store, meta.id, dir.path(), &[])
            .await
            .unwrap();
        assert_eq!(outcome.deleted, ["created.txt"]);
        assert_eq!(outcome.abandoned_events, 5);
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn no_checkpoints_is_a_clear_error() {
        let store = InMemoryStore::default();
        let meta = store.create_session("t").await.unwrap();
        let err = rewind_last_checkpoint(&store, meta.id, Path::new("."), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no checkpoints"));
    }
}

#[cfg(test)]
mod rewind_to_tests {
    use super::*;
    use crate::testing::InMemoryStore;

    const BOTH: RewindScope = RewindScope {
        conversation: true,
        files: true,
    };
    const TALK: RewindScope = RewindScope {
        conversation: true,
        files: false,
    };
    const FILES: RewindScope = RewindScope {
        conversation: false,
        files: true,
    };

    struct Session {
        dir: tempfile::TempDir,
        store: InMemoryStore,
        id: SessionId,
    }

    impl Session {
        async fn new() -> Self {
            let store = InMemoryStore::default();
            let id = store.create_session("t").await.unwrap().id;
            Self {
                dir: tempfile::tempdir().unwrap(),
                store,
                id,
            }
        }

        async fn say(&self, text: &str) {
            let event = SessionEvent::Task {
                text: text.into(),
                attachments: Vec::new(),
            };
            self.store.append(self.id, &event).await.unwrap();
        }

        /// The agent writes `text` to `path`, checkpoint first.
        async fn write(&self, path: &str, text: &str) {
            let target = self.dir.path().join(path);
            let event = SessionEvent::Checkpoint {
                path: path.into(),
                prior_content_b64: std::fs::read(&target).ok().map(|b| b64::encode(&b)),
                event_index: self.store.event_count(self.id).await.unwrap() + 1,
                uncaptured: false,
            };
            self.store.append(self.id, &event).await.unwrap();
            std::fs::write(target, text).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            std::fs::read_to_string(self.dir.path().join(path)).ok()
        }

        async fn points(&self) -> Vec<RewindPoint> {
            rewind_points(&self.store.load(self.id).await.unwrap(), self.dir.path())
        }

        async fn at(&self, text: &str) -> u64 {
            self.points()
                .await
                .into_iter()
                .find(|p| p.text == text)
                .unwrap()
                .at
        }

        async fn rewind(&self, at: u64, scope: RewindScope) -> crate::Result<Rewind> {
            rewind_to(&self.store, self.id, self.dir.path(), at, scope).await
        }

        async fn talk(&self) -> Vec<String> {
            let events = self.store.load(self.id).await.unwrap();
            teumi_types::branch::live_events(&events)
                .iter()
                .filter_map(|e| match e {
                    SessionEvent::Task { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        async fn note(&self) -> String {
            match self.store.load(self.id).await.unwrap().last() {
                Some(SessionEvent::Rewound { note, .. }) => note.clone(),
                other => panic!("no rewind at the end: {other:?}"),
            }
        }
    }

    async fn two_edits() -> Session {
        let s = Session::new().await;
        std::fs::write(s.dir.path().join("a.txt"), "zero").unwrap();
        s.say("first").await;
        s.write("a.txt", "one").await;
        s.say("second").await;
        s.write("a.txt", "two").await;
        s.write("new.txt", "made").await;
        s.write("a.txt", "three").await;
        s
    }

    fn says(calls: &[&str]) -> SessionEvent {
        let call = |id: &&str| crate::ToolCall {
            id: id.to_string(),
            name: "edit".into(),
            arguments: serde_json::json!({}),
        };
        let mut message = crate::Message::assistant("on it");
        message.tool_calls = calls.iter().map(call).collect();
        SessionEvent::Message {
            parent_id: None,
            message,
        }
    }

    fn ends(call: &str) -> SessionEvent {
        SessionEvent::ToolResult {
            call_id: call.into(),
            outcome: crate::ToolOutcome::ok("done"),
        }
    }

    impl Session {
        async fn add(&self, event: SessionEvent) {
            self.store.append(self.id, &event).await.unwrap();
        }

        async fn undo(&self) -> crate::Result<RewindOutcome> {
            rewind_last_checkpoint(&self.store, self.id, self.dir.path(), &[]).await
        }

        async fn live(&self) -> Vec<SessionEvent> {
            let events = self.store.load(self.id).await.unwrap();
            teumi_types::branch::live_events(&events).into_owned()
        }
    }

    /// `teumi rewind`, again and again: one change at a time, the user's own
    /// later words in that file come back with the branch, and a file that
    /// the undone call did not touch stays as the user left it.
    #[tokio::test]
    async fn the_last_change_goes_back_and_a_hand_edit_is_kept() {
        let s = Session::new().await;
        std::fs::write(s.dir.path().join("a.txt"), "zero").unwrap();
        s.say("first").await;
        s.add(says(&["r1", "c1"])).await;
        s.add(ends("r1")).await;
        s.write("a.txt", "one").await;
        s.add(ends("c1")).await;
        s.add(says(&["c2", "c3"])).await;
        s.write("b.txt", "made").await;
        s.write("c.txt", "made").await;
        s.add(ends("c3")).await;
        s.add(ends("c2")).await;
        s.add(says(&[])).await;
        std::fs::write(s.dir.path().join("a.txt"), "one, and mine").unwrap();
        std::fs::write(s.dir.path().join("b.txt"), "made, and mine").unwrap();

        // Two calls side by side go back together, their answer with them.
        let done = s.undo().await.unwrap();
        assert_eq!(done.restored, ["b.txt", "c.txt"]);
        assert_eq!(done.deleted, done.restored);
        assert_eq!((s.read("b.txt"), s.read("c.txt")), (None, None));
        assert_eq!(s.read("a.txt").unwrap(), "one, and mine");
        let live = s.live().await;
        let last = live
            .iter()
            .rposition(|e| matches!(e, SessionEvent::ToolResult { .. }));
        assert_eq!(last, Some(4), "goes on after the first change: {live:?}");

        // What the user had written into the file comes back with the branch.
        let left = s.points().await.into_iter().find(|p| p.branch.is_some());
        let left = left.expect("the change that was taken back");
        assert_eq!((left.branch, left.text.as_str()), (Some(0), "first"));
        s.rewind(left.at, BOTH).await.unwrap();
        assert_eq!(s.read("b.txt").unwrap(), "made, and mine");

        // Again, and once more: the change before that one.
        s.undo().await.unwrap();
        let done = s.undo().await.unwrap();
        assert_eq!(done.restored, ["a.txt"]);
        assert_eq!(s.read("a.txt").unwrap(), "zero");
        assert_eq!(s.talk().await, ["first"]);
        let live = s.live().await;
        assert!(
            !live
                .iter()
                .any(|e| matches!(e, SessionEvent::ToolResult { .. })),
            "{live:?}"
        );
        let error = s.undo().await.unwrap_err().to_string();
        assert!(error.contains("no checkpoints"), "{error}");
    }

    /// An earlier release noted beside the log what it took back.
    #[tokio::test]
    async fn a_part_that_an_earlier_release_took_back_is_passed_over() {
        let s = two_edits().await;
        std::fs::write(s.dir.path().join("a.txt"), "one").unwrap();
        let end = s.store.event_count(s.id).await.unwrap();
        let from = s.at("second").await;
        let left = [(from, end)];
        let done = rewind_last_checkpoint(&s.store, s.id, s.dir.path(), &left).await;
        assert_eq!(done.unwrap().restored, ["a.txt"]);
        assert_eq!(s.read("a.txt").unwrap(), "zero");
        assert_eq!(s.read("new.txt").unwrap(), "made");
    }

    #[tokio::test]
    async fn both_go_back_and_the_branch_brings_both_forward_again() {
        let s = two_edits().await;
        let points = s.points().await;
        assert_eq!(
            points
                .iter()
                .map(|p| (p.text.as_str(), p.turn, p.files, p.branch))
                .collect::<Vec<_>>(),
            [("second", 2, 2, None), ("first", 1, 2, None)]
        );
        let done = s.rewind(points[0].at, BOTH).await.unwrap();
        assert_eq!(done.prompt.as_deref(), Some("second"));
        assert_eq!(done.files, ["a.txt", "new.txt"]);
        assert_eq!(s.read("a.txt").as_deref(), Some("one"));
        assert_eq!(s.read("new.txt"), None);
        assert_eq!(s.talk().await, ["first"]);
        assert_eq!(s.note().await, "", "files and conversation agree");

        s.say("other way").await;
        s.write("a.txt", "four").await;
        let points = s.points().await;
        assert_eq!(points.len(), 3);
        assert_eq!(points[2].text, "second");
        assert_eq!(points[2].branch, Some(1));
        assert_eq!(points[2].files, 2);
        // Back to the end of the branch that was left.
        let done = s.rewind(points[2].at, BOTH).await.unwrap();
        assert_eq!(done.prompt, None);
        assert_eq!(s.read("a.txt").as_deref(), Some("three"));
        assert_eq!(s.read("new.txt").as_deref(), Some("made"));
        assert_eq!(s.talk().await, ["first", "second"]);
        // The left turn stands where these files do: nothing differs.
        let points = s.points().await;
        assert_eq!(points[0].files, 2, "{points:?}");
        // And to the start of everything from there.
        s.rewind(s.at("first").await, BOTH).await.unwrap();
        assert_eq!(s.read("a.txt").as_deref(), Some("zero"));
        assert!(s.talk().await.is_empty());
    }

    #[tokio::test]
    async fn one_without_the_other_tells_the_model() {
        let s = two_edits().await;
        let at = s.at("second").await;
        let done = s.rewind(at, TALK).await.unwrap();
        assert!(done.files.is_empty());
        assert_eq!(s.read("a.txt").as_deref(), Some("three"));
        assert_eq!(s.talk().await, ["first"]);
        let note = s.note().await;
        assert!(note.contains("a.txt, new.txt"), "{note}");

        let s = two_edits().await;
        let at = s.at("second").await;
        let done = s.rewind(at, FILES).await.unwrap();
        assert_eq!(done.prompt, None);
        assert_eq!(s.read("a.txt").as_deref(), Some("one"));
        assert_eq!(s.talk().await, ["first", "second"]);
        let note = s.note().await;
        assert!(note.contains("before the message \"second\""), "{note}");
        // Nothing is left to put back.
        let err = s.rewind(at, FILES).await.unwrap_err().to_string();
        assert!(err.contains("no file has changed"), "{err}");
    }

    #[tokio::test]
    async fn a_file_whose_earlier_content_is_unknown_stays_and_is_named() {
        let s = two_edits().await;
        let event = SessionEvent::Checkpoint {
            path: "big.bin".into(),
            prior_content_b64: None,
            event_index: 9,
            uncaptured: true,
        };
        s.store.append(s.id, &event).await.unwrap();
        std::fs::write(s.dir.path().join("big.bin"), "kept").unwrap();
        let done = s.rewind(s.at("second").await, BOTH).await.unwrap();
        assert_eq!(done.kept, ["big.bin (its earlier content was not kept)"]);
        assert_eq!(s.read("big.bin").as_deref(), Some("kept"));
        assert_eq!(s.read("a.txt").as_deref(), Some("one"));
        assert!(s.note().await.contains("big.bin"));
    }

    #[test]
    fn a_file_that_cannot_be_written_puts_the_earlier_ones_back() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "now").unwrap();
        std::fs::create_dir(dir.path().join("b")).unwrap();
        let restore = |path: &str, now: Option<String>| Restore {
            path: path.into(),
            target: dir.path().join(path),
            content: Some(b"then".to_vec()),
            now,
        };
        let restores = [restore("a", Some(b64::encode(b"now"))), restore("b", None)];
        let err = write_all(&restores).unwrap_err().to_string();
        assert!(err.contains("cannot put b back"), "{err}");
        assert_eq!(std::fs::read(dir.path().join("a")).unwrap(), b"now");
    }

    #[tokio::test]
    async fn runs_teumi_started_are_no_places_but_count_as_turns() {
        let s = Session::new().await;
        s.say("[background command bg1 finished, exit code: 0]")
            .await;
        s.say("mine").await;
        let points = s.points().await;
        assert_eq!(points.len(), 1);
        assert_eq!((points[0].text.as_str(), points[0].turn), ("mine", 2));
        assert!(s.rewind(99, BOTH).await.is_err());
    }
}

#[cfg(test)]
mod fork_cut_tests {
    use super::*;
    use crate::Message;

    fn task(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    fn reply(text: &str) -> SessionEvent {
        SessionEvent::Message {
            parent_id: None,
            message: Message::user(text),
        }
    }

    /// Three user turns; each has an answer, and turn 2 has a checkpoint.
    fn three_turns() -> Vec<SessionEvent> {
        vec![
            task("one"),
            reply("answer one"),
            task("two"),
            reply("answer two"),
            SessionEvent::Checkpoint {
                path: "a.txt".into(),
                prior_content_b64: None,
                event_index: 4,
                uncaptured: false,
            },
            task("three"),
            reply("answer three"),
        ]
    }

    #[test]
    fn team_stage_notes_do_not_move_turns_or_the_cut() {
        // A Progress note after every event (a team run's stage notes) leaves
        // the turn count and the kept conversation unchanged.
        let plain = three_turns();
        let note = |n: usize| SessionEvent::Progress {
            text: format!("note {n}"),
        };
        let mut noted = Vec::new();
        for (n, event) in plain.iter().enumerate() {
            noted.push(event.clone());
            noted.push(note(n));
        }
        let kept_text = |events: &[SessionEvent], cut: usize| -> Vec<String> {
            events[..cut]
                .iter()
                .filter(|e| !matches!(e, SessionEvent::Progress { .. }))
                .map(|e| format!("{e:?}"))
                .collect()
        };
        for turn in [None, Some(1), Some(2), Some(3)] {
            let (cut, turns) = fork_cut(&plain, turn).unwrap();
            let (noted_cut, noted_turns) = fork_cut(&noted, turn).unwrap();
            assert_eq!(noted_turns, turns, "turn count for {turn:?}");
            assert_eq!(
                kept_text(&noted, noted_cut),
                kept_text(&plain, cut),
                "kept conversation for {turn:?}"
            );
        }
    }

    #[test]
    fn tip_keeps_everything_and_counts_all_turns() {
        let events = three_turns();
        assert_eq!(fork_cut(&events, None).unwrap(), (events.len(), 3));
    }

    #[test]
    fn fork_at_turn_keeps_that_turns_answer_and_stops_before_the_next_task() {
        let events = three_turns();
        // After turn 1: the first task and its answer, nothing from turn 2.
        assert_eq!(fork_cut(&events, Some(1)).unwrap(), (2, 1));
        // After turn 2: the checkpoint belongs to turn 2 and comes along.
        assert_eq!(fork_cut(&events, Some(2)).unwrap(), (5, 2));
        // After the last turn: the whole log.
        assert_eq!(fork_cut(&events, Some(3)).unwrap(), (events.len(), 3));
    }

    #[test]
    fn turn_zero_and_past_the_end_are_refused_with_plain_messages() {
        let events = three_turns();
        let zero = fork_cut(&events, Some(0)).unwrap_err().to_string();
        assert!(zero.contains("numbered from 1"), "{zero}");
        let past = fork_cut(&events, Some(4)).unwrap_err().to_string();
        assert!(past.contains("turn 4 is out of range"), "{past}");
        assert!(past.contains("3 user turns"), "{past}");
    }

    #[test]
    fn a_session_without_turns_has_no_turn_to_fork_at() {
        let events = vec![reply("orphan")];
        assert_eq!(fork_cut(&events, None).unwrap(), (1, 0));
        let err = fork_cut(&events, Some(1)).unwrap_err().to_string();
        assert!(err.contains("no user turns"), "{err}");
    }
}
