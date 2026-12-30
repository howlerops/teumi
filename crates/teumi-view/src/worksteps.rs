//! A turn's work as steps: each says why it was done, with which tools, and
//! what it changed. A step is a point of the agent's plan; without a plan it
//! is what the agent said before it set to work. The list grows with the
//! steps, never with the files. Laelaps cuts its steps by the same rules in
//! TypeScript, and both pass `tests/steps-examples.json`.
//!
//! [`cut_steps`] has the rules and knows nothing of Teumi's log;
//! [`turn_steps`] feeds it from a conversation's entries.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::steps::{refused, same_file, step_failed, FileChange};
use crate::{ToolEvent, TranscriptEntry};

/// How far a point of the plan is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointState {
    Next,
    Active,
    Blocked,
    Done,
}

/// A point of the plan. Points of two versions of it match by their text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point<'a> {
    pub text: &'a str,
    pub state: PointState,
}

/// What a call is to its step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallKind {
    Search,
    Read,
    Fetch,
    Change,
    Run,
    Helper,
    /// A tool of any other kind: it is named.
    Other,
}

/// How a call, or the newest run of a command, stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallState {
    Going,
    Ok,
    Failed,
    /// The user said no: it never ran, and that is no failure.
    Refused,
    /// The turn ended before it did.
    Stopped,
}

/// One tool call.
#[derive(Clone, Debug, PartialEq)]
pub struct Call<'a> {
    /// Tells it from the other calls of the turn, for whoever opens it.
    pub id: &'a str,
    pub kind: CallKind,
    /// The command, the file, what was searched for, or the tool's name.
    pub what: Cow<'a, str>,
    pub state: CallState,
    /// What it changed, and how many files more it did not name.
    pub files: &'a [FileChange],
    pub more: u32,
}

/// A turn's log, in the order the calls began.
#[derive(Clone, Debug, PartialEq)]
pub enum Item<'a> {
    Say(&'a str),
    /// The whole plan, each time it is written.
    Plan(Vec<Point<'a>>),
    Call(Call<'a>),
}

/// How the turn stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Running,
    Done,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Working,
    Done,
    /// The turn ended in an error here.
    Failed,
    /// The turn was stopped here, or the point is blocked.
    Stopped,
    /// Not begun.
    Next,
}

/// Where a step's name is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameFrom {
    Plan,
    /// The agent's own words.
    Words,
    /// Only what it did.
    Did,
}

/// One command, however often it ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub command: String,
    pub failed: usize,
    /// How its newest run stands.
    pub last: CallState,
    /// The ids of its runs, the first one first.
    pub runs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Stays the same while the turn goes on, for what the user opened.
    pub id: String,
    pub name: String,
    pub from: NameFrom,
    /// Why it was done, in the agent's words; empty when it gave no reason.
    pub why: String,
    pub state: StepState,
    pub searches: usize,
    pub reads: usize,
    pub pages: usize,
    /// Each file once, with this step's part of it.
    pub changed: Vec<FileChange>,
    /// How many files it changed: more than `changed` names when a list was
    /// cut on the way, and then `exact` says whether it is all of them.
    pub count: usize,
    pub exact: bool,
    pub ran: Vec<Ran>,
    /// Tools of other kinds, each name once.
    pub used: Vec<String>,
    /// The helpers it started: their call, their name, how they stand.
    pub helpers: Vec<(String, String, CallState)>,
    /// The call that is going on.
    pub now: Option<String>,
    /// The ids of all its calls, in their order.
    pub calls: Vec<String>,
}

/// The longest name and the longest reason, in characters.
const NAME_MAX: usize = 60;
const WHY_MAX: usize = 200;

/// `text` in at most `max` characters, cut between words.
fn clip(text: &str, max: usize) -> String {
    let Some((end, _)) = text.char_indices().nth(max) else {
        return text.to_string();
    };
    let head = &text[..end];
    let space = head
        .rfind(' ')
        .filter(|at| head[..*at].chars().count() > max / 2);
    let last = head.char_indices().last().map_or(0, |(at, _)| at);
    let cut = head[..space.unwrap_or(last)]
        .trim_end_matches(|c: char| c.is_whitespace() || ",;:.".contains(c));
    format!("{cut}\u{2026}")
}

