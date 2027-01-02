//! The pages of `page_req`: what fills the context, what was spent, what is
//! remembered, the to-do list, and what helps to find out why something went
//! wrong. Text for the reader screen; a line that starts with `# ` is a
//! heading.

use std::sync::Arc;

use teumi_core::context_use::ContextPart;
use teumi_core::memory::MemoryStore;
use teumi_core::{Engine, SessionEvent, SessionId};
use teumi_protocol::{PageKind, Payload};
use teumi_types::{Timestamp, Usage};
use teumi_view::{compact_tokens, sanitize_display, short};

use crate::dispatch::ServerState;
use crate::usage::{cache_hit_column, cost_text, subagent_split, usage_row_cost, Spend};

/// Sessions `/usage` reads, the newest first.
const USAGE_SESSIONS: usize = 300;
/// Model calls the debug page lists, the latest last.
const TRACES: usize = 20;
/// Characters of one remembered fact shown.
const FACT_CHARS: usize = 400;
/// The width of the bars.
const BAR: usize = 24;

pub async fn read(
    state: &Arc<ServerState>,
    session: Option<SessionId>,
    page: PageKind,
) -> Result<Payload, String> {
    let (title, text) = match page {
        PageKind::ReleaseNotes => return crate::github::release_notes().await,
        PageKind::Context => ("context", context(state, session).await?),
        PageKind::Usage => ("usage", usage(state, session).await?),
        PageKind::Memory => ("memory", memory(&engine(state, session).await?)),
        PageKind::Todo => ("to-do list", todo(state, session).await?),
        PageKind::Debug => ("debug", debug(state, session).await?),
        PageKind::Mcp => {
            let engine = state.hub.template().ok_or("no engine yet")?;
            (
                "MCP servers",
                crate::mcp::page(engine.tools.mcp(), &state.hub.mcp_not_signed_in()),
            )
        }
        PageKind::Cloud => ("cloud", crate::cloud::page(state).await?),
        PageKind::Report => {
            let text = crate::report::text(state.store.as_ref(), Timestamp::now()).await?;
            ("report", text)
        }
        PageKind::ReportAdvice => ("report", advice(state, session).await?),
        PageKind::Workflows => {
            let dir = engine(state, session).await?.config.working_dir;
            ("workflows", crate::workflow::page(&dir))
        }
    };
    Ok(Payload::Page {
        title: title.into(),
        text,
    })
}

