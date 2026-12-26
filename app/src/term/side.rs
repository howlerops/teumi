//! The panel beside the conversation on a wide window: what is happening
//! now, the plan, what was done, and what changed.

use teumi_types::AgentState;
use teumi_view::agents::AGENTS_TITLE;
use teumi_view::steps::{step_failed, step_words, FileChange};
use teumi_view::{ToolEvent, TranscriptEntry};

use super::ink::Ink;
use super::row::{gap, row, runs_width, t, Row, Run};
use super::{talk, Scene};
use crate::chat::UiAction;
use crate::nav::NavStep;

/// The window needs this many columns for a panel beside the text.
pub const FROM: usize = 110;

/// Helpers at work that have rows of their own.
const HELPERS: usize = 4;

/// The panel's columns on a window of `cols`, its rule and gap included.
pub fn width(cols: usize) -> usize {
    (cols * 32 / 100).clamp(36, 50)
}

fn title(text: &str) -> Row {
    row([t(text).muted()])
}

/// `running`: the turn still does. A step without a result in one that was
/// stopped does not go on.
fn entry(event: &ToolEvent, running: bool, spinner: &str) -> Row {
    let (verb, what) = step_words(event);
    if !event.done && !running {
        return row([t("\u{25a0} ").muted(), t(format!("{verb} {what}")).muted()]);
    }
    if !event.done {
        return row([t(format!("{spinner} ")).gold(), t(format!("{verb} ")).bold(), t(what)])
            .right([talk::step_end(event)]);
    }
    let mark = if step_failed(event) {
        t("\u{2717} ").ink(Ink::Bad)
    } else {
        t("\u{2713} ").ink(Ink::Good)
    };
    let row = row([mark, t(format!("{verb} {what}"))]);
    // How it went wrong, and how much a change is; the rest is on ctrl+t.
    if step_failed(event) || !event.files.is_empty() {
        row.right([talk::step_end(event)])
    } else {
        row
    }
}

/// The tail of `rows`, with a count of what was cut.
fn tail(rows: Vec<Row>, room: usize) -> Vec<Row> {
    if rows.len() <= room {
        return rows;
    }
    let cut = rows.len() - room.max(1) + 1;
    let mut out = vec![row([t(format!("{cut} before these")).ink(Ink::Faint)])];
    out.extend(rows.into_iter().skip(cut));
    out
}

/// The helpers at work, each with what it does under its name, and how many
/// are over: the way to the overview stays when the last one is done.
fn helpers(scene: &Scene) -> Vec<Row> {
    let all = scene.nav.helpers.iter().map(|row| &row.agent);
    let (work, over): (Vec<_>, Vec<_>) = all.partition(|agent| agent.running);
    let open = UiAction::Nav(NavStep::OpenHelpers);
    let key = [t("ctrl+a").ink(Ink::Faint)];
    if work.is_empty() {
        let count = t(format!("  {} finished", over.len())).muted();
        return vec![row([t(AGENTS_TITLE).muted(), count]).right(key).hit(open)];
    }
    let mut out = vec![title(AGENTS_TITLE).right(key).hit(open.clone())];
    let now = teumi_view::now_epoch_ms();
    let shown = if work.len() > HELPERS + 1 { HELPERS } else { work.len() };
    for agent in &work[..shown] {
        let step = UiAction::Nav(NavStep::OpenAgent(agent.id.clone()));
        let name = [talk::helper_mark(agent, scene.spinner), t(talk::helper_name(agent))];
        let time = [t(agent.time(now)).ink(Ink::Faint)];
        out.push(row(name).right(time).hit(step.clone()));
        let doing = talk::helper_doing(agent);
        let quiet = agent.state == AgentState::Running;
        let doing = if quiet { doing.muted() } else { doing };
        out.push(row([t("  "), doing]).hit(step));
    }
    let more = work.len() - shown;
    let rest = match (more, over.len()) {
        (0, 0) => return out,
        (0, over) => format!("{over} finished"),
        (more, 0) => format!("{more} more at work"),
        (more, over) => format!("{more} more at work, {over} finished"),
    };
    out.push(row([t("  "), t(rest).ink(Ink::Faint)]).hit(open));
    out
}

/// Money and memory, small, at the bottom.
fn totals(scene: &Scene) -> Vec<Row> {
    let s = &scene.snap;
    let mut out = Vec::new();
    if let Some(gauge) = s.context_gauge.filter(|g| g.window > 0) {
        let share = gauge.used * 100 / gauge.window;
        let ink = if share >= 85 { Ink::Warn } else { Ink::Muted };
        out.push(row([t("Memory").muted()]).right([t(format!("{share}% full")).ink(ink)]));
    }
    let cost: f64 = s
        .history
        .iter()
        .filter_map(|row| match &row.entry {
            TranscriptEntry::Usage { cost_usd, .. } => *cost_usd,
            _ => None,
        })
        .sum();
    if s.cumulative_tokens > 0 {
        let used = teumi_view::compact_tokens(s.cumulative_tokens);
        let spent = if cost > 0.0 { format!(", ${cost:.2}") } else { String::new() };
        out.push(row([t("Used").muted()]).right([t(format!("{used} tokens{spent}")).muted()]));
    }
    out
}

