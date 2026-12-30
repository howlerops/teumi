//! The panel beside the conversation on a wide window: how wide it is, and
//! what stands under its list of steps or files ([`super::work_rows`]).

use teumi_view::agents::AGENTS_TITLE;
use teumi_view::TranscriptEntry;

use super::ink::Ink;
use super::row::{row, t, Row};
use super::Scene;
use crate::chat::UiAction;
use crate::nav::NavStep;

/// The window needs this many columns for a panel beside the text.
pub const FROM: usize = 110;

/// The panel's columns on a window of `cols`, its rule and gap included.
pub fn width(cols: usize) -> usize {
    (cols * 32 / 100).clamp(36, 50)
}

/// The way to the overview of the helpers, while there are any.
fn helpers(scene: &Scene) -> Option<Row> {
    let all = scene.nav.helpers.len();
    let work = scene.nav.helpers.iter().filter(|row| row.agent.running).count();
    let said = match (all, work) {
        (0, _) => return None,
        (all, 0) => format!("{all} finished"),
        (_, work) => format!("{work} at work"),
    };
    let right = [t(format!("{said}  ")).muted(), t("ctrl+a").ink(Ink::Faint)];
    let open = UiAction::Nav(NavStep::OpenHelpers);
    Some(row([t(AGENTS_TITLE).muted()]).right(right).hit(open))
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

/// The rows at the foot of the panel.
pub fn below(scene: &Scene) -> Vec<Row> {
    helpers(scene).into_iter().chain(totals(scene)).collect()
}
