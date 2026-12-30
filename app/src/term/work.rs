//! What the panel, the page behind Ctrl+T and the line above the message box
//! know: the turns as steps ([`Model`]), and what the user opened of them
//! ([`State`]). [`Desk`] keeps both for the host and asks the server for what
//! is missing. The rows are in [`super::work_rows`].
//!
//! A row that opens says so with the step it takes ([`WorkStep`]). The same
//! step is what a click on it does and what the cursor of the keys stands on,
//! so both reach the same places.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ratatui::layout::Rect;
use teumi_mobile_core::view::{AgentRowView, FilePage};
use teumi_mobile_core::{ConnectionState, ViewModelSnapshot};
use teumi_view::filekinds::{
    is_generated, looks_first, reading_order, FileKind, FileList, Swap, Totals, Work, WorkFile,
};
use teumi_view::steps::{same_file, FileChange};
use teumi_view::worksteps::{changed_by, steps_of_file, Step, StepState, Turn, Turns};
use teumi_view::{ToolEvent, TranscriptEntry};
use uuid::Uuid;

use super::work_rows::{self, List};
use crate::chat::{Key, UiAction};
use crate::clock::Instant;

/// A count changes on screen at most this often.
const COUNT_EVERY: Duration = Duration::from_millis(250);
/// The server is asked at most this often while a turn works.
const ASK_EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tab {
    #[default]
    Steps,
    Files,
}

/// A step of a turn, by the keys of both.
pub type StepAt = (String, String);

/// What a row, a click or a key does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkStep {
    /// Ctrl+T and the line above the message box: opens the page, or closes it.
    Page,
    /// Esc: back one level.
    Back,
    Show(Tab),
    NextTab,
    /// Opens or closes what this key names.
    Fold(String),
    /// The files of a step, or all of them.
    Files(Option<StepAt>),
    File(String),
    /// Goes to a step.
    Step(StepAt),
    /// Goes to the step of a call: the line of it in the conversation.
    Call(String),
    /// The rest of a long list.
    More(String),
    /// Everything that changed in the file, or only what differs.
    Whole,
    /// Another file of the list.
    Near(isize),
    /// A key on the page (see [`Desk::key`]).
    Move(isize),
    /// Rows to scroll by, down is positive.
    Scroll(isize),
    Top,
    Bottom,
    Open,
    Shut,
    Find,
    Typed(char),
    Erase,
}

/// Where the first row of a list stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum First {
    /// With what is going on in sight.
    #[default]
    Follow,
    /// With the row of the cursor in sight.
    Cursor,
    Row(usize),
}

/// What the user opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The page has the window, and the keys.
    pub page: bool,
    pub tab: Tab,
    /// What was opened or closed by hand; the rest is as [`Model::opens`] says.
    pub folds: BTreeMap<String, bool>,
    /// Lists shown to their end.
    pub more: BTreeSet<String>,
    /// The Files tab shows this step's.
    pub step: Option<StepAt>,
    pub find: Option<String>,
    /// Keys go to the search.
    pub finding: bool,
    pub cursor: Option<WorkStep>,
    pub file: Option<String>,
    /// The file has the window: there was no panel when it was opened.
    pub over: bool,
    /// All of the file's changed lines are shown.
    pub whole: bool,
    pub steps_at: First,
    pub files_at: usize,
    pub file_at: usize,
}

/// How the panel's list and the file take the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The page, or a file where there is no panel: nothing else is there.
    Page,
    /// A file in place of the conversation, beside the panel.
    Beside,
    /// The conversation, with the panel or without.
    Talk,
}

impl State {
    pub fn shape(&self, panel: bool) -> Shape {
        match (self.page, &self.file) {
            (true, _) => Shape::Page,
            (false, Some(_)) if self.over => Shape::Page,
            (false, Some(_)) if panel => Shape::Beside,
            // The panel left, and with it the file: a question on the side
            // or an empty conversation has the window.
            (false, _) => Shape::Talk,
        }
    }

    pub fn is_open(&self, key: &str, model: &Model) -> bool {
        self.folds.get(key).copied().unwrap_or_else(|| model.opens(key))
    }

    /// How long lists of the Files tab are told apart.
    fn at(&mut self, tab: Tab) -> &mut usize {
        match tab {
            Tab::Steps => {
                if !matches!(self.steps_at, First::Row(_)) {
                    self.steps_at = First::Row(0);
                }
                match &mut self.steps_at {
                    First::Row(at) => at,
                    _ => unreachable!("it was just set"),
                }
            }
            Tab::Files => &mut self.files_at,
        }
    }
}

/// A turn as the panel shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnView {
    /// Tells it from the others, also on the wire.
    pub key: String,
    pub said: String,
    pub steps: Vec<Step>,
    pub turn: Arc<Turn>,
    /// The calls that have no result yet.
    pub live: Vec<ToolEvent>,
    /// What the server says of its files.
    pub work: Option<Arc<Work>>,
    pub running: bool,
}

/// How many files, as far as anyone knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Count {
    pub files: usize,
    /// There may be more than `files`.
    pub least: bool,
    /// Those to read; `None` while the files are not sorted.
    pub read: Option<usize>,
    pub added: u32,
    pub removed: u32,
}

impl Count {
    fn of(totals: &Totals) -> Self {
        Self {
            files: totals.files as usize,
            least: false,
            read: Some(totals.read as usize),
            added: totals.added,
            removed: totals.removed,
        }
    }

    fn list(list: &FileList) -> Self {
        let mut count = Self::of(&Totals::of(&list.files));
        count.files += list.more as usize;
        count
    }

    fn told((files, count, all): &(Vec<FileChange>, usize, bool)) -> Self {
        // The lines of some of them are not those of all.
        let files = if files.len() == *count { files.as_slice() } else { &[] };
        Self {
            files: *count,
            least: !all,
            read: None,
            added: files.iter().map(|file| file.added).sum(),
            removed: files.iter().map(|file| file.removed).sum(),
        }
    }
}

impl TurnView {
    pub fn count(&self) -> Count {
        match &self.work {
            Some(work) => Count::of(&work.turn),
            None => Count::told(&changed_by(&self.steps)),
        }
    }