/// A line without the mark Markdown starts it with.
fn unmarked(line: &str) -> &str {
    let line = line.trim_start();
    let digits = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let hashes = line.trim_start_matches('#');
    let rest = if digits.len() < line.len() {
        digits.strip_prefix(['.', ')'])
    } else if hashes.len() < line.len() {
        (line.len() - hashes.len() <= 6).then_some(hashes)
    } else {
        line.strip_prefix(['-', '*', '+', '>'])
    };
    rest.filter(|rest| rest.starts_with(char::is_whitespace))
        .unwrap_or(line)
}

/// The agent's words on one line, without Markdown's marks and code blocks.
fn plain(text: &str) -> String {
    // Every other part between fences is code; one left open is code too.
    let prose: Vec<&str> = text.split("```").step_by(2).collect();
    let mut out = String::new();
    for line in prose.join("\n").lines() {
        let mut rest = unmarked(line);
        // `[words](address)` keeps its words.
        while let Some(at) = rest.find('[') {
            let link = rest[at + 1..].split_once(']').and_then(|(words, after)| {
                let (_, after) = after.strip_prefix('(')?.split_once(')')?;
                Some((words, after))
            });
            let (words, after) = link.unwrap_or(("[", &rest[at + 1..]));
            out.push_str(&rest[..at]);
            out.push_str(words);
            rest = after;
        }
        out.push_str(rest);
        out.push(' ');
    }
    let out = out.replace("**", "").replace("__", "").replace('`', "");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first sentence of `text`, and the rest. A stop inside a name
/// (`auth.rs`, `v0.2`) ends none.
fn first_sentence(text: &str) -> (&str, &str) {
    let ends = |at: usize| {
        let after = &text[at + 1..];
        let next = after.trim_start();
        next.is_empty()
            || (next.len() < after.len()
                && next.starts_with(|c: char| {
                    c.is_ascii_uppercase() || c.is_ascii_digit() || "\u{201c}\"'`(".contains(c)
                }))
    };
    let stop = text
        .match_indices(['.', '!', '?', ':'])
        .find(|(at, _)| ends(*at));
    match stop {
        None => (text, ""),
        Some((at, sign)) => {
            let name = at + usize::from(sign == "!" || sign == "?");
            (&text[..name], text[at + 1..].trim())
        }
    }
}

/// `1 file`, `1,204 files`.
pub fn plural(n: usize, one: &str, many: &str) -> String {
    let digits = n.to_string();
    let mut told = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            told.push(',');
        }
        told.push(digit);
    }
    format!("{told} {}", if n == 1 { one } else { many })
}

/// Files, each once whatever its path is written as.
#[derive(Default)]
struct Files {
    list: Vec<FileChange>,
    /// Where the files of each name stand in `list`.
    by_name: HashMap<String, Vec<usize>>,
}

/// The name of a file, and the folder it is in, if the path says.
fn name_and_folder(path: &str) -> (&str, Option<&str>) {
    let mut parts = path.rsplit(['/', '\\']);
    let name = parts.next().unwrap_or_default();
    (name, parts.next().filter(|folder| *folder != "."))
}

impl Files {
    fn add(&mut self, change: &FileChange) {
        let (name, folder) = name_and_folder(&change.path);
        let same = |at: &&usize| {
            let have = &self.list[**at].path;
            // Many files share a name (`mod.rs`): their folder tells first.
            let near = match (name_and_folder(have).1, folder) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            };
            near && same_file(have, &change.path)
        };
        let known = self.by_name.get(name);
        match known.and_then(|all| all.iter().find(same).copied()) {
            Some(at) => {
                self.list[at].added += change.added;
                self.list[at].removed += change.removed;
            }
            None => {
                let all = self.by_name.entry(name.to_string()).or_default();
                all.push(self.list.len());
                self.list.push(change.clone());
            }
        }
    }
}

/// A step while its calls are gathered.
struct Draft<'i, 'a> {
    id: String,
    name: String,
    from: NameFrom,
    why: String,
    /// How the plan has it; `None` for a step that is none of its points.
    point: Option<PointState>,
    calls: Vec<&'i Call<'a>>,
}

