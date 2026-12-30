//! The rows of the panel, of the page behind Ctrl+T, of one file, and the
//! line above the message box. The list grows with the steps, never with the
//! files: those are folded, and shown a few at a time.

use teumi_mobile_core::view::{AgentRowView, FilePage};
use teumi_types::AgentState;
use teumi_view::filekinds::{looks_first, reading_order, FileKind, Swap, WorkFile, WorkLine};
use teumi_view::steps::{step_failed, step_result, step_words};
use teumi_view::worksteps::{
    call_kind, plural, where_line, CallKind, CallState, NameFrom, Ran, Step, StepState,
};
use teumi_view::{last_output, live_output, terminal_text, ToolEvent};

use super::ink::{Band, Ink};
use super::row::{clip_text, gap, row, runs_width, t, width, wrap, wrapped, Row, Run};
use super::talk::{self, step_end};
use super::work::{
    self, earlier_key, helper_key, step_key, turn_key, Count, Model, State, StepAt, Tab, TurnView,
    WorkStep, FIRST,
};
use crate::chat::UiAction;

/// Rows of a list before the rest is one row.
const PART: usize = 20;
/// More steps than this, and the oldest fold.
const STEPS: usize = 12;
/// More helpers than this in a step, and they are one row.
const HELPERS: usize = 4;
/// From here a row has room for more than its first words.
const WIDE: usize = 60;
/// Columns before what a row inside a step says.
const LABEL: usize = 11;
/// Lines between two changed ones that leave a blank row.
const NEAR: u32 = 6;

/// A row and how deep it is, for ← to close what it is in.
#[derive(Clone, Debug, Default)]
pub struct Line {
    pub row: Row,
    pub level: u8,
}

impl Line {
    /// What the row does.
    pub fn step(&self) -> Option<&WorkStep> {
        match &self.row.hit {
            Some(UiAction::Work(step)) => Some(step),
            _ => None,
        }
    }
}

/// A list, and the rows of it to have in sight.
#[derive(Clone, Debug, Default)]
pub struct List {
    pub rows: Vec<Line>,
    pub focus: (usize, usize),
}

impl List {
    fn add(&mut self, level: u8, row: Row) {
        self.rows.push(Line { row, level });
    }
}

/// `1,204`.
fn num(n: usize) -> String {
    let told = plural(n, "", "");
    told.trim_end().to_string()
}

fn chevron(open: bool) -> Run {
    t(if open { "\u{2304}" } else { "\u{203a}" }).muted()
}

fn hit(step: WorkStep) -> UiAction {
    UiAction::Work(step)
}

/// `+6,049 −4,520`.
pub fn counts(added: u32, removed: u32) -> Vec<Run> {
    let mut out = Vec::new();
    if added > 0 {
        out.push(t(format!("+{}", num(added as usize))).ink(Ink::Good));
    }
    if removed > 0 {
        let gap = if out.is_empty() { "" } else { " " };
        out.push(t(format!("{gap}\u{2212}{}", num(removed as usize))).ink(Ink::Bad));
    }
    out
}

/// The end of a long path says which file it is.
pub fn path_end(path: &str, cols: usize) -> String {
    let path = terminal_text(path);
    if width(&path) <= cols {
        return path.into_owned();
    }
    let mut from = path.len();
    let mut used = 1;
    for (at, c) in path.char_indices().rev() {
        used += width(c.encode_utf8(&mut [0; 4]));
        if used > cols {
            break;
        }
        from = at;
    }
    format!("\u{2026}{}", &path[from..])
}

fn mark(state: StepState, spinner: &str) -> Run {
    match state {
        StepState::Working => t(format!("{spinner} ")).gold(),
        StepState::Done => t("\u{2713} ").ink(Ink::Good),
        StepState::Failed => t("\u{2717} ").ink(Ink::Bad),
        StepState::Stopped => t("\u{25a0} ").muted(),
        StepState::Next => t("  "),
    }
}

/// The rows of the tab that is open.
pub fn list(model: &Model, state: &State, cols: usize, spinner: &str) -> List {
    let of = Of { model, state, cols: cols.max(12), spinner, parent: None };
    match state.tab {
        Tab::Steps => of.turns(),
        Tab::Files => of.files(),
    }
}

/// What the rows are made of and for.
struct Of<'a> {
    model: &'a Model,
    state: &'a State,
    cols: usize,
    spinner: &'a str,
    /// The helper whose steps these are.
    parent: Option<&'a str>,
}

