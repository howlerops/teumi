//! The `delegate` tool (Phase 5c A2 — the Kilo post-orchestrator pattern):
//! spawns a subagent in an isolated context, optionally shaped by a named
//! persona (`[agents.<name>]` — its own system prompt, forced model, tool
//! permissions) with its own token budget. Large tasks become subtasks that
//! run in their own context; the parent sees the result, not the work.
//!
//! `explore` remains the read-only special case; `delegate` is the general
//! form (it can edit files when the run's approval mode and the persona's
//! lists allow it).

use crate::common::{internal_tool_error, tool_err};
use crate::reduce::reduce_output;
use crate::subagent_output;
use crate::validate::validate_args;
use std::sync::Mutex;
use teumi_core::{Tool, ToolCtx, ToolOutcome, ToolSpec};

const NAME: &str = "delegate";
const MERGE_NAME: &str = "merge_worktree";
/// The agent a call runs when it names none (when defined).
const DEFAULT_AGENT: &str = "general";
const MAX_BYTES: usize = 10 * 1024;
/// Budget when neither the call nor the agent names one.
const DEFAULT_BUDGET_TOKENS: u64 = teumi_core::agents::GENERAL_BUDGET_TOKENS;
/// Highest budget a call or agent may ask for, in price-weighted tokens
/// (`teumi_core::budget::cost_weighted_tokens`). A sanity bound, not a
/// working limit: the child's turn cap stops a runaway child long before it
/// (and `--max-cost`, when the user sets one; there is none by default).
const MAX_BUDGET_TOKENS: u64 = 50_000_000;
/// Process-wide cap on background delegates that are running at once.
const MAX_BACKGROUND_DELEGATES: usize = 4;

/// Builds a `git` command rooted at `dir` with provider credentials removed
/// from its environment (the git steps themselves live in
/// `teumi_core::worktree`, which scrubs the same way).
#[cfg(test)]
fn git_command(dir: &std::path::Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    teumi_core::hooks::scrub_tokio_command(&mut cmd);
    cmd.current_dir(dir);
    cmd
}

/// A running background delegate's join handle, kept so the engine can abort
/// it on interrupt. `registry` and `id` let an abort mark the status entry.
struct BackgroundTask {
    id: String,
    registry:
        std::sync::Arc<Mutex<std::collections::HashMap<String, teumi_core::BackgroundDelegate>>>,
    handle: tokio::task::JoinHandle<()>,
}

static BACKGROUND_TASKS: Mutex<Vec<BackgroundTask>> = Mutex::new(Vec::new());

fn background_tasks() -> std::sync::MutexGuard<'static, Vec<BackgroundTask>> {
    BACKGROUND_TASKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Drops finished tasks and returns how many are still running.
fn running_background_count(tasks: &mut Vec<BackgroundTask>) -> usize {
    tasks.retain(|t| !t.handle.is_finished());
    tasks.len()
}

fn background_cap_error() -> ToolOutcome {
    tool_err(
        NAME,
        format!(
            "{MAX_BACKGROUND_DELEGATES} background subagents are already running; wait for one \
             to finish (check with delegate_status), then retry"
        ),
        MAX_BYTES,
    )
}

/// Aborts every background delegate that is still running and marks its
/// status entry as failed. Returns how many were aborted. Registered as a
/// `teumi_core::interrupt` hook by the default tool registry, so a user
/// interrupt (TUI Esc, Ctrl-C) stops detached delegates too.
pub fn abort_background_delegates() -> usize {
    let tasks = std::mem::take(&mut *background_tasks());
    let mut aborted = 0;
    for task in tasks {
        if task.handle.is_finished() {
            continue;
        }
        task.handle.abort();
        aborted += 1;
        if let Ok(mut guard) = task.registry.lock() {
            if let Some(entry) = guard.get_mut(&task.id) {
                if matches!(entry.status, teumi_core::BackgroundStatus::Running) {
                    entry.status = teumi_core::BackgroundStatus::Done {
                        brief: "aborted before it finished".to_string(),
                        tokens: 0,
                        turns: 0,
                        is_error: true,
                    };
                }
            }
        }
    }
    aborted
}

/// Writes what a background child spent to its lead's log, like the usage of
/// a child the lead waited for.
async fn log_spend(
    engine: &teumi_core::Engine,
    lead: teumi_core::SessionId,
    spent: &teumi_core::subagent::ChildSpend,
) {
    if spent.usage.total() == 0 {
        return;
    }
    let event = teumi_core::SessionEvent::Usage {
        model: match spent.model.as_str() {
            "" => format!("subagent ({NAME})"),
            model => format!("subagent ({NAME}: {model})"),
        },
        usage: spent.usage,
    };
    if let Err(error) = engine.store.append(lead, &event).await {
        tracing::warn!(session = %lead, %error, "a background subagent's cost is not saved");
    }
}