impl Draft<'_, '_> {
    fn finish(self, state: StepState) -> Step {
        let mut step = Step {
            id: self.id,
            name: self.name,
            from: self.from,
            why: self.why,
            state,
            searches: 0,
            reads: 0,
            pages: 0,
            changed: Vec::new(),
            count: 0,
            exact: true,
            ran: Vec::new(),
            used: Vec::new(),
            helpers: Vec::new(),
            now: None,
            calls: Vec::new(),
        };
        let mut files = Files::default();
        // Two calls that left names out may have left out the same ones.
        let (mut changing, mut cut) = (0, false);
        for call in self.calls {
            call.files.iter().for_each(|file| files.add(file));
            let whole = call.files.len() + call.more as usize;
            changing += usize::from(whole > 0);
            cut |= call.more > 0;
            step.count = step.count.max(whole);
            if call.state == CallState::Going {
                step.now = Some(call.id.to_string());
            }
            // Helpers that one call started have its id in common.
            if step.calls.last().is_none_or(|last| last != call.id) {
                step.calls.push(call.id.to_string());
            }
            match call.kind {
                CallKind::Search => step.searches += 1,
                CallKind::Read => step.reads += 1,
                CallKind::Fetch => step.pages += 1,
                CallKind::Change => {}
                CallKind::Run => {
                    let command = call.what.split_whitespace().collect::<Vec<_>>().join(" ");
                    let at = step.ran.iter().position(|ran| ran.command == command);
                    let at = at.unwrap_or_else(|| {
                        step.ran.push(Ran {
                            command,
                            failed: 0,
                            last: call.state,
                            runs: Vec::new(),
                        });
                        step.ran.len() - 1
                    });
                    let ran = &mut step.ran[at];
                    ran.failed += usize::from(call.state == CallState::Failed);
                    ran.last = call.state;
                    ran.runs.push(call.id.to_string());
                }
                CallKind::Helper => {
                    let helper = (call.id.to_string(), call.what.to_string(), call.state);
                    step.helpers.push(helper);
                }
                CallKind::Other => {
                    if !step.used.iter().any(|name| *name == call.what) {
                        step.used.push(call.what.to_string());
                    }
                }
            }
        }
        step.changed = files.list;
        if cut {
            step.count = step.count.max(step.changed.len());
            step.exact = changing == 1;
        } else {
            step.count = step.changed.len();
        }
        if step.name.is_empty() {
            step.name = step.did();
        }
        step
    }
}

/// The steps of one turn, from its log.
pub fn cut_steps(items: &[Item], end: TurnEnd) -> Vec<Step> {
    let mut drafts: Vec<Draft> = Vec::new();
    let mut by_point: HashMap<&str, usize> = HashMap::new();
    // The plan as it stands, the point a call belongs to, and what the agent
    // said since the last thing it did.
    let mut plan: &[Point] = &[];
    let mut finished: Option<&str> = None;
    let mut said = String::new();
    let mut last: Option<usize> = None;
    for item in items {
        let call = match item {
            Item::Say(text) => {
                let words = plain(text);
                if !said.is_empty() && !words.is_empty() {
                    said.push(' ');
                }
                said.push_str(&words);
                continue;
            }
            Item::Plan(points) => {
                let was = |text| {
                    plan.iter()
                        .any(|p| p.text == text && p.state == PointState::Done)
                };
                let mut done = points.iter().filter(|p| p.state == PointState::Done);
                finished = done
                    .clone()
                    .rfind(|p| !was(p.text))
                    .or_else(|| done.rfind(|p| finished == Some(p.text)))
                    .map(|p| p.text);
                plan = points;
                continue;
            }
            Item::Call(call) => call,
        };
        let active = plan.iter().find(|p| p.state == PointState::Active);
        let at = match active.map(|p| p.text).or(finished) {
            Some(point) => {
                let at = *by_point.entry(point).or_insert_with(|| {
                    drafts.push(Draft {
                        id: format!("point:{point}"),
                        name: point.to_string(),
                        from: NameFrom::Plan,
                        why: String::new(),
                        point: Some(PointState::Done),
                        calls: Vec::new(),
                    });
                    drafts.len() - 1
                });
                // When it had no words at first, the first that come are why.
                if drafts[at].why.is_empty() {
                    drafts[at].why = clip(&said, WHY_MAX);
                }
                at
            }
            None => match last {
                Some(at) if said.is_empty() && drafts[at].point.is_none() => at,
                _ => {
                    let (name, rest) = first_sentence(&said);
                    let short = clip(name, NAME_MAX);
                    // A name that was cut stands under it in full.
                    let rest = if short == name { rest } else { &said };
                    drafts.push(Draft {
                        id: format!("call:{}", call.id),
                        name: short,
                        from: if said.is_empty() {
                            NameFrom::Did
                        } else {
                            NameFrom::Words
                        },
                        why: clip(rest, WHY_MAX),
                        point: None,
                        calls: Vec::new(),
                    });
                    drafts.len() - 1
                }
            },
        };
        drafts[at].calls.push(call);
        last = Some(at);
        said.clear();
    }

    // What stood before the plan or left it, then the plan's own order.
    let mut order: Vec<Draft> = Vec::new();
    let mut points: HashMap<String, Draft> = HashMap::new();
    for draft in drafts {
        if draft.point.is_some() && plan.iter().any(|p| p.text == draft.name) {
            points.insert(draft.name.clone(), draft);
        } else {
            order.push(draft);
        }
    }
    let before = order.len();
    for point in plan {
        if order[before..].iter().any(|draft| draft.name == point.text) {
            continue;
        }
        let draft = points.remove(point.text).unwrap_or_else(|| Draft {
            id: format!("point:{}", point.text),
            name: point.text.to_string(),
            from: NameFrom::Plan,
            why: String::new(),
            point: None,
            calls: Vec::new(),
        });
        order.push(Draft {
            point: Some(point.state),
            ..draft
        });
    }

    let active = |draft: &Draft| draft.point == Some(PointState::Active);
    let newest = order.iter().rposition(|draft| !draft.calls.is_empty());
    let working = order
        .iter()
        .position(active)
        .or(newest)
        .filter(|_| end == TurnEnd::Running);
    let over = match end {
        TurnEnd::Failed => Some(StepState::Failed),
        TurnEnd::Stopped => Some(StepState::Stopped),
        TurnEnd::Running | TurnEnd::Done => None,
    };
    let steps = order.into_iter().enumerate().map(|(at, draft)| {
        let state = match draft.point {
            _ if working == Some(at) => StepState::Working,
            Some(PointState::Next) if draft.calls.is_empty() => StepState::Next,
            Some(PointState::Active) => over.unwrap_or(StepState::Stopped),
            Some(PointState::Blocked) => StepState::Stopped,
            Some(PointState::Next | PointState::Done) => StepState::Done,
            None if newest == Some(at) => over.unwrap_or(StepState::Done),
            None => StepState::Done,
        };
        draft.finish(state)
    });
    steps.collect()
}