impl Of<'_> {
    fn open(&self, key: &str) -> bool {
        self.state.is_open(key, self.model)
    }

    // ---- the steps ----------------------------------------------------------

    /// The earlier turns, one row each, and the steps of the newest.
    fn turns(&self) -> List {
        let mut out = List::default();
        let Some((newest, earlier)) = self.model.turns.split_last() else {
            let nothing = "What it does shows up here, step by step.";
            for line in wrapped(&[t(nothing).muted()], self.cols, 0) {
                out.add(0, line);
            }
            return out;
        };
        for turn in earlier {
            let key = turn_key(&turn.key);
            let open = self.open(&key);
            let count = [t(format!("{} ", turn.steps.len())).muted(), chevron(open)];
            let said = if turn.said.is_empty() { "Before that" } else { &turn.said };
            let said = clip_text(said, self.cols.saturating_sub(runs_width(&count) + 1));
            out.add(0, row([t(said).muted()]).right(count).hit(hit(WorkStep::Fold(key))));
            if open {
                self.steps(turn, 1, &mut out);
                out.add(1, gap());
            }
        }
        if !earlier.is_empty() && !out.rows.last().is_some_and(|line| line.row.is_blank()) {
            out.add(0, gap());
        }
        let from = out.rows.len();
        let focus = self.steps(newest, 0, &mut out);
        out.focus = focus.unwrap_or((from, out.rows.len()));
        out
    }

    /// The steps of a turn. Gives back where the one to look at stands.
    fn steps(&self, turn: &TurnView, level: u8, out: &mut List) -> Option<(usize, usize)> {
        let mut focus = None;
        let done = |step: &Step| step.state == StepState::Done;
        let over = turn.steps.iter().take_while(|step| done(step)).count();
        let hidden = turn.steps.len().saturating_sub(STEPS).min(over);
        if hidden > 1 {
            let key = earlier_key(&turn.key);
            let open = self.open(&key);
            let text = t(format!("  {}", plural(hidden, "earlier step", "earlier steps"))).muted();
            out.add(level, row([text]).right([chevron(open)]).hit(hit(WorkStep::Fold(key))));
            if open {
                for step in &turn.steps[..hidden] {
                    self.step(turn, step, level + 1, out);
                }
            }
        }
        let from = if hidden > 1 { hidden } else { 0 };
        let current = turn.current().map(|step| step.id.as_str());
        for step in turn.steps.iter().skip(from) {
            let at = out.rows.len();
            self.step(turn, step, level, out);
            if current == Some(&step.id) {
                focus = Some((at, out.rows.len()));
            }
        }
        focus
    }

    fn step(&self, turn: &TurnView, step: &Step, level: u8, out: &mut List) {
        let name = terminal_text(&step.name);
        if step.state == StepState::Next {
            for line in wrap(&[t(&*name).muted()], self.cols.saturating_sub(3)) {
                out.add(level, row(line).pad(2));
            }
            return;
        }
        let key = step_key(&turn.key, &step.id);
        let open = self.open(&key);
        let count = turn.step_count(step);
        let failed = step.not_fixed();
        let mut right = Vec::new();
        if failed > 0 && !open {
            right.push(t(format!("{failed} failed ")).ink(Ink::Bad));
        }
        // A name that says how many it changed says it once.
        if count.files > 0 && step.from != NameFrom::Did {
            let least = if count.least { "+" } else { "" };
            right.push(t(format!("{}{least} ", num(count.files))).muted());
        }
        right.push(chevron(open));
        let band = if open { Band::Soft } else { Band::None };
        let action = || hit(WorkStep::Fold(key.clone()));
        let text = if open { t(&*name).bold() } else { t(&*name) };
        let room = self.cols.saturating_sub(runs_width(&right) + 3).max(8);
        for (at, line) in wrap(&[text], room).into_iter().enumerate() {
            let mut runs = vec![if at == 0 { mark(step.state, self.spinner) } else { t("  ") }];
            runs.extend(line);
            let right = if at == 0 { std::mem::take(&mut right) } else { Vec::new() };
            out.add(level, row(runs).right(right).on(band).hit(action()));
        }
        if open {
            self.inside(turn, step, level + 1, out);
        }
    }

    /// `  ran      cargo test          3 times ›` and what it opens to.
    fn part(&self, label: &str, said: Vec<Run>, right: Vec<Run>) -> Row {
        let mut runs = vec![t(format!("  {label:<9}")).muted()];
        runs.extend(said);
        row(runs).right(right).on(Band::Soft)
    }

    /// Why the step was done, and one row for each kind of tool.
    fn inside(&self, turn: &TurnView, step: &Step, level: u8, out: &mut List) {
        let room = self.cols.saturating_sub(LABEL + 2).max(8);
        let wide = self.cols > WIDE;
        let base = step_key(&turn.key, &step.id);
        let soft = |row: Row| row.on(Band::Soft);
        let why = match step.why.as_str() {
            "" if step.from == NameFrom::Words => None,
            "" => Some("No reason given".to_string()),
            why => Some(terminal_text(why).into_owned()),
        };
        for line in why.iter().flat_map(|why| wrap(&[t(why).muted()], self.cols.saturating_sub(3)))
        {
            out.add(level, soft(row(line).pad(2)));
        }
        let looked = step.looked_line();
        if !looked.is_empty() {
            let key = format!("{base}:looked");
            let open = self.open(&key);
            let looked = if wide { looked.as_str() } else { looked.trim_end_matches(" read") };
            let said = vec![t(clip_text(looked, room))];
            let line = self.part("looked", said, vec![chevron(open)]);
            out.add(level, line.hit(hit(WorkStep::Fold(key.clone()))));
            if open {
                let kinds = [CallKind::Search, CallKind::Read, CallKind::Fetch];
                self.calls(turn, step, &kinds, &key, level + 1, out);
            }
        }
        let count = turn.step_count(step);
        if count.files > 0 {
            let at: StepAt = (turn.key.clone(), step.id.clone());
            // A helper's own files are not told apart from the others.
            let known = self.model.turns.iter().any(|known| known.key == turn.key);
            let folded = count.read.map_or(0, |read| count.files.saturating_sub(read));
            let said = match count.read {
                Some(read) => format!("{} to read", num(read)),
                None if count.least => {
                    format!("{} and more, not listed", plural(count.files, "file", "files"))
                }
                None => plural(count.files, "file", "files"),
            };
            let mut right = Vec::new();
            if folded > 0 {
                right.push(t(format!("{} folded ", num(folded))).muted());
            }
            if wide || right.is_empty() && !count.least {
                right.extend(counts(count.added, count.removed));
                right.push(t(" "));
            }
            if known {
                right.push(chevron(false));
            }
            let line = self.part("changed", vec![t(said)], right);
            let line = if known { line.hit(hit(WorkStep::Files(Some(at)))) } else { line };
            out.add(level, line);
        }
        self.ran(turn, step, level, out);
        if !step.used.is_empty() {
            let key = format!("{base}:used");
            let open = self.open(&key);
            let said = vec![t(clip_text(&terminal_text(&step.used.join(", ")), room))];
            let line = self.part("used", said, vec![chevron(open)]);
            out.add(level, line.hit(hit(WorkStep::Fold(key.clone()))));
            if open {
                self.calls(turn, step, &[CallKind::Other], &key, level + 1, out);
            }
        }
        self.helpers(turn, step, level, out);
        self.now(turn, step, level, out);
    }

    /// The call that goes on. A command opens to what it prints.
    fn now(&self, turn: &TurnView, step: &Step, level: u8, out: &mut List) {
        let Some(event) = step.now.as_deref().and_then(|id| turn.event(id)) else { return };
        let (verb, what) = step_words(event);
        let command = call_kind(&event.name) == CallKind::Run;
        let what = if command { what } else { format!("{verb} {what}") };
        let mut right = vec![step_end(event)];
        let id = event.call_id.as_deref().unwrap_or_default();
        let ran = step.ran.iter().find(|ran| ran.runs.iter().any(|run| run == id));
        // The key of its command's row, so that it stays open once it is done.
        let key = ran.map(|ran| run_key(turn, step, ran));
        let open = key.as_ref().is_some_and(|key| self.open(key));
        if key.is_some() {
            right.extend([t(" "), chevron(open)]);
        }
        let room = self.cols.saturating_sub(LABEL + runs_width(&right) + 1).max(8);
        let mut line = self.part("now", vec![t(clip_text(&terminal_text(&what), room))], right);
        line.hit = key.map(|key| hit(WorkStep::Fold(key)));
        out.add(level, line);
        if open && ran.is_some_and(|ran| ran.runs.len() == 1) {
            for line in self.a_try(event, turn.running, None) {
                out.add(level + 1, line.pad(LABEL).on(Band::Soft));
            }
        }
    }

    /// The commands: one or two by name, more behind their count, and each
    /// opens to its tries.
    fn ran(&self, turn: &TurnView, step: &Step, level: u8, out: &mut List) {
        let room = self.cols.saturating_sub(LABEL + 2).max(8);
        // One that runs for the first time stands in the last row of the step.
        let first_run = |ran: &&Ran| ran.runs.len() == 1 && ran.last == CallState::Going;
        let all: Vec<&Ran> = step.ran.iter().filter(|ran| !first_run(ran)).collect();
        if all.len() <= 2 {
            for (at, ran) in all.into_iter().enumerate() {
                let label = if at == 0 { "ran" } else { "" };
                self.command(turn, step, ran, label, level, out);
            }
            return;
        }
        let key = format!("{}:ran", step_key(&turn.key, &step.id));
        let open = self.open(&key);
        let count = plural(all.len(), "command", "commands");
        let mut said = vec![t(clip_text(&count, room))];
        if let n @ 1.. = step.not_fixed() {
            said.push(t(format!(", {n} failed")).ink(Ink::Bad));
        }
        let line = self.part("ran", said, vec![chevron(open)]);
        out.add(level, line.hit(hit(WorkStep::Fold(key))));
        if open {
            let mut all = all;
            all.sort_by_key(|ran| ran.last != CallState::Failed);
            for ran in all {
                self.command(turn, step, ran, "", level + 1, out);
            }
        }
    }

    fn command(
        &self,
        turn: &TurnView,
        step: &Step,
        ran: &Ran,
        label: &str,
        level: u8,
        out: &mut List,
    ) {
        let key = run_key(turn, step, ran);
        let open = self.open(&key);
        let bad = ran.last == CallState::Failed;
        let said = if self.cols > WIDE {
            ran.result()
        } else {
            match (ran.runs.len(), bad) {
                (1, _) => ran.result(),
                (n, true) => format!("failed {n}x"),
                (n, false) => format!("{n}x"),
            }
        };
        let room = self.cols.saturating_sub(LABEL + width(&said) + 4).max(8);
        let said = t(said).ink(if bad { Ink::Bad } else { Ink::Muted });
        let name = t(clip_text(&terminal_text(&ran.command), room));
        let gap = t(if said.text.is_empty() { "" } else { " " });
        let line = self.part(label, vec![name], vec![said, gap, chevron(open)]);
        out.add(level, line.hit(hit(WorkStep::Fold(key))));
        if !open {
            return;
        }
        // The whole command, where its row had to cut it.
        let command = terminal_text(&ran.command).into_owned();
        if width(&command) > room {
            for line in wrap(&[t(command).muted()], self.cols.saturating_sub(LABEL + 1)) {
                out.add(level + 1, row(line).pad(LABEL).on(Band::Soft));
            }
        }
        let many = ran.runs.len() > 1;
        for (at, id) in ran.runs.iter().enumerate() {
            let Some(event) = turn.event(id) else { continue };
            for line in self.a_try(event, turn.running, many.then_some(at + 1)) {
                out.add(level + 1, line.pad(LABEL).on(Band::Soft));
            }
        }
    }

    /// `✗ failed, try 2` and the last lines that it printed.
    fn a_try(&self, event: &ToolEvent, running: bool, nth: Option<usize>) -> Vec<Row> {
        let word = |mark: &str, said: &str, ink| t(format!("{mark} {said}")).ink(ink);
        let how = match event.done {
            false if running => word(self.spinner, "running", Ink::Gold),
            false => word("\u{25a0}", "stopped", Ink::Muted),
            true if teumi_view::steps::refused(event) => {
                word("\u{25a0}", "you said no", Ink::Muted)
            }
            true if step_failed(event) => word("\u{2717}", "failed", Ink::Bad),
            true => word("\u{2713}", "passed", Ink::Good),
        };
        let nth = nth.map(|n| format!(", try {n}")).unwrap_or_default();
        let end = step_result(event);
        let end =
            if step_failed(event) && !end.is_empty() { format!(", {end}") } else { "".into() };
        let mut out = vec![row([how, t(format!("{nth}{end}")).muted()])];
        let lines = match event.done {
            true => last_output(event),
            false => live_output(event, teumi_view::TOOL_TAIL_KEEP),
        };
        let room = self.cols.saturating_sub(LABEL + 3).max(8);
        for line in lines {
            out.push(row([t(clip_text(&terminal_text(line), room)).muted()]).pad(2));
        }
        out
    }

    /// The calls of some kinds, one row each.
    fn calls(
        &self,
        turn: &TurnView,
        step: &Step,
        kinds: &[CallKind],
        key: &str,
        level: u8,
        out: &mut List,
    ) {
        let events = step.calls.iter().filter_map(|id| turn.event(id));
        let events: Vec<&ToolEvent> =
            events.filter(|event| kinds.contains(&call_kind(&event.name))).collect();
        let shown = self.shown(events.len(), key);
        for event in &events[..shown] {
            let (verb, what) = step_words(event);
            let end = step_end(event);
            let room = self.cols.saturating_sub(LABEL + end.width() + 2).max(8);
            let said = clip_text(terminal_text(&format!("{verb} {what}")).trim_end(), room);
            let line = row([t(said).muted()]).pad(LABEL).right([end, t(" ")]);
            out.add(level, line.on(Band::Soft));
        }
        self.rest(events.len() - shown, key, LABEL, Band::Soft, level, out);
    }

    /// How many rows of a list of `all` are on screen: a row for one more
    /// would take as much room as that one.
    fn shown(&self, all: usize, key: &str) -> usize {
        if all <= PART + 1 || self.state.more.contains(key) {
            all
        } else {
            PART
        }
    }

    fn rest(&self, left: usize, key: &str, pad: usize, band: Band, level: u8, out: &mut List) {
        if left > 0 {
            let text = t(format!("{} more", num(left))).muted();
            let line = row([text]).pad(pad).on(band).hit(hit(WorkStep::More(key.to_string())));
            out.add(level, line);
        }
    }

    fn helpers(&self, turn: &TurnView, step: &Step, level: u8, out: &mut List) {
        let key = format!("{}:helpers", step_key(&turn.key, &step.id));
        let many = step.helpers.len() > HELPERS;
        if many {
            let open = self.open(&key);
            let line = self.part("helpers", vec![t(step.helpers_line())], vec![chevron(open)]);
            out.add(level, line.hit(hit(WorkStep::Fold(key))));
            if !open {
                return;
            }
        }
        // Helpers of one name are told apart by their order in the session.
        let before = turn.steps.iter().take_while(|other| other.id != step.id);
        let earlier = self.model.turns.iter().take_while(|_| self.parent.is_none());
        let earlier = earlier.take_while(|other| other.key != turn.key);
        let before = earlier.flat_map(|turn| &turn.steps).chain(before);
        let mut seen: Vec<&str> =
            before.flat_map(|step| &step.helpers).map(|(_, name, _)| name.as_str()).collect();
        for (at, (_, name, how)) in step.helpers.iter().enumerate() {
            let nth = seen.iter().filter(|before| **before == name).count();
            seen.push(name);
            let label = if at == 0 && !many { "helpers" } else { "" };
            let agent = self.model.helper(name, nth, self.parent);
            self.helper(name, *how, agent, label, level + u8::from(many), out);
        }
    }

    /// A helper opens to its own steps, by the same rules.
    fn helper(
        &self,
        name: &str,
        how: CallState,
        agent: Option<&AgentRowView>,
        label: &str,
        level: u8,
        out: &mut List,
    ) {
        let room = self.cols.saturating_sub(LABEL + 5).max(8);
        let mark = match (agent, how) {
            (Some(agent), _) => talk::helper_mark(agent, self.spinner),
            (_, CallState::Going) => mark(StepState::Working, self.spinner),
            (_, CallState::Ok) => mark(StepState::Done, ""),
            (_, CallState::Failed) => mark(StepState::Failed, ""),
            (_, CallState::Refused | CallState::Stopped) => mark(StepState::Stopped, ""),
        };
        let said = vec![mark, t(clip_text(&terminal_text(name), room))];
        let session =
            agent.and_then(|agent| agent.session_id.as_deref()).and_then(|id| id.parse().ok());
        let (Some(agent), Some(session)) = (agent, session) else {
            out.add(level, self.part(label, said, Vec::new()));
            return;
        };
        let key = helper_key(&agent.id);
        let open = self.open(&key);
        let line = self.part(label, said, vec![chevron(open)]);
        out.add(level, line.hit(hit(WorkStep::Fold(key))));
        if !open {
            return;
        }
        let own: Option<&TurnView> = self.model.helpers.get(&session).map(|view| view.as_ref());
        match own.filter(|view| !view.steps.is_empty()) {
            // Its steps are a list of the same kind, two columns in.
            Some(view) => {
                let inner =
                    Of { cols: self.cols.saturating_sub(4), parent: Some(&agent.id), ..*self };
                let mut own = List::default();
                inner.steps(view, level + 1, &mut own);
                for line in own.rows {
                    let row = Row { band: Band::None, ..line.row.clone() }.pad(4);
                    out.add(line.level, Row { band: Band::Soft, ..row });
                }
            }
            None => {
                let doing = match agent.state {
                    AgentState::Running if own.is_none() => "Reading what it did".to_string(),
                    _ => agent.doing(),
                };
                out.add(level + 1, row([t(doing).muted()]).pad(LABEL + 2).on(Band::Soft));
            }
        }
    }

    // ---- the files ----------------------------------------------------------

    fn files(&self) -> List {
        let mut out = List::default();
        let step = self.state.step.as_ref();
        let listed = self.model.listed(step);
        let files = &listed.files;
        if let Some((turn, nth)) = step.and_then(|at| self.model.step(at)) {
            let name = format!("Step {}: {}", nth + 1, terminal_text(&turn.steps[nth].name));
            let all = [t("all  \u{2715}").muted()];
            let line = row([t(clip_text(&name, self.cols.saturating_sub(8)))]).right(all);
            out.add(0, line.on(Band::Soft).hit(hit(WorkStep::Files(None))));
            out.add(0, gap());
        }
        let words = self.state.find.as_deref().filter(|words| !words.trim().is_empty());
        if let Some(words) = words {
            let found = work::find(files, words);
            let count = match found.len() {
                0 => "No file has this in its path".to_string(),
                n => format!("{} found", plural(n, "file", "files")),
            };
            out.add(0, row([t(count).muted()]));
            self.some("found", &found, files, "", 0, &mut out);
            return out;
        }
        // The server compares them, which takes a moment for hundreds.
        let sorting = listed.loose && listed.more > 0 && !self.model.off;
        if sorting {
            let text = format!("Reading {}", plural(files.len() + listed.more, "file", "files"));
            out.add(0, row([t(format!("{} ", self.spinner)).gold(), t(text).muted()]));
            if !files.is_empty() {
                out.add(0, gap());
            }
        } else if files.is_empty() && listed.more == 0 {
            let text = match self.model.newest().is_some_and(|turn| turn.running) {
                true => "No files changed yet",
                false => "No files changed",
            };
            out.add(0, row([t(text).muted()]));
        }
        let (first, folders) = reading_order(files);
        let read = first.len() + folders.iter().map(|(_, files)| files.len()).sum::<usize>();
        if !files.is_empty() {
            let head = match (listed.loose, read) {
                (true, _) => format!("Changed, {}", num(read)),
                (false, 0) => "Nothing needs reading here".to_string(),
                (false, _) => format!("To read, {}", num(read)),
            };
            out.add(0, row([t(head).bold()]));
        }
        if !first.is_empty() {
            self.group(FIRST, "Look here first", "", &first, files, &mut out);
        }
        for (folder, at) in &folders {
            let name = if folder.is_empty() { "Top folder" } else { folder };
            self.group(&format!("files/in {folder}"), name, folder, at, files, &mut out);
        }
        let mut gone = false;
        for (kind, name) in [
            (FileKind::Same, "Same change"),
            (FileKind::Moved, "Moved"),
            (FileKind::Generated, "Generated"),
        ] {
            let all: Vec<usize> = (0..files.len()).filter(|at| files[*at].kind == kind).collect();
            if all.is_empty() {
                continue;
            }
            if !std::mem::replace(&mut gone, true) {
                out.add(0, gap());
            }
            self.folded(kind, name, &all, files, &mut out);
        }
        if listed.more > 0 && !sorting {
            let more = format!("{} more, not listed", num(listed.more));
            out.add(0, row([t(more).muted()]));
        }
        let outside = self.model.all.as_ref().map_or(0, |work| work.outside as usize);
        if outside > 0 && step.is_none() {
            let files = plural(outside, "file", "files");
            let text = format!("{files} changed outside the steps");
            for line in wrap(&[t(text).muted()], self.cols) {
                out.add(0, row(line));
            }
        }
        out
    }

    /// Files to read of one folder.
    fn group(
        &self,
        key: &str,
        name: &str,
        folder: &str,
        at: &[usize],
        files: &[WorkFile],
        out: &mut List,
    ) {
        let open = self.open(key);
        let count = num(at.len());
        let name = path_end(name, self.cols.saturating_sub(width(&count) + 3));
        let left = [chevron(open), t(" "), t(name)];
        let line = row(left).right([t(count).muted()]);
        out.add(0, line.hit(hit(WorkStep::Fold(key.to_string()))));
        if open {
            self.some(key, at, files, folder, 1, out);
        }
    }

    /// The files that are told as one: what they got, and how many.
    fn folded(&self, kind: FileKind, name: &str, at: &[usize], files: &[WorkFile], out: &mut List) {
        let key = format!("files/{name}");
        let open = self.open(&key);
        let left = t(format!("{name}, {}", num(at.len()))).muted();
        let what = match kind {
            FileKind::Same => swap_words(self.model.swaps()),
            FileKind::Generated if at.iter().all(|at| is_lock(&files[*at].path)) => {
                "lock files".to_string()
            }
            _ => String::new(),
        };
        let room = self.cols.saturating_sub(left.width() + 4);
        let what = if width(&what) <= room { what } else { String::new() };
        let line = row([chevron(open), t(" "), left]).right([t(what).ink(Ink::Faint)]);
        out.add(0, line.hit(hit(WorkStep::Fold(key.clone()))));
        if !open {
            return;
        }
        if kind == FileKind::Same {
            let first = at.iter().filter(|at| looks_first(&files[**at].path)).count();
            if first > 0 {
                let are = if first == 1 { "is a" } else { "are" };
                let of = if first == 1 { "CI or package file" } else { "CI or package files" };
                let text = format!("{} {are} {of}", num(first));
                out.add(1, row([t(clip_text(&text, self.cols.saturating_sub(4))).muted()]).pad(4));
            }
        }
        self.some(&key, at, files, "", 1, out);
    }

    /// Some files of a list, each on its row.
    fn some(
        &self,
        key: &str,
        at: &[usize],
        files: &[WorkFile],
        folder: &str,
        level: u8,
        out: &mut List,
    ) {
        let pad = if level == 0 { 0 } else { 4 };
        let shown = self.shown(at.len(), key);
        for at in &at[..shown] {
            let file = &files[*at];
            let mut right = Vec::new();
            if file.deleted {
                right.push(t("deleted ").ink(Ink::Bad));
            }
            right.extend(counts(file.added, file.removed));
            let name = match folder {
                "" => file.path.as_str(),
                folder => file.path[folder.len()..].trim_start_matches('/'),
            };
            let room = self.cols.saturating_sub(pad + runs_width(&right) + 1);
            let here = self.state.file.as_ref() == Some(&file.path);
            let name = t(path_end(name, room));
            let line = row([if here { name.bold() } else { name }]).pad(pad).right(right);
            let line = line.on(if here { Band::Pick } else { Band::None });
            out.add(level, line.hit(hit(WorkStep::File(file.path.clone()))));
        }
        self.rest(at.len() - shown, key, pad, Band::None, level, out);
    }
}