    /// The files of one step.
    fn list(&self, step: &str) -> Option<&FileList> {
        let steps = &self.work.as_ref()?.steps;
        steps.iter().find(|files| files.id == step).map(|files| &files.list)
    }

    pub fn step_count(&self, step: &Step) -> Count {
        match self.list(&step.id) {
            Some(list) => Count::list(list),
            None => Count::told(&changed_by(std::slice::from_ref(step))),
        }
    }

    /// A call of it.
    pub fn event(&self, id: &str) -> Option<&ToolEvent> {
        let groups = self.turn.entries.iter().filter_map(|entry| match entry {
            TranscriptEntry::ToolSummary { events, .. } => Some(events),
            _ => None,
        });
        let mut all = groups.flatten().chain(&self.live);
        all.find(|event| event.call_id.as_deref() == Some(id))
    }

    /// The steps that touched a file, counted from one.
    pub fn touched(&self, path: &str) -> Vec<usize> {
        let Some(work) = &self.work else {
            return steps_of_file(path, &self.steps);
        };
        // A step can have moved what the whole work shows as deleted.
        let is_it = |file: &WorkFile| file.path == path || file.from.as_deref() == Some(path);
        let has = |step: &Step| {
            let list = work.steps.iter().find(|files| files.id == step.id);
            list.is_some_and(|files| files.list.files.iter().any(is_it))
        };
        (1..).zip(&self.steps).filter(|(_, step)| has(step)).map(|(n, _)| n).collect()
    }

    /// The step to look at: the one going on, or the one it ended in.
    pub fn current(&self) -> Option<&Step> {
        let on = |state| self.steps.iter().find(|step| step.state == state);
        on(StepState::Working).or_else(|| on(StepState::Failed))
    }
}

/// The files a list is about.
#[derive(Clone, Debug, Default)]
pub struct Listed {
    pub files: Vec<WorkFile>,
    pub more: usize,
    /// The names alone are known: which of them to read is not.
    pub loose: bool,
}

impl Listed {
    fn told((files, count, _): (Vec<FileChange>, usize, bool)) -> Self {
        Self {
            more: count.saturating_sub(files.len()),
            files: files.iter().map(loose).collect(),
            loose: true,
        }
    }
}

/// Everything the rows are made from.
#[derive(Clone, Debug, Default)]
pub struct Model {
    /// The turns that have steps, oldest first.
    pub turns: Vec<Arc<TurnView>>,
    /// The newest word on the files of the whole session.
    pub all: Option<Arc<Work>>,
    /// The server says nothing of files.
    pub off: bool,
    pub file: Option<Arc<FilePage>>,
    pub agents: Vec<AgentRowView>,
    /// The steps of the helpers that were opened, by their session.
    pub helpers: BTreeMap<Uuid, Arc<TurnView>>,
    /// What each finished turn changed, for its row in the conversation, by
    /// the turn's key; `counts_rev` changes with them.
    pub counts: Arc<BTreeMap<String, Count>>,
    pub counts_rev: u64,
    /// The steps that are open before anyone touched them, by their keys.
    opened: BTreeSet<String>,
    /// What the calls told of the files, while the server has not.
    told: Option<(Count, Listed)>,
}

/// The key of a step's row.
pub fn step_key(turn: &str, step: &str) -> String {
    format!("{turn}/{step}")
}

/// The key of the group to look at first.
pub const FIRST: &str = "files/first";

impl Model {
    pub fn newest(&self) -> Option<&Arc<TurnView>> {
        self.turns.last()
    }

    pub fn turn(&self, key: &str) -> Option<&TurnView> {
        let turns = self.turns.iter().chain(self.helpers.values());
        turns.map(Arc::as_ref).find(|turn| turn.key == key)
    }

    pub fn step(&self, at: &StepAt) -> Option<(&TurnView, usize)> {
        let turn = self.turn(&at.0)?;
        let step = turn.steps.iter().position(|step| step.id == at.1)?;
        Some((turn, step))
    }

    /// Whether what `key` names is open before anyone touched it.
    pub fn opens(&self, key: &str) -> bool {
        if key == FIRST {
            return true;
        }
        self.opened.contains(key)
    }

    /// Works out what every frame asks for.
    fn ready(mut self) -> Self {
        let turns = self.turns.iter().chain(self.helpers.values());
        let steps = turns.flat_map(|turn| turn.steps.iter().map(move |step| (turn, step)));
        let open =
            steps.filter(|(_, step)| matches!(step.state, StepState::Working | StepState::Failed));
        self.opened = open.map(|(turn, step)| step_key(&turn.key, &step.id)).collect();
        if self.all.is_none() {
            let steps = self.turns.iter().flat_map(|turn| turn.steps.iter().cloned());
            let changed = changed_by(&steps.collect::<Vec<_>>());
            self.told = Some((Count::told(&changed), Listed::told(changed)));
        }
        self
    }

    /// The files of a step, or of the whole session.
    pub fn listed(&self, step: Option<&StepAt>) -> Listed {
        let known = |list: &FileList| Listed {
            files: list.files.clone(),
            more: list.more as usize,
            loose: false,
        };
        match step {
            None => match &self.all {
                Some(work) => known(&work.all),
                None => self.told.as_ref().map(|told| told.1.clone()).unwrap_or_default(),
            },
            Some(at) => match self.step(at) {
                Some((turn, nth)) => match turn.list(&at.1) {
                    Some(list) => known(list),
                    None => Listed::told(changed_by(&turn.steps[nth..=nth])),
                },
                None => Listed::default(),
            },
        }
    }

    /// How many files the session changed.
    pub fn count(&self) -> Count {
        match &self.all {
            Some(work) => Count::list(&work.all),
            None => self.told.as_ref().map(|told| told.0).unwrap_or_default(),
        }
    }

    pub fn swaps(&self) -> &[Swap] {
        self.all.as_ref().map(|work| work.swaps.as_slice()).unwrap_or_default()
    }