impl Step {
    /// What it did, for a step with no words of its own: `Changed 118 files`.
    fn did(&self) -> String {
        if self.count > 0 {
            let least = if self.exact { "" } else { "at least " };
            let files = plural(self.count, "file", "files");
            return format!("Changed {least}{files}");
        }
        match (&self.ran[..], &self.helpers[..], &self.used[..]) {
            ([one], ..) => clip(&format!("Ran {}", one.command), NAME_MAX),
            ([_, ..], ..) => format!("Ran {}", plural(self.ran.len(), "command", "commands")),
            (_, [_, ..], _) => {
                let count = plural(self.helpers.len(), "helper", "helpers");
                format!("Started {count}")
            }
            (.., [_, ..]) => format!("Used {}", plural(self.used.len(), "tool", "tools")),
            _ => "Looked around".into(),
        }
    }

    /// `4 searches, 17 files read`; empty when it did not look.
    pub fn looked_line(&self) -> String {
        [
            (self.searches, "search", "searches"),
            (self.reads, "file read", "files read"),
            (self.pages, "page opened", "pages opened"),
        ]
        .into_iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, one, many)| plural(n, one, many))
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Commands that failed and were not run again with success.
    pub fn not_fixed(&self) -> usize {
        let failed = |ran: &&Ran| ran.last == CallState::Failed;
        self.ran.iter().filter(failed).count()
    }

    /// The commands in few rows: one or two by name, more as a count.
    pub fn ran_lines(&self) -> Vec<String> {
        if self.ran.len() <= 2 {
            return self.ran.iter().map(Ran::line).collect();
        }
        let count = plural(self.ran.len(), "command", "commands");
        match self.not_fixed() {
            0 => vec![count],
            n => vec![format!("{count}, {n} failed")],
        }
    }

    /// `2 helpers, 1 working`; empty when it started none.
    pub fn helpers_line(&self) -> String {
        let going = |helper: &&(_, _, CallState)| helper.2 == CallState::Going;
        match (
            self.helpers.len(),
            self.helpers.iter().filter(going).count(),
        ) {
            (0, _) => String::new(),
            (n, 0) => plural(n, "helper", "helpers"),
            (n, going) => format!("{}, {going} working", plural(n, "helper", "helpers")),
        }
    }
}

