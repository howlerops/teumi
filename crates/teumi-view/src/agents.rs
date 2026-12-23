//! The subagent tree every client shows: one line per subagent, children
//! under the subagent that started them, and the block header that sums
//! the run. Shared copy, so the terminal and the web read the same.
//!
//! A line reads `✓ explore · Find callers · 3 turns · 12.4k tok · 41s`;
//! a running one adds what it is doing (`· now grep`), a nested one is
//! indented under its parent with `↳`.

use crate::{agent_state_word, SwarmRow};
use teumi_types::AgentState;

/// Deepest nesting the tree indents; deeper rows stay at this depth.
const MAX_INDENT: usize = 4;

/// The glyph in front of a row, by state.
pub fn state_glyph(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "⏵",
        AgentState::WaitingApproval => "⧗",
        AgentState::Done => "✓",
        AgentState::Failed => "✗",
        AgentState::Killed => "■",
    }
}

/// Token counts for agent rows: `950`, `12.4k`, `180k`, `1.2M`.
pub fn agent_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=99_999 => format!("{:.1}k", n as f64 / 1_000.0),
        100_000..=999_999 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// Elapsed time for agent rows: `41s`, `2m 05s`, `1h 03m`.
pub fn agent_elapsed(ms: u64) -> String {
    let secs = ms / 1_000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3_600, (secs % 3_600) / 60),
    }
}

/// How long a step runs before its row says so.
pub const LONG_STEP_MS: u64 = 15_000;
/// The same for a file read or a search, which normally take milliseconds.
pub const LONG_FILE_STEP_MS: u64 = 5_000;

/// What a live row adds once its step has run for `ms`: the time, and for a
/// file read that it is the file (its drive) that does not answer. `None`
/// for a short step.
pub fn long_step_note(tool: &str, ms: u64) -> Option<String> {
    let reads = matches!(tool, "read" | "read_minified");
    let searches = matches!(tool, "glob" | "grep");
    let long = if reads || searches {
        LONG_FILE_STEP_MS
    } else {
        LONG_STEP_MS
    };
    if ms < long {
        return None;
    }
    let time = agent_elapsed(ms);
    Some(if reads {
        format!("no answer for {time}")
    } else {
        time
    })
}

/// The tool a live row names: `● read …` for the run's own, `… · now read`
/// for a subagent's. `None` for a row that is not live.
pub fn live_row_tool(row: &str) -> Option<&str> {
    let row = row.trim_start_matches([' ', '↳']);
    if let Some(rest) = row.strip_prefix("● ") {
        return rest.split_whitespace().next();
    }
    row.starts_with(state_glyph(AgentState::Running))
        .then(|| row.rsplit_once(" · now ").map(|(_, tool)| tool))
        .flatten()
}

/// One row's line, without indentation. `now_ms` is the clock for a row's
/// elapsed time (`None` leaves it out, as for rows rebuilt from a snapshot).
pub fn agent_line(row: &SwarmRow, now_ms: Option<u64>) -> String {
    let state = row.effective_state();
    let mut parts = vec![format!("{} {}", state_glyph(state), row.label)];
    match state {
        AgentState::Running => {}
        other => parts.push(agent_state_word(other).to_string()),
    }
    parts.push(format!(
        "{} turn{}",
        row.turns,
        if row.turns == 1 { "" } else { "s" }
    ));
    parts.push(format!("{} tok", agent_tokens(row.tokens)));
    if let (Some(start), Some(now)) = (row.started_ms, now_ms) {
        parts.push(agent_elapsed(now.saturating_sub(start)));
    }
    if matches!(state, AgentState::Running | AgentState::WaitingApproval) {
        if let Some(tool) = row.last_tool.as_deref() {
            parts.push(format!("now {tool}"));
        }
    }
    parts.join(" · ")
}

/// The tree: rows in start order, each child right under its parent and
/// indented one step per level. A row whose parent is not in `rows` is a
/// top-level row.
pub fn agent_tree(rows: &[SwarmRow], now_ms: Option<u64>) -> Vec<String> {
    agent_tree_order(rows)
        .into_iter()
        .map(|(index, depth)| {
            let line = agent_line(&rows[index], now_ms);
            if depth == 0 {
                line
            } else {
                let indent = "  ".repeat(depth.min(MAX_INDENT) - 1);
                format!("{indent}  ↳ {line}")
            }
        })
        .collect()
}

/// The order [`agent_tree`] draws `rows` in, as `(index into rows, depth)`.
/// Screens that pair each drawn line with its row (to open or kill it) use
/// this so a tap on a nested line opens that line's agent.
pub fn agent_tree_order(rows: &[SwarmRow]) -> Vec<(usize, usize)> {
    let known = |id: &str| rows.iter().any(|r| r.id == id);
    let mut out = Vec::with_capacity(rows.len());
    let mut placed = vec![false; rows.len()];
    for (index, row) in rows.iter().enumerate() {
        let top = row
            .parent_id
            .as_deref()
            .is_none_or(|p| !known(p) || p == row.id);
        if top {
            place(rows, index, 0, &mut placed, &mut out);
        }
    }
    // Anything left (a parent loop) still shows, at the top level.
    for index in 0..rows.len() {
        if !placed[index] {
            place(rows, index, 0, &mut placed, &mut out);
        }
    }
    out
}