/// The key of a command's row.
fn run_key(turn: &TurnView, step: &Step, ran: &Ran) -> String {
    let first = ran.runs.first().map(String::as_str).unwrap_or_default();
    format!("{}:run {first}", step_key(&turn.key, &step.id))
}

fn is_lock(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    name.contains("lock") || name == "go.sum"
}

/// `modron → teumi`: what most of them got.
fn swap_words(swaps: &[Swap]) -> String {
    let words = swaps.first().map(|swap| format!("{} \u{2192} {}", swap.old, swap.new));
    terminal_text(&words.unwrap_or_default()).into_owned()
}

/// Whether what many files share is one name that became another.
fn is_rename(swaps: &[Swap]) -> bool {
    let name = |text: &str| {
        !text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || "_-.".contains(c))
    };
    swaps.first().is_some_and(|swap| name(&swap.old) && name(&swap.new))
}

/// The tabs, and what all of it comes to where there is room.
pub fn tabs(model: &Model, state: &State, cols: usize) -> Row {
    let count = model.count();
    let tab = |tab: Tab, text: String| {
        let text = if state.tab == tab { t(text).bold() } else { t(text).muted() };
        text.hit(hit(WorkStep::Show(tab)))
    };
    let least = if count.least { "+" } else { "" };
    let files = match count.files {
        0 => "Files".to_string(),
        n => format!("Files {}{least}", num(n)),
    };
    let left = [tab(Tab::Steps, "Steps".into()), t("   "), tab(Tab::Files, files)];
    let right = if cols > WIDE { counts(count.added, count.removed) } else { Vec::new() };
    row(left).right(right)
}

