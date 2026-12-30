//! The conversation as rows: what you said on a gold bar, what Teumi says as
//! text, and what it did as one quiet line you can open.

use std::path::Path;
use std::sync::Arc;

use ratatui::style::Modifier;
use teumi_mobile_core::view::{route_warning, AgentLogView, AgentRowView};
use teumi_mobile_core::{RenderedRow, ViewModelSnapshot};
use teumi_types::{AgentState, ChangedFile};
use teumi_view::agents::{agents_count, AGENTS_TITLE};
use teumi_view::diff::{diff_row_text, DiffKind, DiffRow};
use teumi_view::steps::{
    closing_diff, closing_more, files_of, same_file, step_failed, step_result, step_words,
    steps_line, FileChange, CHANGED_INDENT, CHANGED_LEAD, CLOSING_FILES,
};
use teumi_view::{ToolEvent, TranscriptEntry};

use super::ink::{Band, Ink};
use super::row::{gap, row, t, wrap, wrapped, PictureAt, Row, Run};
use super::{chart, rich, words};
use crate::chat::UiAction;
use crate::mascot::Sprite;
use crate::nav::{HelperRow, NavStep};
use crate::picture::Picture;

/// Columns before and after the text.
pub const LEAD: usize = 2;
/// A longer message of yours is folded to this many rows.
const PROMPT_ROWS: usize = 10;
/// Steps on screen while a turn works; the ones before are counted.
const LIVE_STEPS: usize = 6;
/// Helpers at work that have a row in the conversation.
const LIVE_HELPERS: usize = 5;
/// Characters of a helper's name in the line of helpers.
const HELPER_NAME: usize = 28;

/// What the conversation is drawn for.
pub struct At<'a> {
    pub cols: usize,
    /// The session's files, for links to them.
    pub folder: Option<&'a Path>,
    /// The side panel shows the steps, the plan and the helpers.
    pub panel: bool,
    pub running: bool,
    /// Every step has its row: a page that is about the steps.
    pub open: bool,
}

impl At<'_> {
    /// The columns the text gets.
    fn text(&self) -> usize {
        self.cols.saturating_sub(2 * LEAD).max(8)
    }
}

fn pad(rows: Vec<Row>) -> impl Iterator<Item = Row> {
    rows.into_iter().map(|row| row.pad(LEAD))
}

/// One row of words with something at the right edge, inside the margins.
fn sides(at: &At, left: Vec<Run>, right: Vec<Run>) -> Row {
    let flat = row(left).right(right).flat(at.text());
    row(flat).pad(LEAD)
}

/// What you said: a gold bar and a soft band, folded when it is long.
pub fn prompt(text: &str, cols: usize) -> Vec<Row> {
    let text = teumi_view::terminal_text(text);
    let width = cols.saturating_sub(4).max(4);
    let lines: Vec<Vec<Run>> =
        text.lines().flat_map(|line| wrap(&[t(line).bold()], width)).collect();
    let hidden = lines.len().saturating_sub(PROMPT_ROWS);
    // One row more is no reason to fold.
    let (shown, hidden) = if hidden > 1 { (PROMPT_ROWS, hidden) } else { (lines.len(), 0) };
    let bar = |mut runs: Vec<Run>| {
        let mut out = vec![t("\u{258c} ").gold().on(Band::Soft)];
        out.append(&mut runs);
        row(out).on(Band::Soft)
    };
    let mut out: Vec<Row> = lines.into_iter().take(shown).map(bar).collect();
    if hidden > 0 {
        out.push(bar(vec![t(format!("\u{2026} {hidden} more lines")).muted()]));
    }
    out
}

/// The pictures you sent with it, side by side in the same band.
fn went_along(pictures: &[Arc<Picture>], cols: usize) -> Vec<Row> {
    const ROWS: usize = 6;
    const WIDE: usize = 26;
    let (mut x, mut placed) = (2, Vec::new());
    for picture in pictures {
        let (w, h) = picture.fit(WIDE, ROWS);
        if x + w + 2 > cols {
            break;
        }
        placed.push((picture, x, w, h));
        x += w + 2;
    }
    let high = placed.iter().map(|(.., h)| *h).max().unwrap_or(0);
    let line = |at: usize| {
        let on_it = placed.iter().filter(|(.., h)| at < *h);
        let pictures = on_it.map(|(picture, x, cols, rows)| PictureAt {
            picture: (*picture).clone(),
            x: *x,
            cols: *cols,
            rows: *rows,
            at,
        });
        let bar = t("\u{258c} ").gold().on(Band::Soft);
        Row { pictures: pictures.collect(), ..row([bar]).on(Band::Soft) }
    };
    (0..high).map(line).collect()
}

/// A step on its own row: `✓ Read src/a.js      9 lines`.
fn step(at: &At, event: &ToolEvent, spinner: &str) -> Row {
    let (verb, what) = step_words(event);
    let (mark, verb, what) = if !event.done {
        (t(format!("{spinner} ")).gold(), t(verb).bold(), t(what))
    } else if step_failed(event) {
        (t("\u{2717} ").ink(Ink::Bad), t(verb).muted(), t(what).muted())
    } else {
        (t("\u{2713} ").ink(Ink::Good), t(verb).muted(), t(what).muted())
    };
    let result = step_end(event);
    let space = what.with(" ");
    sides(at, vec![mark, verb, space, what], vec![result])
}