/// Stops the background delegates of a process that is about to end, and
/// waits until each has written what it spent, at most `limit`.
pub async fn settle_background_delegates(limit: std::time::Duration) {
    let end = tokio::time::Instant::now() + limit;
    while running_background_count(&mut background_tasks()) > 0 && tokio::time::Instant::now() < end
    {
        // Again each time: one that was only just started joins late.
        teumi_core::subagent::stop_background();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The child's tool filter: the call's list narrowed to the agent's list.
/// A call can narrow an agent's tools, never widen them.
fn narrow_tools(asked: Option<Vec<String>>, allowed: Option<Vec<String>>) -> Option<Vec<String>> {
    match (asked, allowed) {
        (Some(asked), Some(allowed)) => {
            let may = |t: &String| teumi_core::other_agents::lists_tool(&allowed, t);
            Some(asked.into_iter().filter(may).collect())
        }
        (Some(asked), None) => Some(asked),
        (None, allowed) => allowed,
    }
}

/// A child that stopped at its turn or token limit with work left, kept so
/// the lead can continue it (`delegate {"continue": "<id>"}`).
#[derive(Clone)]
struct Paused {
    /// The lead session it belongs to (`None` outside a session: tests).
    lead: Option<teumi_core::SessionId>,
    /// The child's own session, which a continue resumes.
    child: teumi_core::SessionId,
    label: String,
    persona: Option<teumi_core::PersonaSpec>,
    tool_filter: Option<Vec<String>>,
    budget: u64,
    /// Where it works: the lead's tree, or its own worktree.
    dir: std::path::PathBuf,
    /// Its worktree is a `[pair] intercom = "branches"` item: merge it into
    /// the lead's tree once it finishes.
    merge: bool,
}

/// Paused children by check-in id, each with its insertion sequence number
/// (eviction drops the oldest). Process-wide like the persistent-session
/// map; entries are scoped by lead session on lookup.
type PausedMap = std::collections::BTreeMap<String, (u64, Paused)>;

static PAUSED: Mutex<PausedMap> = Mutex::new(std::collections::BTreeMap::new());
static PAUSED_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Entries kept before the oldest are dropped (a bound, not a policy).
const MAX_PAUSED: usize = 256;

fn paused() -> std::sync::MutexGuard<'static, PausedMap> {
    PAUSED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records a paused child and returns its check-in id.
fn remember_paused(entry: Paused, id: Option<String>) -> String {
    let seq = PAUSED_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    insert_paused(&mut paused(), MAX_PAUSED, seq, entry, id)
}

/// Inserts `entry` under `id` (a fresh id when `None` or already taken:
/// an existing entry is never overwritten), dropping the oldest entries
/// first so at most `cap` remain.
fn insert_paused(
    map: &mut PausedMap,
    cap: usize,
    seq: u64,
    entry: Paused,
    id: Option<String>,
) -> String {
    let id = match id {
        Some(id) if !map.contains_key(&id) => id,
        _ => loop {
            let fresh = format!("p-{}", teumi_core::subagent::new_worktree_id());
            if !map.contains_key(&fresh) {
                break fresh;
            }
        },
    };
    while map.len() >= cap.max(1) {
        let oldest = map
            .iter()
            .min_by_key(|(_, (seq, _))| *seq)
            .map(|(id, _)| id.clone());
        match oldest {
            Some(oldest) => map.remove(&oldest),
            None => break,
        };
    }
    map.insert(id.clone(), (seq, entry));
    id
}

/// Takes the paused child `id` of lead session `lead`.
fn take_paused(id: &str, lead: Option<teumi_core::SessionId>) -> Option<Paused> {
    let mut map = paused();
    if map.get(id).is_some_and(|(_, p)| p.lead == lead) {
        map.remove(id).map(|(_, p)| p)
    } else {
        None
    }
}

/// Forgets `lead`'s paused entries for child session `child` (a persistent
/// hand-off resumed that child, so its check-in no longer applies).
fn drop_paused_child(lead: Option<teumi_core::SessionId>, child: teumi_core::SessionId) {
    paused().retain(|_, (_, p)| !(p.lead == lead && p.child == child));
}

/// When `report` stopped at a limit, records the child as paused and
/// returns its check-in: which limit, its own status, and the question.
/// `None` when it ended on its own (or was stopped by the user).
fn check_in(
    report: &teumi_core::subagent::ExploreReport,
    template: Paused,
    reuse_id: Option<String>,
) -> Option<String> {
    let limit = report.limit.filter(|_| !report.killed)?;
    let child = report.session?;
    let detail = match limit {
        teumi_core::subagent::ChildLimit::Turns => format!(
            "{} turns",
            teumi_core::agents::subagent_max_turns(template.persona.as_ref())
        ),
        teumi_core::subagent::ChildLimit::Budget => {
            format!("{} weighted tokens", template.budget)
        }
    };
    let merge = template.merge;
    let dir = template.dir.clone();
    let id = remember_paused(Paused { child, ..template }, reuse_id);
    let status = match report.brief.trim() {
        "" => "(it gave no status)",
        text => text,
    };
    let place = if merge {
        format!(
            " It keeps working in its worktree {} and is merged into your tree when it finishes.",
            dir.display()
        )
    } else {
        String::new()
    };
    Some(format!(
        "PAUSED at its {} ({detail}), not finished. Its status:\n{status}\n\n\
         Keep going? `delegate {{\"continue\": \"{id}\"}}` resumes it where it stopped with a \
         fresh allowance of the same size (add `task` for guidance).{place} \
         Or do the rest yourself.",
        limit.name()
    ))
}

/// The task a continued child gets.
fn continue_task(entry: &Paused, guidance: Option<&str>) -> String {
    let mut task = format!(
        "Your lead asks you to keep going. Continue where you stopped and finish the remaining \
         work, then give your normal final report. You have a fresh allowance ({} turns, {} \
         weighted tokens).",
        teumi_core::agents::subagent_max_turns(entry.persona.as_ref()),
        entry.budget
    );
    if let Some(guidance) = guidance {
        task.push_str(&format!("\n\nYour lead adds: {guidance}"));
    }
    task
}

/// `delegate {"continue": id}`: resumes the paused child `id` in its own
/// session and place with a fresh allowance of the same size. A branches
/// item is merged into the lead's tree when it finishes; one that pauses
/// again checks in again under the same id.
async fn continue_paused(
    engine: &std::sync::Arc<teumi_core::Engine>,
    ctx: &ToolCtx,
    id: &str,
    args: &serde_json::Value,
) -> ToolOutcome {
    for key in ["tasks", "background", "isolate", "output_schema"] {
        if args.get(key).is_some_and(|v| !v.is_null() && v != false) {
            return tool_err(
                NAME,
                format!("`continue` resumes one paused subagent; drop `{key}`"),
                MAX_BYTES,
            );
        }
    }
    let Some(entry) = take_paused(id, ctx.session_id) else {
        return tool_err(
            NAME,
            format!(
                "no paused subagent `{id}` in this session (it may have been continued already); \
                 start a new `task` instead"
            ),
            MAX_BYTES,
        );
    };
    let guidance = args
        .get("task")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let task = continue_task(&entry, guidance);
    // Kept to re-register under the same id when the continue fails.
    let retry = entry.clone();
    let owner =
        teumi_core::subagent::ChildOwner::for_session(ctx.session_id).resuming(Some(entry.child));
    let report = teumi_core::subagent::delegate_labeled(
        owner,
        &entry.label,
        engine,
        &task,
        entry.persona.as_ref(),
        entry.tool_filter.as_deref(),
        entry.budget,
        Some(&entry.dir),
    )
    .await;
    let mut report = match report {
        Ok(report) => report,
        Err(e) => {
            let kept = if retry.merge {
                format!(" (its worktree is kept at {})", retry.dir.display())
            } else {
                String::new()
            };
            // Still paused under the same id: the lead may retry.
            let id = remember_paused(retry, Some(id.to_string()));
            return charged(
                tool_err(
                    NAME,
                    format!(
                        "continuing `{id}` failed: {e}. It is still paused{kept}: retry with \
                         `delegate {{\"continue\": \"{id}\"}}` or do the rest yourself"
                    ),
                    MAX_BYTES,
                ),
                teumi_core::subagent::failed_spend(&e),
            );
        }
    };
    if report.killed && entry.merge {
        report.brief = format!(
            "{}\nmerge: {}",
            report.brief,
            ItemMerge::Kept(entry.dir.clone()).line()
        );
    }
    let merge = entry.merge && !report.killed;
    let tree = entry.dir.clone();
    let paused = check_in(&report, entry, Some(id.to_string()));
    let mut text = match &paused {
        Some(check_in) => check_in.clone(),
        None => std::mem::take(&mut report.brief),
    };
    let mut meta = teumi_core::subagent::spend_meta(&report);
    if merge && paused.is_none() {
        let merged = merge_item(ctx, &tree, &format!("{id} (continued)")).await;
        text.push_str(&format!("\nmerge: {}", merged.line()));
        meta["intercom_merges"] = merge_meta(&[Some(merged)]);
    }
    ToolOutcome {
        content: reduce_output(
            format!(
                "{text}\n(delegate: {} tok, {} turns)",
                report.usage.total(),
                report.turns
            ),
            MAX_BYTES,
        ),
        is_error: report.killed || (paused.is_none() && text.trim().is_empty()),
        usage: Some(report.usage),
        meta: Some(meta),
        pictures: Vec::new(),
    }
}

/// Most children one batch call may name.
const MAX_BATCH_TASKS: usize = 8;
/// Children of one batch that run at the same time; the rest wait
/// (`[pair] max_parallel` raises or lowers it for pair mode's tool).
const MAX_PARALLEL_CHILDREN: usize = 4;
/// Room for a batch's combined result (each brief gets an equal share).
const MAX_BATCH_BYTES: usize = 24 * 1024;

/// One child, resolved from a call (or one item of a batch): its row label,
/// the full task text, the agent, the tool filter and the budget.
struct Job {
    label: String,
    task: String,
    persona: Option<teumi_core::PersonaSpec>,
    tool_filter: Option<Vec<String>>,
    budget: u64,
}

/// Resolves one child from `item` (the call's own arguments, or one entry
/// of `tasks`). An unknown agent is an error listing what exists, never a
/// silent fall-through to another agent.
fn prepare_job(
    engine: &teumi_core::Engine,
    item: &serde_json::Value,
    shared_context: Option<&str>,
    lead_context: Option<&str>,
    default_agent: Option<&str>,
) -> Result<Job, String> {
    let task = item
        .get("task")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "missing `task`".to_string())?;
    // An explicitly named agent always wins; the tool's default agent (pair
    // mode's partner) only fills in when the call names none.
    let named = named_agent(item).or(default_agent);
    let personas = &engine.config.personas;
    let nested = engine.config.subagent_depth > 0;
    // No agent named: the `general` agent when it is defined (its budget),
    // else the plain parent-shaped child. A subagent's own children must be
    // one of the agents its `spawns` lists, never the plain child.
    let persona = match named {
        None if nested && !personas.contains_key(DEFAULT_AGENT) => {
            let allowed: Vec<&str> = personas.keys().map(|s| s.as_str()).collect();
            return Err(format!(
                "name an `agent`: this subagent may start {}",
                allowed.join(", ")
            ));
        }
        None => personas.get(DEFAULT_AGENT),
        Some(name) => match personas.get(name) {
            Some(persona) => Some(persona),
            None => {
                let available: Vec<&str> = personas.keys().map(|s| s.as_str()).collect();
                return Err(format!(
                    "unknown agent `{name}` — configured: {}",
                    if available.is_empty() {
                        "(none)".to_string()
                    } else {
                        available.join(", ")
                    }
                ));
            }
        },
    };
    let agent_name = named.unwrap_or(if personas.contains_key(DEFAULT_AGENT) {
        DEFAULT_AGENT
    } else {
        NAME
    });
    let label = teumi_core::subagent::child_label(
        agent_name,
        item.get("description").and_then(|v| v.as_str()),
        task,
    );
    let asked_tools = item.get("tools").and_then(|v| v.as_array()).map(|items| {
        items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<String>>()
    });
    let budget = item
        .get("budget_tokens")
        .and_then(|v| v.as_u64())
        .or(persona.and_then(|p| p.budget_tokens))
        .unwrap_or(DEFAULT_BUDGET_TOKENS)
        .clamp(1_000, MAX_BUDGET_TOKENS);
    // A nested child never gets more than its parent subagent's own budget.
    let budget = match engine.config.max_total_tokens {
        cap if nested && cap > 0 => budget.min(cap.max(1_000)),
        _ => budget,
    };
    // The call can narrow the agent's tools, never widen them.
    let tool_filter = narrow_tools(asked_tools, persona.and_then(|p| p.tools.clone()));
    let task = match shared_context {
        Some(context) => format!("{context}\n\n## Your task\n{task}"),
        None => task.to_string(),
    };
    // An agent with `full_context` (pair mode's partner) also gets the
    // lead's conversation so far, ahead of everything else.
    let task = match lead_context.filter(|_| persona.and_then(|p| p.full_context) == Some(true)) {
        Some(conversation) if shared_context.is_some() => format!("{conversation}\n\n{task}"),
        Some(conversation) => format!("{conversation}\n\n## Your task\n{task}"),
        None => task,
    };
    Ok(Job {
        label,
        task,
        persona: persona.cloned(),
        tool_filter,
        budget,
    })
}

/// The lead's conversation, when any child of this call goes to an agent
/// with `full_context`; read once per call. `None` otherwise, or outside a
/// session (unit tests).
async fn lead_context_for(
    engine: &teumi_core::Engine,
    ctx: &ToolCtx,
    items: Option<&serde_json::Value>,
    args: &serde_json::Value,
    seen: usize,
    default_agent: Option<&str>,
) -> Option<(String, usize)> {
    let wants_full = |item: &serde_json::Value| {
        named_agent(item)
            .or(default_agent)
            .and_then(|name| engine.config.personas.get(name))
            .and_then(|p| p.full_context)
            == Some(true)
    };
    let any = match items.and_then(|v| v.as_array()) {
        Some(list) => list.iter().any(wants_full),
        None => wants_full(args),
    };
    if !any {
        return None;
    }
    teumi_core::subagent::handoff_transcript(
        engine,
        ctx.session_id?,
        teumi_core::subagent::MAX_HANDOFF_CHARS,
        seen,
    )
    .await
}

/// The agent a call names (`agent`, or the older `persona`).
fn named_agent(item: &serde_json::Value) -> Option<&str> {
    item.get("agent")
        .or_else(|| item.get("persona"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
}

/// Runs a batch: every item is checked first (one bad item fails the call
/// before any child starts), then up to `parallel` run at
/// once ([`MAX_PARALLEL_CHILDREN`] unless pair mode sets `max_parallel`). The result lists each child in order, with its own outcome; the
/// call is an error only when every child failed.
#[allow(clippy::too_many_arguments)]
async fn run_batch(
    engine: &std::sync::Arc<teumi_core::Engine>,
    ctx: &ToolCtx,
    items: &serde_json::Value,
    shared_context: Option<&str>,
    lead_context: Option<&str>,
    schema: Option<&serde_json::Value>,
    args: &serde_json::Value,
    default_agent: Option<&str>,
    parallel: usize,
) -> ToolOutcome {
    let Some(items) = items.as_array() else {
        return tool_err(NAME, "`tasks` must be an array of objects", MAX_BYTES);
    };
    if items.is_empty() {
        return tool_err(NAME, "`tasks` is empty", MAX_BYTES);
    }
    if items.len() > MAX_BATCH_TASKS {
        return tool_err(
            NAME,
            format!(
                "`tasks` has {} items; at most {MAX_BATCH_TASKS} per call",
                items.len()
            ),
            MAX_BYTES,
        );
    }
    for key in ["background", "isolate"] {
        if args.get(key).and_then(|v| v.as_bool()).unwrap_or(false) {
            return tool_err(
                NAME,
                format!("`{key}` works with a single `task`, not with `tasks`"),
                MAX_BYTES,
            );
        }
    }
    let mut jobs = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return tool_err(
                NAME,
                format!("`tasks[{index}]` must be an object with a `task`"),
                MAX_BYTES,
            );
        }
        match prepare_job(engine, item, shared_context, lead_context, default_agent) {
            Ok(mut job) => {
                if let Some(schema) = schema {
                    job.task.push_str(&subagent_output::schema_prompt(schema));
                }
                jobs.push(job);
            }
            Err(message) => {
                return tool_err(NAME, format!("`tasks[{index}]`: {message}"), MAX_BYTES);
            }
        }
    }

    // G8 `[pair] intercom = "branches"`: every item works in its own git
    // worktree and is merged back afterwards.
    let branches = engine.config.subagent_depth == 0
        && engine
            .config
            .intercom
            .as_ref()
            .is_some_and(|i| i.mode() == teumi_core::board::IntercomMode::Branches);
    let mut trees: Vec<Option<std::path::PathBuf>> = vec![None; jobs.len()];
    let mut lead_dirty = false;
    if branches {
        for slot in trees.iter_mut() {
            let path = teumi_core::worktree::path_for(
                &ctx.working_dir,
                &teumi_core::subagent::new_worktree_id(),
            );
            if let Err(detail) = teumi_core::worktree::create(&ctx.working_dir, &path).await {
                for made in trees.iter().flatten() {
                    teumi_core::worktree::remove(&ctx.working_dir, made).await;
                }
                return tool_err(
                    NAME,
                    format!(
                        "`[pair] intercom = \"branches\"` needs a git repo with at least one commit: {detail}"
                    ),
                    MAX_BYTES,
                );
            }
            *slot = Some(path);
        }
        lead_dirty = teumi_core::worktree::is_dirty(&ctx.working_dir)
            .await
            .unwrap_or(false);
    }

    let owner = teumi_core::subagent::ChildOwner::for_session(ctx.session_id);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(parallel));
    // A JoinSet aborts its children when dropped, so a cancelled turn stops
    // the whole batch.
    let mut set = tokio::task::JoinSet::new();
    let labels: Vec<String> = jobs.iter().map(|job| job.label.clone()).collect();
    let templates: Vec<Paused> = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| Paused {
            lead: ctx.session_id,
            child: teumi_core::SessionId::nil(),
            label: job.label.clone(),
            persona: job.persona.clone(),
            tool_filter: job.tool_filter.clone(),
            budget: job.budget,
            dir: trees[index]
                .clone()
                .unwrap_or_else(|| ctx.working_dir.clone()),
            merge: trees[index].is_some(),
        })
        .collect();
    for (index, job) in jobs.into_iter().enumerate() {
        let engine = std::sync::Arc::clone(engine);
        let slots = std::sync::Arc::clone(&slots);
        let dir = trees[index]
            .clone()
            .unwrap_or_else(|| ctx.working_dir.clone());
        let schema = schema.cloned();
        set.spawn(async move {
            let _slot = slots.acquire_owned().await;
            let report = teumi_core::subagent::delegate_labeled(
                owner,
                &job.label,
                &engine,
                &job.task,
                job.persona.as_ref(),
                job.tool_filter.as_deref(),
                job.budget,
                Some(&dir),
            )
            .await;
            let typed = match (report, schema) {
                (Ok(mut report), Some(schema)) if !report.killed && report.limit.is_none() => {
                    let typed =
                        finish_typed(owner, &job.label, &engine, &dir, &schema, &mut report).await;
                    (Ok(report), Some(typed))
                }
                (report, _) => (report, None),
            };
            (index, typed)
        });
    }
    type Typed = Option<Result<serde_json::Value, String>>;
    let mut reports: Vec<Option<(Result<teumi_core::subagent::ExploreReport, String>, Typed)>> =
        (0..labels.len()).map(|_| None).collect();
    // What the items that failed mid-run had spent: charged with the rest.
    let mut failed_spend = teumi_core::subagent::ChildSpend::default();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((index, (report, typed))) => {
                if let Err(e) = &report {
                    if let Some(spent) = teumi_core::subagent::failed_spend(e) {
                        failed_spend.add(&spent);
                    }
                }
                reports[index] = Some((report.map_err(|e| e.to_string()), typed));
            }
            Err(e) => tracing::warn!(error = %e, "batch subagent task ended abnormally"),
        }
    }

    // G8 branches: merge the finished items into the lead's tree one at a
    // time, in item order. A conflict is returned, never overwritten.
    let mut merges: Vec<Option<ItemMerge>> = (0..labels.len()).map(|_| None).collect();
    if branches {
        for (index, tree) in trees.iter().enumerate() {
            let Some(tree) = tree else { continue };
            let finished = matches!(&reports[index], Some((Ok(r), _)) if !r.killed);
            let paused = matches!(&reports[index], Some((Ok(r), _)) if r.limit.is_some());
            merges[index] = Some(if paused {
                ItemMerge::Paused(tree.clone())
            } else if finished {
                merge_item(ctx, tree, &labels[index]).await
            } else {
                ItemMerge::Kept(tree.clone())
            });
        }
    }

    let share = MAX_BATCH_BYTES / labels.len();
    let mut usage = failed_spend.usage;
    let mut spend_usd = failed_spend.spend_usd;
    let mut model_tokens: std::collections::BTreeMap<String, u64> = Default::default();
    if !failed_spend.model.is_empty() {
        model_tokens.insert(failed_spend.model.clone(), failed_spend.usage.total());
    }
    let mut ok = 0usize;
    let mut not_done: Vec<usize> = Vec::new();
    let mut paused_items: Vec<usize> = Vec::new();
    let mut sections = Vec::with_capacity(labels.len());
    // Pair mode: the contract-heavy files each item named or reported on.
    let mut contract_items: Vec<(usize, Vec<teumi_core::delegation::ContractFlag>)> = Vec::new();
    for (index, (label, report)) in labels.iter().zip(reports).enumerate() {
        let n = index + 1;
        let done_before = ok;
        if default_agent.is_some() {
            let mut text = items[index]
                .get("task")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            if let Some((Ok(report), _)) = &report {
                text.push('\n');
                text.push_str(&report.brief);
            }
            let dir = ctx.working_dir.clone();
            let flags = teumi_core::fsguard::run_within(
                &ctx.working_dir,
                teumi_core::fsguard::CHECK_LIMIT,
                move || teumi_core::delegation::contract_files_in_text(&dir, &text),
            )
            .await
            .unwrap_or_default();
            if !flags.is_empty() {
                contract_items.push((n, flags));
            }
        }
        let section = match report {
            Some((Ok(report), typed)) => {
                add_usage(&mut usage, &report.usage);
                spend_usd += report.spend_usd;
                if !report.model.is_empty() {
                    *model_tokens.entry(report.model.clone()).or_default() += report.usage.total();
                }
                let paused = check_in(&report, templates[index].clone(), None);
                let (state, text) = match typed {
                    _ if report.killed => ("stopped", report.brief),
                    _ if paused.is_some() => {
                        paused_items.push(n);
                        ("paused at limit", paused.unwrap_or_default())
                    }
                    Some(Ok(value)) => {
                        ok += 1;
                        (
                            "done",
                            serde_json::to_string_pretty(&value).unwrap_or_default(),
                        )
                    }
                    Some(Err(problem)) => (
                        "result did not match output_schema",
                        format!("{problem}\n\nIts answer:\n{}", report.brief),
                    ),
                    None if report.brief.trim().is_empty() => ("no result", report.brief),
                    None => {
                        ok += 1;
                        ("done", report.brief)
                    }
                };
                format!(
                    "### {n}. {label} ({state} · {} tok · {} turns)\n{}",
                    report.usage.total(),
                    report.turns,
                    reduce_output(text, share)
                )
            }
            Some((Err(message), _)) => {
                format!(
                    "### {n}. {label} (failed)\n{}",
                    reduce_output(message, share)
                )
            }
            None => format!("### {n}. {label} (failed)\nthe subagent ended without a result"),
        };
        if ok == done_before && paused_items.last() != Some(&n) {
            not_done.push(n);
        }
        let section = match &merges[index] {
            Some(merge) => format!("{section}\nmerge: {}", merge.line()),
            None => section,
        };
        sections.push(section);
    }
    let total = labels.len();
    let list = |items: &[usize]| {
        items
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut head = if not_done.is_empty() && paused_items.is_empty() {
        format!("{total} subagents finished.")
    } else {
        format!("{total} subagents finished: {ok} done")
    };
    if !paused_items.is_empty() {
        head.push_str(&format!(
            ", {} paused at a limit (item {}: each asks whether to keep going; continue it with \
             its `continue` id or do the rest yourself)",
            paused_items.len(),
            list(&paused_items)
        ));
    }
    if !not_done.is_empty() {
        head.push_str(&format!(
            ", {} did not. Not done: item {}. Rerun only those in a new `tasks` call.",
            not_done.len(),
            list(&not_done)
        ));
    } else if !paused_items.is_empty() {
        head.push('.');
    }
    // Pair mode: tell the lead which items touched files with contracts, so
    // it checks those against the contract and not just the visible tests.
    let head = match teumi_core::delegation::contract_reminder(&contract_items) {
        Some(reminder) => format!("{head}\n{reminder}"),
        None => head,
    };
    // Branches: the merge summary goes in the header, the structured
    // conflict list after the items.
    let (head, conflicts) = if branches {
        (
            format!("{head}\n{}", merge_header(&merges, lead_dirty)),
            conflict_list(&merges),
        )
    } else {
        (head, String::new())
    };
    let mut meta = serde_json::json!({
        "delegated_spend_usd": spend_usd,
        "delegated_model": model_tokens
            .into_iter()
            .max_by_key(|(_, tokens)| *tokens)
            .map(|(model, _)| model)
            .unwrap_or_default(),
    });
    if branches {
        meta["intercom_merges"] = merge_meta(&merges);
    }
    ToolOutcome {
        content: reduce_output(
            format!("{head}\n\n{}{conflicts}", sections.join("\n\n")),
            MAX_BATCH_BYTES + 3 * 1024,
        ),
        is_error: ok == 0 && paused_items.is_empty(),
        usage: Some(usage),
        meta: Some(meta),
        pictures: Vec::new(),
    }
}

