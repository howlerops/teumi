//! The subagent tree every client shows: one line per subagent, children
//! under the subagent that started them, and the block header that sums
//! the run. Shared copy, so the terminal and the web read the same.
//!
//! A line reads `✓ explore · Find callers · 3 turns · 12.4k tok · 41s`;
//! a running one adds what it is doing (`· now grep limiter`), a nested one is
//! indented under its parent with `↳`.

use crate::steps::step_words;
use crate::{agent_state_word, SwarmRow, ToolEvent};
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
        .then(|| row.split_once(" · now ")?.1.split_whitespace().next())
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
    if let Some(ms) = now_ms.and_then(|now| row.ran_ms(Some(now))) {
        parts.push(agent_elapsed(ms));
    }
    if matches!(state, AgentState::Running | AgentState::WaitingApproval) {
        if let Some(tool) = row.last_tool.as_deref() {
            let title = row.last_title.as_deref().unwrap_or_default();
            parts.push(format!("now {tool} {title}").trim_end().to_string());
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
    let kin: Vec<Kin> = rows
        .iter()
        .map(|row| (row.id.as_str(), row.parent_id.as_deref()))
        .collect();
    tree_order(&kin)
}

/// A subagent's id and the id of the one that started it.
pub type Kin<'a> = (&'a str, Option<&'a str>);

fn tree_order(rows: &[Kin]) -> Vec<(usize, usize)> {
    let known = |id: &str| rows.iter().any(|(other, _)| *other == id);
    let mut out = Vec::with_capacity(rows.len());
    let mut placed = vec![false; rows.len()];
    for (index, (id, parent)) in rows.iter().enumerate() {
        let top = parent.is_none_or(|p| !known(p) || p == *id);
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

/// One line of the overview of every subagent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Its place in the rows it was made from.
    pub index: usize,
    /// Levels under the subagent that started its family.
    pub depth: usize,
    /// It stands with the ones at work: it works, or one of its family does.
    pub at_work: bool,
}

/// The order of the overview of every subagent: the families with one at work
/// first, as they started, then the ones that are over, the newest first. A
/// child stands under its parent. `rows` are in start order, each with
/// whether it works.
pub fn overview_order(rows: &[(Kin, bool)]) -> Vec<Placed> {
    let kin: Vec<Kin> = rows.iter().map(|(kin, _)| *kin).collect();
    let mut families: Vec<Vec<(usize, usize)>> = Vec::new();
    for (index, depth) in tree_order(&kin) {
        match families.last_mut().filter(|_| depth > 0) {
            Some(family) => family.push((index, depth)),
            None => families.push(vec![(index, depth)]),
        }
    }
    let works = |family: &[(usize, usize)]| family.iter().any(|(index, _)| rows[*index].1);
    let (work, mut over): (Vec<_>, Vec<_>) = families.into_iter().partition(|f| works(f));
    over.reverse();
    let placed = |family: Vec<(usize, usize)>, at_work| {
        family.into_iter().map(move |(index, depth)| Placed {
            index,
            depth: depth.min(MAX_INDENT),
            at_work,
        })
    };
    let work = work.into_iter().flat_map(|family| placed(family, true));
    work.chain(over.into_iter().flat_map(|family| placed(family, false)))
        .collect()
}

/// What a subagent does now, in words: `Reading src/a.rs`, or how it ended.
pub fn agent_doing(state: AgentState, tool: Option<&str>, title: Option<&str>) -> String {
    match state {
        AgentState::Running => match tool.filter(|tool| *tool != THINKING) {
            Some(tool) => {
                let event = ToolEvent {
                    name: tool.to_string(),
                    title: title.map(str::to_string),
                    ..ToolEvent::default()
                };
                let (verb, what) = step_words(&event);
                format!("{verb} {what}").trim_end().to_string()
            }
            None => "Thinking".to_string(),
        },
        AgentState::WaitingApproval => match title {
            Some(title) => format!("{AGENT_WAITS}: {title}"),
            None => AGENT_WAITS.to_string(),
        },
        AgentState::Done => "Done".to_string(),
        AgentState::Failed => "It didn't finish".to_string(),
        AgentState::Killed => "You stopped it".to_string(),
    }
}

/// The overview of every subagent: its title, its two groups, and what it
/// says when there is none.
pub const AGENTS_TITLE: &str = "Helpers";
pub const AGENTS_AT_WORK: &str = "At work";
pub const AGENTS_OVER: &str = "Finished";
pub const AGENTS_NONE: &str = "No helpers in this chat yet.";
pub const AGENTS_NONE_HINT: &str =
    "Teumi starts one for a part of the work that can go on by itself. \
     /subtask starts one of yours.";

/// What the core calls the time between a subagent's tools.
const THINKING: &str = "thinking";

/// A subagent that asked for something says so, and then what it acts on.
const AGENT_WAITS: &str = "Waiting for your yes";

/// How many subagents are at what: `2 working, 1 waiting for your yes, 3
/// done`. Empty when there is none.
pub fn agents_count(states: impl IntoIterator<Item = AgentState>) -> String {
    let mut counts = [0usize; 5];
    for state in states {
        counts[match state {
            AgentState::Running => 0,
            AgentState::WaitingApproval => 1,
            AgentState::Done => 2,
            AgentState::Failed => 3,
            AgentState::Killed => 4,
        }] += 1;
    }
    let words = [
        "working",
        "waiting for your yes",
        "done",
        "didn't finish",
        "stopped",
    ];
    let parts: Vec<String> = counts
        .iter()
        .zip(words)
        .filter(|(n, _)| **n > 0)
        .map(|(n, word)| format!("{n} {word}"))
        .collect();
    parts.join(", ")
}

fn place(
    rows: &[Kin],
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
    let id = rows[index].0;
    for (child, (_, parent)) in rows.iter().enumerate() {
        if *parent == Some(id) && child != index {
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
    fn the_overview_has_the_ones_at_work_first_and_families_together() {
        let rows = [
            (("a", None), false),
            (("b", None), false),
            // b is done, but its child still works.
            (("c", Some("b")), true),
            (("d", Some("a")), false),
            (("e", None), false),
        ];
        let placed: Vec<(&str, usize, bool)> = overview_order(&rows)
            .iter()
            .map(|at| (rows[at.index].0 .0, at.depth, at.at_work))
            .collect();
        assert_eq!(
            placed,
            [
                ("b", 0, true),
                ("c", 1, true),
                ("e", 0, false),
                ("a", 0, false),
                ("d", 1, false),
            ]
        );
        assert!(overview_order(&[]).is_empty());
    }

    #[test]
    fn a_subagent_says_what_it_does_with_the_file_or_command() {
        let doing = |state, tool, title| agent_doing(state, tool, title);
        use AgentState::*;
        for (state, tool, title, words) in [
            (Running, Some("read"), Some("src/A.rs"), "Reading src/A.rs"),
            (Running, Some("bash"), None, "Running a command"),
            (Running, Some("thinking"), None, "Thinking"),
            (Running, None, None, "Thinking"),
            (
                WaitingApproval,
                Some("bash"),
                Some("npm test"),
                "Waiting for your yes: npm test",
            ),
            (Done, Some("read"), Some("a"), "Done"),
            (Failed, None, None, "It didn't finish"),
            (Killed, None, None, "You stopped it"),
        ] {
            assert_eq!(doing(state, tool, title), words);
        }
        let states = [Done, Running, Failed, Running, WaitingApproval, Done];
        assert_eq!(
            agents_count(states),
            "2 working, 1 waiting for your yes, 2 done, 1 didn't finish"
        );
        assert_eq!(agents_count([]), "");
    }

    #[test]
    fn a_live_row_names_what_its_tool_acts_on() {
        let on = SwarmRow {
            last_title: Some("fn main in src".into()),
            ..row("a", "plan", None, AgentState::Running)
        };
        let line = agent_line(&on, None);
        assert!(line.ends_with("now grep fn main in src"), "{line}");
        assert_eq!(live_row_tool(&line), Some("grep"));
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