/// The rows that each running command gets for what it printed last.
fn output_rows(live: &[&ToolEvent]) -> usize {
    let prints = live.iter().filter(|event| !teumi_view::live_output(event, 1).is_empty());
    (teumi_view::LIVE_OUTPUT_LINES / prints.count().max(1)).max(1)
}

/// A step of the turn in progress, and under a command that still runs the
/// last `most` lines it printed.
fn running(at: &At, event: &ToolEvent, most: usize, spinner: &str) -> Vec<Row> {
    let mut out = vec![step(at, event, spinner)];
    let lines = teumi_view::live_output(event, most).iter();
    out.extend(lines.map(|line| sides(at, vec![t("  "), t(line).muted()], Vec::new())));
    out
}

/// What stands at the right of a step: what came of it, or for one that runs
/// how long it has.
pub fn step_end(event: &ToolEvent) -> Run {
    if !event.done {
        let ms = match (teumi_view::now_epoch_ms(), event.started_ms) {
            (Some(now), Some(from)) => now.saturating_sub(from),
            _ => 0,
        };
        // A quick step has no time to show.
        let time = (ms >= 1000).then(|| std::time::Duration::from_millis(ms));
        return t(time.map(crate::chat::elapsed_label).unwrap_or_default()).ink(Ink::Faint);
    }
    let result = t(step_result(event)).muted();
    if step_failed(event) {
        result.ink(Ink::Bad)
    } else {
        result
    }
}

/// A finished group of steps as one line.
fn folded(at: &At, events: &[&ToolEvent], newest: bool) -> Row {
    let failed = events.iter().any(|event| step_failed(event));
    let mark = if failed { t("\u{2022} ").muted() } else { t("\u{2713} ").ink(Ink::Good) };
    let hint = if !newest {
        Vec::new()
    } else if at.cols < 72 {
        vec![t("ctrl+t").ink(Ink::Faint)]
    } else {
        vec![t("ctrl+t shows them").ink(Ink::Faint)]
    };
    let [steps, failed, rest] = steps_line(events);
    sides(at, vec![mark, t(steps).muted(), t(failed).ink(Ink::Bad), t(rest).muted()], hint)
        .hit(UiAction::Tools(crate::chat::ToolsStep::Toggle))
}

/// `src/a.js  +3 −3`.
pub fn change_runs(change: &FileChange, folder: Option<&Path>) -> Vec<Run> {
    let mut out = vec![rich::file_run(&change.path, folder)];
    if change.added > 0 {
        out.push(t(format!("  +{}", change.added)).ink(Ink::Good));
    }
    if change.removed > 0 {
        out.push(t(format!("  \u{2212}{}", change.removed)).ink(Ink::Bad));
    }
    out
}

fn changed(at: &At, files: &[FileChange], lines: &[ChangedFile], newest: bool) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    let shown = files.len().min(CLOSING_FILES);
    for (n, change) in files[..shown].iter().enumerate() {
        let mut left = vec![t(if n == 0 { CHANGED_LEAD } else { CHANGED_INDENT }).muted()];
        left.extend(change_runs(change, at.folder));
        let hint = match n {
            0 if newest && at.cols < 72 => vec![t("/diff").ink(Ink::Faint)],
            0 if newest => vec![t("/diff opens it").ink(Ink::Faint)],
            _ => Vec::new(),
        };
        let open = UiAction::Nav(NavStep::OpenDiff(String::new()));
        out.push(sides(at, left, hint).hit(open));
        let Some(file) = lines.iter().find(|file| same_file(&file.path, &change.path)) else {
            continue;
        };
        let (rows, hidden) = closing_diff(file, shown);
        out.extend(rows.iter().map(|line| sides(at, diff_line(line), Vec::new())));
        if hidden > 0 {
            let more = t(format!("      {}", closing_more(hidden))).ink(Ink::Faint);
            out.push(sides(at, vec![more], Vec::new()));
        }
    }
    if files.len() > shown {
        let more = t(format!("{CHANGED_INDENT}and {} more", files.len() - shown)).muted();
        out.push(sides(at, vec![more], Vec::new()));
    }
    out
}

/// A line of a diff: its number, quiet, then its sign and words.
fn diff_line(line: &DiffRow) -> Vec<Run> {
    let whole = teumi_view::terminal_text(&diff_row_text(line)).into_owned();
    let cut = whole.char_indices().nth(5).map_or(whole.len(), |(at, _)| at);
    let (number, words) = whole.split_at(cut);
    let words = match line.kind {
        DiffKind::Added => t(words).ink(Ink::Good),
        DiffKind::Removed => t(words).ink(Ink::Bad),
        _ => t(words).muted(),
    };
    vec![t(number).ink(Ink::Faint), words]
}