/// The search over the files, and the column of its caret.
pub fn find_row(state: &State, cols: usize) -> Option<(Row, usize)> {
    let words = state.find.as_ref()?;
    let lead = t("Find: ").gold();
    let room = cols.saturating_sub(lead.width() + 1);
    let words = path_end(words, room);
    let caret = lead.width() + width(&words);
    let row = if words.is_empty() {
        row([lead, t("part of a path").ink(Ink::Faint)])
    } else {
        row([lead, t(words)])
    };
    Some((row, caret))
}

/// The keys at the foot of the page. Esc goes back one level here; it stops
/// the turn only in the conversation.
pub fn keys(state: &State) -> &'static str {
    if state.finding {
        "type to search   \u{2191} \u{2193} choose   enter opens it   esc clears it"
    } else if state.file.is_some() {
        "\u{2191} \u{2193} scroll   d everything   \u{2190} \u{2192} other files   esc back"
    } else {
        "\u{2191} \u{2193} move   enter open   \u{2190} close   tab switch   / find   esc back"
    }
}

// ---- one file ----------------------------------------------------------------

/// A file's change: what it is, the steps that made it and why, and the lines
/// that are its own.
pub fn file(model: &Model, state: &State, cols: usize, spinner: &str) -> Vec<Row> {
    let Some(path) = state.file.as_deref() else { return Vec::new() };
    let page = model.file.as_deref().filter(|page| page.path == path);
    let own = page.and_then(|page| page.file.as_ref());
    let right = own.map(|file| counts(file.added, file.removed)).unwrap_or_default();
    let name = path_end(path, cols.saturating_sub(runs_width(&right) + 3));
    let mut out = vec![row([t(name).bold()]).right(right)];
    let touched = model.touched(path);
    if let Some((turn, steps)) = &touched {
        let mut runs = vec![t(if steps.len() == 1 {
            "Changed in step "
        } else {
            "Changed in steps "
        })
        .muted()];
        for (at, n) in steps.iter().enumerate() {
            let step = (turn.key.clone(), turn.steps[n - 1].id.clone());
            let gap = match steps.len() - at {
                _ if at == 0 => "",
                1 => " and ",
                _ => ", ",
            };
            runs.push(t(gap).muted());
            runs.push(t(n.to_string()).ink(Ink::Info).hit(hit(WorkStep::Step(step))));
        }
        out.push(row(runs));
        let why = steps.iter().rev().map(|n| (n, &turn.steps[n - 1].why));
        if let Some((n, why)) = why.into_iter().find(|(_, why)| !why.is_empty()) {
            out.push(gap());
            let why = format!("Why, in step {n}: {}", terminal_text(why));
            out.extend(wrapped(&[t(why).muted()], cols.saturating_sub(1), 0));
        }
    }
    out.push(gap());
    match (page, own) {
        (Some(page), Some(own)) => lines(model, state, page, own, cols, &mut out),
        (Some(page), None) if !page.error.is_empty() => {
            let why = format!("Its lines can't be shown: {}", terminal_text(&page.error));
            out.extend(wrapped(&[t(why).muted()], cols, 0));
        }
        _ => out.push(row([t(format!("{spinner} ")).gold(), t("Reading it").muted()])),
    }
    out
}