/// What happened to one item's worktree when the batch ended
/// (`[pair] intercom = "branches"`).
enum ItemMerge {
    /// Merged cleanly; this many files changed in the lead's tree.
    Merged(usize),
    /// The item changed nothing.
    Same,
    /// Conflicted; nothing was overwritten and the branch is kept.
    Conflict {
        files: Vec<teumi_core::worktree::ConflictFile>,
        tree: std::path::PathBuf,
        sha: String,
    },
    /// Git refused or the commit failed; the branch is kept.
    Refused {
        why: String,
        tree: std::path::PathBuf,
    },
    /// The item did not finish; its worktree is kept as it is.
    Kept(std::path::PathBuf),
    /// The item paused at its turn or token limit and asked to continue;
    /// its worktree is kept for the continue, which merges it.
    Paused(std::path::PathBuf),
}

impl ItemMerge {
    fn line(&self) -> String {
        match self {
            Self::Merged(files) => format!("merged into your tree ({files} files)"),
            Self::Same => "no changes to merge".to_string(),
            Self::Conflict { files, tree, sha } => format!(
                "CONFLICT in {} ({} file{}); nothing overwritten; branch kept at {} (commit {sha:.8})",
                files
                    .iter()
                    .map(|f| f.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                files.len(),
                if files.len() == 1 { "" } else { "s" },
                tree.display()
            ),
            Self::Refused { why, tree } => format!(
                "NOT merged ({}); branch kept at {}",
                why.lines().next().unwrap_or("git refused"),
                tree.display()
            ),
            Self::Kept(tree) => format!(
                "not merged (the item did not finish): do that item's work yourself in your tree; its partial worktree is kept at {}",
                tree.display()
            ),
            Self::Paused(tree) => format!(
                "not merged yet (paused at its limit): a `continue` finishes it in its worktree {} and merges it; or do that item's work yourself",
                tree.display()
            ),
        }
    }
}

/// Commits `tree`'s work and merges it into `main` with a three-way merge.
/// A clean or empty merge removes the worktree; anything else keeps it.
async fn merge_item(ctx: &ToolCtx, tree: &std::path::Path, label: &str) -> ItemMerge {
    let main = ctx.working_dir.as_path();
    let sha = match teumi_core::worktree::commit_all(tree).await {
        Ok(sha) => sha,
        Err(why) => {
            return ItemMerge::Refused {
                why,
                tree: tree.to_path_buf(),
            }
        }
    };
    let message = format!("merge delegated work: {label} ({sha:.8})");
    use teumi_core::worktree::ThreeWay;
    match teumi_core::worktree::merge_three_way(main, &sha, &message).await {
        Ok(ThreeWay::Merged { files }) => {
            record_merge(ctx).await;
            teumi_core::worktree::remove(main, tree).await;
            ItemMerge::Merged(files)
        }
        Ok(ThreeWay::UpToDate) => {
            teumi_core::worktree::remove(main, tree).await;
            ItemMerge::Same
        }
        Ok(ThreeWay::Conflict(files)) => ItemMerge::Conflict {
            files,
            tree: tree.to_path_buf(),
            sha,
        },
        Ok(ThreeWay::Refused(why)) | Err(why) => ItemMerge::Refused {
            why,
            tree: tree.to_path_buf(),
        },
    }
}

/// Keep what the merge just made replaced in the lead's tree, for `/rewind`.
async fn record_merge(ctx: &ToolCtx) {
    let files = teumi_core::worktree::files_before_merge(&ctx.working_dir).await;
    crate::common::record_prior_files(ctx, files).await;
}

/// The batch header's merge summary.
fn merge_header(merges: &[Option<ItemMerge>], lead_dirty: bool) -> String {
    let count = |f: fn(&ItemMerge) -> bool| merges.iter().flatten().filter(|m| f(m)).count();
    let merged = count(|m| matches!(m, ItemMerge::Merged(_) | ItemMerge::Same));
    let conflicted = count(|m| matches!(m, ItemMerge::Conflict { .. }));
    let kept = count(|m| matches!(m, ItemMerge::Refused { .. } | ItemMerge::Kept(_)));
    let paused = count(|m| matches!(m, ItemMerge::Paused(_)));
    let mut head = format!(
        "Merges (own worktrees): {merged} merged, {conflicted} conflicted, {kept} not merged"
    );
    if paused > 0 {
        head.push_str(&format!(", {paused} paused"));
    }
    head.push('.');
    if conflicted + kept > 0 {
        head.push_str(
            " Nothing was overwritten; resolve in your tree (the kept branch has their version) \
             or rerun that item.",
        );
    }
    if lead_dirty {
        head.push_str(
            " Items started from HEAD: your uncommitted changes were not visible to them.",
        );
    }
    head
}

/// The structured conflict list: file, hunk count, and both sides in a line.
fn conflict_list(merges: &[Option<ItemMerge>]) -> String {
    let mut out = String::new();
    for (index, merge) in merges.iter().enumerate() {
        let Some(ItemMerge::Conflict { files, tree, sha }) = merge else {
            continue;
        };
        if out.is_empty() {
            out.push_str("\n\nMerge conflicts (nothing was overwritten):");
        }
        out.push_str(&format!(
            "\nitem {} (branch {}, commit {sha:.8}):",
            index + 1,
            tree.display()
        ));
        for file in files.iter().take(8) {
            out.push_str(&format!(
                "\n  {}: {} conflicting hunk{}\n    ours (your tree): {}\n    theirs (item {}): {}",
                file.path,
                file.hunks,
                if file.hunks == 1 { "" } else { "s" },
                file.ours,
                index + 1,
                file.theirs
            ));
        }
        if files.len() > 8 {
            out.push_str(&format!("\n  ... {} more files", files.len() - 8));
        }
    }
    out
}

/// The same merge facts as JSON for the call's `meta`.
fn merge_meta(merges: &[Option<ItemMerge>]) -> serde_json::Value {
    serde_json::Value::Array(
        merges
            .iter()
            .enumerate()
            .filter_map(|(index, merge)| {
                let merge = merge.as_ref()?;
                let item = index + 1;
                Some(match merge {
                    ItemMerge::Merged(files) => {
                        serde_json::json!({"item": item, "state": "merged", "files": files})
                    }
                    ItemMerge::Same => serde_json::json!({"item": item, "state": "unchanged"}),
                    ItemMerge::Conflict { files, tree, .. } => serde_json::json!({
                        "item": item,
                        "state": "conflict",
                        "branch": tree.display().to_string(),
                        "files": files.iter().map(|f| serde_json::json!({
                            "path": f.path,
                            "hunks": f.hunks,
                            "ours": f.ours,
                            "theirs": f.theirs,
                        })).collect::<Vec<_>>(),
                    }),
                    ItemMerge::Refused { why, tree } => serde_json::json!({
                        "item": item,
                        "state": "not_merged",
                        "reason": why.lines().next().unwrap_or(""),
                        "branch": tree.display().to_string(),
                    }),
                    ItemMerge::Kept(tree) => serde_json::json!({
                        "item": item,
                        "state": "kept",
                        "branch": tree.display().to_string(),
                    }),
                    ItemMerge::Paused(tree) => serde_json::json!({
                        "item": item,
                        "state": "paused",
                        "branch": tree.display().to_string(),
                    }),
                })
            })
            .collect(),
    )
}

/// Tokens one repair run may spend turning an answer into the schema.
const REPAIR_BUDGET_TOKENS: u64 = 8_000;

fn add_usage(total: &mut teumi_core::Usage, more: &teumi_core::Usage) {
    total.input_tokens = total.input_tokens.saturating_add(more.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(more.output_tokens);
    total.cached_input_tokens = total
        .cached_input_tokens
        .saturating_add(more.cached_input_tokens);
}

/// `outcome` with a child's spend attached, so the engine charges it to the
/// run like the spend of a child that finished (C4: a failed child is not
/// free). `None` leaves the outcome as it is.
fn charged(
    mut outcome: ToolOutcome,
    spend: Option<teumi_core::subagent::ChildSpend>,
) -> ToolOutcome {
    if let Some(spend) = spend {
        outcome.meta = Some(spend.meta());
        outcome.usage = Some(spend.usage);
    }
    outcome
}

/// Reads a child's answer as the typed result `schema` asks for. When it
/// does not match, one tool-less repair run rewrites it; its spend is added
/// to `report`. The error says what was still wrong.
async fn finish_typed(
    owner: teumi_core::subagent::ChildOwner,
    label: &str,
    engine: &teumi_core::Engine,
    dir: &std::path::Path,
    schema: &serde_json::Value,
    report: &mut teumi_core::subagent::ExploreReport,
) -> Result<serde_json::Value, String> {
    let problem = match subagent_output::typed_result(schema, &report.brief) {
        Ok(value) => return Ok(value),
        Err(problem) => problem,
    };
    let repair = teumi_core::subagent::delegate_labeled(
        owner,
        &format!("{label} · format"),
        engine,
        &subagent_output::repair_task(schema, &report.brief, &problem),
        None,
        Some(&[]),
        REPAIR_BUDGET_TOKENS,
        Some(dir),
    )
    .await;
    match repair {
        Ok(fixed) => {
            add_usage(&mut report.usage, &fixed.usage);
            report.turns = report.turns.saturating_add(fixed.turns);
            report.spend_usd += fixed.spend_usd;
            subagent_output::typed_result(schema, &fixed.brief)
        }
        Err(e) => {
            // A repair run that failed mid-way still spent tokens.
            if let Some(spent) = teumi_core::subagent::failed_spend(&e) {
                add_usage(&mut report.usage, &spent.usage);
                report.turns = report.turns.saturating_add(spent.turns);
                report.spend_usd += spent.spend_usd;
            }
            Err(format!("{problem} (repair failed: {e})"))
        }
    }
}

/// The `delegate` tool. See [`DelegateTool::with_default_agent`] for pair mode.
#[derive(Default)]
pub struct DelegateTool {
    /// Pair mode: the agent a call runs when it names none, and the model
    /// behind it. `None` outside pair mode (the `general` agent or the plain
    /// child stays the default).
    partner: Option<PartnerRoute>,
    /// Children of one batch that run at once; `None` = the default (4).
    max_parallel: Option<usize>,
    /// `[pair] intercom`: only words in the description (the engine config
    /// carries the real switch).
    intercom: teumi_core::board::IntercomMode,
}

/// The default agent of a pair-mode `delegate` and the model it runs on.
#[derive(Debug, Clone)]
struct PartnerRoute {
    agent: String,
    model: String,
}

impl DelegateTool {
    /// A `delegate` whose calls go to `agent` (running on `model`) unless
    /// they name another agent. Pair mode's way to make the cheap partner
    /// the default instead of the lead's own model.
    pub fn with_default_agent(agent: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            partner: Some(PartnerRoute {
                agent: agent.into(),
                model: model.into(),
            }),
            max_parallel: None,
            intercom: Default::default(),
        }
    }

    /// Mentions `[pair] intercom` in the description (pair mode with the run
    /// board on).
    pub fn with_intercom(mut self, mode: teumi_core::board::IntercomMode) -> Self {
        self.intercom = mode;
        self
    }

    /// Sets how many children of one batch run at once (1 to 8; the rest
    /// wait their turn). Without it the cap is 4.
    pub fn with_max_parallel(mut self, n: usize) -> Self {
        self.max_parallel = Some(n.clamp(1, MAX_BATCH_TASKS));
        self
    }

    fn parallel(&self) -> usize {
        self.max_parallel.unwrap_or(MAX_PARALLEL_CHILDREN)
    }

    /// The default agent for this call: the partner, at the session's own
    /// level only (a subagent's children pick from the agents it may
    /// spawn) and only while that agent is defined.
    fn default_agent<'a>(&'a self, engine: &teumi_core::Engine) -> Option<&'a str> {
        self.partner
            .as_ref()
            .filter(|_| engine.config.subagent_depth == 0)
            .map(|p| p.agent.as_str())
            .filter(|agent| engine.config.personas.contains_key(*agent))
    }
}

/// What the `delegate` description adds for `[pair] intercom` (empty when off).
pub(crate) fn intercom_note(mode: teumi_core::board::IntercomMode) -> &'static str {
    use teumi_core::board::IntercomMode;
    match mode {
        IntercomMode::Off => "",
        IntercomMode::Claims => {
            " Partners share your tree and a `board` tool: a file one partner edits is its claim \
             and another partner's edit of it is refused. Their proposals and questions reach you \
             as a digest; publish, drop or answer with `board`."
        }
        IntercomMode::Branches => {
            " Each `tasks` item works in its own git worktree and is merged into your tree one at a \
             time; conflicts come back as a list and nothing is overwritten. Partners post \
             proposals and questions to `board`; publish, drop or answer there."
        }
    }
}