    /// The helper that a call started under this name, the `nth` of its kind
    /// among those of one `parent`: a helper, or the main run.
    pub fn helper(&self, name: &str, nth: usize, parent: Option<&str>) -> Option<&AgentRowView> {
        let named = |agent: &&AgentRowView| {
            let label = agent.label.split_once(" \u{b7} ").map_or(&*agent.label, |(_, what)| what);
            let is_it = match label.strip_suffix('\u{2026}').or(label.strip_suffix("...")) {
                Some(start) => !start.is_empty() && name.starts_with(start),
                None => name.trim() == label.trim(),
            };
            is_it && agent.parent_id.as_deref() == parent && parent != Some(agent.id.as_str())
        };
        self.agents.iter().filter(named).nth(nth)
    }

    /// The turn whose steps a file's page names: the newest that touched it.
    pub fn touched(&self, path: &str) -> Option<(&TurnView, Vec<usize>)> {
        let mut turns = self.turns.iter().rev().map(|turn| (turn.as_ref(), turn.touched(path)));
        turns.find(|(_, steps)| !steps.is_empty())
    }
}

/// A file of which the name and the counts are known.
fn loose(change: &FileChange) -> WorkFile {
    let generated = is_generated(&change.path);
    WorkFile {
        path: change.path.clone(),
        kind: if generated { FileKind::Generated } else { FileKind::Read },
        added: change.added,
        removed: change.removed,
        first: !generated && looks_first(&change.path),
        ..WorkFile::default()
    }
}

/// Where a list or a file stood in the last frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub area: Rect,
    pub file: bool,
    pub first: usize,
    pub total: usize,
}

/// The panel's part of the host.
#[derive(Default)]
pub struct Desk {
    pub state: State,
    pub model: Arc<Model>,
    session: Option<Uuid>,
    /// What the model was made from, and when.
    made: Option<(Seen, Instant)>,
    /// What was asked of the server, and when: a turn's files, a file.
    asked: BTreeMap<String, (u64, Instant)>,
    asked_file: Option<(String, Instant)>,
    /// The work that the open file was read at.
    file_work: Option<Arc<Work>>,
    /// The helpers that were read: when, and whether they were at work.
    helper_asked: BTreeMap<Uuid, (Instant, bool)>,
    /// The one whose answer is awaited: the client holds one at a time.
    helper_next: Option<(Uuid, Instant)>,
}

/// What says that the steps changed.
#[derive(Clone, PartialEq)]
struct Seen {
    turns: Vec<Arc<Turn>>,
    live: Vec<ToolEvent>,
    running: bool,
    asked: Option<String>,
    work: BTreeMap<String, Arc<Work>>,
    file: Option<Arc<FilePage>>,
    agents: Vec<(String, bool)>,
    log: Option<Log>,
    off: bool,
    epoch: u64,
}

/// A helper's log as far as it was read: whose, and what is new in it.
#[derive(Clone, PartialEq)]
struct Log {
    agent: Uuid,
    read: bool,
    rows: usize,
    last: Option<TranscriptEntry>,
    now: Vec<ToolEvent>,
}

impl Log {
    fn of(s: &ViewModelSnapshot) -> Option<Self> {
        s.agent_log.as_ref().map(|log| Self {
            agent: log.agent,
            read: log.read,
            rows: log.rows.len(),
            // The rows are the newest ones only, so their number may stand.
            last: log.rows.last().map(|row| row.entry.clone()),
            now: log.now.clone(),
        })
    }
}

impl Seen {
    fn of(s: &ViewModelSnapshot) -> Self {
        let agents = s.past_agents.iter().chain(&s.agents);
        Self {
            turns: s.work.turns.clone(),
            live: s.live_tools.clone(),
            running: s.running,
            asked: s.pending_approval.as_ref().map(|asked| asked.request_id.clone()),
            work: s.work.work.clone(),
            file: s.work.file.clone(),
            agents: agents.map(|agent| (agent.id.clone(), agent.running)).collect(),
            log: Log::of(s),
            off: s.work.off,
            epoch: s.work.epoch,
        }
    }

    /// Whether both were made from the same things, by where those are kept.
    fn same(&self, other: &Self) -> bool {
        let turns = self.turns.iter().zip(&other.turns).all(|(a, b)| Arc::ptr_eq(a, b));
        let work = self.work.iter().zip(&other.work).all(|(a, b)| Arc::ptr_eq(a.1, b.1));
        let file = match (&self.file, &other.file) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        turns
            && work
            && file
            && self.turns.len() == other.turns.len()
            && self.work.len() == other.work.len()
            && self.running == other.running
            && self.asked == other.asked
            && self.agents == other.agents
            && self.log == other.log
            && self.off == other.off
            && self.epoch == other.epoch
            && self.live == other.live
    }
}

impl Desk {
    /// Takes in what the snapshot says, at most [`COUNT_EVERY`] while a turn
    /// works, and gives back what to ask the server. `chat`: the conversation
    /// is on screen, and not the page of a helper, which reads its own log.
    pub fn see(&mut self, s: &ViewModelSnapshot, chat: bool, now: Instant) -> Vec<UiAction> {
        if self.session != s.session_id {
            *self = Self { session: s.session_id, ..Self::default() };
        }
        let seen = Seen::of(s);
        // What was answered is gone after a snapshot, and may not be true any
        // more (a rewind): it is asked for again.
        let anew = self.made.as_ref().is_some_and(|(was, _)| was.epoch != seen.epoch);
        if anew {
            self.asked.clear();
            self.asked_file = None;
            self.helper_asked.clear();
            self.helper_next = None;
        }
        let due = match &self.made {
            None => true,
            Some((was, at)) => {
                !was.same(&seen)
                    && (anew
                        || now >= *at + COUNT_EVERY
                        || !s.running
                        || was.turns.len() != seen.turns.len())
            }
        };
        if due {
            self.make(s, anew);
            self.made = Some((seen, now));
        }
        self.ask(s, chat, now)
    }