/// What a file is, in a sentence, when its lines don't say it best.
fn told(model: &Model, file: &WorkFile) -> Option<String> {
    let from = file.from.as_deref().map(|from| format!("Moved from {from}."));
    match file.kind {
        FileKind::Moved => Some(format!("{} Not a line changed.", from.unwrap_or_default())),
        FileKind::Generated if is_lock(&file.path) => {
            Some("A lock file, written by a tool.".into())
        }
        FileKind::Generated => Some("Written by a tool.".into()),
        FileKind::Same => {
            let lines = plural(file.added.max(file.removed) as usize, "line", "lines");
            let words = swap_words(model.swaps());
            let moved = from.map(|from| format!("{from} ")).unwrap_or_default();
            Some(format!("{moved}All it got is {words}, on {lines}."))
        }
        FileKind::Read if file.deleted => {
            let lines = file.removed as usize;
            let are = if lines == 1 { "line is" } else { "lines are" };
            Some(format!("Deleted. Its {} {are} gone.", num(lines)))
        }
        FileKind::Read if file.unknown => {
            Some("Its lines are not known: it is no text, or there is too much of it.".into())
        }
        FileKind::Read => from,
    }
}

fn lines(
    model: &Model,
    state: &State,
    page: &FilePage,
    file: &WorkFile,
    cols: usize,
    out: &mut Vec<Row>,
) {
    if let Some(told) = told(model, file) {
        out.extend(wrapped(&[t(terminal_text(&told).into_owned())], cols, 0));
        out.push(gap());
    }
    let shared = page.lines.iter().filter(|line| line.shared).count();
    if shared > 0 {
        let key = [t("d").ink(Ink::Faint)];
        let what = if is_rename(model.swaps()) { "the rename" } else { "the shared change" };
        let are = if shared == 1 { "is" } else { "are" };
        let text = match state.whole {
            true => t("\u{2304} Everything").muted(),
            false => {
                let lines = plural(shared, "line", "lines");
                t(format!("\u{203a} {lines} with only {what} {are} hidden")).muted()
            }
        };
        out.push(row([text]).right(key).hit(hit(WorkStep::Whole)));
        out.push(gap());
    }
    let shown = page.lines.iter().filter(|line| state.whole || !line.shared);
    let digits = page.lines.iter().map(|line| line.n).max().unwrap_or(0).to_string().len().max(4);
    let mut before: Option<&WorkLine> = None;
    for line in shown {
        if before.is_some_and(|before| before.n.abs_diff(line.n) > NEAR) {
            out.push(gap());
        }
        before = Some(line);
        let (sign, ink) = if line.add { ("+ ", Ink::Good) } else { ("\u{2212} ", Ink::Bad) };
        let text = terminal_text(&line.text).replace('\t', "    ");
        let text = clip_text(&text, cols.saturating_sub(digits + 3));
        let number = t(format!("{:>digits$} ", line.n)).ink(Ink::Faint);
        out.push(row([number, t(sign).ink(ink), t(text).ink(ink)]));
    }
    if page.more > 0 {
        let more = plural(page.more as usize, "more line", "more lines");
        out.push(row([t(format!("{:digits$} {more}", "")).ink(Ink::Faint)]));
    }
}