/// A plan as rows: what is done is quiet, what is on is gold.
pub fn plan_rows(items: &[teumi_types::PlanItem], cols: usize) -> Vec<Row> {
    let done = items.iter().filter(|item| item.status == "done").count();
    let mut out =
        vec![row([t("Plan").bold(), t(format!("  {done} of {} done", items.len())).muted()])];
    for item in items {
        let (mark, text) = match item.status.as_str() {
            "done" => (t("\u{2713} ").ink(Ink::Good), t(&item.text).muted()),
            "active" => (t("\u{25b8} ").gold(), t(&item.text).bold()),
            "blocked" => (t("\u{2717} ").ink(Ink::Bad), t(&item.text)),
            _ => (t("\u{25cb} ").muted(), t(&item.text)),
        };
        for (n, line) in wrap(&[text], cols.saturating_sub(2)).into_iter().enumerate() {
            let mut runs = vec![if n == 0 { mark.clone() } else { t("  ") }];
            runs.extend(line);
            out.push(row(runs));
        }
    }
    out
}

/// Whether the entry has no row of its own.
fn silent(entry: &TranscriptEntry) -> bool {
    match entry {
        TranscriptEntry::Usage { .. }
        | TranscriptEntry::Changes { .. }
        | TranscriptEntry::Steered => true,
        TranscriptEntry::Model { model, reason } => route_warning(model, reason).is_none(),
        TranscriptEntry::ToolSummary { events, .. } => events.is_empty(),
        _ => false,
    }
}

/// The committed conversation. Every block has a blank row before it.
pub fn history(rows: &[RenderedRow], at: &At) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    let entries: Vec<&TranscriptEntry> = rows.iter().map(|row| &row.entry).collect();
    let is_task = |entry: &TranscriptEntry| matches!(entry, TranscriptEntry::Task { .. });
    let last_group = entries.iter().rposition(
        |entry| matches!(entry, TranscriptEntry::ToolSummary { events, .. } if !events.is_empty()),
    );
    let mut from = 0;
    while from < entries.len() {
        // One exchange: your message and everything up to the next one.
        let next = entries[from + 1..].iter().position(|e| is_task(e)).map(|n| from + 1 + n);
        let to = next.unwrap_or(entries.len());
        turn(&entries[from..to], from, &rows[from..to], next.is_none(), last_group, at, &mut out);
        from = to;
    }
    out
}

fn turn(
    entries: &[&TranscriptEntry],
    offset: usize,
    rendered: &[RenderedRow],
    last: bool,
    last_group: Option<usize>,
    at: &At,
    out: &mut Vec<Row>,
) {
    let live = last && at.running;
    let block = |rows: Vec<Row>, out: &mut Vec<Row>| {
        if !rows.is_empty() {
            if !out.is_empty() {
                out.push(gap());
            }
            out.extend(rows);
        }
    };
    let plan = entries.iter().rposition(|e| matches!(e, TranscriptEntry::Plan { .. }));
    let mut i = 0;
    while i < entries.len() {
        let entry = entries[i];
        i += 1;
        match entry {
            entry if silent(entry) => {}
            TranscriptEntry::Task { text } => {
                let mut rows = prompt(text, at.cols);
                rows.extend(went_along(&crate::chat::sent_pictures(text), at.cols));
                block(rows, out);
            }
            TranscriptEntry::Assistant { text } => {
                // Whatever comes after it, words to you are never dimmed.
                let rows = rich::rows(text, at.text(), at.folder);
                block(pad(rows).collect(), out);
            }
            TranscriptEntry::ToolSummary { .. } => {
                let mut events: Vec<&ToolEvent> = Vec::new();
                let first = offset + i - 1;
                let mut end = i - 1;
                while let Some(entry) = entries.get(end) {
                    match entry {
                        TranscriptEntry::ToolSummary { events: more, .. } => events.extend(more),
                        entry if silent(entry) => {}
                        _ => break,
                    }
                    end += 1;
                }
                i = end;
                let newest = last_group.is_some_and(|at| (first..offset + end).contains(&at));
                let open = live && newest && !at.panel;
                let hidden = match (at.open, open) {
                    (true, _) => 0,
                    (false, true) => events.len().saturating_sub(LIVE_STEPS),
                    (false, false) => events.len(),
                };
                let mut rows = Vec::new();
                if hidden > 0 {
                    rows.push(folded(at, &events[..hidden], newest && !live));
                }
                rows.extend(events[hidden..].iter().map(|event| step(at, event, "")));
                block(rows, out);
            }
            TranscriptEntry::Plan { items } => {
                // Only as it stands now, and not beside the panel that has it.
                // While the turn works it stands at the end (see [`live`]).
                if plan == Some(i - 1) && !(at.panel && last) && !live {
                    block(pad(plan_rows(items, at.text())).collect(), out);
                }
            }
            TranscriptEntry::Shell { command, lines, is_error, private } => {
                let mut rows = vec![rich::block(
                    vec![t(" $ ").gold(), t(teumi_view::terminal_text(command)).bold()],
                    if *private { vec![t("only you see this ").muted()] } else { Vec::new() },
                    at.text(),
                )];
                let ink = if *is_error { Ink::Bad } else { Ink::Muted };
                for line in lines {
                    let line = teumi_view::terminal_text(line);
                    for part in wrap(&[t(line).ink(ink)], at.text().saturating_sub(4)) {
                        let mut runs = vec![t("   ")];
                        runs.extend(part);
                        rows.push(rich::block(runs, Vec::new(), at.text()));
                    }
                }
                block(pad(rows).collect(), out);
            }
            TranscriptEntry::Swarm { lines } => {
                let rows = lines
                    .iter()
                    .flat_map(|line| {
                        wrapped(&[t(teumi_view::terminal_text(line)).muted()], at.text(), 0)
                    })
                    .collect();
                let mut rows: Vec<Row> = pad(rows).collect();
                if let Some(first) = rows.first_mut().filter(|_| last) {
                    let hint = if at.cols < 72 { "ctrl+a" } else { "ctrl+a shows their work" };
                    let left = std::mem::take(&mut first.left).split_off(1);
                    *first = sides(at, left, vec![t(hint).ink(Ink::Faint)]);
                    for row in &mut rows {
                        row.hit = Some(UiAction::Nav(NavStep::OpenHelpers));
                    }
                }
                block(rows, out);
            }
            TranscriptEntry::Model { model, reason } => {
                let text = route_warning(model, reason).unwrap_or_default();
                block(
                    pad(wrapped(&[t(words::sentence(&text)).ink(Ink::Warn)], at.text(), 0))
                        .collect(),
                    out,
                );
            }
            TranscriptEntry::GenerativeUi { ui } => {
                block(pad(chart::rows(ui, at.text().min(rich::TEXT_MAX))).collect(), out)
            }
            TranscriptEntry::Compaction { .. } => {
                let text = "Older messages were summed up here to make room.";
                block(pad(wrapped(&[t(text).muted()], at.text(), 0)).collect(), out);
            }
            TranscriptEntry::Review { verdict, findings, .. } => {
                block(pad(review(*verdict, findings, at.text())).collect(), out)
            }
            TranscriptEntry::Note { .. } | TranscriptEntry::User { .. } => {
                let rows = rendered[i - 1]
                    .lines
                    .iter()
                    .flat_map(|line| {
                        wrapped(&[t(teumi_view::terminal_text(line)).muted()], at.text(), 0)
                    })
                    .collect();
                block(pad(rows).collect(), out);
            }
            TranscriptEntry::Usage { .. }
            | TranscriptEntry::Changes { .. }
            | TranscriptEntry::Steered => {}
        }
    }
    let files = files_of(entries.iter().copied());
    if !files.is_empty() && !live {
        // What a turn says of itself; a chat from before has the names alone.
        let own = entries.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::Changes { files } => Some(files.as_slice()),
            _ => None,
        });
        block(changed(at, &files, own.unwrap_or_default(), last), out);
    }
}