    fn make(&mut self, s: &ViewModelSnapshot, anew: bool) {
        let was = Arc::clone(&self.model);
        let newest = s.work.turns.len().checked_sub(1);
        // A call that waits for a yes does not go on.
        let live = s.live_tools.iter().filter(|event| !super::talk::asked(s, event));
        let live: Vec<ToolEvent> = live.cloned().collect();
        let turns = s.work.turns.iter().enumerate().filter_map(|(nth, turn)| {
            let last = newest == Some(nth);
            let running = last && s.running;
            let live = if last { live.as_slice() } else { &[] };
            // The first call of a turn may be the one that runs.
            let first = || live.iter().find_map(|event| event.call_id.as_deref());
            let key = turn.id().or_else(first);
            let key = key.map_or_else(|| format!("turn {nth}"), str::to_string);
            let work = s.work.work.get(&key).cloned();
            let kept = was.turns.iter().find(|kept| {
                Arc::ptr_eq(&kept.turn, turn)
                    && kept.key == key
                    && !(kept.running || running)
                    && kept.live == live
                    && kept.work == work
            });
            if let Some(kept) = kept {
                return Some(Arc::clone(kept));
            }
            let steps = turn.steps(live, running);
            if steps.is_empty() {
                return None;
            }
            let said = turn.said.lines().find(|line| !line.trim().is_empty());
            Some(Arc::new(TurnView {
                said: teumi_view::terminal_text(said.unwrap_or_default()).into_owned(),
                key,
                steps,
                turn: Arc::clone(turn),
                live: live.to_vec(),
                work,
                running,
            }))
        });
        let turns: Vec<Arc<TurnView>> = turns.collect();
        // The file that a turn just changed is news once it is over: a new
        // turn's list starts with what goes on in sight.
        if turns.last().map(|turn| &turn.key) != was.turns.last().map(|turn| &turn.key) {
            self.state.steps_at = First::Follow;
        }
        let all = turns.iter().rev().find_map(|turn| turn.work.clone());
        let all = all.or_else(|| was.all.clone().filter(|_| !anew));
        let over = turns.iter().filter(|turn| !turn.running);
        let counts: BTreeMap<String, Count> =
            over.map(|turn| (turn.key.clone(), turn.count())).collect();
        let same = *was.counts == counts;
        let mut helpers = was.helpers.clone();
        if let Some(log) = s.agent_log.as_ref().filter(|log| log.read) {
            let rows = Turns::of(log.rows.iter().map(|row| &row.entry));
            let agents = s.past_agents.iter().chain(&s.agents);
            let session = log.agent.to_string();
            let mut own = agents.filter(|agent| agent.session_id.as_ref() == Some(&session));
            let running = own.any(|agent| agent.running);
            // One task is all a helper gets, so its last turn has its steps.
            let turn = rows.list.iter().rev().find(|turn| !turn.entries.is_empty());
            if let Some(turn) = turn {
                let view = TurnView {
                    key: format!("helper {}", log.agent),
                    steps: turn.steps(&log.now, running),
                    turn: Arc::clone(turn),
                    live: log.now.clone(),
                    running,
                    ..TurnView::default()
                };
                helpers.insert(log.agent, Arc::new(view));
            }
        }
        let model = Model {
            turns,
            all,
            off: s.work.off,
            file: s.work.file.clone(),
            agents: s.past_agents.iter().chain(&s.agents).cloned().collect(),
            helpers,
            counts: if same { Arc::clone(&was.counts) } else { Arc::new(counts) },
            counts_rev: was.counts_rev + u64::from(!same),
            ..Model::default()
        };
        self.model = Arc::new(model.ready());
        // A rewind can take the step away whose files are listed.
        if self.state.step.as_ref().is_some_and(|at| self.model.step(at).is_none()) {
            self.state.step = None;
        }
        // A call names a file as it likes, the server by its place here.
        if let Some(path) = self.state.file.take() {
            self.state.file = Some(self.plain(path));
        }
    }

    /// The name that the list has for a file.
    fn plain(&self, path: String) -> String {
        let files = self.model.all.as_ref().map(|work| work.all.files.as_slice());
        let files = files.unwrap_or_default();
        if files.iter().any(|file| file.path == path) {
            return path;
        }
        let is_it = files.iter().find(|file| same_file(&file.path, &path));
        is_it.map_or(path, |file| file.path.clone())
    }

    /// What is missing: the files of the newest turn and of those that are
    /// open, the file on show, the steps of the helpers that are open.
    fn ask(&mut self, s: &ViewModelSnapshot, chat: bool, now: Instant) -> Vec<UiAction> {
        let mut out = Vec::new();
        if s.connection != ConnectionState::Connected {
            return out;
        }
        let model = Arc::clone(&self.model);
        if !model.off {
            let newest = model.newest().map(|turn| turn.key.as_str());
            for turn in &model.turns {
                let shown = Some(turn.key.as_str()) == newest
                    || self.state.is_open(&turn_key(&turn.key), &model);
                // A turn's id is its first call that has a result.
                let Some(id) = turn.turn.id().filter(|_| shown) else { continue };
                let stamp = stamp(turn);
                let asked = self.asked.get(id);
                let due = match asked {
                    None => true,
                    Some((was, at)) => *was != stamp && (!turn.running || now >= *at + ASK_EVERY),
                };
                if due {
                    self.asked.insert(id.to_string(), (stamp, now));
                    out.push(UiAction::ReadWork { turn: id.to_string(), stamp });
                }
            }
        }
        if let Some(path) = &self.state.file {
            let news = match (&self.file_work, &model.all) {
                (Some(was), Some(is)) => !Arc::ptr_eq(was, is),
                (was, is) => was.is_some() != is.is_some(),
            };
            let due = match &self.asked_file {
                Some((was, at)) if was == path => news && (!s.running || now >= *at + ASK_EVERY),
                _ => true,
            };
            if due {
                self.asked_file = Some((path.clone(), now));
                self.file_work = model.all.clone();
                out.push(UiAction::ReadWorkFile(path.clone()));
            }
        }
        if let Some((id, at)) = self.helper_next {
            // Its answer is in the model, or it takes too long.
            let made = self.made.as_ref().and_then(|(was, _)| was.log.as_ref());
            let here = made.is_some_and(|log| log.agent == id && log.read);
            if !here && now < at + 3 * ASK_EVERY {
                return out;
            }
            self.helper_next = None;
        }
        for agent in model.agents.iter().filter(|_| chat) {
            let id = agent.session_id.as_deref().and_then(|id| Uuid::parse_str(id).ok());
            let Some(id) = id else { continue };
            if !self.state.is_open(&helper_key(&agent.id), &model) {
                continue;
            }
            // One that was at work when it was read is read once more.
            let due = match self.helper_asked.get(&id) {
                None => true,
                Some((at, worked)) => *worked && (!agent.running || now >= *at + ASK_EVERY),
            };
            if due {
                self.helper_asked.insert(id, (now, agent.running));
                self.helper_next = Some((id, now));
                out.push(UiAction::ReadHelper(id));
                break;
            }
        }
        out
    }

