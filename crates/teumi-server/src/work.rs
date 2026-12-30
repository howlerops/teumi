//! What each step of a turn changed, and the session as a whole: read from the
//! checkpoints that the log keeps for a rewind, and the files as they are now.
//! Worked out when a client asks; the run knows nothing of it.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use crate::side::known;
use crate::ServerState;
use teumi_core::fsguard;
use teumi_core::turn_changes::{stories, FileStory, Held};
use teumi_core::{Role, SessionEvent, SessionId};
use teumi_protocol::Payload;
use teumi_types::ToolCall;
use teumi_view::filekinds::{
    changed_lines, list_change, sort_change, FileList, FileParts, Shared, StepFiles, Totals, Work,
    WorkFile, WorkLine,
};
use teumi_view::worksteps::Turns;
use teumi_view::ToolEvent;

/// The most files that a list names, and that the lists of all steps do.
const MAX_LISTED: usize = 2000;
const MAX_IN_STEPS: usize = 4000;
/// The most shared changes that are named.
const MAX_SWAPS: usize = 3;
/// The most lines of a file, and the most characters of a line.
const MAX_LINES: usize = 4000;
const MAX_LINE_CHARS: usize = 400;
/// How long git may take to say what else changed.
const GIT_LIMIT: Duration = Duration::from_secs(3);

/// A session's log as it counts now, what its files went through, and what git
/// says of its folder when `ask_git`.
async fn read(
    state: &Arc<ServerState>,
    id: SessionId,
    ask_git: bool,
) -> Result<(Vec<SessionEvent>, Vec<FileStory>, Vec<String>), String> {
    let handle = known(state, id).await?;
    let (dir, secrets) = (handle.working_dir(), handle.secrets().clone());
    let log = state.store.load(id).await.map_err(|e| e.to_string())?;
    let at = dir.clone();
    let files = fsguard::run_within(&dir, fsguard::CHECK_LIMIT, move || {
        let events = teumi_types::branch::live_events(&log).into_owned();
        let stories = stories(&events, &at, &secrets);
        (events, stories)
    });
    let git = async {
        match ask_git {
            true => tokio::time::timeout(GIT_LIMIT, teumi_core::changes::uncommitted(&dir)).await,
            false => Ok(Vec::new()),
        }
    };
    let (files, git) = tokio::join!(files, git);
    let (events, stories) = files.map_err(|stalled| stalled.to_string())?;
    Ok((events, stories, git.unwrap_or_default()))
}

/// Comparing hundreds of files takes a moment: not on the server's threads.
async fn beside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| error.to_string())
}

pub async fn work(
    state: &Arc<ServerState>,
    id: SessionId,
    turn: Option<String>,
) -> Result<Payload, String> {
    let (events, stories, changed) = read(state, id, true).await?;
    let asked = turn.clone();
    let work = beside(move || {
        let mut work = work_of(&events, &stories, asked.as_deref());
        let told = |path: &&String| {
            stories.iter().any(|story| match path.ends_with('/') {
                true => story.path.starts_with(path.as_str()),
                false => story.path == **path,
            })
        };
        let outside = changed.iter().filter(|path| !told(path)).count();
        work.outside = u32::try_from(outside).unwrap_or(u32::MAX);
        work
    });
    Ok(Payload::Work {
        session_id: id,
        turn,
        work: Box::new(work.await?),
    })
}

pub async fn work_file(
    state: &Arc<ServerState>,
    id: SessionId,
    path: String,
) -> Result<Payload, String> {
    let (_, stories, _) = read(state, id, false).await?;
    let name = path.clone();
    let (file, mut lines) = beside(move || file_of(&stories, &name))
        .await?
        .ok_or_else(|| format!("this session did not change {path}"))?;
    let more = lines.len().saturating_sub(MAX_LINES);
    lines.truncate(MAX_LINES);
    for line in &mut lines {
        if let Some((cut, _)) = line.text.char_indices().nth(MAX_LINE_CHARS) {
            line.text.truncate(cut);
            line.text.push('\u{2026}');
        }
    }
    Ok(Payload::WorkFile {
        session_id: id,
        file,
        lines,
        more: u32::try_from(more).unwrap_or(u32::MAX),
    })
}

/// A file's entry in the list of the whole session, and its changed lines.
fn file_of(stories: &[FileStory], path: &str) -> Option<(WorkFile, Vec<WorkLine>)> {
    let change = whole(stories);
    let (files, swaps) = list_change(&change);
    let file = files.into_iter().find(|file| file.path == path)?;
    if file.unknown {
        return Some((file, Vec::new()));
    }
    let ends = |path: &str| {
        let story = stories.iter().find(|story| story.path == path)?;
        Some((text(story.held.first()?), text(story.held.last()?)))
    };
    let (own, new) = ends(path)?;
    let old = match &file.from {
        Some(from) => ends(from)?.0,
        None => own,
    };
    let shared = Shared::new(&swaps);
    let lines = changed_lines(old.unwrap_or(""), new.unwrap_or(""), &shared);
    Some((file, lines))
}

fn text(held: &Held) -> Option<&str> {
    match held {
        Held::Text(text) => Some(text),
        Held::Absent | Held::Unknown => None,
    }
}