/// Every file the chat changed.
pub fn all_files(rows: &[RenderedRow]) -> Vec<FileChange> {
    files_of(rows.iter().map(|row| &row.entry))
}

fn review(verdict: teumi_types::ReviewVerdict, findings: &[String], cols: usize) -> Vec<Row> {
    use teumi_types::ReviewVerdict;
    let title = match verdict {
        ReviewVerdict::Pass => [t("\u{2713} ").ink(Ink::Good), t("Reviewed, nothing to fix")],
        ReviewVerdict::Skipped => [t("\u{2022} ").muted(), t("The review was skipped").muted()],
        ReviewVerdict::NeedsFix => {
            let things = if findings.len() == 1 { "thing" } else { "things" };
            let title = format!("The review found {} {things} to fix", findings.len());
            [t("! ").ink(Ink::Warn), t(title).bold()]
        }
    };
    let mut out = vec![row(title)];
    for finding in findings {
        out.extend(wrapped(&[t(teumi_view::terminal_text(finding))], cols, 2));
    }
    out
}

/// Text that is still arriving. An unfinished chart is a word, not its data.
fn streaming(text: &str, at: &At, spinner: &str) -> Vec<Row> {
    let fence = ["```teumi-ui", "```modron-ui"]
        .iter()
        .filter_map(|fence| text.rfind(fence))
        .max()
        .filter(|at| !text[at + 3..].contains("\n```"));
    let shown = &text[..fence.unwrap_or(text.len())];
    let mut out: Vec<Row> = Vec::new();
    for segment in teumi_view::gen_ui::split_generative_ui(shown) {
        if !out.is_empty() {
            out.push(gap());
        }
        out.extend(match segment {
            teumi_view::gen_ui::GenSegment::Text(text) => rich::rows(&text, at.text(), at.folder),
            teumi_view::gen_ui::GenSegment::Ui(ui) => {
                chart::rows(&ui, at.text().min(rich::TEXT_MAX))
            }
        });
    }
    if fence.is_some() {
        if !out.is_empty() {
            out.push(gap());
        }
        out.push(row([t(format!("{spinner} ")).gold(), t("Drawing").muted()]));
    }
    out
}

/// Whether `event` is the call the user is asked about: it does not run yet.
pub fn asked(s: &ViewModelSnapshot, event: &ToolEvent) -> bool {
    !event.done && s.pending_approval.as_ref().is_some_and(|p| p.tool == event.name)
}