    /// The list as the last frame had it, for the keys and the wheel.
    fn list(&self, cols: usize) -> List {
        work_rows::list(&self.model, &self.state, cols, " ")
    }

    /// Takes a step. `places` is what the last frame put where, `panel` that
    /// there is a panel beside the conversation.
    pub fn step(&mut self, step: WorkStep, places: &[Place], panel: bool) -> Vec<UiAction> {
        let list = places.iter().find(|place| !place.file).copied();
        let file = places.iter().find(|place| place.file).copied();
        match step {
            WorkStep::Page => {
                if self.state.shape(panel) == Shape::Page {
                    self.shut();
                } else {
                    self.open_page();
                }
            }
            WorkStep::Back => self.back(panel),
            WorkStep::Show(tab) => self.show(tab, list),
            WorkStep::NextTab => {
                let next = match self.state.tab {
                    Tab::Steps => Tab::Files,
                    Tab::Files => Tab::Steps,
                };
                self.show(next, list);
            }
            WorkStep::Fold(key) => {
                self.pin(list);
                let open = !self.state.is_open(&key, &self.model);
                self.state.folds.insert(key.clone(), open);
                self.state.cursor = Some(WorkStep::Fold(key));
            }
            WorkStep::More(key) => {
                self.state.more.insert(key.clone());
                self.move_cursor(0, list);
            }
            WorkStep::Files(step) => {
                self.need_place(panel);
                self.state.file = None;
                self.state.find = None;
                self.state.tab = Tab::Files;
                self.state.step = step;
                self.found(list);
            }
            WorkStep::File(path) => {
                if self.model.off {
                    // This server tells no lines of one file: all of them.
                    let step = crate::nav::NavStep::OpenDiff(String::new());
                    return vec![UiAction::Nav(step)];
                }
                let path = self.plain(path);
                self.state.cursor = Some(WorkStep::File(path.clone()));
                self.state.file = Some(path);
                self.state.over = !panel;
                self.state.finding = false;
                self.state.file_at = 0;
                self.state.whole = false;
                self.asked_file = None;
            }
            WorkStep::Step(at) => self.go_to(&at, panel),
            WorkStep::Call(id) => {
                let model = Arc::clone(&self.model);
                let has = |step: &&Step| step.calls.contains(&id);
                let at = model.turns.iter().find_map(|turn| {
                    let step = turn.steps.iter().find(has)?;
                    Some((turn.key.clone(), step.id.clone()))
                });
                match at {
                    Some(at) => self.go_to(&at, panel),
                    None => self.need_place(panel),
                }
            }
            WorkStep::Whole => {
                self.state.whole = !self.state.whole;
                self.state.file_at = 0;
            }
            WorkStep::Near(by) => {
                let list = self.reading_list();
                let at = list.iter().position(|path| Some(path) == self.state.file.as_ref());
                let next = at.and_then(|at| at.checked_add_signed(by)).and_then(|at| list.get(at));
                if let Some(path) = next.cloned() {
                    return self.step(WorkStep::File(path), places, panel);
                }
            }
            WorkStep::Move(by) if self.state.file.is_some() => {
                self.scroll_file(by, file);
            }
            WorkStep::Move(by) => self.move_cursor(by, list),
            WorkStep::Scroll(by) => match (self.state.file.is_some(), file) {
                (true, Some(_)) => self.scroll_file(by, file),
                _ => self.scroll_list(by, list),
            },
            WorkStep::Top => match self.state.file {
                Some(_) => self.state.file_at = 0,
                None => self.move_cursor(-isize::MAX, list),
            },
            WorkStep::Bottom => match self.state.file {
                Some(_) => self.scroll_file(isize::MAX, file),
                None => self.move_cursor(isize::MAX, list),
            },
            WorkStep::Open => {
                if let Some(step) = self.state.cursor.clone() {
                    return self.step(step, places, panel);
                }
                self.move_cursor(0, list);
            }
            WorkStep::Shut => self.close_row(list),
            WorkStep::Find => {
                self.state.tab = Tab::Files;
                self.state.finding = true;
                self.state.find.get_or_insert_default();
                self.found(list);
            }
            WorkStep::Typed(c) => {
                self.state.find.get_or_insert_default().push(c);
                self.found(list);
            }
            WorkStep::Erase => {
                if self.state.find.get_or_insert_default().pop().is_none() {
                    self.state.finding = false;
                    self.state.find = None;
                }
                self.found(list);
            }
        }
        Vec::new()
    }

    /// The wheel over a list or a file, wherever the keys are.
    pub fn wheel(&mut self, over_file: bool, rows: isize, places: &[Place]) {
        let place = places.iter().find(|place| place.file == over_file).copied();
        match over_file {
            true => self.scroll_file(rows, place),
            false => self.scroll_list(rows, place),
        }
    }

    /// The cursor goes to the first that fits.
    fn found(&mut self, list: Option<Place>) {
        self.state.files_at = 0;
        self.state.cursor = None;
        self.move_cursor(0, list.map(|place| Place { first: 0, ..place }));
    }

    fn shut(&mut self) {
        self.state.page = false;
        self.state.file = None;
        self.state.find = None;
        self.state.finding = false;
    }

    /// The page opens on the step that is open.
    fn open_page(&mut self) {
        self.shut();
        self.state.page = true;
        self.state.tab = Tab::Steps;
        self.state.step = None;
        self.state.steps_at = First::Follow;
        self.state.cursor = self.open_step();
    }