#[async_trait::async_trait]
impl Tool for DelegateTool {
    fn spec(&self) -> ToolSpec {
        let default_note = match &self.partner {
            Some(p) => format!(
                "Agent to run (see Subagents in the system prompt). Default: {} ({}, cheaper than you).",
                p.agent, p.model
            ),
            None => "Agent to run (see Subagents in the system prompt). Default: general.".to_string(),
        };
        ToolSpec {
            name: NAME.to_string(),
            description: match &self.partner {
                Some(p) => format!(
                    "Spawn a subagent in an isolated context to run a subtask end-to-end \
                     (its own budget and session; results come back as a summary). \
                     With no `agent`, the subagent is `{agent}`, your cheaper partner ({model}); \
                     name another `agent` (see Subagents in the system prompt) for work that needs your own model. \
                     Independent parts go in ONE `tasks` call, one item per part (they run in parallel, up to {par} at once), \
                     each with a self-contained brief; use a single `task` only for work that is sequential. \
                     Keep items whose files carry explicit contracts (doc-comment rules, SPEC.md) yourself, \
                     or put the contract text in the brief; send mechanical items to the partner. \
                     The parent context only sees the result.{board}",
                    agent = p.agent,
                    model = p.model,
                    par = self.parallel(),
                    board = intercom_note(self.intercom)
                ),
                None => "Spawn a subagent in an isolated context to run a subtask end-to-end \
                         (its own budget and session; results come back as a summary). \
                         Pick an agent by name (see Subagents in the system prompt) and give \
                         a short description. For several independent subtasks, pass \
                         `tasks` (with shared `context`) to run them in parallel. Use for self-contained subtasks; the parent context only \
                         sees the result."
                    .to_string(),
            },
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "A 3-6 word label for the subagent, shown to the user (e.g. \"Audit rate limiter\")."},
                    "task": {"type": "string", "description": "The subtask to run. Use this or `tasks`."},
                    "agent": {"type": "string", "description": default_note},
                    "persona": {"type": "string", "description": "Older name for `agent`."},
                    "tools": {"type": "array", "items": {"type": "string"}, "description": "Optional tool allow-list for the subagent."},
                    "budget_tokens": {"type": "integer", "description": "Token budget, price-weighted (cache reads count 0.1, output 5; default: the agent's budget, else 100000)."},
                    "continue": {"type": "string", "description": "Resume a subagent that paused at its limit (the id from its check-in); `task` adds guidance."},
                    "context": {"type": "string", "description": "Background every subagent of this call gets before its task (files, decisions, constraints)."},
                    "tasks": {
                        "type": "array",
                        "description": format!("Run several subagents at once (up to {MAX_BATCH_TASKS}, {} at a time) and get one combined result. Each item takes task, description, agent, tools and budget_tokens.", self.parallel()),
                        "items": {
                            "type": "object",
                            "properties": {
                                "task": {"type": "string"},
                                "description": {"type": "string"},
                                "agent": {"type": "string", "description": default_note},
                                "tools": {"type": "array", "items": {"type": "string"}},
                                "budget_tokens": {"type": "integer"}
                            },
                            "required": ["task"]
                        }
                    },
                    "output_schema": {"type": "object", "description": "A JSON Schema the result must match. The subagent ends with that JSON and you get it back as JSON (checked; one repair try). Applies to every item of `tasks`."},
                    "background": {"type": "boolean", "description": "Run detached; check later with delegate_status (single task only)."},
                    "isolate": {"type": "boolean", "description": "Run in a git worktree under .teumi/worktrees/ (requires git; results reported, never auto-merged; single task only)."}
                },
                "required": []
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> teumi_core::Result<ToolOutcome> {
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(engine) = ctx.engine.as_ref() else {
            return Ok(tool_err(
                NAME,
                "no engine attached to this context — delegate needs a running agent",
                MAX_BYTES,
            ));
        };
        // Nested delegation (a subagent starting its own): only at the
        // levels `subagent::may_nest` allows, in the foreground, and in the
        // parent's own worktree.
        let depth = engine.config.subagent_depth;
        if depth >= teumi_core::subagent::MAX_SUBAGENT_DEPTH {
            return Ok(tool_err(
                NAME,
                "subagents nest two levels at most; finish this task yourself",
                MAX_BYTES,
            ));
        }
        if depth > 0 {
            for key in ["background", "isolate"] {
                if args.get(key).and_then(|v| v.as_bool()).unwrap_or(false) {
                    return Ok(tool_err(
                        NAME,
                        format!("a subagent's own subagents run in the foreground; drop `{key}`"),
                        MAX_BYTES,
                    ));
                }
            }
        }
        let schema = args.get("output_schema").filter(|v| !v.is_null());
        if let Some(schema) = schema {
            if let Err(message) = subagent_output::check_schema(schema) {
                return Ok(tool_err(NAME, message, MAX_BYTES));
            }
            if args
                .get("background")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                return Ok(tool_err(
                    NAME,
                    "`output_schema` works in the foreground, not with `background`",
                    MAX_BYTES,
                ));
            }
        }
        let default_agent = self.default_agent(engine);
        let shared_context = args
            .get("context")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty());

        // Continue a child that paused at its limit: same session, same
        // place, a fresh allowance of the same size.
        if let Some(id) = args.get("continue").and_then(|v| v.as_str()) {
            return Ok(continue_paused(engine, ctx, id.trim(), &args).await);
        }

        // Batch form: `tasks` runs several children at once and returns one
        // combined result.
        if let Some(items) = args.get("tasks") {
            if args.get("task").is_some() {
                return Ok(tool_err(
                    NAME,
                    "pass either `task` or `tasks`, not both",
                    MAX_BYTES,
                ));
            }
            // A batch runs its children side by side, so a persistent agent
            // starts fresh here; its kept session is for single hand-offs.
            let lead_context =
                lead_context_for(engine, ctx, Some(items), &args, 0, default_agent).await;
            return Ok(run_batch(
                engine,
                ctx,
                items,
                shared_context,
                lead_context.as_ref().map(|(text, _)| text.as_str()),
                schema,
                &args,
                default_agent,
                self.parallel(),
            )
            .await);
        }

        // A persistent agent (pair mode's partner) continues its session
        // from the last hand-off of this lead session, in the foreground
        // and in the lead's own working tree only.
        let keep = named_agent(&args)
            .or(default_agent)
            .filter(|name| {
                engine.config.personas.get(*name).and_then(|p| p.persistent) == Some(true)
            })
            .filter(|_| {
                !args
                    .get("background")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    && !args
                        .get("isolate")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
            })
            .zip(ctx.session_id)
            .map(|(name, lead)| (name.to_string(), lead));
        let earlier = keep
            .as_ref()
            .and_then(|(name, lead)| teumi_core::subagent::persistent_session(*lead, name));
        // A new hand-off resumes the partner's session: a check-in it gave
        // earlier (paused at its limit) no longer applies.
        if let Some((child, _)) = earlier {
            drop_paused_child(ctx.session_id, child);
        }
        let lead_context = lead_context_for(
            engine,
            ctx,
            None,
            &args,
            earlier.map_or(0, |(_, seen)| seen),
            default_agent,
        )
        .await;
        let lead_seen = lead_context
            .as_ref()
            .map(|(_, count)| *count)
            .or(earlier.map(|(_, seen)| seen))
            .unwrap_or(0);
        let mut job = match prepare_job(
            engine,
            &args,
            shared_context,
            lead_context.as_ref().map(|(text, _)| text.as_str()),
            default_agent,
        ) {
            Ok(job) => job,
            Err(message) => return Ok(tool_err(NAME, message, MAX_BYTES)),
        };
        if let Some(schema) = schema {
            job.task.push_str(&subagent_output::schema_prompt(schema));
        }
        let Job {
            label: row_label,
            task,
            persona,
            tool_filter,
            budget,
        } = job;
        let task = task.as_str();
        let persona = persona.as_ref();

        // Worktree isolation (Phase 5i I3): the child's working dir becomes
        // a fresh git worktree; results are reported, never auto-merged.
        let mut child_working_dir = ctx.working_dir.clone();
        let isolate = args
            .get("isolate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Background mode (Phase 5i I2): detached child, state in the
        // engine registry, `delegate_status` reads it later.
        let background = args
            .get("background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Fast refusal before any worktree is created; the authoritative
        // check happens under the lock at spawn time below.
        if background
            && running_background_count(&mut background_tasks()) >= MAX_BACKGROUND_DELEGATES
        {
            return Ok(background_cap_error());
        }
        if isolate {
            let id = teumi_core::subagent::new_worktree_id();
            let worktree = teumi_core::worktree::path_for(&ctx.working_dir, &id);
            match teumi_core::worktree::create(&ctx.working_dir, &worktree).await {
                Ok(()) => {
                    child_working_dir = worktree;
                }
                Err(detail) => {
                    return Ok(tool_err(
                        NAME,
                        format!(
                            "worktree isolation failed (is this a git repo with at least one commit?): {detail}"
                        ),
                        MAX_BYTES,
                    ));
                }
            }
        }
        // The child runs IN the worktree (its ToolCtx working dir follows
        // via delegate's working_dir parameter) — results are reported,
        // never auto-merged.

        // H3c: the child belongs to the run that spawns it. Capture that run's
        // token now, during the call, so a background child started here can
        // ask only while this run lasts (never during a later run). H3d: the
        // owner also names the session the child is steerable/killable under.
        let owner = teumi_core::subagent::ChildOwner::for_session(ctx.session_id)
            .resuming(earlier.map(|(child, _)| child));

        if background {
            let bg = engine.config.background_subagents.clone();
            let id = teumi_core::subagent::new_worktree_id();
            let id_for_msg = id.clone();
            let persona_for_task = persona.cloned();
            let task = task.to_string();
            let tool_filter = tool_filter.clone();
            let engine = std::sync::Arc::clone(engine);
            let child_dir = child_working_dir.clone();
            // Hold the task registry across the cap check, the status insert
            // and the spawn so concurrent requests cannot both take the last
            // slot. The spawned body never takes this lock.
            let mut tasks = background_tasks();
            if running_background_count(&mut tasks) >= MAX_BACKGROUND_DELEGATES {
                return Ok(background_cap_error());
            }
            bg.lock().unwrap().insert(
                id.clone(),
                teumi_core::BackgroundDelegate {
                    label: row_label.clone(),
                    lead: ctx.session_id,
                    status: teumi_core::BackgroundStatus::Running,
                    uncharged: None,
                },
            );
            let registry = bg.clone();
            let task_id = id.clone();
            let label = row_label.clone();
            let template = Paused {
                lead: ctx.session_id,
                child: teumi_core::SessionId::nil(),
                label: row_label.clone(),
                persona: persona.cloned(),
                tool_filter: tool_filter.clone(),
                budget,
                dir: child_working_dir.clone(),
                merge: false,
            };
            let handle = tokio::spawn(async move {
                let report = teumi_core::subagent::delegate_labeled(
                    owner.detached(),
                    &label,
                    &engine,
                    &task,
                    persona_for_task.as_ref(),
                    tool_filter.as_deref(),
                    budget,
                    Some(&child_dir),
                )
                .await;
                let spent = match &report {
                    Ok(report) => Some(teumi_core::subagent::ChildSpend::of(report)),
                    Err(e) => teumi_core::subagent::failed_spend(e),
                };
                // Into the lead's log now: its run may be over, and nobody
                // may ever ask for this child's result.
                if let (Some(lead), Some(spent)) = (owner.session, &spent) {
                    log_spend(&engine, lead, spent).await;
                }
                let mut guard = registry.lock().unwrap();
                if let Some(entry) = guard.get_mut(&task_id) {
                    let failed = spent.clone().unwrap_or_default();
                    entry.uncharged = spent;
                    entry.status = match report {
                        Ok(report) if report.killed => teumi_core::BackgroundStatus::Killed {
                            brief: report.brief,
                            tokens: report.usage.total(),
                            turns: report.turns,
                        },
                        Ok(report) => teumi_core::BackgroundStatus::Done {
                            brief: check_in(&report, template, None).unwrap_or(report.brief),
                            tokens: report.usage.total(),
                            turns: report.turns,
                            is_error: false,
                        },
                        Err(e) => teumi_core::BackgroundStatus::Done {
                            brief: e.to_string(),
                            tokens: failed.usage.total(),
                            turns: failed.turns,
                            is_error: true,
                        },
                    };
                }
            });
            tasks.push(BackgroundTask {
                id,
                registry: bg,
                handle,
            });
            drop(tasks);
            return Ok(ToolOutcome::ok(format!(
                "subagent {id_for_msg} started in the background — check with delegate_status {{\"id\": \"{id_for_msg}\"}}"
            )));
        }

        match teumi_core::subagent::delegate_labeled(
            owner,
            &row_label,
            engine,
            task,
            persona,
            tool_filter.as_deref(),
            budget,
            Some(&child_working_dir),
        )
        .await
        {
            Ok(mut report) => {
                if let Some((name, lead)) = &keep {
                    let entry = report.session.map(|child| (child, lead_seen));
                    teumi_core::subagent::remember_persistent_session(*lead, name, entry);
                }
                // H3d: a user stop is a failed call; its spend still counts.
                let killed = report.killed;
                let mut mismatch = false;
                // A child that stopped at its limit checks in instead.
                let paused = check_in(
                    &report,
                    Paused {
                        lead: ctx.session_id,
                        child: teumi_core::SessionId::nil(),
                        label: row_label.clone(),
                        persona: persona.cloned(),
                        tool_filter: tool_filter.clone(),
                        budget,
                        dir: child_working_dir.clone(),
                        merge: false,
                    },
                    None,
                );
                if let Some(text) = &paused {
                    report.brief = text.clone();
                } else if let (Some(schema), false) = (schema, killed) {
                    let dir = child_working_dir.clone();
                    match finish_typed(owner, &row_label, engine, &dir, schema, &mut report).await {
                        Ok(value) => {
                            report.brief = serde_json::to_string_pretty(&value).unwrap_or_default();
                        }
                        Err(problem) => {
                            mismatch = true;
                            report.brief = format!(
                                "the subagent's result did not match output_schema: {problem}\n\nIts answer:\n{}",
                                report.brief
                            );
                        }
                    }
                }
                let meta = teumi_core::subagent::spend_meta(&report);
                let mut brief = report.brief;
                if isolate {
                    brief = format!(
                        "{brief}\n(worktree: {} — results are NOT merged; review and merge explicitly)",
                        child_working_dir.display()
                    );
                }
                let body = reduce_output(
                    format!(
                        "{}\n(delegate: {} tok, {} turns)",
                        brief,
                        report.usage.total(),
                        report.turns
                    ),
                    MAX_BYTES,
                );
                Ok(ToolOutcome {
                    content: body,
                    is_error: killed || mismatch || brief.is_empty(),
                    usage: Some(report.usage),
                    meta: Some(meta),
                    pictures: Vec::new(),
                })
            }
            Err(e) => {
                // A kept session that cannot continue is dropped, so the
                // next hand-off starts fresh.
                if let Some((name, lead)) = &keep {
                    teumi_core::subagent::remember_persistent_session(*lead, name, None);
                }
                let error = internal_tool_error(NAME, e.to_string());
                match teumi_core::subagent::failed_spend(&e) {
                    // The child was billed for turns before it failed: the
                    // same error text, as an outcome that carries the spend.
                    Some(spent) => Ok(charged(ToolOutcome::err(error.to_string()), Some(spent))),
                    None => Err(error),
                }
            }
        }
    }
}

/// `delegate_status` (Phase 5i I2): list background subagents — running
/// ones with their label, completed ones with their brief.
pub struct DelegateStatusTool;

impl Default for DelegateStatusTool {
    fn default() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl Tool for DelegateStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate_status".to_string(),
            description: "Check background subagents: list all, or fetch one by id (returns the result brief when done)."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "Optional subagent id."}}
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> teumi_core::Result<ToolOutcome> {
        let Some(engine) = ctx.engine.as_ref() else {
            return Ok(tool_err(NAME, "no engine attached", MAX_BYTES));
        };
        let registry = engine.config.background_subagents.clone();
        let guard = registry.lock().unwrap();
        if let Some(id) = args.get("id").and_then(|v| v.as_str()) {
            return match guard.get(id) {
                Some(entry) => Ok(ToolOutcome::ok(format_status(id, entry))),
                None => Ok(tool_err(
                    NAME,
                    format!(
                        "no background subagent `{id}` — use delegate_status with no id to list"
                    ),
                    MAX_BYTES,
                )),
            };
        }
        if guard.is_empty() {
            return Ok(ToolOutcome::ok("no background subagents"));
        }
        let lines: Vec<String> = guard
            .iter()
            .map(|(id, entry)| format_status(id, entry))
            .collect();
        Ok(ToolOutcome::ok(lines.join("\n")))
    }
}