/// What the running turn is at now, under the committed rows.
pub fn live(s: &ViewModelSnapshot, helpers: &[HelperRow], at: &At, spinner: &str) -> Vec<Row> {
    let mut blocks: Vec<Vec<Row>> = Vec::new();
    if !at.panel && s.running {
        let turn = s.history.iter().rev();
        let turn = turn.take_while(|row| !matches!(row.entry, TranscriptEntry::Task { .. }));
        let plan = turn.into_iter().find_map(|row| match &row.entry {
            TranscriptEntry::Plan { items } => Some(plan_rows(items, at.text())),
            _ => None,
        });
        blocks.push(pad(plan.unwrap_or_default()).collect());
    }
    if !at.panel {
        // The newest steps; a long run before them is one line.
        let live: Vec<&ToolEvent> = s.live_tools.iter().filter(|event| !asked(s, event)).collect();
        let hidden = live.len().saturating_sub(LIVE_STEPS);
        let hidden = if hidden > 1 { hidden } else { 0 };
        let mut steps: Vec<Row> = Vec::new();
        if hidden > 0 {
            steps.push(folded(at, &live[..hidden], false));
        }
        let most = output_rows(&live);
        steps.extend(live[hidden..].iter().flat_map(|event| running(at, event, most, spinner)));
        blocks.push(steps);
        blocks.push(helpers_at_work(helpers, at, spinner));
    } else {
        // The panel has the steps; what a command prints is too wide for it.
        let live: Vec<&ToolEvent> = s.live_tools.iter().filter(|e| !asked(s, e)).collect();
        let most = output_rows(&live);
        let prints = live.iter().filter(|event| !teumi_view::live_output(event, 1).is_empty());
        blocks.push(prints.flat_map(|event| running(at, event, most, spinner)).collect());
    }
    if s.show_reasoning && !s.streaming_reasoning.trim().is_empty() {
        let text = teumi_view::terminal_text(&s.streaming_reasoning);
        let run = t(text.trim().replace('\n', " ")).muted().mods(Modifier::ITALIC);
        let lines = wrap(&[run], at.text());
        let tail = lines.len().saturating_sub(3);
        blocks.push(lines.into_iter().skip(tail).map(|line| row(line).pad(LEAD)).collect());
    }
    if !s.streaming_text.trim().is_empty() {
        blocks.push(pad(streaming(&s.streaming_text, at, spinner)).collect());
    }
    let busy = s.live_tools.iter().any(|event| !event.done) || s.agents.iter().any(|a| a.running);
    let asks = s.pending_approval.is_some() || s.plan_pending.is_some();
    if s.running && !busy && !asks && s.streaming_text.trim().is_empty() {
        let runs = [t(format!("{spinner} ")).gold(), t("Thinking").muted()];
        blocks.push(vec![row(runs).pad(LEAD)]);
    }
    for steer in &s.pending_steers {
        let mut rows = prompt(steer, at.cols);
        if let Some(first) = rows.first_mut() {
            first.right = vec![t("it reads this next ").muted().on(Band::Soft)];
        }
        blocks.push(rows);
    }
    let mut out = Vec::new();
    for rows in blocks.into_iter().filter(|rows| !rows.is_empty()) {
        out.push(gap());
        out.extend(rows);
    }
    out
}

/// The helpers at work under a line that counts all of them, which names the
/// key of the overview. Nothing while none works.
fn helpers_at_work(helpers: &[HelperRow], at: &At, spinner: &str) -> Vec<Row> {
    let work: Vec<&AgentRowView> =
        helpers.iter().map(|row| &row.agent).filter(|agent| agent.running).collect();
    if work.is_empty() {
        return Vec::new();
    }
    let open = UiAction::Nav(NavStep::OpenHelpers);
    let count = agents_count(helpers.iter().map(|row| row.agent.state));
    let title = vec![t(AGENTS_TITLE).bold(), t(format!("  {count}")).muted()];
    let hint = if at.cols < 72 { "ctrl+a" } else { "ctrl+a shows them all" };
    let mut out = vec![sides(at, title, vec![t(hint).ink(Ink::Faint)]).hit(open.clone())];
    let now = teumi_view::now_epoch_ms();
    // One row more is no reason to count.
    let shown = if work.len() > LIVE_HELPERS + 1 { LIVE_HELPERS } else { work.len() };
    out.extend(work[..shown].iter().map(|agent| {
        sides(at, helper_runs(agent, spinner), vec![t(agent.time(now)).ink(Ink::Faint)])
            .hit(UiAction::Nav(NavStep::OpenAgent(agent.id.clone())))
    }));
    if shown < work.len() {
        let more = t(format!("  and {} more", work.len() - shown)).muted();
        out.push(sides(at, vec![more], Vec::new()).hit(open));
    }
    out
}

/// What a helper did and does now, and how it stands. Every step is there:
/// this is the page to look at its work.
pub fn helper(
    agent: &AgentRowView,
    log: Option<&AgentLogView>,
    at: &At,
    spinner: &str,
) -> Vec<Row> {
    let at = At { panel: false, running: agent.running, open: true, ..*at };
    let mut out = log.map(|log| history(&log.rows, &at)).unwrap_or_default();
    let mut end = Vec::new();
    if agent.running {
        end.extend(log.into_iter().flat_map(|log| &log.now).map(|e| step(&at, e, spinner)));
    }
    // Its row can be a moment ahead of its log, or the log of the row.
    if !agent.running || agent.state == AgentState::WaitingApproval || end.is_empty() {
        let word = if agent.state == AgentState::Running {
            t("Thinking").muted()
        } else {
            helper_doing(agent)
        };
        let mark = helper_mark(agent, spinner);
        end.push(sides(&at, vec![mark, word], vec![t(helper_size(agent)).muted()]));
    }
    if !out.is_empty() {
        out.push(gap());
    }
    out.extend(end);
    out
}