    /// The row of the step that is open, the newest turn's first without one.
    fn open_step(&self) -> Option<WorkStep> {
        let turn = self.model.newest();
        turn.and_then(|turn| {
            let open = |step: &&Step| {
                let key = step_key(&turn.key, &step.id);
                step.state != StepState::Next && self.state.is_open(&key, &self.model)
            };
            let step = turn.current().or_else(|| turn.steps.iter().rev().find(open));
            let step = step.or(turn.steps.first())?;
            Some(WorkStep::Fold(step_key(&turn.key, &step.id)))
        })
    }

    /// The list is on screen, on the page where there is no panel.
    fn need_place(&mut self, panel: bool) {
        self.state.page |= !panel;
    }

    fn go_to(&mut self, at: &StepAt, panel: bool) {
        let newest = self.model.newest().is_some_and(|turn| turn.key == at.0);
        self.need_place(panel);
        self.state.file = None;
        self.state.find = None;
        self.state.finding = false;
        self.state.step = None;
        self.state.tab = Tab::Steps;
        if !newest {
            self.state.folds.insert(turn_key(&at.0), true);
        }
        self.state.folds.insert(earlier_key(&at.0), true);
        let key = step_key(&at.0, &at.1);
        self.state.folds.insert(key.clone(), true);
        self.state.cursor = Some(WorkStep::Fold(key));
        self.state.steps_at = First::Cursor;
    }

    fn back(&mut self, panel: bool) {
        if self.state.finding || self.state.find.is_some() && self.state.file.is_none() {
            self.state.finding = false;
            self.state.find = None;
            self.state.cursor = None;
        } else if self.state.file.take().is_some() {
            // The list is as it was, with the cursor on this file.
        } else if let Some(at) = self.state.step.take().filter(|_| self.state.page) {
            self.go_to(&at.clone(), panel);
            self.state.cursor = Some(WorkStep::Files(Some(at)));
        } else {
            self.shut();
        }
    }

    fn show(&mut self, tab: Tab, list: Option<Place>) {
        self.state.tab = tab;
        self.state.step = None;
        self.state.find = None;
        self.state.finding = false;
        if self.state.page {
            self.state.file = None;
        }
        match tab {
            Tab::Steps => self.state.cursor = self.open_step(),
            Tab::Files => self.found(list),
        }
    }

    /// What was opened by hand stays where it is, also when more comes.
    fn pin(&mut self, list: Option<Place>) {
        if let Some(place) = list {
            *self.state.at(self.state.tab) = place.first;
        }
    }

    fn scroll_list(&mut self, by: isize, list: Option<Place>) {
        if let Some(place) = list {
            let last = place.total.saturating_sub(usize::from(place.area.height));
            let first = place.first.saturating_add_signed(by).min(last);
            *self.state.at(self.state.tab) = first;
        }
    }

    fn scroll_file(&mut self, by: isize, file: Option<Place>) {
        if let Some(place) = file {
            let last = place.total.saturating_sub(usize::from(place.area.height));
            self.state.file_at = place.first.saturating_add_signed(by).min(last);
        }
    }

    /// The cursor goes `by` rows that open, and stays in sight.
    fn move_cursor(&mut self, by: isize, place: Option<Place>) {
        let Some(place) = place else { return };
        let list = self.list(usize::from(place.area.width));
        // The rows of the list that do something, each with where it is; a
        // name of two lines is one of them.
        let mut stops: Vec<(&WorkStep, usize, usize)> = Vec::new();
        for (at, row) in list.rows.iter().enumerate() {
            match (row.step(), stops.last_mut()) {
                (Some(step), Some(last)) if last.0 == step && last.2 + 1 == at => last.2 = at,
                (Some(step), _) => stops.push((step, at, at)),
                (None, _) => {}
            }
        }
        let was = self.state.cursor.as_ref();
        let at = stops.iter().position(|(step, ..)| Some(*step) == was);
        let next = match at {
            Some(at) => at.saturating_add_signed(by).min(stops.len() - 1),
            // It is gone, or there was none: the first in sight.
            None => stops.iter().position(|(_, from, _)| *from >= place.first).unwrap_or(0),
        };
        let Some((step, from, to)) = stops.get(next) else {
            self.state.cursor = None;
            return;
        };
        let room = usize::from(place.area.height).max(1);
        // Whatever stands above the first of them stays with it.
        let from = if next == 0 { 0 } else { *from };
        let first = match place.first {
            first if from < first => from,
            first if *to >= first + room => *to + 1 - room,
            first => first,
        };
        let cursor = (*step).clone();
        self.state.cursor = Some(cursor);
        *self.state.at(self.state.tab) = first;
    }

    /// ← closes the row, or the one it is in.
    fn close_row(&mut self, place: Option<Place>) {
        let Some(place) = place else { return };
        let list = self.list(usize::from(place.area.width));
        let at = list.rows.iter().position(|row| row.step() == self.state.cursor.as_ref());
        let Some(at) = at.filter(|_| self.state.cursor.is_some()) else { return };
        let open = |at: &usize| match list.rows[*at].step() {
            Some(WorkStep::Fold(key)) => self.state.is_open(key, &self.model),
            _ => false,
        };
        let level = list.rows[at].level;
        let above = (0..at).rev().find(|above| list.rows[*above].level < level && open(above));
        let Some(row) = Some(at).filter(open).or(above) else { return };
        if let Some(WorkStep::Fold(key)) = list.rows[row].step() {
            let key = key.clone();
            self.state.folds.insert(key.clone(), false);
            self.state.cursor = Some(WorkStep::Fold(key));
            self.move_cursor(0, Some(place));
        }
    }

    /// The files of the list in the order they are read.
    fn reading_list(&self) -> Vec<String> {
        reading_list(&self.model, &self.state)
    }