fn format_status(id: &str, entry: &teumi_core::BackgroundDelegate) -> String {
    match &entry.status {
        teumi_core::BackgroundStatus::Running => {
            format!("{id}: running ({})", entry.label)
        }
        teumi_core::BackgroundStatus::Done {
            brief,
            tokens,
            turns,
            is_error,
        } => {
            let mark = if *is_error { "FAILED" } else { "done" };
            format!("{id}: {mark} ({tokens} tok, {turns} turns)\n{brief}")
        }
        teumi_core::BackgroundStatus::Killed {
            brief,
            tokens,
            turns,
        } => format!("{id}: killed ({tokens} tok, {turns} turns)\n{brief}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_an_engine_it_errors_honestly() {
        let outcome = DelegateTool::default()
            .execute(serde_json::json!({"task": "x"}), &ToolCtx::new("."))
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("no engine attached"));
    }

    #[test]
    fn a_call_narrows_but_never_widens_an_agents_tools() {
        let v = |items: &[&str]| Some(items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(narrow_tools(None, None), None);
        assert_eq!(narrow_tools(None, v(&["read"])), v(&["read"]));
        assert_eq!(narrow_tools(v(&["bash"]), None), v(&["bash"]));
        assert_eq!(
            narrow_tools(v(&["read", "bash"]), v(&["read", "grep"])),
            v(&["read"])
        );
    }

    #[tokio::test]
    async fn unknown_persona_lists_configured_agents() {
        let dir = tempfile::tempdir().unwrap();
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "reviewer".to_string(),
            teumi_core::PersonaSpec {
                system: Some("review".into()),
                ..Default::default()
            },
        );
        let engine = teumi_core::Engine {
            selector: std::sync::Arc::new(teumi_core::testing::StaticSelector::new("m", "mock")),
            providers: std::collections::HashMap::new(),
            tools: std::sync::Arc::new(teumi_core::ToolRegistry::new()),
            store: std::sync::Arc::new(teumi_core::testing::InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                working_dir: dir.path().to_path_buf(),
                personas,
                ..teumi_core::EngineConfig::default()
            },
        };
        let outcome = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "x", "persona": "nope"}),
                &ToolCtx {
                    working_dir: dir.path().to_path_buf(),
                    sandbox: Default::default(),
                    engine: Some(std::sync::Arc::new(engine)),
                    session_id: None,
                },
            )
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("unknown agent `nope`"));
        assert!(outcome.content.contains("configured: reviewer"));
    }
}