/// What a helper does now, or how it ended, in the colour that goes with it.
pub fn helper_doing(agent: &AgentRowView) -> Run {
    let word = t(agent.doing());
    match agent.state {
        AgentState::Running => word,
        AgentState::WaitingApproval => word.gold(),
        AgentState::Failed => word.ink(Ink::Bad),
        AgentState::Done | AgentState::Killed => word.muted(),
    }
}

/// `explore, 3 turns, 41s, 12.4k tokens`: who a helper is and what it used.
fn helper_size(agent: &AgentRowView) -> String {
    let who = teumi_view::terminal_text(&agent.label);
    let mut parts: Vec<String> =
        who.split_once(" \u{b7} ").map(|(who, _)| who.to_string()).into_iter().collect();
    match agent.turns {
        0 => {}
        1 => parts.push("1 turn".into()),
        n => parts.push(format!("{n} turns")),
    }
    parts.push(agent.time(teumi_view::now_epoch_ms()));
    parts.retain(|part| !part.is_empty());
    if agent.tokens > 0 {
        parts.push(format!("{} tokens", teumi_view::agents::agent_tokens(agent.tokens)));
    }
    parts.join(", ")
}

/// What a helper is there for: `Find every caller` of `explore · Find every
/// caller`.
pub fn helper_name(agent: &AgentRowView) -> String {
    let label = teumi_view::terminal_text(&agent.label);
    label.split_once(" \u{b7} ").map_or(label.as_ref(), |(_, what)| what).to_string()
}

pub fn helper_mark(agent: &AgentRowView, spinner: &str) -> Run {
    match agent.state {
        AgentState::Running => t(format!("{spinner} ")).gold(),
        AgentState::WaitingApproval => t("\u{25cf} ").gold(),
        AgentState::Done => t("\u{2713} ").ink(Ink::Good),
        AgentState::Failed => t("\u{2717} ").ink(Ink::Bad),
        AgentState::Killed => t("\u{25a0} ").muted(),
    }
}

/// A helper at work in one row: what it is there for, and what it is at.
pub fn helper_runs(agent: &AgentRowView, spinner: &str) -> Vec<Run> {
    let doing = helper_doing(agent);
    let doing = if agent.state == AgentState::Running { doing.muted() } else { doing };
    let gap = doing.with("  ");
    vec![helper_mark(agent, spinner), t(helper_name(agent)), gap, doing]
}

/// The helpers in one line, the open one marked: as many as fit, around it.
pub fn helper_strip(helpers: &[HelperRow], open: Option<&str>, cols: usize, spinner: &str) -> Row {
    let most = HELPER_NAME.min(cols.saturating_sub(24).max(6));
    let name = |agent: &AgentRowView| {
        let label = helper_name(agent);
        let mut name: String = label.chars().take(most).collect();
        if label.chars().count() > most {
            name = format!("{}\u{2026}", name.trim_end());
        }
        name
    };
    let helpers: Vec<&AgentRowView> = helpers.iter().map(|row| &row.agent).collect();
    let at = helpers.iter().position(|a| Some(a.id.as_str()) == open).unwrap_or(0);
    let wide = |agent: &AgentRowView| super::row::width(&name(agent)) + 5;
    let room = cols.saturating_sub(2 * LEAD + 12);
    let (mut from, mut to) = (at, (at + 1).min(helpers.len()));
    let mut used = helpers.get(at).map_or(0, |agent| wide(agent));
    // Grow to both sides while it fits.
    loop {
        let after = helpers.get(to).map(|agent| wide(agent)).filter(|w| used + w <= room);
        let before = from.checked_sub(1).map(|i| wide(helpers[i])).filter(|w| used + w <= room);
        match (after, before) {
            (Some(w), _) => (used, to) = (used + w, to + 1),
            (None, Some(w)) => (used, from) = (used + w, from - 1),
            (None, None) => break,
        }
    }
    let mut left = vec![t("Helpers  ").muted()];
    if from > 0 {
        left.push(t("\u{2039} ").ink(Ink::Faint));
    }
    for (i, agent) in helpers.iter().enumerate().take(to).skip(from) {
        let mark = helper_mark(agent, spinner);
        let open = i == at;
        let act = UiAction::Nav(NavStep::OpenAgent(agent.id.clone()));
        let mut runs = vec![mark, t(name(agent))];
        if open {
            runs = runs.into_iter().map(|run| run.bold().on(Band::Soft)).collect();
        } else {
            runs = runs.into_iter().map(|run| run.muted().hit(act.clone())).collect();
        }
        left.extend(runs);
        left.push(t("   "));
    }
    if to < helpers.len() {
        left.push(t("\u{203a}").ink(Ink::Faint));
    }
    row(left).pad(LEAD)
}