impl Ran {
    /// What came of it: `3 times: 2 failed, last passed`. Empty for one that
    /// ran once and passed.
    pub fn result(&self) -> String {
        let (times, failed) = (self.runs.len(), self.failed);
        if times == 1 {
            return match self.last {
                CallState::Ok => "",
                CallState::Going => "running",
                CallState::Failed => "failed",
                CallState::Refused => "you said no",
                CallState::Stopped => "stopped",
            }
            .into();
        }
        let told = match times {
            2 => "twice".to_string(),
            n => format!("{n} times"),
        };
        match self.last {
            CallState::Going if failed > 0 => format!("{told}: {failed} failed, running again"),
            CallState::Going => format!("{told}, running again"),
            CallState::Refused => format!("{told}: you said no to the last"),
            CallState::Stopped => format!("{told}: the last one was stopped"),
            _ if failed == 0 => told,
            _ if failed == times => format!("{told}, failed each time"),
            CallState::Ok => format!("{told}: {failed} failed, last passed"),
            CallState::Failed => format!("{told}: last one failed"),
        }
    }

    /// The command and what came of it.
    pub fn line(&self) -> String {
        format!("{} {}", self.command, self.result())
            .trim_end()
            .to_string()
    }
}

/// `Step 3 of 5`, `5 steps`, or `Step 3` where the agent made no plan.
pub fn where_line(steps: &[Step]) -> String {
    let working = |step: &Step| step.state == StepState::Working;
    match steps.iter().position(working) {
        None => plural(steps.len(), "step", "steps"),
        Some(at) if steps.iter().any(|step| step.from == NameFrom::Plan) => {
            format!("Step {} of {}", at + 1, steps.len())
        }
        Some(at) => format!("Step {}", at + 1),
    }
}

/// The files that `steps` changed together, each once, how many there are at
/// least, and whether that is all of them. The names may be fewer.
pub fn changed_by(steps: &[Step]) -> (Vec<FileChange>, usize, bool) {
    let mut files = Files::default();
    let changing: Vec<&Step> = steps.iter().filter(|step| step.count > 0).collect();
    let named = changing.iter().flat_map(|step| &step.changed);
    named.for_each(|file| files.add(file));
    let most = changing.iter().map(|step| step.count).max().unwrap_or(0);
    let count = files.list.len().max(most);
    let exact = match &changing[..] {
        [one] => one.exact,
        // Two that left names out may have left out the same ones.
        many => many.iter().all(|step| step.changed.len() == step.count),
    };
    (files.list, count, exact)
}

/// The steps that changed `path`, counted from one.
pub fn steps_of_file(path: &str, steps: &[Step]) -> Vec<usize> {
    let touched = |step: &Step| step.changed.iter().any(|file| same_file(&file.path, path));
    let numbered = steps.iter().enumerate();
    numbered
        .filter(|(_, step)| touched(step))
        .map(|(at, _)| at + 1)
        .collect()
}

// ---- from Teumi's log --------------------------------------------------------

/// What a tool's call is to its step. The kinds are the ones an ACP client is
/// told (teumi-cli `acp_steps::kind`), so both apps count the same.
pub fn call_kind(tool: &str) -> CallKind {
    match tool {
        "bash" | "verify" | "diagnostics" | "interact" => CallKind::Run,
        "read" | "read_minified" => CallKind::Read,
        "edit" | "edit_lines" | "write" | "replace" => CallKind::Change,
        "grep" | "glob" | "explore" | "memory_search" | "tool_search" => CallKind::Search,
        "webfetch" | "web_search" => CallKind::Fetch,
        "delegate" => CallKind::Helper,
        _ => CallKind::Other,
    }
}

fn call_of(event: &ToolEvent, running: bool) -> Call<'_> {
    let kind = call_kind(&event.name);
    let title = event.command.as_deref().or(event.title.as_deref());
    let what = match (kind, title) {
        (CallKind::Other, _) | (_, None) => {
            let name = event.name.strip_prefix("mcp__").unwrap_or(&event.name);
            Cow::from(name.replace("__", " "))
        }
        (_, Some(title)) => Cow::from(title),
    };
    let state = match event.done {
        true if refused(event) => CallState::Refused,
        true if step_failed(event) => CallState::Failed,
        true => CallState::Ok,
        false if running => CallState::Going,
        false => CallState::Stopped,
    };
    let did = !event.is_error;
    Call {
        id: event.call_id.as_deref().unwrap_or_default(),
        kind,
        what,
        state,
        files: if did { &event.files } else { &[] },
        more: if did { event.more_files } else { 0 },
    }
}