// ---- in the conversation -------------------------------------------------------

/// The line above the message box: the step that goes on, or how it went.
pub fn line(model: &Model, cols: usize, spinner: &str) -> Option<Row> {
    let turn = model.newest()?;
    let count = turn.count();
    let files = |count: &Count| {
        let least = if count.least { "at least " } else { "" };
        format!("{least}{}", plural(count.files, "file", "files"))
    };
    let steps = &turn.steps;
    let at = |state| steps.iter().position(|step| step.state == state);
    let of = |at: usize| match steps.iter().any(|step| step.from == NameFrom::Plan) {
        true => format!("step {} of {}", at + 1, steps.len()),
        false => format!("step {}", at + 1),
    };
    let (state, step, mut rest) = if turn.running {
        let on = at(StepState::Working);
        (StepState::Working, on, on.map_or_else(|| where_line(steps), of))
    } else if let Some(on) = at(StepState::Failed) {
        (StepState::Failed, Some(on), format!("failed at {}", of(on)))
    } else if let Some(on) = at(StepState::Stopped) {
        (StepState::Stopped, Some(on), format!("stopped at {}", of(on)))
    } else {
        (StepState::Done, None, String::new())
    };
    if count.files > 0 {
        let gap = if rest.is_empty() { "" } else { ", " };
        rest.push_str(&format!("{gap}{}", files(&count)));
        if let (None, Some(read)) = (step, count.read) {
            rest.push_str(&format!(", {} to read", num(read)));
        }
    }
    let name = match step {
        Some(at) => terminal_text(&steps[at].name).into_owned(),
        None => plural(steps.len(), "step", "steps"),
    };
    let key = if cols < 60 { "" } else { "ctrl+t " };
    let room = cols.saturating_sub(4 + 2 + 2 + width(&rest) + 2 + width(key) + 1);
    let mut left = vec![mark(state, spinner), t(clip_text(&name, room.max(12)))];
    if !rest.is_empty() {
        left.push(t(format!("  {rest}")).muted());
    }
    let right = vec![t(key).ink(Ink::Faint), chevron(false)];
    let flat = row(left).right(right).flat(cols.saturating_sub(4));
    Some(row(flat).pad(2).hit(hit(WorkStep::Page)))
}

/// What a finished turn changed, as one row at the end of its words.
pub fn changed(count: &Count, one: Option<&str>, cols: usize) -> Row {
    let right = counts(count.added, count.removed);
    let room = cols.saturating_sub(runs_width(&right) + 1);
    let (left, step) = match one.filter(|_| count.files == 1) {
        Some(path) => {
            let path = path_end(path, room.saturating_sub(8));
            (vec![t("Changed ").muted(), t(path)], WorkStep::File(one.unwrap_or_default().into()))
        }
        None => {
            let least = if count.least { "At least " } else { "" };
            let mut left =
                vec![t(format!("{least}{} changed", plural(count.files, "file", "files")))];
            if let Some(read) = count.read.filter(|read| *read != count.files) {
                left.push(t(format!(", {} to read", num(read))).muted());
            }
            (left, WorkStep::Files(None))
        }
    };
    row(row(left).right(right).flat(cols)).hit(hit(step))
}