fn place(
    rows: &[SwarmRow],
    index: usize,
    depth: usize,
    placed: &mut [bool],
    out: &mut Vec<(usize, usize)>,
) {
    if placed[index] {
        return;
    }
    placed[index] = true;
    out.push((index, depth));
    let id = rows[index].id.as_str();
    for (child, row) in rows.iter().enumerate() {
        if row.parent_id.as_deref() == Some(id) && child != index {
            place(rows, child, depth + 1, placed, out);
        }
    }
}

/// The block header: `⎇ 3 agents · 2 done, 1 failed · 45.2k tok`.
pub fn agent_block_header(rows: &[SwarmRow]) -> String {
    let count = rows.len();
    let mut tally: Vec<(AgentState, usize)> = Vec::new();
    for row in rows {
        let state = row.effective_state();
        match tally.iter_mut().find(|(s, _)| *s == state) {
            Some((_, n)) => *n += 1,
            None => tally.push((state, 1)),
        }
    }
    let order = [
        AgentState::Running,
        AgentState::WaitingApproval,
        AgentState::Done,
        AgentState::Failed,
        AgentState::Killed,
    ];
    let states: Vec<String> = order
        .iter()
        .filter_map(|state| {
            tally
                .iter()
                .find(|(s, _)| s == state)
                .map(|(_, n)| format!("{n} {}", agent_state_word(*state)))
        })
        .collect();
    let tokens: u64 = rows.iter().map(|r| r.tokens).sum();
    format!(
        "⎇ {count} agent{} · {} · {} tok",
        if count == 1 { "" } else { "s" },
        states.join(", "),
        agent_tokens(tokens)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, label: &str, parent: Option<&str>, state: AgentState) -> SwarmRow {
        SwarmRow {
            id: id.into(),
            label: label.into(),
            turns: 3,
            tokens: 12_400,
            last_tool: Some("grep".into()),
            done: None,
            started_ms: Some(1_000),
            state,
            parent_id: parent.map(str::to_string),
            ..SwarmRow::default()
        }
    }

    #[test]
    fn a_step_that_takes_long_says_how_long() {
        assert_eq!(long_step_note("read", 4_999), None);
        assert_eq!(long_step_note("grep", 6_000).as_deref(), Some("6s"));
        assert_eq!(long_step_note("bash", 14_999), None);
        assert_eq!(
            long_step_note("read", 45_000).as_deref(),
            Some("no answer for 45s")
        );
        assert_eq!(
            long_step_note("thinking", 125_000).as_deref(),
            Some("2m 05s")
        );
        let running = agent_line(&row("a", "plan", None, AgentState::Running), None);
        assert_eq!(live_row_tool(&format!("    ↳ {running}")), Some("grep"));
        assert_eq!(live_row_tool("● bash …"), Some("bash"));
        assert_eq!(live_row_tool("✓ read — 2 KB"), None);
        let done = agent_line(&row("a", "plan", None, AgentState::Done), None);
        assert_eq!(live_row_tool(&done), None);
    }

    #[test]
    fn a_running_row_says_what_it_is_doing() {
        let line = agent_line(
            &row("a", "explore · Find callers", None, AgentState::Running),
            Some(42_000),
        );
        assert_eq!(
            line,
            "⏵ explore · Find callers · 3 turns · 12.4k tok · 41s · now grep"
        );
        let done = agent_line(&row("a", "plan", None, AgentState::Done), None);
        assert_eq!(done, "✓ plan · done · 3 turns · 12.4k tok");
    }

    #[test]
    fn children_sit_under_their_parent() {
        let rows = vec![
            row("a", "general · Fix the bug", None, AgentState::Running),
            row("b", "reviewer · Check it", None, AgentState::Done),
            row("c", "explore · Find callers", Some("a"), AgentState::Failed),
            row("d", "explore · Read tests", Some("c"), AgentState::Killed),
            row("e", "orphan", Some("zz"), AgentState::Done),
        ];
        let tree = agent_tree(&rows, None);
        assert_eq!(tree.len(), 5);
        assert!(tree[0].starts_with("⏵ general · Fix the bug"));
        assert!(tree[1].starts_with("  ↳ ✗ explore · Find callers · failed"));
        assert!(tree[2].starts_with("    ↳ ■ explore · Read tests · killed"));
        assert!(tree[3].starts_with("✓ reviewer"));
        assert!(
            tree[4].starts_with("✓ orphan"),
            "an unknown parent is top level"
        );
        // Screens pair line i with this order's row i.
        let order: Vec<usize> = agent_tree_order(&rows).iter().map(|(i, _)| *i).collect();
        assert_eq!(order, vec![0, 2, 3, 1, 4]);
    }

    #[test]
    fn a_parent_loop_still_shows_every_row() {
        let rows = vec![
            row("a", "one", Some("b"), AgentState::Done),
            row("b", "two", Some("a"), AgentState::Done),
        ];
        assert_eq!(agent_tree(&rows, None).len(), 2);
    }

    #[test]
    fn the_header_counts_states_and_tokens() {
        let rows = vec![
            row("a", "x", None, AgentState::Done),
            row("b", "y", None, AgentState::Done),
            row("c", "z", None, AgentState::Failed),
        ];
        assert_eq!(
            agent_block_header(&rows),
            "⎇ 3 agents · 2 done, 1 failed · 37.2k tok"
        );
        assert_eq!(agent_tokens(950), "950");
        assert_eq!(agent_tokens(180_400), "180k");
        assert_eq!(agent_tokens(1_250_000), "1.2M");
        assert_eq!(agent_elapsed(125_000), "2m 05s");
        assert_eq!(agent_elapsed(3_780_000), "1h 03m");
    }
}