/// The calls of one answer, and between them each of `plans` where the call
/// that wrote it stands.
fn add_calls<'a>(
    out: &mut Vec<Item<'a>>,
    events: &'a [ToolEvent],
    plans: &mut VecDeque<Item<'a>>,
    running: bool,
) {
    for event in events {
        if event.name != "plan" {
            let call = call_of(event, running);
            for (nth, name) in event.helpers.iter().enumerate() {
                let files = if nth == 0 { call.files } else { &[] };
                out.push(Item::Call(Call {
                    what: Cow::from(name.as_str()),
                    files,
                    ..call.clone()
                }));
            }
            if event.helpers.is_empty() {
                out.push(Item::Call(call));
            }
        } else if event.done && !event.is_error {
            out.extend(plans.pop_front());
        }
    }
}

/// A turn's log in the order its calls began.
///
/// The results of one answer reach the log together, after every plan that a
/// call among them wrote. So a plan waits for its own call: what was called
/// before that belongs to the point before.
fn turn_items<'a>(
    entries: impl IntoIterator<Item = &'a TranscriptEntry>,
    live: &'a [ToolEvent],
    running: bool,
) -> Vec<Item<'a>> {
    let mut out: Vec<Item> = Vec::new();
    let mut plans: VecDeque<Item> = VecDeque::new();
    for entry in entries {
        match entry {
            TranscriptEntry::Assistant { text } => {
                out.extend(plans.drain(..));
                out.push(Item::Say(text));
            }
            TranscriptEntry::Plan { items } => {
                let points = items.iter().map(|item| Point {
                    text: &item.text,
                    state: match item.status.as_str() {
                        "done" => PointState::Done,
                        "active" => PointState::Active,
                        "blocked" => PointState::Blocked,
                        _ => PointState::Next,
                    },
                });
                plans.push_back(Item::Plan(points.collect()));
            }
            TranscriptEntry::ToolSummary { events, .. } => {
                add_calls(&mut out, events, &mut plans, running)
            }
            _ => {}
        }
    }
    add_calls(&mut out, live, &mut plans, running);
    out.extend(plans);
    out
}

/// A turn as its steps need it: what it was asked, and what it did since.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Turn {
    /// The user's words. Empty for work that came before any.
    pub said: String,
    /// The agent's words, its plans and its calls, in order.
    pub entries: Vec<TranscriptEntry>,
    /// How it ended, when that was not well.
    pub ended: Option<TurnEnd>,
}

impl Turn {
    /// The id of its first call, which tells it from the other turns.
    pub fn id(&self) -> Option<&str> {
        self.entries.iter().find_map(|entry| match entry {
            TranscriptEntry::ToolSummary { events, .. } => {
                events.iter().find_map(|event| event.call_id.as_deref())
            }
            _ => None,
        })
    }

    pub fn steps(&self, live: &[ToolEvent], running: bool) -> Vec<Step> {
        let end = match running {
            true => TurnEnd::Running,
            false => self.ended.unwrap_or(TurnEnd::Done),
        };
        turn_steps(&self.entries, live, end)
    }
}

/// The turns of a session, for the panel: a transcript entry goes to the turn
/// it belongs to. A message that a run at work took along starts none.
#[derive(Clone, Debug, Default)]
pub struct Turns {
    pub list: Vec<Arc<Turn>>,
}

/// The most turns that are kept; the oldest go first.
const TURNS_MAX: usize = 200;

impl Turns {
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a TranscriptEntry>) -> Self {
        let mut turns = Self::default();
        entries.into_iter().for_each(|entry| turns.add(entry));
        turns
    }

    pub fn add(&mut self, entry: &TranscriptEntry) {
        match entry {
            // The turn that the message seemed to start is the one before.
            TranscriptEntry::Steered => {
                let begun = self.list.last().is_some_and(|turn| turn.entries.is_empty());
                if begun && self.list.len() > 1 {
                    self.list.pop();
                }
            }
            TranscriptEntry::Task { text } => {
                self.list.push(Arc::new(Turn {
                    said: text.clone(),
                    ..Turn::default()
                }));
                let over = self.list.len().saturating_sub(TURNS_MAX);
                self.list.drain(..over);
            }
            TranscriptEntry::Assistant { .. }
            | TranscriptEntry::Plan { .. }
            | TranscriptEntry::ToolSummary { .. } => {
                if self.list.is_empty() {
                    self.list.push(Arc::default());
                }
                if let Some(turn) = self.list.last_mut() {
                    Arc::make_mut(turn).entries.push(entry.clone());
                }
            }
            _ => {}
        }
    }

    /// The newest turn is over, and not well.
    pub fn end(&mut self, how: TurnEnd) {
        if let Some(turn) = self.list.last_mut() {
            Arc::make_mut(turn).ended = Some(how);
        }
    }
}