/// The panel in `cols` by `rows`.
pub fn rows(scene: &Scene, files: &[FileChange], cols: usize, rows: usize) -> Vec<Row> {
    let s = &scene.snap;
    let from = s.history.iter().rposition(|row| matches!(row.entry, TranscriptEntry::Task { .. }));
    let turn = &s.history[from.unwrap_or(0)..];
    let committed = turn.iter().flat_map(|row| match &row.entry {
        TranscriptEntry::ToolSummary { events, .. } => events.as_slice(),
        _ => &[],
    });
    let (done, now): (Vec<&ToolEvent>, Vec<&ToolEvent>) = committed
        .chain(s.live_tools.iter().filter(|event| !talk::asked(s, event)))
        .partition(|event| event.done);
    let show = |event: &&ToolEvent| entry(event, s.running, scene.spinner);

    let mut top: Vec<Vec<Row>> = Vec::new();
    let plan = turn.iter().rev().find_map(|row| match &row.entry {
        TranscriptEntry::Plan { items } => Some(items),
        _ => None,
    });
    if let Some(items) = plan {
        top.push(talk::plan_rows(items, cols));
    }
    let mut bottom: Vec<Vec<Row>> = Vec::new();
    if !scene.nav.helpers.is_empty() {
        bottom.push(helpers(scene));
    }
    if !files.is_empty() {
        let mut section = vec![title("Changed in this chat").right([t("/diff").ink(Ink::Faint)])];
        let list = files.iter().map(|file| {
            // The end of a long path says which file it is.
            let counts: Vec<Run> = talk::change_runs(file, None).split_off(1);
            let room = cols.saturating_sub(runs_width(&counts) + 1);
            let mut path = file.path.clone();
            if super::row::width(&path) > room {
                let cut = path.chars().count() - room.saturating_sub(1).min(path.chars().count());
                path = format!("\u{2026}{}", path.chars().skip(cut).collect::<String>());
            }
            let name = super::rich::file_run(&file.path, scene.folder.as_deref()).with(path);
            row([name]).right(counts).hit(UiAction::Nav(NavStep::OpenDiff(String::new())))
        });
        section.extend(tail(list.collect(), 8));
        bottom.push(section);
    }
    let totals = totals(scene);
    let tall = |sections: &[Vec<Row>]| sections.iter().map(|s| s.len() + 1).sum::<usize>();
    let left = rows.saturating_sub(tall(&top) + tall(&bottom) + totals.len() + 1);
    // What runs is the list's newest row, so nothing moves when it is done.
    let steps: Vec<Row> = done.iter().chain(&now).map(show).collect();
    if !steps.is_empty() && left >= 4 {
        let mut section = vec![title("Steps in this turn")];
        section.extend(tail(steps, left - 2));
        top.push(section);
    }
    let mut out: Vec<Row> = Vec::new();
    for section in top.into_iter().chain(bottom) {
        if !out.is_empty() {
            out.push(gap());
        }
        out.extend(section);
    }
    out.truncate(rows.saturating_sub(totals.len() + 1));
    while out.len() + totals.len() < rows {
        out.push(gap());
    }
    out.extend(totals);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_says_how_it_failed_and_how_much_it_changed() {
        let event = |name: &str| ToolEvent {
            name: name.into(),
            title: Some("a.js".into()),
            done: true,
            ..ToolEvent::default()
        };
        let text = |event: &ToolEvent| {
            let row = entry(event, false, "*");
            (row.left.iter().map(|run| run.text.as_str()).collect::<String>(), row.right)
        };
        let failed = ToolEvent { exit: Some(2), ..event("bash") };
        let (left, right) = text(&failed);
        assert_eq!((left.as_str(), right[0].text.as_str()), ("\u{2717} Ran a.js", "exit 2"));
        let change = FileChange { path: "a.js".into(), added: 2, removed: 1 };
        let (left, right) = text(&ToolEvent { files: vec![change], ..event("edit") });
        assert_eq!(
            (left.as_str(), right[0].text.as_str()),
            ("\u{2713} Changed a.js", "+2 \u{2212}1")
        );
        let (left, _) = text(&ToolEvent { is_error: true, ..event("edit") });
        assert_eq!(left, "\u{2717} Couldn't change a.js");
        assert!(text(&event("read")).1.is_empty());
    }
}