/// The report with a model's advice ahead of it.
async fn advice(state: &Arc<ServerState>, session: Option<SessionId>) -> Result<String, String> {
    let report = crate::report::text(state.store.as_ref(), Timestamp::now()).await?;
    let engine = engine(state, session).await?;
    let said = engine.read_report(session, &report).await;
    let said = said.map_err(|e| e.to_string())?;
    Ok(format!(
        "# advice\n{}\n\n{report}",
        said.lines()
            .map(sanitize_display)
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// The session's engine, or the one a new session would get.
pub(crate) async fn engine(
    state: &Arc<ServerState>,
    session: Option<SessionId>,
) -> Result<Engine, String> {
    match session {
        Some(id) => {
            let handle = crate::side::known(state, id).await?;
            let engine = handle.engine_cell().clone();
            Ok(engine)
        }
        None => state
            .hub
            .template()
            .ok_or("the server is still starting".into()),
    }
}

async fn events(
    state: &Arc<ServerState>,
    session: Option<SessionId>,
) -> Result<Vec<SessionEvent>, String> {
    match session {
        Some(id) => state.store.load(id).await.map_err(|e| e.to_string()),
        None => Ok(Vec::new()),
    }
}

/// Rows with the first column to the left and the others to the right.
pub(crate) fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let wide = |at: usize| {
        rows.iter()
            .filter_map(|row| row.get(at))
            .map(|cell| cell.chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..columns).map(wide).collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (at, cell) in row.iter().enumerate() {
            let width = widths[at];
            if at == 0 {
                line.push_str(&format!("{cell:<width$}"));
            } else {
                line.push_str(&format!("  {cell:>width$}"));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn percent(part: u64, of: u64) -> String {
    match part.saturating_mul(100) / of.max(1) {
        0 if part > 0 => "<1%".into(),
        n => format!("{n}%"),
    }
}

fn plural(n: usize, thing: &str) -> String {
    format!("{n} {thing}{}", if n == 1 { "" } else { "s" })
}

async fn context(state: &Arc<ServerState>, session: Option<SessionId>) -> Result<String, String> {
    let engine = engine(state, session).await?;
    let used = engine
        .context_use(session)
        .await
        .map_err(|e| e.to_string())?;
    let mut out = format!(
        "# {} of {} tokens ({})\nEstimates of what the next request carries.\n\n",
        compact_tokens(used.used),
        compact_tokens(used.window),
        percent(used.used, used.window)
    );
    // One scale and one set of columns for both lists, so that they compare.
    let all = || used.fixed.iter().chain(&used.conversation);
    let wide = all().map(|part| sanitize_display(&part.label).chars().count());
    let wide = wide.max().unwrap_or(0);
    let most = all().map(|part| part.tokens).max().unwrap_or(0).max(1);
    let rows = |parts: &[ContextPart]| {
        let rows: Vec<Vec<String>> = parts
            .iter()
            .map(|part| {
                let bar = teumi_view::gen_ui::bar(part.tokens as f64 / most as f64, BAR);
                vec![
                    format!("{:<wide$}", sanitize_display(&part.label)),
                    format!("{:>6}", compact_tokens(part.tokens)),
                    format!("{:>4}", percent(part.tokens, used.window)),
                    format!("{bar:<BAR$}"),
                ]
            })
            .collect();
        table(&rows)
    };
    out.push_str("# with every request\n");
    out.push_str(&rows(&used.fixed));
    if !used.conversation.is_empty() {
        out.push_str("\n# the conversation\n");
        out.push_str(&rows(&used.conversation));
    }
    let limit = &engine.config.compaction;
    out.push_str("\n# making room\n");
    out.push_str(&match used.droppable.call_ids.len() {
        0 => "/context drop has nothing to take out: no old tool output worth it.\n".into(),
        n => format!(
            "/context drop takes the output of {} out, about {} tokens, without asking a model. \
             The next message is then read without the cache once.\n",
            plural(n, "old tool call"),
            compact_tokens(used.droppable.tokens)
        ),
    });
    out.push_str("/compact writes a summary of the older part with a model.\n");
    out.push_str(&if limit.enabled {
        format!(
            "Teumi does that by itself at {:.0}%.\n",
            limit.threshold_frac * 100.0
        )
    } else {
        "Teumi does not do that by itself: /autocompact on.\n".into()
    });
    Ok(out)
}

/// `/context drop`.
pub async fn drop_output(state: &Arc<ServerState>, id: SessionId) -> Result<Payload, String> {
    let handle = crate::side::known(state, id).await?;
    if handle.is_busy() {
        return Err("a task is running: /context drop when it is done".into());
    }
    let engine = handle.engine_cell().clone();
    let old = engine
        .drop_old_output(id)
        .await
        .map_err(|e| e.to_string())?;
    handle.refresh_context().await;
    Ok(Payload::Note {
        text: match old {
            None => "no old tool output worth taking out".into(),
            Some(old) => format!(
                "about {} tokens of old tool output taken out",
                compact_tokens(old.tokens)
            ),
        },
    })
}

fn spend_rows(spend: &Spend) -> String {
    let row = |label: &str, usage: &Usage, cost: f64| {
        vec![
            sanitize_display(label),
            compact_tokens(usage.input_tokens),
            compact_tokens(usage.output_tokens),
            cache_hit_column(usage),
            cost_text(cost),
        ]
    };
    let mut rows = vec![["", "in", "out", "from cache", "cost"]
        .map(String::from)
        .to_vec()];
    for model in &spend.order {
        let usage = &spend.per_model[model];
        rows.push(row(model, usage, usage_row_cost(model, usage)));
    }
    if spend.order.len() > 1 {
        let (total, cost) = spend.total();
        rows.push(row("total", &total, cost));
    }
    let mut out = table(&rows);
    if let Some((lead, sub)) = subagent_split(&spend.order, &spend.per_model) {
        out.push_str(&format!(
            "sub-agents took {:.0}% of the cost\n",
            100.0 * sub / (lead + sub)
        ));
    }
    out
}

/// The accounts of each provider that has several, and which one answers.
fn accounts_in_use() -> String {
    use teumi_core::accounts::{provider_name, rows, CHATGPT};
    let registry = teumi_core::auth::provider_registry().into_iter();
    let providers = std::iter::once(CHATGPT).chain(registry.map(|info| info.provider_id));
    let mut out = String::new();
    for provider in providers {
        let rows = rows(provider);
        if rows.len() < 2 {
            continue;
        }
        out.push_str(&format!("\n# {}\n", provider_name(provider)));
        for row in rows {
            let (kind, number) = (row.kind.word(), row.number);
            // By number only: guests of a share link can read the page too.
            out.push_str(&format!("- {kind} {number}: {}\n", row.state));
        }
    }
    out
}

async fn usage(state: &Arc<ServerState>, session: Option<SessionId>) -> Result<String, String> {
    let mut out = String::from("# this session\n");
    let mut here = Spend::default();
    here.add(&events(state, session).await?);
    if here.is_empty() {
        out.push_str("nothing yet\n");
    } else {
        out.push_str(&spend_rows(&here));
    }

    out.push_str(&accounts_in_use());
    let now = Timestamp::now();
    let sessions = state.store.list().await.map_err(|e| e.to_string())?;
    let mut spans = [
        ("last 24 hours", 1),
        ("last 7 days", 7),
        ("last 30 days", 30),
    ]
    .map(|(name, days)| (name, days, 0usize, Spend::default()));
    let recent: Vec<_> = sessions
        .iter()
        .filter(|meta| (now - meta.updated_at).as_hours() < 30 * 24)
        // Its spend stands in its lead's log too.
        .filter(|meta| meta.agent_of.is_none())
        .collect();
    for meta in recent.iter().take(USAGE_SESSIONS) {
        let log = state.store.load(meta.id).await.unwrap_or_default();
        let age = (now - meta.updated_at).as_hours();
        for (_, days, count, spend) in &mut spans {
            if age < i64::from(*days) * 24 {
                *count += usize::from(spend.add(&log));
            }
        }
    }
    out.push_str("\n# all sessions, by when they were last used\n");
    let mut rows = vec![["", "sessions", "in", "out", "from cache", "cost"]
        .map(String::from)
        .to_vec()];
    for (name, _, count, spend) in &spans {
        let (total, cost) = spend.total();
        rows.push(vec![
            name.to_string(),
            count.to_string(),
            compact_tokens(total.input_tokens),
            compact_tokens(total.output_tokens),
            cache_hit_column(&total),
            cost_text(cost),
        ]);
    }
    out.push_str(&table(&rows));
    let month = &spans[2].3;
    if !month.is_empty() {
        out.push_str("\n# last 30 days, by model\n");
        out.push_str(&spend_rows(month));
    }
    out.push_str("\nTokens as the providers report them. Costs are list prices: a subscription is not billed like this, and n/a means a model without a price.\n");
    if recent.len() > USAGE_SESSIONS {
        out.push_str(&format!(
            "Only the newest {USAGE_SESSIONS} sessions are counted; `teumi usage` reads them all.\n"
        ));
    }
    Ok(out)
}

fn facts(store: teumi_core::Result<MemoryStore>) -> String {
    let Ok(store) = store else {
        return "cannot be read\n".into();
    };
    let stats = store.stats();
    let mut out = String::new();
    for (id, label, _) in store.facts_oldest_first() {
        let title = teumi_core::memory::entry_title(&label);
        let resting = stats.get(&id).is_some_and(|stat| stat.relegated);
        let body = store.read_entry(title).ok().flatten().unwrap_or_default();
        let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!(
            "- {}: {}{}\n",
            sanitize_display(title),
            short(&sanitize_display(&body), FACT_CHARS),
            if resting {
                " (only found by a search)"
            } else {
                ""
            }
        ));
    }
    if out.is_empty() {
        out.push_str("nothing yet\n");
    }
    out
}

fn memory(engine: &Engine) -> String {
    let dir = &engine.config.working_dir;
    let mut out = String::from(
        "# files the agent reads at the start\n\
         a change counts from the next chat, or after /compact\n",
    );
    let file = ["AGENTS.md", "CLAUDE.md"]
        .into_iter()
        .find(|name| dir.join(name).is_file());
    match file {
        Some(name) => out.push_str(&format!(
            "{name}, about {} tokens\n",
            compact_tokens(teumi_core::estimate_tokens(
                &teumi_core::context::load_memory(dir)
            ))
        )),
        None => out.push_str("no AGENTS.md here: /init writes one\n"),
    }
    for source in teumi_core::context::project_rule_sources(dir) {
        out.push_str(&sanitize_display(&source));
        out.push('\n');
    }
    let (rules, wrong) = teumi_core::rules::list(dir, engine.config.skills.home());
    if !rules.is_empty() || !wrong.is_empty() {
        out.push_str("\n# rules it hears only when it breaks them\n");
        for rule in rules {
            let source = sanitize_display(&rule.source);
            out.push_str(&format!("{source}, on {}\n", rule.on.label()));
        }
        for why in wrong {
            out.push_str(&format!("not used: {}\n", sanitize_display(&why)));
        }
    }
    match &engine.config.memory_root {
        None => out.push_str("\nTeumi remembers nothing between sessions here.\n"),
        Some(root) => {
            out.push_str("\n# remembered about this project\n");
            out.push_str(&facts(MemoryStore::for_workspace(root, dir)));
            out.push_str("\n# remembered about you, in every project\n");
            out.push_str(&facts(MemoryStore::for_global(root)));
            out.push_str("\n/memory forget <title> removes one.\n");
        }
    }
    out
}

/// `/memory forget <title>`: from the project's memory, else from the one
/// every project shares.
pub async fn forget(
    state: &Arc<ServerState>,
    session: Option<SessionId>,
    title: &str,
) -> Result<Payload, String> {
    let engine = engine(state, session).await?;
    let root = engine
        .config
        .memory_root
        .as_ref()
        .ok_or("Teumi remembers nothing between sessions here")?;
    let stores = [
        MemoryStore::for_workspace(root, &engine.config.working_dir),
        MemoryStore::for_global(root),
    ];
    for store in stores {
        let store = store.map_err(|e| e.to_string())?;
        if store.forget(title).map_err(|e| e.to_string())? {
            teumi_core::first_read::read_again_everywhere();
            return Ok(Payload::Note {
                text: format!("forgot: {}", sanitize_display(title.trim())),
            });
        }
    }
    Err(format!(
        "nothing is remembered as \"{}\": /memory lists the titles",
        sanitize_display(title.trim())
    ))
}

async fn todo(state: &Arc<ServerState>, session: Option<SessionId>) -> Result<String, String> {
    let events = events(state, session).await?;
    let events = teumi_core::branch::live_events(&events);
    let items = events.iter().rev().find_map(|event| match event {
        SessionEvent::Plan { items } => Some(items),
        _ => None,
    });
    let items = items.map(Vec::as_slice).unwrap_or_default();
    if items.is_empty() {
        return Ok("The agent keeps no list for this session. It makes one for work of several steps, or when you ask.\n".into());
    }
    let done = items.iter().filter(|item| item.status == "done").count();
    let mut out = format!("# {done} of {} done\n", items.len());
    for item in items {
        let mark = match item.status.as_str() {
            "done" => "[x]",
            "active" => "[>]",
            "blocked" => "[!]",
            _ => "[ ]",
        };
        out.push_str(&format!("{mark} {}\n", sanitize_display(&item.text)));
        let check = sanitize_display(item.done_criteria.trim());
        if !check.is_empty() {
            out.push_str(&format!("    done when: {check}\n"));
        }
    }
    Ok(out)
}

/// A setting as its wire word.
fn word<T: serde::Serialize>(value: T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(word)) => word,
        _ => "unknown".into(),
    }
}

async fn debug(state: &Arc<ServerState>, session: Option<SessionId>) -> Result<String, String> {
    let engine = engine(state, session).await?;
    let config = &engine.config;
    let mut rows = vec![
        ("Teumi", state.version.clone()),
        (
            "system",
            format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ),
        ("server process", std::process::id().to_string()),
        ("folder", config.working_dir.display().to_string()),
    ];
    if let Some(id) = session {
        let live = crate::side::known(state, id).await?.live_state();
        rows.extend([
            ("session", id.to_string()),
            ("model", format!("{} ({})", live.model, live.provider)),
            ("approvals", word(live.approval_mode)),
            ("sandbox", word(live.sandbox)),
        ]);
    }
    let mut providers: Vec<&str> = engine.providers.keys().map(String::as_str).collect();
    providers.sort_unstable();
    rows.push(("providers ready", providers.join(", ")));
    let mut out = String::from("# this installation\n");
    for (name, value) in rows {
        out.push_str(&format!("{name:<16}  {}\n", sanitize_display(&value)));
    }

    out.push_str("\n# tools\n");
    let used = engine.context_use(None).await.map_err(|e| e.to_string())?;
    for part in used
        .fixed
        .iter()
        .filter(|part| part.label.contains(" tools"))
    {
        out.push_str(&format!("{}\n", sanitize_display(&part.label)));
    }

    let events = events(state, session).await?;
    let mut traces: Vec<Vec<String>> = Vec::new();
    for event in &events {
        let SessionEvent::TurnTrace {
            turn,
            model,
            latency_ms,
            usage,
            cost_usd,
            failure_label,
            ..
        } = event
        else {
            continue;
        };
        let ended = failure_label.clone().unwrap_or_default();
        // The record that closes a run made no call of its own.
        if let (None, Some(last)) = (usage, traces.last_mut()) {
            last[5] = ended;
            continue;
        }
        let tokens = |u: Usage| compact_tokens(u.input_tokens + u.output_tokens);
        traces.push(vec![
            format!("{turn}  {}", sanitize_display(model)),
            latency_ms.map_or("-".into(), |ms| format!("{:.1}s", ms as f64 / 1000.0)),
            usage.map_or("-".into(), tokens),
            usage.map_or("-".into(), |u| cache_hit_column(&u)),
            cost_usd.map_or("-".into(), cost_text),
            ended,
        ]);
    }
    out.push_str("\n# model calls, the latest last\n");
    if traces.is_empty() {
        out.push_str("none yet\n");
    } else {
        let mut rows = vec![["call", "time", "tokens", "from cache", "cost", "ended"]
            .map(String::from)
            .to_vec()];
        rows.extend_from_slice(&traces[traces.len().saturating_sub(TRACES)..]);
        out.push_str(&table(&rows));
        if traces.len() > TRACES {
            let id = session.map(|id| id.to_string()).unwrap_or_default();
            out.push_str(&format!(
                "{} calls in all: teumi traces {id}\n",
                traces.len()
            ));
        }
    }
    let log = teumi_core::brand::env_var("RUST_LOG").filter(|v| !v.is_empty());
    out.push_str(
        "\n# for more\n`teumi doctor` checks the sign-ins and the tools on this machine.\n",
    );
    out.push_str(&match log {
        Some(level) => format!("The server logs at {}.\n", sanitize_display(&level)),
        None => "Start with `teumi --verbose` to have the server log what it does.\n".into(),
    });
    out.push_str("/feedback <text> reports a problem.\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_lines_up() {
        let rows =
            [["", "in"], ["claude", "12k"], ["x", "3"]].map(|row| row.map(String::from).to_vec());
        assert_eq!(table(&rows), "         in\nclaude  12k\nx         3\n");
        assert_eq!(percent(1, 1000), "<1%");
        assert_eq!(percent(0, 1000), "0%");
        assert_eq!(percent(5, 0), "500%");
    }
}