/// The steps of the turn that `entries` hold, and `live` the calls of it that
/// are not among them yet.
pub fn turn_steps<'a>(
    entries: impl IntoIterator<Item = &'a TranscriptEntry>,
    live: &'a [ToolEvent],
    end: TurnEnd,
) -> Vec<Step> {
    cut_steps(&turn_items(entries, live, end == TurnEnd::Running), end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, id: &str) -> ToolEvent {
        ToolEvent {
            name: name.into(),
            call_id: Some(id.into()),
            title: Some(id.into()),
            done: true,
            ..ToolEvent::default()
        }
    }

    fn group(events: Vec<ToolEvent>) -> TranscriptEntry {
        TranscriptEntry::ToolSummary {
            line: String::new(),
            events,
        }
    }

    fn plan(points: &[(&str, &str)]) -> TranscriptEntry {
        let item = |(text, status): &(&str, &str)| teumi_types::PlanItem {
            text: text.to_string(),
            done_criteria: String::new(),
            status: status.to_string(),
        };
        TranscriptEntry::Plan {
            items: points.iter().map(item).collect(),
        }
    }

    fn ran(step: &Step) -> Vec<&str> {
        step.ran.iter().map(|ran| ran.command.as_str()).collect()
    }

    #[test]
    fn a_call_beside_the_plan_belongs_to_the_point_it_was_made_under() {
        // One answer ran the tests, ticked the point off and built the docs.
        // The log has the plan first, then the three results.
        let entries = [
            plan(&[("Fix it", "active"), ("Write docs", "pending")]),
            group(vec![event("plan", "p1")]),
            plan(&[("Fix it", "done"), ("Write docs", "active")]),
            group(vec![
                event("bash", "cargo test"),
                event("plan", "p2"),
                event("bash", "mkdocs"),
            ]),
        ];
        let steps = turn_steps(&entries, &[], TurnEnd::Running);
        assert_eq!(ran(&steps[0]), ["cargo test"]);
        assert_eq!(ran(&steps[1]), ["mkdocs"]);
        assert_eq!(steps[1].state, StepState::Working);
        assert_eq!(where_line(&steps), "Step 2 of 2");
    }

    #[test]
    fn a_message_that_the_run_took_along_starts_no_turn() {
        let said = |text: &str| TranscriptEntry::Task { text: text.into() };
        let mut turns = Turns::of(&[
            said("do it"),
            group(vec![event("bash", "a")]),
            said("the other one"),
            TranscriptEntry::Steered,
            group(vec![event("bash", "b")]),
        ]);
        assert_eq!(turns.list.len(), 1);
        assert_eq!(turns.list[0].id(), Some("a"));
        assert_eq!(turns.list[0].steps(&[], false)[0].calls, ["a", "b"]);
        turns.add(&said("next"));
        turns.add(&group(vec![event("bash", "c")]));
        turns.end(TurnEnd::Failed);
        assert_eq!(turns.list[1].said, "next");
        let steps = turns.list[1].steps(&[], false);
        assert_eq!(steps[0].state, StepState::Failed);
    }

    #[test]
    fn each_helper_of_a_call_has_its_own_name() {
        let helpers = |args| crate::steps::helpers("delegate", &args);
        let several = serde_json::json!({"tasks": [
            {"task": "Look at\nit", "description": "Read  it"},
            {"task": "Count the crates\nall of them"},
        ]});
        assert_eq!(helpers(several.clone()), ["Read it", "Count the crates"]);
        assert_eq!(helpers(serde_json::json!({"task": "Do it"})), ["Do it"]);
        let call = ToolEvent {
            helpers: helpers(several),
            ..event("delegate", "d")
        };
        let steps = turn_steps(&[group(vec![call])], &[], TurnEnd::Done);
        assert_eq!(steps[0].name, "Started 2 helpers");
        assert_eq!(steps[0].helpers[1].1, "Count the crates");
        assert_eq!(steps[0].calls, ["d"]);
    }

    #[test]
    fn a_running_call_is_what_the_step_does_now() {
        let entries = [plan(&[("Fix it", "active")])];
        let going = ToolEvent {
            done: false,
            ..event("bash", "make")
        };
        let live = [event("plan", "p"), going];
        let steps = turn_steps(&entries, &live, TurnEnd::Running);
        assert_eq!(steps[0].now.as_deref(), Some("make"));
        assert_eq!(steps[0].ran_lines(), ["make running"]);
        // The same call in a turn that was stopped does not go on.
        let steps = turn_steps(&entries, &live, TurnEnd::Stopped);
        assert_eq!(steps[0].state, StepState::Stopped);
        assert_eq!(steps[0].now, None);
        assert_eq!(steps[0].ran_lines(), ["make stopped"]);
    }

    #[test]
    fn a_count_that_is_short_says_so_and_a_no_is_no_failure() {
        let file = |path: &str| FileChange {
            path: path.into(),
            added: 1,
            removed: 0,
        };
        let sweep = ToolEvent {
            files: vec![file("/w/src/a.rs"), file("src/a.rs"), file("b/a.rs")],
            more_files: 115,
            ..event("bash", "sed")
        };
        let no = ToolEvent {
            is_error: true,
            output: vec!["denied by the user".into()],
            files: vec![file("c.rs")],
            ..event("bash", "git push")
        };
        let twice = [group(vec![sweep.clone(), sweep.clone()])];
        let name = |entries: &[_]| turn_steps(entries, &[], TurnEnd::Done).remove(0).name;
        assert_eq!(name(&twice), "Changed at least 118 files");
        let entries = [group(vec![sweep, no])];
        let steps = turn_steps(&entries, &[], TurnEnd::Done);
        assert_eq!((steps[0].changed.len(), steps[0].count), (2, 118));
        assert_eq!(steps[0].changed[0].added, 2);
        assert_eq!(steps[0].name, "Changed 118 files");
        assert_eq!(steps[0].not_fixed(), 0);
        assert_eq!(steps[0].ran_lines(), ["sed", "git push you said no"]);
        assert_eq!(steps_of_file("src/a.rs", &steps), [1]);
    }

    #[test]
    fn a_blocked_point_is_stopped_and_one_that_left_the_plan_keeps_its_work() {
        let entries = [
            plan(&[("Old", "active"), ("Never begun", "pending")]),
            group(vec![event("plan", "p1"), event("bash", "a")]),
            plan(&[("New", "blocked"), ("Later", "pending")]),
            group(vec![event("plan", "p2")]),
        ];
        let steps = turn_steps(&entries, &[], TurnEnd::Done);
        let told: Vec<_> = steps.iter().map(|s| (s.name.as_str(), s.state)).collect();
        let want = [
            ("Old", StepState::Done),
            ("New", StepState::Stopped),
            ("Later", StepState::Next),
        ];
        assert_eq!(told, want);
    }

    #[test]
    fn words_lose_their_marks_and_a_name_is_one_sentence() {
        let said =
            "## Now\n- see [the docs](https://e.com) in `auth.rs`\n```sh\nls\n```\n1. **go**";
        assert_eq!(plain(said), "Now see the docs in auth.rs go");
        assert_eq!(plain("a[0] and [x] stay, ``` open"), "a[0] and [x] stay,");
        let (name, rest) = first_sentence("Fix v0.2 in auth.rs first. Then the rest.");
        assert_eq!(
            (name, rest),
            ("Fix v0.2 in auth.rs first", "Then the rest.")
        );
        assert_eq!(first_sentence("Ready? Yes").0, "Ready?");
        assert_eq!(first_sentence("e.g. this one").0, "e.g. this one");
        let long = "word ".repeat(20);
        let cut = clip(long.trim(), 60);
        assert!(
            cut.ends_with("word\u{2026}") && cut.chars().count() <= 60,
            "{cut}"
        );
        assert_eq!(clip(&"\u{e9}".repeat(70), 60).chars().count(), 60);
        assert_eq!(plural(1_204_000, "file", "files"), "1,204,000 files");
    }

    #[test]
    fn a_command_says_what_came_of_all_its_runs() {
        let line = |ends: &[Option<i32>]| {
            let run = |exit: &Option<i32>| ToolEvent {
                exit: *exit,
                done: exit.is_some(),
                ..event("bash", "t")
            };
            let events = [group(ends.iter().map(run).collect())];
            turn_steps(&events, &[], TurnEnd::Running)[0].ran[0].line()
        };
        assert_eq!(line(&[Some(0)]), "t");
        assert_eq!(line(&[Some(0), Some(0)]), "t twice");
        assert_eq!(line(&[Some(1), Some(1)]), "t twice, failed each time");
        assert_eq!(line(&[Some(0), Some(1)]), "t twice: last one failed");
        assert_eq!(
            line(&[Some(1), Some(2), None]),
            "t 3 times: 2 failed, running again"
        );
    }
}