    /// The step a key takes on the page; `None` for one it has no use for.
    pub fn key(&self, key: Key, chord: bool, room: usize) -> Option<WorkStep> {
        if chord {
            return (key == Key::Char('t')).then_some(WorkStep::Page);
        }
        let page = isize::try_from(room.saturating_sub(1).max(1)).unwrap_or(1);
        if self.state.finding {
            return match key {
                Key::Char(c) => Some(WorkStep::Typed(c)),
                Key::Backspace => Some(WorkStep::Erase),
                Key::Enter => Some(WorkStep::Open),
                Key::Escape => Some(WorkStep::Back),
                Key::Up => Some(WorkStep::Move(-1)),
                Key::Down => Some(WorkStep::Move(1)),
                _ => None,
            };
        }
        if let Some(path) = &self.state.file {
            return match key {
                Key::Escape | Key::Backspace => Some(WorkStep::Back),
                Key::Up => Some(WorkStep::Move(-1)),
                Key::Down | Key::Enter => Some(WorkStep::Move(1)),
                Key::PageUp => Some(WorkStep::Move(-page)),
                Key::PageDown | Key::Char(' ') => Some(WorkStep::Move(page)),
                Key::Home => Some(WorkStep::Top),
                Key::End => Some(WorkStep::Bottom),
                Key::Left => Some(WorkStep::Near(-1)),
                Key::Right => Some(WorkStep::Near(1)),
                Key::Char('d') => Some(WorkStep::Whole),
                // The steps that its page names, by their numbers.
                Key::Char(c) => {
                    let (turn, steps) = self.model.touched(path)?;
                    let n = c.to_digit(10)? as usize;
                    let step = turn.steps.get(steps.into_iter().find(|step| *step == n)? - 1)?;
                    Some(WorkStep::Step((turn.key.clone(), step.id.clone())))
                }
                _ => None,
            };
        }
        match key {
            Key::Escape => Some(WorkStep::Back),
            Key::Up => Some(WorkStep::Move(-1)),
            Key::Down => Some(WorkStep::Move(1)),
            Key::PageUp => Some(WorkStep::Move(-page)),
            Key::PageDown => Some(WorkStep::Move(page)),
            Key::Home => Some(WorkStep::Top),
            Key::End => Some(WorkStep::Bottom),
            Key::Enter => Some(WorkStep::Open),
            Key::Right => match &self.state.cursor {
                Some(WorkStep::Fold(key)) if self.state.is_open(key, &self.model) => {
                    Some(WorkStep::Move(1))
                }
                _ => Some(WorkStep::Open),
            },
            Key::Left => Some(WorkStep::Shut),
            Key::Tab | Key::BackTab => Some(WorkStep::NextTab),
            Key::Char('/') => Some(WorkStep::Find),
            _ => None,
        }
    }
}

/// The files to read in the order they are read, or those that a search found.
pub fn reading_list(model: &Model, state: &State) -> Vec<String> {
    let listed = model.listed(state.step.as_ref());
    let path = |at: usize| listed.files[at].path.clone();
    if let Some(found) = state.find.as_deref().filter(|find| !find.trim().is_empty()) {
        return find(&listed.files, found).into_iter().map(path).collect();
    }
    let (first, folders) = reading_order(&listed.files);
    let read = first.into_iter().chain(folders.into_iter().flat_map(|(_, files)| files));
    read.map(path).collect()
}

/// The files whose path has `words` in it.
pub fn find(files: &[WorkFile], words: &str) -> Vec<usize> {
    let words = words.trim().to_lowercase();
    (0..files.len()).filter(|at| files[*at].path.to_lowercase().contains(&words)).collect()
}

/// The key of an earlier turn's row, of the row of steps folded in a turn, and
/// of a helper's.
pub fn turn_key(turn: &str) -> String {
    format!("turn {turn}")
}

pub fn earlier_key(turn: &str) -> String {
    format!("earlier {turn}")
}

pub fn helper_key(agent: &str) -> String {
    format!("helper {agent}")
}