#[cfg(test)]
mod phase5i_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};

    /// Background tests share the process-wide task registry, so they run
    /// one at a time.
    static BG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn engine_with(
        script: MockProvider,
        personas: Option<teumi_core::PersonaSpec>,
    ) -> Arc<teumi_core::Engine> {
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::new(script));
        let mut personas_map = std::collections::BTreeMap::new();
        if let Some(p) = personas {
            personas_map.insert("builder".to_string(), p);
        }
        Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                personas: personas_map,
                ..teumi_core::EngineConfig::default()
            },
        })
    }

    fn ctx_with(engine: &Arc<teumi_core::Engine>, dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            working_dir: dir.to_path_buf(),
            sandbox: Default::default(),
            engine: Some(Arc::clone(engine)),
            session_id: None,
        }
    }

    /// An agent that lists `spawns` starts its own subagent; the grandchild
    /// runs without `delegate`, so nesting stops at two levels.
    #[tokio::test]
    async fn an_agent_with_spawns_starts_its_own_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(
            MockProvider::new()
                .then_tool_call(
                    "c1",
                    "delegate",
                    serde_json::json!({"agent": "explore", "task": "find the callers"}),
                )
                .then_text("found three callers")
                .then_text("lead: three callers, all in core"),
        );
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), provider.clone());
        let mut registry = teumi_core::ToolRegistry::new();
        registry.register(Arc::new(DelegateTool::default()));
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "lead".to_string(),
            teumi_core::PersonaSpec {
                spawns: vec!["explore".into()],
                ..Default::default()
            },
        );
        personas.insert("explore".to_string(), teumi_core::PersonaSpec::default());
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                personas,
                approvals: teumi_core::ApprovalPolicy {
                    mode: teumi_core::ApprovalMode::ApproveAll,
                    ..Default::default()
                },
                ..teumi_core::EngineConfig::default()
            },
        });
        let outcome = DelegateTool::default()
            .execute(
                serde_json::json!({"agent": "lead", "task": "map the callers"}),
                &ctx_with(&engine, dir.path()),
            )
            .await
            .unwrap();
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("lead: three callers"),
            "{}",
            outcome.content
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let has_delegate = |i: usize| requests[i].tools.iter().any(|t| t.name == "delegate");
        // The lead child keeps `delegate`; its explore child does not.
        assert!(has_delegate(0));
        assert!(!has_delegate(1));
    }

    /// A subagent cannot start the plain child, nest past two levels, or
    /// run its own children in the background.
    #[tokio::test]
    async fn nested_calls_are_limited() {
        let dir = tempfile::tempdir().unwrap();
        let engine_at = |depth: u8| {
            let mut personas = std::collections::BTreeMap::new();
            personas.insert("explore".to_string(), teumi_core::PersonaSpec::default());
            Arc::new(teumi_core::Engine {
                selector: Arc::new(StaticSelector::new("mock-model", "mock")),
                providers: HashMap::new(),
                tools: Arc::new(teumi_core::ToolRegistry::new()),
                store: Arc::new(InMemoryStore::default()),
                config: teumi_core::EngineConfig {
                    personas,
                    subagent_depth: depth,
                    ..teumi_core::EngineConfig::default()
                },
            })
        };
        let run = |engine: Arc<teumi_core::Engine>, args: serde_json::Value| {
            let ctx = ctx_with(&engine, dir.path());
            async move { DelegateTool::default().execute(args, &ctx).await.unwrap() }
        };
        let no_agent = run(engine_at(1), serde_json::json!({"task": "x"})).await;
        assert!(no_agent.is_error);
        assert!(
            no_agent.content.contains("may start explore"),
            "{}",
            no_agent.content
        );
        let background = run(
            engine_at(1),
            serde_json::json!({"agent": "explore", "task": "x", "background": true}),
        )
        .await;
        assert!(
            background.content.contains("run in the foreground"),
            "{}",
            background.content
        );
        let too_deep = run(
            engine_at(2),
            serde_json::json!({"agent": "explore", "task": "x"}),
        )
        .await;
        assert!(
            too_deep.content.contains("two levels at most"),
            "{}",
            too_deep.content
        );
    }

    /// The swarm row names the agent and what it is doing, not a generic
    /// `delegate` / `persona` word.
    #[tokio::test]
    async fn rows_carry_the_agent_and_description() {
        let dir = tempfile::tempdir().unwrap();
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(MockProvider::new().then_text("a").then_text("b")),
        );
        let mut personas = std::collections::BTreeMap::new();
        personas.insert("builder".to_string(), teumi_core::PersonaSpec::default());
        let labels: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&labels);
        let sink: Arc<dyn Fn(teumi_core::ToolActivity) + Send + Sync> = Arc::new(move |activity| {
            if let teumi_core::ToolActivity::SubagentStarted { label, .. } = activity {
                seen.lock().unwrap().push(label);
            }
        });
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                personas,
                on_tool_event: Some(sink),
                ..teumi_core::EngineConfig::default()
            },
        });
        let ctx = ctx_with(&engine, dir.path());
        DelegateTool::default()
            .execute(
                serde_json::json!({"task": "fix it", "persona": "builder", "description": "Fix the rate limiter"}),
                &ctx,
            )
            .await
            .unwrap();
        DelegateTool::default()
            .execute(
                serde_json::json!({"task": "Count the callers of foo"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            *labels.lock().unwrap(),
            vec![
                "builder · Fix the rate limiter".to_string(),
                "delegate · Count the callers of foo".to_string(),
            ]
        );
    }

    /// An agent with `full_context` gets the lead's conversation ahead of
    /// its task; other agents get only the task.
    #[tokio::test]
    async fn a_full_context_agent_gets_the_leads_conversation() {
        use teumi_core::SessionStore as _;
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockProvider::new().then_text("report").then_text("report"));
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let store = Arc::new(InMemoryStore::default());
        let session = store.create_session("lead").await.unwrap().id;
        store
            .append(
                session,
                &teumi_core::SessionEvent::Task {
                    text: "Make the flaky parser test pass".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        let mut config = teumi_core::EngineConfig::default();
        config.personas.insert(
            "partner".into(),
            teumi_core::PersonaSpec {
                full_context: Some(true),
                ..Default::default()
            },
        );
        config
            .personas
            .insert("helper".into(), teumi_core::PersonaSpec::default());
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store,
            config,
        });
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(session);
        for agent in ["partner", "helper"] {
            let out = DelegateTool::default()
                .execute(
                    serde_json::json!({"task": "Fix parser.rs", "agent": agent}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(!out.is_error, "{}", out.content);
        }
        let asked: Vec<String> = mock
            .requests()
            .iter()
            .map(|r| r.messages[0].content.clone())
            .collect();
        assert!(
            asked[0].starts_with("## The lead's conversation so far"),
            "{}",
            asked[0]
        );
        assert!(asked[0].contains("User: Make the flaky parser test pass"));
        assert!(
            asked[0].ends_with("## Your task\nFix parser.rs"),
            "{}",
            asked[0]
        );
        assert_eq!(asked[1], "Fix parser.rs");
    }

    /// A persistent agent's second hand-off continues its first session and
    /// gets only the lead's messages since the first.
    #[tokio::test]
    async fn a_persistent_agent_continues_its_session() {
        use teumi_core::SessionStore as _;
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("first report")
                .then_text("second report"),
        );
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let store = Arc::new(InMemoryStore::default());
        let lead = store.create_session("lead").await.unwrap().id;
        let task = |text: &str| teumi_core::SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        };
        store
            .append(lead, &task("Make the flaky parser test pass"))
            .await
            .unwrap();
        let mut config = teumi_core::EngineConfig::default();
        config.personas.insert(
            "partner".into(),
            teumi_core::PersonaSpec {
                full_context: Some(true),
                persistent: Some(true),
                ..Default::default()
            },
        );
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: store.clone(),
            config,
        });
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(lead);
        let call = |text: &str| serde_json::json!({"task": text, "agent": "partner"});
        let out = DelegateTool::default()
            .execute(call("Fix parser.rs"), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        store
            .append(lead, &task("Also handle empty input"))
            .await
            .unwrap();
        let out = DelegateTool::default()
            .execute(call("Handle empty input"), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let requests = mock.requests();
        let second = &requests[1].messages;
        assert!(
            second.iter().any(|m| m.content.contains("first report")),
            "the second hand-off continues the first session: {second:?}"
        );
        let newest = &second.last().unwrap().content;
        assert!(
            newest.starts_with("## The lead's conversation since your last task"),
            "{newest}"
        );
        assert!(newest.contains("Also handle empty input"), "{newest}");
        assert!(
            !newest.contains("Make the flaky parser test pass"),
            "{newest}"
        );
    }

    /// A batch runs every item, hands each child the shared context, and
    /// returns one result that lists the children in order.
    #[tokio::test]
    async fn a_batch_runs_every_task_and_lists_each_result() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("finding")
                .then_text("finding"),
        );
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig::default(),
        });
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({
                    "context": "The repo is a Rust workspace.",
                    "tasks": [
                        {"task": "Read the README", "description": "Read README"},
                        {"task": "Count the crates", "description": "Count crates"}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with("2 subagents finished."),
            "{}",
            out.content
        );
        let first = out
            .content
            .find("### 1. delegate · Read README (done")
            .unwrap();
        let second = out
            .content
            .find("### 2. delegate · Count crates (done")
            .unwrap();
        assert!(first < second, "{}", out.content);
        let asked: Vec<String> = mock
            .requests()
            .iter()
            .map(|r| r.messages[0].content.clone())
            .collect();
        assert_eq!(asked.len(), 2);
        assert!(
            asked
                .iter()
                .all(|text| text.starts_with("The repo is a Rust workspace.\n\n## Your task\n")),
            "{asked:?}"
        );
        assert!(out.usage.is_some());
    }

    /// One bad item fails the whole call before any child starts, and the
    /// batch refuses the single-task options.
    /// One failed item is named in the header, so the lead can rerun just
    /// that item; the finished items keep their short reports.
    #[tokio::test]
    async fn a_batch_names_the_items_that_did_not_finish() {
        let dir = tempfile::tempdir().unwrap();
        // Three items; the script has two replies, so one child fails.
        let mock = Arc::new(MockProvider::new().then_text("ok one").then_text("ok two"));
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock);
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig::default(),
        });
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .with_max_parallel(1)
            .execute(
                serde_json::json!({"tasks": [
                    {"task": "a", "description": "A"},
                    {"task": "b", "description": "B"},
                    {"task": "c", "description": "C"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let head = out.content.lines().next().unwrap();
        assert!(
            head.starts_with("3 subagents finished: 2 done, 1 did not. Not done: item 3."),
            "{head}"
        );
        assert!(head.contains("Rerun only those"), "{head}");
        assert!(out.content.contains("### 3. "), "{}", out.content);
        assert!(out.content.contains("(failed)"), "{}", out.content);
        assert!(
            out.content.contains("### 1. delegate \u{b7} A (done"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn a_batch_checks_every_item_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockProvider::new().then_text("never"));
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig::default(),
        });
        let ctx = ctx_with(&engine, dir.path());
        for (args, expect) in [
            (
                serde_json::json!({"tasks": [{"task": "ok"}, {"task": "x", "agent": "nope"}]}),
                "`tasks[1]`: unknown agent `nope`",
            ),
            (
                serde_json::json!({"tasks": [{"task": "ok"}, {"description": "no task"}]}),
                "`tasks[1]`: missing `task`",
            ),
            (serde_json::json!({"tasks": []}), "`tasks` is empty"),
            (
                serde_json::json!({"tasks": [{"task": "a"}], "background": true}),
                "`background` works with a single `task`",
            ),
            (
                serde_json::json!({"task": "a", "tasks": [{"task": "b"}]}),
                "either `task` or `tasks`",
            ),
            (serde_json::json!({}), "missing `task`"),
        ] {
            let out = DelegateTool::default().execute(args, &ctx).await.unwrap();
            assert!(
                out.is_error && out.content.contains(expect),
                "{}",
                out.content
            );
        }
        let many: Vec<serde_json::Value> = (0..9)
            .map(|i| serde_json::json!({"task": format!("t{i}")}))
            .collect();
        let out = DelegateTool::default()
            .execute(serde_json::json!({"tasks": many}), &ctx)
            .await
            .unwrap();
        assert!(
            out.is_error && out.content.contains("at most 8"),
            "{}",
            out.content
        );
        assert!(mock.requests().is_empty(), "no child may start");
    }

    fn mock_engine(mock: &Arc<MockProvider>) -> Arc<teumi_core::Engine> {
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig::default(),
        })
    }

    fn count_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"]
        })
    }

    /// A typed call gets the checked JSON back, and the child was told the
    /// schema.
    #[tokio::test]
    async fn a_typed_call_returns_the_checked_json() {
        let dir = tempfile::tempdir().unwrap();
        let mock =
            Arc::new(MockProvider::new().then_text("Counted.\n```json\n{\"count\": 3}\n```"));
        let engine = mock_engine(&mock);
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "count the crates", "output_schema": count_schema()}),
                &ctx_with(&engine, dir.path()),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with("{\n  \"count\": 3\n}"),
            "{}",
            out.content
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "no repair run when the answer matches");
        assert!(requests[0].messages[0].content.contains("## Result format"));
    }

    /// An answer that does not match gets one tool-less repair run; when
    /// that fails too, the call is an error that says why.
    #[tokio::test]
    async fn a_mismatched_answer_gets_one_repair_run() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("There are three crates.")
                .then_text("```json\n{\"count\": 3}\n```"),
        );
        let engine = mock_engine(&mock);
        let ctx = ctx_with(&engine, dir.path());
        let args = serde_json::json!({"task": "count", "output_schema": count_schema()});
        let out = DelegateTool::default()
            .execute(args.clone(), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"count\": 3"), "{}", out.content);
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].tools.is_empty(), "the repair run has no tools");
        assert!(requests[1].messages[0]
            .content
            .contains("the answer has no JSON value"));

        let mock = Arc::new(
            MockProvider::new()
                .then_text("{\"count\": \"three\"}")
                .then_text("still not right"),
        );
        let engine = mock_engine(&mock);
        let out = DelegateTool::default()
            .execute(args, &ctx_with(&engine, dir.path()))
            .await
            .unwrap();
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with(
                "the subagent's result did not match output_schema: the answer has no JSON value"
            ),
            "{}",
            out.content
        );
        assert_eq!(mock.requests().len(), 2, "one repair try, no more");
    }

    #[tokio::test]
    async fn a_typed_call_refuses_background_and_bad_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockProvider::new());
        let engine = mock_engine(&mock);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "a", "background": true, "output_schema": count_schema()}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.is_error && out.content.contains("foreground"),
            "{}",
            out.content
        );
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "a", "output_schema": {"description": "x".repeat(9000)}}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.is_error && out.content.contains("at most"),
            "{}",
            out.content
        );
        assert!(mock.requests().is_empty());
    }

    /// A batch where every child fails is an error; the text says why.
    #[tokio::test]
    async fn a_batch_where_every_child_fails_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // An empty script: every child's first turn errors.
        let engine = engine_with(MockProvider::new(), None);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"tasks": [{"task": "a"}, {"task": "b"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content
                .starts_with("2 subagents finished: 0 done, 2 did not."),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn background_delegate_reports_started_then_done() {
        let _guard = BG_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with(
            MockProvider::new().then_text("background brief result"),
            None,
        );
        let ctx = ctx_with(&engine, dir.path());

        let started = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "work", "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error);
        assert!(
            started.content.contains("started in the background"),
            "{started:?}"
        );

        // The child completes quickly (mock); poll status.
        let status = DelegateStatusTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap();
        let mut saw_done = false;
        for _ in 0..50 {
            let status = DelegateStatusTool
                .execute(serde_json::json!({}), &ctx)
                .await
                .unwrap();
            if status.content.contains("done") {
                saw_done = true;
                assert!(
                    status.content.contains("background brief result"),
                    "{status:?}"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_done, "background child must complete: {status:?}");
    }

    /// A turn that reports 150 tokens of usage.
    fn billed(text: &str, tool_call: bool) -> teumi_core::TurnResponse {
        teumi_core::TurnResponse {
            text: text.into(),
            tool_calls: if tool_call {
                vec![teumi_core::ToolCall {
                    id: "c1".into(),
                    name: "missing_tool".into(),
                    arguments: serde_json::json!({}),
                }]
            } else {
                Vec::new()
            },
            usage: teumi_core::Usage {
                input_tokens: 100,
                output_tokens: 50,
                cached_input_tokens: 0,
            },
            stop_reason: if tool_call {
                teumi_core::StopReason::ToolUse
            } else {
                teumi_core::StopReason::EndTurn
            },
            provider_blocks: Vec::new(),
        }
    }

    /// C4: a child that fails after a billed turn is an error outcome that
    /// still carries its usage, so the parent run charges it.
    #[tokio::test]
    async fn a_child_that_fails_mid_run_still_charges_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        // One billed tool turn, then the script is dry: the next turn errors.
        let engine = engine_with(MockProvider::new().then_response(billed("", true)), None);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(serde_json::json!({"task": "work"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("mock script exhausted"), "{out:?}");
        assert_eq!(out.usage.map(|u| u.total()), Some(150));
        let meta = out.meta.expect("spend meta");
        assert_eq!(meta["delegated_model"], "mock-model");
        assert!(meta["delegated_spend_usd"].is_number());

        // Same in a batch: the failed item's spend joins the batch total.
        let engine = engine_with(
            MockProvider::new()
                .then_response(billed("", true))
                .then_response(billed("", true)),
            None,
        );
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .with_max_parallel(1)
            .execute(
                serde_json::json!({"tasks": [{"task": "a"}, {"task": "b"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error, "{}", out.content);
        // Item a: two billed turns, then the dry script. Item b: none.
        assert_eq!(out.usage.map(|u| u.total()), Some(300), "{}", out.content);
    }

    /// The `Usage` rows in a session's log, as (label, tokens).
    async fn logged_usage(
        engine: &teumi_core::Engine,
        session: teumi_core::SessionId,
    ) -> Vec<(String, u64)> {
        let events = engine.store.load(session).await.unwrap();
        events
            .iter()
            .filter_map(|event| match event {
                teumi_core::SessionEvent::Usage { model, usage } => {
                    Some((model.clone(), usage.total()))
                }
                _ => None,
            })
            .collect()
    }

    /// C4: a background child's spend is in its lead's log once it has
    /// settled, though nobody reads its result, and reading it adds nothing.
    #[tokio::test]
    async fn a_background_child_nobody_asks_about_is_charged_once() {
        let _guard = BG_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with(
            MockProvider::new().then_response(billed("background result", false)),
            None,
        );
        let lead = engine.store.create_session("lead").await.unwrap().id;
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(lead);
        let started = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "work", "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error, "{started:?}");
        assert!(started.usage.is_none(), "nothing spent yet");

        while running_background_count(&mut background_tasks()) > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let row = [("subagent (delegate: mock-model)".to_string(), 150)];
        assert_eq!(logged_usage(&engine, lead).await, row);

        let status = DelegateStatusTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert!(status.content.contains("done (150 tok"), "{status:?}");
        assert!(status.usage.is_none(), "{status:?}");
        assert_eq!(logged_usage(&engine, lead).await, row);
    }

    /// The process ends while a child works: the child stops, and what it
    /// spent up to then is in the lead's log.
    #[tokio::test]
    async fn a_background_child_is_charged_when_the_process_ends() {
        let _guard = BG_TEST_LOCK.lock().await;
        let (engine, events) = blocking_engine();
        let lead = engine.store.create_session("lead").await.unwrap().id;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(lead);
        DelegateTool::default()
            .execute(
                serde_json::json!({"task": "work", "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        wait_for_started(&events).await;
        settle_background_delegates(std::time::Duration::from_secs(5)).await;
        let logged = logged_usage(&engine, lead).await;
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert_eq!(logged[0].1, 1_050);
    }

    #[tokio::test]
    async fn background_cap_refuses_fifth_and_abort_marks_status() {
        let _guard = BG_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with(MockProvider::new().then_text("ok"), None);
        let ctx = ctx_with(&engine, dir.path());
        // Fill the cap with tasks that never finish on their own.
        let bg = engine.config.background_subagents.clone();
        for n in 0..MAX_BACKGROUND_DELEGATES {
            let id = format!("pending-{n}");
            bg.lock().unwrap().insert(
                id.clone(),
                teumi_core::BackgroundDelegate {
                    label: "delegate".into(),
                    lead: None,
                    status: teumi_core::BackgroundStatus::Running,
                    uncharged: None,
                },
            );
            let handle = tokio::spawn(std::future::pending::<()>());
            background_tasks().push(BackgroundTask {
                id,
                registry: bg.clone(),
                handle,
            });
        }
        let refused = DelegateTool::default()
            .execute(serde_json::json!({"task": "x", "background": true}), &ctx)
            .await
            .unwrap();
        assert!(refused.is_error, "{refused:?}");
        assert!(
            refused.content.contains("wait for one"),
            "{}",
            refused.content
        );

        // Abort stops the four and marks their status entries failed.
        assert_eq!(abort_background_delegates(), MAX_BACKGROUND_DELEGATES);
        assert_eq!(
            abort_background_delegates(),
            0,
            "second abort finds nothing"
        );
        let status = DelegateStatusTool
            .execute(serde_json::json!({"id": "pending-0"}), &ctx)
            .await
            .unwrap();
        assert!(status.content.contains("FAILED"), "{}", status.content);
        assert!(
            status.content.contains("aborted before it finished"),
            "{}",
            status.content
        );

        // With slots free again, a new background delegate is accepted.
        let started = DelegateTool::default()
            .execute(serde_json::json!({"task": "x", "background": true}), &ctx)
            .await
            .unwrap();
        assert!(!started.is_error, "{started:?}");
        abort_background_delegates();
    }

    /// A `read` the child calls; it blocks until the child is killed.
    struct BlockingRead;

    #[async_trait::async_trait]
    impl Tool for BlockingRead {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read".into(),
                description: "blocks until killed".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolCtx,
        ) -> teumi_core::Result<ToolOutcome> {
            std::future::pending().await
        }
    }

    /// Parent whose child spends 1000 in + 50 out on a `read` that blocks.
    /// Every tool-activity event the parent sees is captured.
    fn blocking_engine() -> (
        Arc<teumi_core::Engine>,
        Arc<Mutex<Vec<teumi_core::ToolActivity>>>,
    ) {
        let spent = teumi_core::TurnResponse {
            text: String::new(),
            tool_calls: vec![teumi_core::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            }],
            usage: teumi_core::Usage {
                input_tokens: 1_000,
                output_tokens: 50,
                cached_input_tokens: 0,
            },
            stop_reason: teumi_core::StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(MockProvider::new().then_response(spent)),
        );
        let mut registry = teumi_core::ToolRegistry::new();
        registry.register(Arc::new(BlockingRead));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let sink: Arc<teumi_core::ToolActivitySink> =
            Arc::new(move |activity: teumi_core::ToolActivity| {
                sink_events.lock().unwrap().push(activity);
            });
        let engine = teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                on_tool_event: Some(sink),
                ..teumi_core::EngineConfig::default()
            },
        };
        (Arc::new(engine), events)
    }

    /// The id of the first sub-agent that has paid for a turn (10s budget).
    /// Its start is announced before that turn, when it has spent nothing.
    async fn wait_for_started(events: &Mutex<Vec<teumi_core::ToolActivity>>) -> String {
        for _ in 0..2_000 {
            let found = events.lock().unwrap().iter().find_map(|e| match e {
                teumi_core::ToolActivity::SubagentProgress { id, tokens, .. } if *tokens > 0 => {
                    Some(id.clone())
                }
                _ => None,
            });
            if let Some(id) = found {
                return id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the sub-agent never started");
    }

    #[tokio::test]
    async fn killing_a_foreground_child_fails_the_call_and_keeps_its_spend() {
        let _guard = BG_TEST_LOCK.lock().await;
        let (engine, events) = blocking_engine();
        let session = teumi_core::SessionId::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let call = {
            let ctx = ToolCtx {
                working_dir: dir.path().to_path_buf(),
                sandbox: Default::default(),
                engine: Some(Arc::clone(&engine)),
                session_id: Some(session),
            };
            tokio::spawn(async move {
                DelegateTool::default()
                    .execute(serde_json::json!({"task": "find it"}), &ctx)
                    .await
            })
        };
        let id = wait_for_started(&events).await;
        teumi_core::subagent::kill_agent(session, &id).unwrap();
        let outcome = call.await.unwrap().unwrap();
        assert!(outcome.is_error, "{outcome:?}");
        assert!(
            outcome.content.contains("was stopped by the user"),
            "{}",
            outcome.content
        );
        assert_eq!(
            outcome.usage.map(|u| u.total()),
            Some(1_050),
            "the spend before the stop is charged to the parent"
        );
    }

    #[tokio::test]
    async fn killing_a_background_child_marks_it_killed_in_delegate_status() {
        let _guard = BG_TEST_LOCK.lock().await;
        let (engine, events) = blocking_engine();
        let session = teumi_core::SessionId::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            working_dir: dir.path().to_path_buf(),
            sandbox: Default::default(),
            engine: Some(Arc::clone(&engine)),
            session_id: Some(session),
        };
        let started = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "work", "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error, "{started:?}");
        let id = wait_for_started(&events).await;
        teumi_core::subagent::kill_agent(session, &id).unwrap();

        let mut status = String::new();
        for _ in 0..200 {
            status = DelegateStatusTool
                .execute(serde_json::json!({}), &ctx)
                .await
                .unwrap()
                .content;
            if status.contains("killed") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(status.contains("killed"), "{status}");
        assert!(status.contains("was stopped by the user"), "{status}");
        assert!(status.contains("1050 tok"), "{status}");

        // The settlement is pushed once, and it is a failure.
        let finished: Vec<bool> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                teumi_core::ToolActivity::BackgroundFinished { ok, .. } => Some(*ok),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec![false]);
        assert!(
            teumi_core::subagent::kill_agent(session, &id).is_err(),
            "a settled child is no longer live"
        );
    }

    #[tokio::test]
    async fn worktree_isolation_creates_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        // git repo with one commit.
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-C",
                dir.path().to_str().unwrap(),
                "config",
                "user.email",
                "t@t",
            ])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-C",
                dir.path().to_str().unwrap(),
                "config",
                "user.name",
                "t",
            ])
            .status()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        std::process::Command::new("git")
            .args(["-C", dir.path().to_str().unwrap(), "add", "-A"])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", dir.path().to_str().unwrap(), "commit", "-qm", "init"])
            .status()
            .unwrap();

        let engine = engine_with(MockProvider::new().then_text("isolated work done"), None);
        let ctx = ctx_with(&engine, dir.path());
        let outcome = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "mutate freely", "isolate": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!outcome.is_error, "{outcome:?}");
        assert!(outcome.content.contains("worktree:"), "{outcome:?}");
        assert!(
            outcome.content.contains("NOT merged"),
            "review-first semantics: {outcome:?}"
        );
        let wt = dir.path().join(".teumi").join("worktrees");
        assert!(wt.exists(), "worktree dir created");
    }

    #[tokio::test]
    async fn worktree_isolation_without_git_errors_actionably() {
        let dir = tempfile::tempdir().unwrap(); // not a git repo
        let engine = engine_with(MockProvider::new(), None);
        let ctx = ctx_with(&engine, dir.path());
        let outcome = DelegateTool::default()
            .execute(serde_json::json!({"task": "x", "isolate": true}), &ctx)
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("worktree isolation failed"));
    }

    /// An engine for the pair-mode routing tests: a `partner` agent forced
    /// to `cheap-model` and a `reviewer` agent on the session's model; every
    /// child's row label lands in `labels`.
    fn pair_engine(
        replies: usize,
    ) -> (
        Arc<teumi_core::Engine>,
        Arc<MockProvider>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let mock = Arc::new((0..replies).fold(MockProvider::new(), |m, _| m.then_text("report")));
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "partner".to_string(),
            teumi_core::PersonaSpec {
                model: Some("cheap-model".into()),
                provider: Some("mock".into()),
                ..Default::default()
            },
        );
        personas.insert("reviewer".to_string(), teumi_core::PersonaSpec::default());
        let labels: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&labels);
        let sink: Arc<dyn Fn(teumi_core::ToolActivity) + Send + Sync> = Arc::new(move |activity| {
            if let teumi_core::ToolActivity::SubagentStarted { label, .. } = activity {
                seen.lock().unwrap().push(label);
            }
        });
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("lead-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                personas,
                on_tool_event: Some(sink),
                ..teumi_core::EngineConfig::default()
            },
        });
        (engine, mock, labels)
    }

    fn pair_tool() -> DelegateTool {
        DelegateTool::with_default_agent("partner", "cheap-model")
    }

    /// Pair mode: a call that names no agent runs the partner, on the
    /// partner's model, and the spend is booked to that model.
    #[tokio::test]
    async fn pair_mode_sends_an_unnamed_delegate_to_the_partner() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(1);
        let ctx = ctx_with(&engine, dir.path());
        let out = pair_tool()
            .execute(
                serde_json::json!({"task": "Count the callers", "description": "Count callers"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *labels.lock().unwrap(),
            vec!["partner \u{b7} Count callers".to_string()]
        );
        let meta = out.meta.expect("spend meta");
        assert_eq!(meta["delegated_model"], "cheap-model");
    }

    /// Pair mode: the batch result header names the items that named or
    /// reported on contract-heavy files; without such files, or outside pair
    /// mode, there is no reminder.
    #[tokio::test]
    async fn a_pair_batch_reminds_the_lead_which_items_touched_contract_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/pqueue.rs"),
            "//! Priority queue.\n//! Contract: equal priorities come out in insertion order (FIFO ties).\n\nfn f() {}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/fmt.rs"), "fn f() {}\n").unwrap();
        let tasks = serde_json::json!({"tasks": [
            {"task": "Fix src/fmt.rs spacing", "description": "Spacing"},
            {"task": "Make the pqueue tests pass in src/pqueue.rs", "description": "Fix pqueue"}
        ]});

        let (engine, _mock, _labels) = pair_engine(2);
        let ctx = ctx_with(&engine, dir.path());
        let out = pair_tool().execute(tasks.clone(), &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        let second_line = out.content.lines().nth(1).unwrap_or("");
        assert!(
            second_line.starts_with("Contract check: item 2: src/pqueue.rs (rules:"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("item 1:"), "{}", out.content);

        let (engine, _mock, _labels) = pair_engine(2);
        let ctx = ctx_with(&engine, dir.path());
        let plain = DelegateTool::default().execute(tasks, &ctx).await.unwrap();
        assert!(
            !plain.content.contains("Contract check"),
            "{}",
            plain.content
        );

        let (engine, _mock, _labels) = pair_engine(1);
        let ctx = ctx_with(&engine, dir.path());
        let none = pair_tool()
            .execute(
                serde_json::json!({"tasks": [{"task": "Fix src/fmt.rs spacing"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!none.content.contains("Contract check"), "{}", none.content);
    }

    /// An agent the call names still wins over the pair default.
    #[tokio::test]
    async fn pair_mode_keeps_an_explicitly_named_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(2);
        let ctx = ctx_with(&engine, dir.path());
        for key in ["agent", "persona"] {
            let out = pair_tool()
                .execute(
                    serde_json::json!({"task": "Review it", "description": "Review", key: "reviewer"}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.meta.unwrap()["delegated_model"], "lead-model");
        }
        assert_eq!(
            *labels.lock().unwrap(),
            vec![
                "reviewer \u{b7} Review".to_string(),
                "reviewer \u{b7} Review".to_string()
            ]
        );
    }

    /// Outside pair mode nothing changes: no agent named means the plain
    /// child on the session's model, even when a `partner` agent exists.
    #[tokio::test]
    async fn without_pair_mode_an_unnamed_delegate_stays_the_plain_child() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(1);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "Count the callers", "description": "Count callers"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *labels.lock().unwrap(),
            vec!["delegate \u{b7} Count callers".to_string()]
        );
        assert_eq!(out.meta.unwrap()["delegated_model"], "lead-model");
    }

    /// Batch items that name no agent go to the partner; a named item keeps
    /// its own agent.
    #[tokio::test]
    async fn pair_mode_routes_unnamed_batch_items_to_the_partner() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, _labels) = pair_engine(3);
        let ctx = ctx_with(&engine, dir.path());
        let out = pair_tool()
            .execute(
                serde_json::json!({"tasks": [
                    {"task": "Read the README", "description": "Read README"},
                    {"task": "Review it", "description": "Review", "agent": "reviewer"},
                    {"task": "Count crates", "description": "Count crates"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        for heading in [
            "### 1. partner \u{b7} Read README (done",
            "### 2. reviewer \u{b7} Review (done",
            "### 3. partner \u{b7} Count crates (done",
        ] {
            assert!(out.content.contains(heading), "{heading}: {}", out.content);
        }
    }

    /// A provider whose turns all wait until `want` of them are in flight at
    /// once; it fails the turn when they never meet. Records the peak.
    struct MeetingProvider {
        want: usize,
        inflight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl teumi_core::ModelProvider for MeetingProvider {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(
            &self,
            _req: Arc<teumi_core::TurnRequest>,
        ) -> teumi_core::Result<teumi_core::TurnResponse> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.inflight.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(now, SeqCst);
            let met = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while self.peak.load(SeqCst) < self.want {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await;
            self.inflight.fetch_sub(1, SeqCst);
            if met.is_err() {
                return Err(teumi_core::Error::Provider {
                    provider: "mock".into(),
                    message: format!("only {} turns ran at once", self.peak.load(SeqCst)),
                });
            }
            Ok(teumi_core::TurnResponse {
                text: "report".into(),
                tool_calls: vec![],
                usage: teumi_core::Usage::default(),
                stop_reason: teumi_core::StopReason::EndTurn,
                provider_blocks: vec![],
            })
        }
    }

    /// With a persistent partner that already has a kept session, a batch
    /// still runs its items side by side on fresh sessions, up to the cap,
    /// and a single hand-off afterwards continues the kept session.
    async fn persistent_batch(
        want: usize,
        tool: DelegateTool,
        items: usize,
    ) -> (ToolOutcome, Arc<MeetingProvider>) {
        use teumi_core::SessionStore as _;
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MeetingProvider {
            want,
            inflight: Default::default(),
            peak: Default::default(),
        });
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), provider.clone());
        let store = Arc::new(InMemoryStore::default());
        let lead = store.create_session("lead").await.unwrap().id;
        store
            .append(
                lead,
                &teumi_core::SessionEvent::Task {
                    text: "Fix 8 modules".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        let mut config = teumi_core::EngineConfig::default();
        config.personas.insert(
            "partner".into(),
            teumi_core::PersonaSpec {
                full_context: Some(true),
                persistent: Some(true),
                ..Default::default()
            },
        );
        let engine = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store,
            config,
        });
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(lead);
        let tasks: Vec<_> = (0..items)
            .map(|i| serde_json::json!({"task": format!("Fix module {i}"), "description": format!("Module {i}")}))
            .collect();
        let out = tool
            .execute(serde_json::json!({"tasks": tasks}), &ctx)
            .await
            .unwrap();
        (out, provider)
    }

    #[tokio::test]
    async fn a_batch_of_a_persistent_partner_runs_its_items_concurrently() {
        let (out, provider) = persistent_batch(4, pair_tool(), 6).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("6 subagents finished."),
            "{}",
            out.content
        );
        assert_eq!(
            provider.peak.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "the default cap is 4 at once"
        );
    }

    #[tokio::test]
    async fn max_parallel_raises_and_lowers_the_batch_cap() {
        let (out, provider) = persistent_batch(6, pair_tool().with_max_parallel(6), 8).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(provider.peak.load(std::sync::atomic::Ordering::SeqCst), 6);
        // Cap 1 runs one at a time: four never meet, so the turns fail.
        let (out, provider) = persistent_batch(2, pair_tool().with_max_parallel(1), 2).await;
        assert!(out.is_error, "{}", out.content);
        assert_eq!(provider.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The cap never exceeds the 8 items a batch may hold.
        let wide = pair_tool().with_max_parallel(99);
        assert!(wide.spec().description.contains("up to 8 at once"));
    }

    /// The pair default needs the agent to exist, and a subagent's own
    /// children never inherit it.
    #[tokio::test]
    async fn the_pair_default_needs_a_defined_partner_at_the_top_level() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(1);
        let mut config = engine.config.clone();
        config.personas.remove("partner");
        let without = Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("lead-model", "mock")),
            providers: engine.providers.clone(),
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config,
        });
        let out = pair_tool()
            .execute(
                serde_json::json!({"task": "x", "description": "Plain"}),
                &ctx_with(&without, dir.path()),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *labels.lock().unwrap(),
            vec!["delegate \u{b7} Plain".to_string()]
        );
    }

    /// What the lead sees: in pair mode the description and the `agent`
    /// schema say the default is the partner (and its model); otherwise
    /// they keep naming `general`.
    #[test]
    fn the_description_names_the_partner_as_the_default_in_pair_mode() {
        let pair = pair_tool().spec();
        assert!(
            pair.description
                .contains("`partner`, your cheaper partner (cheap-model)"),
            "{}",
            pair.description
        );
        assert!(pair.description.contains("name another `agent`"));
        // Fan-out steering lives here, not in the system prompt.
        assert!(
            pair.description
                .contains("Independent parts go in ONE `tasks` call"),
            "{}",
            pair.description
        );
        assert!(pair.description.contains("up to 4 at once"));
        assert!(pair.description.contains("self-contained brief"));
        assert!(pair
            .description
            .contains("only for work that is sequential"));
        // Spec-aware routing: contract-heavy items stay with the lead.
        assert!(
            pair.description
                .contains("Keep items whose files carry explicit contracts"),
            "{}",
            pair.description
        );
        assert!(pair.description.contains("mechanical items to the partner"));
        assert!(
            pair.description.len() < 1_100,
            "keep it short: {}",
            pair.description.len()
        );
        assert!(DelegateTool::default()
            .spec()
            .description
            .contains("run them in parallel"));
        let wide = pair_tool().with_max_parallel(6).spec();
        assert!(wide.description.contains("up to 6 at once"));
        assert!(wide.parameters["properties"]["tasks"]["description"]
            .as_str()
            .unwrap()
            .contains("6 at a time"));
        let agent_help = |spec: &ToolSpec| {
            spec.parameters["properties"]["agent"]["description"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(agent_help(&pair).contains("Default: partner (cheap-model, cheaper than you)"));
        let batch_item = pair.parameters["properties"]["tasks"]["items"]["properties"]["agent"]
            ["description"]
            .as_str()
            .unwrap();
        assert!(batch_item.contains("Default: partner"), "{batch_item}");

        let plain = DelegateTool::default().spec();
        assert!(!plain.description.contains("partner"));
        assert!(agent_help(&plain).contains("Default: general."));
    }
}
/// `merge_worktree` (Phase 6f): merge an isolated delegate's git worktree
/// back into the current branch with a merge commit. Conflicts abort with
/// an actionable error — review-first; the agent never force-resolves.
pub struct MergeWorktreeTool;

impl Default for MergeWorktreeTool {
    fn default() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl Tool for MergeWorktreeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: MERGE_NAME.to_string(),
            description: "Merge an isolated delegate's worktree (path from a delegate result) \
                          back into the current branch. Conflicts abort with an error — resolve \
                          them yourself; never force."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The worktree directory to merge."},
                    "message": {"type": "string", "description": "Optional merge commit message."}
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> teumi_core::Result<ToolOutcome> {
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                MERGE_NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
            return Ok(tool_err(MERGE_NAME, "missing `path`", MAX_BYTES));
        };
        // A relative path is relative to the run's working dir, not the
        // process cwd.
        let raw = std::path::Path::new(path);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            ctx.working_dir.join(raw)
        };
        // The worktree must live under the repo's .teumi/worktrees (or the
        // pre-rename .modron/worktrees) — merging arbitrary paths is not
        // this tool's contract.
        let canonical = joined.canonicalize().map_err(|e| teumi_core::Error::Tool {
            tool: MERGE_NAME.into(),
            message: format!("worktree path unreadable: {e}"),
        })?;
        let allowed = teumi_core::worktree::worktree_roots(&ctx.working_dir)
            .into_iter()
            .map(|root| root.canonicalize().unwrap_or(root))
            .any(|root| canonical.starts_with(&root));
        if !allowed {
            return Ok(tool_err(
                MERGE_NAME,
                "path is not under .teumi/worktrees — only isolated delegate worktrees can be merged",
                MAX_BYTES,
            ));
        }

        // Commit any uncommitted work in the worktree first (the delegate
        // may not have committed), then merge its HEAD.
        let sha = match teumi_core::worktree::commit_all(&canonical).await {
            Ok(sha) => sha,
            Err(message) => return Ok(tool_err(MERGE_NAME, message, MAX_BYTES)),
        };
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("merge delegated work ({sha:.8})"));
        match teumi_core::worktree::merge_into(&ctx.working_dir, &sha, &message).await {
            Ok(teumi_core::worktree::MergeOutcome::Merged) => {
                record_merge(ctx).await;
                Ok(ToolOutcome::ok(format!(
                    "merged {sha:.8} into the current branch ({})",
                    ctx.working_dir.display()
                )))
            }
            Ok(teumi_core::worktree::MergeOutcome::Conflict(report)) => Ok(tool_err(
                MERGE_NAME,
                format!("merge conflicted and was aborted — resolve manually: {report}"),
                MAX_BYTES,
            )),
            Err(message) => Err(teumi_core::Error::Tool {
                tool: MERGE_NAME.into(),
                message,
            }),
        }
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn git_helper_scrubs_provider_keys_but_keeps_path() {
        // Unique name: no other test reads or sets it.
        let key = "TEUMI_LD_TEST_API_KEY";
        std::env::set_var(key, "sekrit");
        let cmd = git_command(std::path::Path::new("."));
        std::env::remove_var(key);
        let envs: Vec<(String, bool)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        assert!(
            envs.iter().any(|(k, set)| k == key && !set),
            "secret removed from child env: {envs:?}"
        );
        assert!(
            !envs.iter().any(|(k, _)| k == "PATH"),
            "PATH is inherited, not overridden: {envs:?}"
        );
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo_with_worktree() -> (tempfile::TempDir, std::path::PathBuf) {
        repo_with_worktree_in(".teumi")
    }

    fn repo_with_worktree_in(project_dir_name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "t@t"]);
        git(dir.path(), &["config", "user.name", "t"]);
        std::fs::write(dir.path().join("base.txt"), "base").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "init"]);
        // The worktree an isolated delegate would have created.
        let wt = dir
            .path()
            .join(project_dir_name)
            .join("worktrees")
            .join("abc12345");
        git(dir.path(), &["worktree", "add", wt.to_str().unwrap()]);
        // Uncommitted delegate work inside it.
        std::fs::write(wt.join("feature.txt"), "delegated").unwrap();
        (dir, wt)
    }

    #[tokio::test]
    async fn merges_delegated_work_with_commit() {
        let (dir, wt) = repo_with_worktree();
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": wt.to_str().unwrap(), "message": "merge feat"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{out:?}");
        assert!(
            dir.path().join("feature.txt").exists(),
            "file landed in main tree"
        );
        // What `/rewind` keeps of it.
        use teumi_core::rewind::Before;
        let kept = teumi_core::worktree::files_before_merge(dir.path()).await;
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].path.ends_with("feature.txt"));
        assert_eq!(kept[0].before, Before::Absent);
        let log = std::process::Command::new("git")
            .args(["log", "--oneline", "-1"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&log.stdout).contains("merge feat"),
            "merge commit exists"
        );
    }

    #[tokio::test]
    async fn merges_work_from_a_pre_rename_modron_worktree() {
        let (dir, wt) = repo_with_worktree_in(".modron");
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": wt.to_str().unwrap(), "message": "merge old"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{out:?}");
        assert!(dir.path().join("feature.txt").exists());
    }

    #[tokio::test]
    async fn refuses_paths_outside_worktrees() {
        let (dir, _wt) = repo_with_worktree();
        let outside = dir.path().join("..");
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(serde_json::json!({"path": outside.to_str().unwrap()}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not under .teumi/worktrees"));
    }

    #[tokio::test]
    async fn relative_worktree_path_resolves_against_working_dir() {
        let (dir, _wt) = repo_with_worktree();
        // Relative to ctx.working_dir, not the process cwd (the test binary
        // runs from the crate directory, where this path does not exist).
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": ".teumi/worktrees/abc12345"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{out:?}");
        assert!(
            dir.path().join("feature.txt").exists(),
            "relative path merged the worktree"
        );
    }

    #[tokio::test]
    async fn merge_tool_errors_are_labelled_merge_worktree() {
        let (dir, _wt) = repo_with_worktree();
        let ctx = ToolCtx::new(dir.path());
        // Outcome error from the path guard.
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": dir.path().join("..").to_str().unwrap()}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(
            out.content.starts_with("merge_worktree:"),
            "{}",
            out.content
        );
        // Hard error from an unreadable path.
        let err = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": dir.path().join("no-such-dir").to_str().unwrap()}),
                &ctx,
            )
            .await
            .unwrap_err();
        match err {
            teumi_core::Error::Tool { tool, .. } => assert_eq!(tool, "merge_worktree"),
            other => panic!("expected a tool error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn conflict_aborts_review_first() {
        let (dir, wt) = repo_with_worktree();
        // Diverge: main and worktree both change base.txt differently.
        std::fs::write(dir.path().join("base.txt"), "main-change").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "main change"]);
        std::fs::write(wt.join("base.txt"), "delegate-change").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", "delegate change"]);

        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(serde_json::json!({"path": wt.to_str().unwrap()}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error, "conflict must fail the tool");
        assert!(out.content.contains("conflicted"), "{}", out.content);
        // Repo is left clean (merge aborted), not mid-conflict.
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&status.stdout).contains("UU"),
            "no unresolved conflict state left behind"
        );
    }
}