/// The part of each file's story between the checkpoints that `is_of` takes.
/// Checkpoints that follow each other are one part.
fn parts<'a>(stories: &'a [FileStory], is_of: impl Fn(usize) -> bool) -> Vec<FileParts<'a>> {
    let of_story = |story: &'a FileStory| {
        let mut file = FileParts {
            path: &story.path,
            ..FileParts::default()
        };
        let mut open: Option<usize> = None;
        for nth in 0..=story.at.len() {
            let taken = story.at.get(nth).is_some_and(|at| is_of(*at));
            match (taken, open) {
                (true, None) => open = Some(nth),
                (false, Some(from)) => {
                    let (old, new) = (&story.held[from], &story.held[nth]);
                    file.unknown |= *old == Held::Unknown || *new == Held::Unknown;
                    file.parts.push((text(old), text(new)));
                    open = None;
                }
                _ => {}
            }
        }
        (!file.parts.is_empty()).then_some(file)
    };
    stories.iter().filter_map(of_story).collect()
}

fn whole(stories: &[FileStory]) -> Vec<FileParts<'_>> {
    parts(stories, |_| true)
}

/// The turns of the log, each from its message to the next. A message that a
/// run took along is no start.
fn turns_of(events: &[SessionEvent]) -> Vec<Range<usize>> {
    let mut starts = vec![0];
    for (at, event) in events.iter().enumerate().skip(1) {
        let steered = matches!(events.get(at + 1), Some(SessionEvent::Steered {}));
        if matches!(event, SessionEvent::Task { .. }) && !steered {
            starts.push(at);
        }
    }
    let ends = starts.iter().skip(1).copied().chain([events.len()]);
    starts
        .iter()
        .copied()
        .zip(ends)
        .map(|(a, b)| a..b)
        .collect()
}

fn calls_of(event: &SessionEvent) -> &[ToolCall] {
    match event {
        SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
            &message.tool_calls
        }
        _ => &[],
    }
}

/// Which call each checkpoint of a turn was made for, by its place in the
/// log, and the calls that have no result yet.
fn owners(events: &[SessionEvent], turn: Range<usize>) -> (HashMap<usize, &str>, Vec<&ToolCall>) {
    let file_of = |call: &ToolCall| -> Option<String> {
        matches!(call.name.as_str(), "write" | "edit" | "edit_lines")
            .then(|| call.arguments.get("path")?.as_str().map(str::to_string))
            .flatten()
    };
    let mut owners = HashMap::new();
    let mut open: Vec<&ToolCall> = Vec::new();
    let mut begun: Option<&str> = None;
    for at in turn {
        match &events[at] {
            event if !calls_of(event).is_empty() => {
                open = calls_of(event).iter().collect();
                begun = None;
            }
            SessionEvent::ToolStarted { call_id } => begun = Some(call_id),
            SessionEvent::ToolResult { call_id, .. } => open.retain(|call| call.id != *call_id),
            SessionEvent::Checkpoint { path, .. } => {
                // The call that names the file, else the command or the
                // helper at work: one of those changes files alone.
                let named = |call: &&&ToolCall| file_of(call).as_deref() == Some(path);
                let begun = |call: &&&ToolCall| Some(call.id.as_str()) == begun;
                let other = |call: &&&ToolCall| file_of(call).is_none();
                let owner = open
                    .iter()
                    .find(named)
                    .or_else(|| open.iter().filter(other).find(begun))
                    .or_else(|| open.iter().find(other))
                    .or_else(|| open.last());
                if let Some(call) = owner {
                    owners.insert(at, call.id.as_str());
                }
            }
            _ => {}
        }
    }
    (owners, open)
}

/// The turn that has the call `asked`, else the newest that called a tool.
fn work_of(events: &[SessionEvent], stories: &[FileStory], asked: Option<&str>) -> Work {
    let (all, mut swaps) = list_change(&whole(stories));
    swaps.truncate(MAX_SWAPS);
    let mut work = Work {
        all: FileList::new(all, MAX_LISTED),
        swaps,
        ..Work::default()
    };
    let has = |turn: &Range<usize>| {
        let mut calls = events[turn.clone()].iter().flat_map(calls_of);
        calls.any(|call| asked.is_none_or(|id| call.id == id))
    };
    let turns = turns_of(events);
    let Some(turn) = turns.into_iter().rev().find(has) else {
        return work;
    };
    let (files, sorted) = sort_change(&parts(stories, |at| turn.contains(&at)));
    let listed = files
        .iter()
        .enumerate()
        .map(|(at, file)| WorkFile::of(file, sorted.kinds[at], sorted.first[at]));
    work.turn = Totals::of(&listed.collect::<Vec<_>>());

    let (owners, open) = owners(events, turn.clone());
    // As the client has them: the calls that go on are not in the log yet.
    let live: Vec<ToolEvent> = open.iter().map(|call| going(call)).collect();
    let entries = teumi_view::replay(&events[turn]);
    let turns = Turns::of(&entries);
    let steps = turns
        .list
        .last()
        .map(|turn| turn.steps(&live, !live.is_empty()));
    let steps = steps.unwrap_or_default();
    let mut step_of: HashMap<&str, usize> = HashMap::new();
    for (nth, step) in steps.iter().enumerate() {
        step_of.extend(step.calls.iter().map(|call| (call.as_str(), nth)));
    }
    let mut room = MAX_IN_STEPS;
    for (nth, step) in steps.iter().enumerate() {
        let is_of = |at| owners.get(&at).and_then(|call| step_of.get(call)) == Some(&nth);
        let (files, _) = list_change(&parts(stories, is_of));
        if !files.is_empty() {
            let list = FileList::new(files, room.min(MAX_LISTED));
            room -= list.files.len();
            work.steps.push(StepFiles {
                id: step.id.clone(),
                list,
            });
        }
    }
    work
}

/// A call that has no result yet.
fn going(call: &ToolCall) -> ToolEvent {
    ToolEvent {
        name: call.name.clone(),
        call_id: Some(call.id.clone()),
        title: teumi_view::tool_title(&call.name, &call.arguments),
        ..ToolEvent::default()
    }
}