/// Changes when the files of a turn may have: with every call that ended.
fn stamp(turn: &TurnView) -> u64 {
    let calls: usize = turn.steps.iter().map(|step| step.calls.len()).sum();
    let files: usize = turn.steps.iter().map(|step| step.count).sum();
    let going = turn.live.iter().filter(|event| !event.done).count();
    let over = (calls - going.min(calls)) as u64;
    over << 24 | (files as u64 & 0x7f_ffff) << 1 | u64::from(!turn.running)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "c1";

    fn call(id: &str, name: &str) -> ToolEvent {
        ToolEvent {
            name: name.into(),
            call_id: Some(id.into()),
            done: true,
            ..ToolEvent::default()
        }
    }

    fn turn(events: Vec<ToolEvent>) -> Vec<Arc<Turn>> {
        let entries = [
            TranscriptEntry::Task { text: "do it".into() },
            TranscriptEntry::ToolSummary { line: String::new(), events },
        ];
        Turns::of(&entries).list
    }

    fn snapshot(events: Vec<ToolEvent>) -> ViewModelSnapshot {
        let mut s = ViewModelSnapshot {
            connection: ConnectionState::Connected,
            session_id: Some(Uuid::from_u128(1)),
            ..ViewModelSnapshot::default()
        };
        s.work.turns = turn(events);
        s
    }

    fn work(path: &str) -> Arc<Work> {
        let file = WorkFile { path: path.into(), ..WorkFile::default() };
        let all = FileList { files: vec![file], more: 0 };
        Arc::new(Work { turn: Totals::of(&all.files), all, ..Work::default() })
    }

    fn agent(id: u128, label: &str, parent: Option<u128>, running: bool) -> AgentRowView {
        let mut row = AgentRowView::from_row(&teumi_view::SwarmRow::default());
        row.id = id.to_string();
        row.label = format!("explore \u{b7} {label}");
        row.parent_id = parent.map(|id| id.to_string());
        row.session_id = Some(Uuid::from_u128(id).to_string());
        row.running = running;
        row
    }

    fn desk() -> Desk {
        Desk { session: Some(Uuid::from_u128(1)), ..Desk::default() }
    }

    fn asks(out: &[UiAction]) -> usize {
        out.iter().filter(|ask| matches!(ask, UiAction::ReadWork { .. })).count()
    }

    #[test]
    fn a_snapshot_that_drops_the_answers_has_them_asked_for_again() {
        let (mut desk, now) = (desk(), Instant::now());
        let mut s = snapshot(vec![call(KEY, "bash")]);
        assert_eq!(asks(&desk.see(&s, true, now)), 1);
        s.work.work.insert(KEY.into(), work("src/a.rs"));
        assert_eq!(asks(&desk.see(&s, true, now)), 0);
        assert_eq!(desk.model.count().files, 1);
        // The link came back, or the user went back in the conversation.
        s.work.work.clear();
        s.work.epoch += 1;
        assert_eq!(asks(&desk.see(&s, true, now)), 1);
        assert_eq!(desk.model.count().files, 0, "what was is not what is");
        assert_eq!(asks(&desk.see(&s, true, now)), 0, "once");
    }

    #[test]
    fn a_file_is_asked_for_by_its_place_in_the_folder() {
        let (mut desk, now) = (desk(), Instant::now());
        let mut s = snapshot(vec![call(KEY, "edit")]);
        desk.see(&s, true, now);
        // The call has the whole path, and the server has not answered yet.
        desk.step(WorkStep::File("/w/src/a.rs".into()), &[], true);
        s.work.work.insert(KEY.into(), work("src/a.rs"));
        let out = desk.see(&s, true, now);
        assert!(out.contains(&UiAction::ReadWorkFile("src/a.rs".into())), "{out:?}");
        desk.step(WorkStep::File("/w/src/a.rs".into()), &[], true);
        assert_eq!(desk.state.file.as_deref(), Some("src/a.rs"));
        // Without the panel, as when the user asks something on the side, the
        // conversation has the window back.
        assert_eq!(desk.state.shape(true), Shape::Beside);
        assert_eq!(desk.state.shape(false), Shape::Talk);
        desk.step(WorkStep::File("src/a.rs".into()), &[], false);
        assert_eq!(desk.state.shape(false), Shape::Page);
    }

    #[test]
    fn a_server_that_does_not_say_is_noticed_while_nothing_else_changes() {
        let (mut desk, now) = (desk(), Instant::now());
        let mut s = snapshot(vec![call(KEY, "bash")]);
        desk.see(&s, true, now);
        s.work.off = true;
        desk.see(&s, true, now);
        assert!(desk.model.off);
    }

    #[test]
    fn a_step_that_a_rewind_took_is_no_filter_any_more() {
        let (mut desk, now) = (desk(), Instant::now());
        let mut s = snapshot(vec![call(KEY, "bash")]);
        desk.see(&s, true, now);
        let step = (KEY.to_string(), desk.model.turns[0].steps[0].id.clone());
        desk.step(WorkStep::Files(Some(step)), &[], true);
        s.work.turns = turn(vec![call("c0", "read")]);
        s.work.epoch += 1;
        desk.see(&s, true, now);
        assert_eq!(desk.state.step, None);
    }

    /// The log of a helper that did one thing, or handed its task on.
    fn log(id: u128, event: ToolEvent) -> teumi_mobile_core::view::AgentLogView {
        let entries = [
            TranscriptEntry::Task { text: "look".into() },
            TranscriptEntry::ToolSummary { line: String::new(), events: vec![event] },
        ];
        let row = |entry| teumi_mobile_core::RenderedRow { entry, lines: Vec::new() };
        teumi_mobile_core::view::AgentLogView {
            agent: Uuid::from_u128(id),
            rows: entries.into_iter().map(row).collect(),
            now: Vec::new(),
            read: true,
        }
    }

    #[test]
    fn a_helper_that_hands_its_task_on_under_the_same_name_is_not_its_own() {
        let (mut desk, now) = (desk(), Instant::now());
        let start = |id| ToolEvent { helpers: vec!["Look".into()], ..call(id, "delegate") };
        let mut s = snapshot(vec![start(KEY)]);
        s.past_agents = vec![agent(7, "Look", None, false), agent(8, "Look", Some(7), false)];
        s.agent_log = Some(log(7, ToolEvent { is_error: true, ..start("h1") }));
        for id in [7, 8] {
            desk.state.folds.insert(helper_key(&id.to_string()), true);
        }
        desk.see(&s, true, now);
        let steps: Vec<String> = desk.model.turns[0]
            .steps
            .iter()
            .chain(&desk.model.helpers[&Uuid::from_u128(7)].steps)
            .map(|step| step.id.clone())
            .collect();
        for (key, step) in [KEY, &format!("helper {}", Uuid::from_u128(7))].iter().zip(steps) {
            desk.state.folds.insert(step_key(key, &step), true);
        }
        // Each opens to its own; a helper inside itself would never end.
        let rows = desk.list(80).rows;
        let folds = |id: &str| {
            let step = WorkStep::Fold(helper_key(id));
            rows.iter().filter(|row| row.step() == Some(&step)).count()
        };
        assert_eq!((folds("7"), folds("8")), (1, 1));
    }

    #[test]
    fn helpers_that_are_open_are_read_in_turn_and_once_more_at_the_end() {
        let (mut desk, start) = (desk(), Instant::now());
        let names = vec!["One".to_string(), "Two".to_string()];
        let mut s = snapshot(vec![ToolEvent { helpers: names, ..call(KEY, "delegate") }]);
        s.agents = vec![agent(7, "One", None, true), agent(8, "Two", None, true)];
        for id in ["7", "8"] {
            desk.state.folds.insert(helper_key(id), true);
        }
        let read = |out: Vec<UiAction>| {
            out.into_iter().find_map(|ask| match ask {
                UiAction::ReadHelper(id) => Some(id.as_u128()),
                _ => None,
            })
        };
        assert_eq!(read(desk.see(&s, true, start)), Some(7));
        assert_eq!(read(desk.see(&s, true, start)), None, "its answer is not here yet");
        s.agent_log = Some(log(7, call("h1", "read")));
        assert_eq!(read(desk.see(&s, true, start)), Some(8));
        assert!(desk.model.helpers.contains_key(&Uuid::from_u128(7)));
        s.agent_log = Some(log(8, call("h2", "read")));
        assert_eq!(read(desk.see(&s, true, start)), None, "not again at once");
        // Both are over: what they did last is read too, and that is it.
        for agent in &mut s.agents {
            agent.running = false;
        }
        assert_eq!(read(desk.see(&s, true, start)), Some(7));
        s.agent_log = Some(log(7, call("h3", "read")));
        assert_eq!(read(desk.see(&s, true, start)), Some(8));
        s.agent_log = Some(log(8, call("h4", "read")));
        assert_eq!(read(desk.see(&s, true, start + 9 * ASK_EVERY)), None);
    }
}