#[cfg(test)]
mod check_in_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};

    fn engine(mock: Arc<MockProvider>, max_turns: u32) -> Arc<teumi_core::Engine> {
        engine_with_partner(
            mock,
            teumi_core::PersonaSpec {
                max_turns: Some(max_turns),
                ..Default::default()
            },
        )
    }

    fn engine_with_partner(
        mock: Arc<MockProvider>,
        partner: teumi_core::PersonaSpec,
    ) -> Arc<teumi_core::Engine> {
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock);
        let mut personas = std::collections::BTreeMap::new();
        personas.insert("partner".to_string(), partner);
        Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: teumi_core::EngineConfig {
                personas,
                ..teumi_core::EngineConfig::default()
            },
        })
    }

    fn ctx(engine: &Arc<teumi_core::Engine>, dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            working_dir: dir.to_path_buf(),
            sandbox: Default::default(),
            engine: Some(Arc::clone(engine)),
            session_id: None,
        }
    }

    /// The check-in id in a `delegate` result.
    fn continue_id(text: &str) -> String {
        let at = text.find("\"continue\": \"").expect("a continue id") + 13;
        text[at..].split('"').next().unwrap().to_string()
    }

    #[test]
    fn budgets_are_no_longer_clamped_at_200k() {
        let engine = engine(Arc::new(MockProvider::new()), 1);
        let job = prepare_job(
            &engine,
            &serde_json::json!({"task": "x", "budget_tokens": 5_000_000}),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(job.budget, 5_000_000);
        let job = prepare_job(
            &engine,
            &serde_json::json!({"task": "x", "budget_tokens": u64::MAX}),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(job.budget, MAX_BUDGET_TOKENS);
    }

    #[tokio::test]
    async fn a_partner_at_its_limit_checks_in_and_continue_finishes_it() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({"path": "x"}))
                .then_text("Done: read x. Left: fix y.")
                .then_text("fixed y; all done"),
        );
        let engine = engine(mock.clone(), 1);
        let tool = DelegateTool::with_default_agent("partner", "m");
        let ctx = ctx(&engine, dir.path());
        let first = tool
            .execute(serde_json::json!({"task": "fix x and y"}), &ctx)
            .await
            .unwrap();
        assert!(
            !first.is_error,
            "a pause is not a failure: {}",
            first.content
        );
        assert!(
            first.content.contains("PAUSED at its turn limit (1 turns)"),
            "{}",
            first.content
        );
        assert!(first.content.contains("Done: read x. Left: fix y."));
        assert!(first.content.contains("Keep going?"));
        let id = continue_id(&first.content);

        let second = tool
            .execute(
                serde_json::json!({"continue": id, "task": "y is in lib.rs"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!second.is_error, "{}", second.content);
        assert!(
            second.content.contains("fixed y; all done"),
            "{}",
            second.content
        );
        // The same child session continued: it saw its own status and the
        // lead's guidance.
        let last = mock.requests().last().unwrap().clone();
        let texts: Vec<&str> = last.messages.iter().map(|m| m.content.as_str()).collect();
        assert!(texts.contains(&"Done: read x. Left: fix y."), "{texts:?}");
        assert!(texts.last().unwrap().contains("y is in lib.rs"));
        assert!(texts.last().unwrap().contains("fresh allowance (1 turns"));

        // A continued child is no longer paused.
        let again = tool
            .execute(serde_json::json!({"continue": id}), &ctx)
            .await
            .unwrap();
        assert!(again.is_error);
        assert!(
            again.content.contains("no paused subagent"),
            "{}",
            again.content
        );
    }

    #[tokio::test]
    async fn a_batch_item_at_its_limit_is_paused_not_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("one done")
                .then_tool_call("c1", "read", serde_json::json!({"path": "x"}))
                .then_text("Done: half. Left: the other half."),
        );
        let engine = engine(mock, 1);
        let tool = DelegateTool::with_default_agent("partner", "m").with_max_parallel(1);
        let out = tool
            .execute(
                serde_json::json!({"tasks": [{"task": "one"}, {"task": "two"}]}),
                &ctx(&engine, dir.path()),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .contains("2 subagents finished: 1 done, 1 paused at a limit (item 2"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("did not"), "{}", out.content);
        assert!(
            out.content.contains("(paused at limit ·"),
            "{}",
            out.content
        );
        assert!(out.content.contains("Left: the other half."));
    }

    fn in_session(
        engine: &Arc<teumi_core::Engine>,
        dir: &std::path::Path,
        lead: teumi_core::SessionId,
    ) -> ToolCtx {
        ToolCtx {
            session_id: Some(lead),
            ..ctx(engine, dir)
        }
    }

    fn template(lead: Option<teumi_core::SessionId>) -> Paused {
        Paused {
            lead,
            child: teumi_core::SessionId::new_v4(),
            label: "partner".into(),
            persona: None,
            tool_filter: None,
            budget: 1_000,
            dir: std::path::PathBuf::from("."),
            merge: false,
        }
    }

    #[test]
    fn a_killed_child_is_not_reported_as_paused() {
        let report = teumi_core::subagent::ExploreReport {
            brief: "stopped".into(),
            usage: Default::default(),
            turns: 3,
            killed: true,
            spend_usd: 0.0,
            model: String::new(),
            session: Some(teumi_core::SessionId::new_v4()),
            limit: Some(teumi_core::subagent::ChildLimit::Turns),
        };
        assert!(check_in(&report, template(None), None).is_none());
    }

    #[test]
    fn eviction_drops_the_oldest_and_ids_never_collide() {
        let mut map = PausedMap::new();
        // Ids sort opposite to their age, so key order is not age order.
        for (seq, id) in [(1, "z"), (2, "m"), (3, "a")] {
            insert_paused(&mut map, 3, seq, template(None), Some(id.into()));
        }
        insert_paused(&mut map, 3, 4, template(None), Some("q".into()));
        let mut ids: Vec<&str> = map.keys().map(String::as_str).collect();
        ids.sort();
        assert_eq!(ids, vec!["a", "m", "q"], "the oldest (z) went first");
        // At the cap again, the next oldest (m) goes.
        insert_paused(&mut map, 3, 5, template(None), None);
        assert!(!map.contains_key("m"));
        assert_eq!(map.len(), 3);
        // A taken id is never overwritten: the entry gets a fresh one.
        let kept_child = map["q"].1.child;
        let fresh = insert_paused(&mut map, 10, 6, template(None), Some("q".into()));
        assert_ne!(fresh, "q");
        assert_eq!(map["q"].1.child, kept_child);
        assert_eq!(map.len(), 4);
    }

    #[tokio::test]
    async fn a_continue_from_another_lead_session_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({}))
                .then_text("Done: half.")
                .then_text("finished"),
        );
        let engine = engine(mock, 1);
        let tool = DelegateTool::with_default_agent("partner", "m");
        let lead_a = teumi_core::SessionId::new_v4();
        let lead_b = teumi_core::SessionId::new_v4();
        let first = tool
            .execute(
                serde_json::json!({"task": "work"}),
                &in_session(&engine, dir.path(), lead_a),
            )
            .await
            .unwrap();
        let id = continue_id(&first.content);
        let other = tool
            .execute(
                serde_json::json!({"continue": id}),
                &in_session(&engine, dir.path(), lead_b),
            )
            .await
            .unwrap();
        assert!(other.is_error);
        assert!(
            other.content.contains("no paused subagent"),
            "{}",
            other.content
        );
        let own = tool
            .execute(
                serde_json::json!({"continue": id}),
                &in_session(&engine, dir.path(), lead_a),
            )
            .await
            .unwrap();
        assert!(!own.is_error, "{}", own.content);
        assert!(own.content.contains("finished"), "{}", own.content);
    }

    #[tokio::test]
    async fn a_continued_child_that_pauses_again_keeps_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({}))
                .then_text("Done: a. Left: b, c.")
                .then_tool_call("c2", "read", serde_json::json!({}))
                .then_text("Done: b. Left: c.")
                .then_text("c done"),
        );
        let engine = engine(mock, 1);
        let tool = DelegateTool::with_default_agent("partner", "m");
        let ctx = ctx(&engine, dir.path());
        let first = tool
            .execute(serde_json::json!({"task": "a, b, c"}), &ctx)
            .await
            .unwrap();
        let id = continue_id(&first.content);
        let second = tool
            .execute(serde_json::json!({"continue": id}), &ctx)
            .await
            .unwrap();
        assert!(second.content.contains("PAUSED"), "{}", second.content);
        assert!(second.content.contains("Done: b. Left: c."));
        assert_eq!(continue_id(&second.content), id);
        let third = tool
            .execute(serde_json::json!({"continue": id}), &ctx)
            .await
            .unwrap();
        assert!(third.content.contains("c done"), "{}", third.content);
    }

    #[tokio::test]
    async fn a_failed_continue_stays_paused_under_the_same_id() {
        let dir = tempfile::tempdir().unwrap();
        // The script runs dry on the continue: the child's run errors.
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({}))
                .then_text("Done: a. Left: b."),
        );
        let engine = engine(mock, 1);
        let tool = DelegateTool::with_default_agent("partner", "m");
        let ctx = ctx(&engine, dir.path());
        let first = tool
            .execute(serde_json::json!({"task": "a, b"}), &ctx)
            .await
            .unwrap();
        let id = continue_id(&first.content);
        for _ in 0..2 {
            let failed = tool
                .execute(serde_json::json!({"continue": id}), &ctx)
                .await
                .unwrap();
            assert!(failed.is_error);
            assert!(
                failed.content.contains("It is still paused"),
                "{}",
                failed.content
            );
            assert_eq!(continue_id(&failed.content), id);
        }
    }

    #[tokio::test]
    async fn a_new_hand_off_to_a_paused_persistent_partner_drops_its_check_in() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_tool_call("c1", "read", serde_json::json!({}))
                .then_text("Done: a. Left: b.")
                .then_text("did the new thing"),
        );
        let engine = engine_with_partner(
            mock,
            teumi_core::PersonaSpec {
                max_turns: Some(1),
                persistent: Some(true),
                ..Default::default()
            },
        );
        let tool = DelegateTool::with_default_agent("partner", "m");
        let lead = teumi_core::SessionId::new_v4();
        let ctx = in_session(&engine, dir.path(), lead);
        let first = tool
            .execute(serde_json::json!({"task": "a, b"}), &ctx)
            .await
            .unwrap();
        let id = continue_id(&first.content);
        let next = tool
            .execute(serde_json::json!({"task": "something else"}), &ctx)
            .await
            .unwrap();
        assert!(
            next.content.contains("did the new thing"),
            "{}",
            next.content
        );
        let stale = tool
            .execute(serde_json::json!({"continue": id}), &ctx)
            .await
            .unwrap();
        assert!(stale.is_error);
        assert!(
            stale.content.contains("no paused subagent"),
            "{}",
            stale.content
        );
    }
}