/// A blank chat: the fox, where you are, and what happens when you type.
pub fn welcome(s: &ViewModelSnapshot, place: &str, at: &At) -> Vec<Row> {
    use teumi_mobile_core::ApprovalModeWire;
    let does = match s.approval_mode {
        _ if s.phase == teumi_mobile_core::Phase::Plan => [
            "It plans first, and changes nothing until you say so.",
            "/build lets it start working.",
        ],
        Some(ApprovalModeWire::Ask) => [
            "It asks you before it edits files or runs commands.",
            "/mode yolo lets it work without asking.",
        ],
        Some(ApprovalModeWire::Deny) => {
            ["It reads files, and changes nothing.", "/mode ask lets it ask you for more."]
        }
        _ => [
            "It edits files and runs commands here without asking.",
            "/mode ask makes it check with you first.",
        ],
    };
    let mut lines = vec![gap(), row([t("Teumi").bold()])];
    if !place.is_empty() {
        lines.push(row([t(format!("Working in {}", place.replacen(" on ", ", on ", 1))).muted()]));
    }
    lines.push(gap());
    lines.push(row([t("Say what you want done, in your own words.")]));
    lines.extend(does.map(|line| row([t(line).muted()])));
    if crate::theme::first_run() {
        lines.push(row([t("/theme picks a look, ? lists the keys.").muted()]));
    }
    let widest = lines.iter().map(|row| super::row::runs_width(&row.left)).max().unwrap_or(0);
    let fox = Sprite::Icon;
    if !crate::mascot::enabled() || at.cols < 2 * LEAD + fox.cols() + 3 + widest {
        return lines.into_iter().flat_map(|line| wrapped(&line.left, at.cols, LEAD)).collect();
    }
    lines.resize(lines.len().max(fox.cell_rows()), gap());
    lines
        .into_iter()
        .enumerate()
        .map(|(n, line)| {
            let line = line.pad(2);
            if n < fox.cell_rows() {
                Row { sprite: Some((fox, n)), ..line }
            } else {
                line.pad(LEAD + fox.cols() + 1)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(cols: usize, running: bool) -> At<'static> {
        At { cols, folder: None, panel: false, running, open: false }
    }

    fn rendered(entry: TranscriptEntry) -> RenderedRow {
        RenderedRow { lines: teumi_mobile_core::entry_lines(&entry), entry }
    }

    fn event(name: &str, title: &str, file: Option<&str>) -> ToolEvent {
        ToolEvent {
            name: name.into(),
            title: Some(title.into()),
            done: true,
            files: file
                .map(|path| FileChange { path: path.into(), added: 3, removed: 1 })
                .into_iter()
                .collect(),
            ..ToolEvent::default()
        }
    }

    fn exchange() -> Vec<RenderedRow> {
        let tools = |events| TranscriptEntry::ToolSummary { line: String::new(), events };
        [
            TranscriptEntry::Task { text: "fix the reset test".into() },
            TranscriptEntry::Assistant { text: "Looking at the limiter.".into() },
            tools(vec![event("read", "a.js", None)]),
            TranscriptEntry::Model { model: "m".into(), reason: "r".into() },
            tools(vec![event("edit", "a.js", Some("a.js")), event("bash", "npm test", None)]),
            TranscriptEntry::Assistant { text: "It was the **window**.".into() },
        ]
        .map(rendered)
        .to_vec()
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|row| row.text().trim_end().to_string()).collect()
    }

    #[test]
    fn a_finished_turn_is_a_message_one_quiet_line_an_answer_and_its_files() {
        let out = texts(&history(&exchange(), &at(80, false)));
        let want = [
            "\u{258c} fix the reset test",
            "",
            "  Looking at the limiter.",
            "",
            "  \u{2713} 3 steps: 1 command, 1 file read, 1 changed",
            "",
            "  It was the window.",
            "",
            "  Changed  a.js  +3  \u{2212}1",
        ];
        assert_eq!(out.len(), want.len(), "{out:#?}");
        for (line, want) in out.iter().zip(want) {
            assert!(line.starts_with(want), "{line:?} is not {want:?}");
        }
        assert!(out[4].ends_with("ctrl+t shows them"));
        assert!(out[8].ends_with("/diff opens it"));
    }

    #[test]
    fn what_failed_is_red_and_stays_on_a_narrow_line() {
        let mut events: Vec<ToolEvent> =
            (0..3).map(|n| event("bash", &format!("test {n}"), None)).collect();
        events.extend([event("read", "a.js", None), event("edit", "a.js", Some("a.js"))]);
        events[0].exit = Some(1);
        let rows = [
            TranscriptEntry::Task { text: "fix it".into() },
            TranscriptEntry::ToolSummary { line: String::new(), events },
        ]
        .map(rendered);
        let out = history(&rows, &at(40, false));
        let line = out.iter().find(|row| row.text().contains("5 steps")).expect("the line");
        assert!(line.text().starts_with("  \u{2022} 5 steps, 1 failed: 3"), "{}", line.text());
        let failed = line.left.iter().find(|run| run.text.contains("failed")).expect("a run");
        assert_eq!(failed.ink, Ink::Bad);
    }

    #[test]
    fn a_step_shows_its_own_time_and_not_the_turns() {
        let mut run = ToolEvent { done: false, ..event("bash", "npm test", None) };
        assert_eq!(step_end(&run).text, "");
        run.started_ms = teumi_view::now_epoch_ms().map(|now| now - 42_000);
        assert!(step_end(&run).text.starts_with("42s"), "{}", step_end(&run).text);
    }

    #[test]
    fn steps_stay_open_while_the_turn_runs() {
        let rows = exchange();
        let out = texts(&history(&rows[..5], &at(80, true)));
        assert!(out.iter().any(|line| line.contains("\u{2713} Read a.js")), "{out:#?}");
        assert!(!out.iter().any(|line| line.contains("Changed  a.js")), "not over yet: {out:#?}");
        // Beside the panel they are one line.
        let beside = At { panel: true, ..at(80, true) };
        assert!(texts(&history(&rows[..5], &beside)).iter().any(|l| l.contains("3 steps")));
    }

    #[test]
    fn a_long_message_of_yours_is_folded() {
        let text = (1..=30).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        let out = prompt(&text, 40);
        assert_eq!(out.len(), PROMPT_ROWS + 1);
        assert!(out[PROMPT_ROWS].text().contains("20 more lines"));
        assert_eq!(prompt(&text[..text.find("line 12").unwrap_or(0) - 1], 40).len(), 11);
    }

    #[test]
    fn an_answer_that_arrives_with_a_chart_shows_the_chart_and_never_its_data() {
        let half = "Here:\n```teumi-ui\n{\"type\":\"chart\",\"kind\":\"bar\",\"poi";
        let out = texts(&streaming(half, &at(60, true), "*"));
        assert_eq!(out, ["Here:", "", "* Drawing"]);
        let whole = "Here:\n```teumi-ui\n{\"type\":\"chart\",\"kind\":\"bar\",\"points\":[{\"label\":\"a\",\"value\":2}]}\n```\nDone.";
        let out = texts(&streaming(whole, &at(60, true), "*")).join("\n");
        assert!(
            out.contains('\u{2588}') && out.contains("Done.") && !out.contains("teumi-ui"),
            "{out}"
        );
    }

    #[test]
    fn an_answer_stays_bright_when_more_work_follows() {
        let step = ToolEvent { name: "read".into(), done: true, ..ToolEvent::default() };
        let entries = [
            TranscriptEntry::Task { text: "sync".into() },
            TranscriptEntry::Assistant { text: "All **eight** skills are in.".into() },
            TranscriptEntry::ToolSummary { line: String::new(), events: vec![step] },
            TranscriptEntry::Assistant { text: "Checked.".into() },
        ];
        let rows: Vec<RenderedRow> =
            entries.iter().map(|e| RenderedRow { entry: e.clone(), lines: Vec::new() }).collect();
        let out = history(&rows, &at(60, false));
        let said = out.iter().find(|row| row.text().contains("eight")).unwrap();
        let words = said.left.iter().filter(|run| !run.text.trim().is_empty());
        assert!(words.clone().all(|run| run.ink == Ink::Text), "{said:?}");
        assert!(words.clone().any(|run| run.mods.contains(Modifier::BOLD)));
    }

    #[test]
    fn a_helpers_page_has_every_step_what_runs_now_and_how_it_stands() {
        let events: Vec<ToolEvent> =
            (1..=9).map(|n| event("read", &format!("{n}.js"), None)).collect();
        let entries = [
            TranscriptEntry::Task { text: "Find every caller".into() },
            TranscriptEntry::ToolSummary { line: String::new(), events },
        ];
        let log = AgentLogView {
            rows: entries.map(rendered).to_vec(),
            now: vec![ToolEvent { done: false, ..event("bash", "npm test", None) }],
            read: true,
            ..Default::default()
        };
        let mut agent = AgentRowView {
            id: "b".into(),
            label: "explore \u{b7} Find every caller of the limiter in here".into(),
            running: true,
            turns: 3,
            tokens: 12_400,
            ..Default::default()
        };
        let out = texts(&helper(&agent, Some(&log), &at(80, false), "*"));
        assert_eq!(out.iter().filter(|line| line.contains("Read ")).count(), 9, "{out:#?}");
        assert_eq!(out.last().unwrap(), "  * Running npm test");
        agent.running = false;
        agent.state = AgentState::Done;
        let out = texts(&helper(&agent, Some(&log), &at(80, false), "*"));
        let last = out.last().unwrap();
        assert!(last.starts_with("  \u{2713} Done"), "{last:?}");
        assert!(last.ends_with("explore, 3 turns, 12.4k tokens"), "{last:?}");

        // The line of helpers shows the open one whatever fits.
        let row = |n: usize| AgentRowView { id: n.to_string(), ..agent.clone() };
        let row = |n| HelperRow { agent: row(n), depth: 0, at_work: false };
        let many: Vec<HelperRow> = (0..9).map(row).collect();
        for cols in [40, 80, 140] {
            let strip = helper_strip(&many, Some("6"), cols, "*");
            let text = strip.text();
            assert!(super::super::row::width(&text) <= cols, "{cols}: {text:?}");
            let open: Vec<&Run> = strip.left.iter().filter(|r| r.band == Band::Soft).collect();
            assert!(open.iter().any(|run| run.text.starts_with("Find every")), "{text}");
        }
    }

    #[test]
    fn a_blank_chat_says_what_happens_when_you_type() {
        let ask = ViewModelSnapshot {
            approval_mode: Some(teumi_mobile_core::ApprovalModeWire::Ask),
            ..ViewModelSnapshot::default()
        };
        let text = texts(&welcome(&ask, "shop on main", &at(40, false))).join("\n");
        assert!(
            text.contains("Working in shop, on main") && text.contains("It asks you"),
            "{text}"
        );
        assert!(texts(&welcome(&ask, "", &at(24, false)))
            .iter()
            .all(|l| super::super::row::width(l) <= 24));
    }
}
