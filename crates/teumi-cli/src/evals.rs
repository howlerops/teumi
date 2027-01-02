//! Phase 6c — the eval harness: a mini SWE-bench for the harness itself.
//!
//! Each eval task = (prompt, optional setup script, verify script). The task
//! runs the FULL engine (real model + tools) in a fresh temp workspace:
//! setup prepares it, the agent works, then `verify` runs — exit 0 = solved.
//! Completion alone is not success; the objective verifier decides. That is
//! the difference between "the model said done" and "the work is done".

use crate::{config, short, AgentSinks, Cli};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use teumi_core::{Engine, RunSummary, SessionEvent};

/// One eval task (loaded from a committed TOML suite).
#[derive(Clone, Debug, Deserialize)]
pub struct EvalTask {
    pub id: String,
    /// What the agent is asked to do.
    pub prompt: String,
    /// Shell script preparing the workspace (before the agent runs).
    #[serde(default)]
    pub setup: Option<String>,
    /// Shell script deciding success: exit 0 = solved.
    pub verify: String,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub budget_tokens: Option<u64>,
}

/// The committed mini-SWE suite: five tasks covering creation, debugging
/// via test feedback, extraction, transformation, and multi-input synthesis.
pub const MINI_SWE_TOML: &str = include_str!("../../../evals/mini_swe.toml");

/// The edit-focused suite (twelve tasks, each checked by a shell verifier
/// that compares the resulting file byte for byte). Selected by
/// `teumi eval --suite edit`; the mini-SWE suite stays the default.
pub const EDIT_SUITE_TOML: &str = include_str!("edit_suite.toml");

/// Longer tasks across many files, where a lead can hand broad work to a
/// partner (`teumi eval --suite long`).
pub const LONG_SUITE_TOML: &str = include_str!("../../../evals/long_suite.toml");

/// `--suite` choices for `teumi eval`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EvalSuite {
    /// The committed mini-SWE tasks (default).
    Mini,
    /// The edit-focused benchmark (`crates/teumi-cli/src/edit_suite.toml`).
    Edit,
    /// Longer many-file tasks (`evals/long_suite.toml`), for comparing
    /// single, routed and pair runs.
    Long,
}

impl EvalSuite {
    fn toml(self) -> &'static str {
        match self {
            Self::Mini => MINI_SWE_TOML,
            Self::Edit => EDIT_SUITE_TOML,
            Self::Long => LONG_SUITE_TOML,
        }
    }
}

/// `--edit-tool` choices for `teumi eval`. `Edit` is the production default
/// (the `edit` string-replace tool); `EditLines` offers `edit_lines` plus
/// `read` line hashes instead, via `teumi_tools::prefer_edit_lines`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EditArm {
    #[value(name = "edit")]
    Edit,
    #[value(name = "edit_lines")]
    EditLines,
}

impl EditArm {
    fn label(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::EditLines => "edit_lines",
        }
    }
}

/// `--arms` choices for `teumi eval`: how each task's run picks models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EvalArm {
    /// As configured, with no override (the default).
    Default,
    /// Every turn on the `--models` model, no routing, no pair.
    Single,
    /// The per-turn router picks each turn's model; no pair.
    Routed,
    /// Pair mode with the `--models` model leading and a persistent partner.
    Pair,
    /// Pair mode with a fresh partner session for each hand-off.
    #[value(name = "pair-fresh")]
    PairFresh,
}

impl EvalArm {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Single => "single",
            Self::Routed => "routed",
            Self::Pair => "pair",
            Self::PairFresh => "pair-fresh",
        }
    }

    /// Set up the CLI flags and config for this arm on `model`.
    fn apply(self, cli: &mut Cli, cfg: &mut config::Config, model: &str) {
        match self {
            Self::Default => cli.model = Some(model.to_string()),
            Self::Single => {
                cli.model = Some(model.to_string());
                cli.pair = false;
                cli.no_pair = true;
            }
            Self::Routed => {
                cli.model = None;
                cfg.default_model = None;
                cli.pair = false;
                cli.no_pair = true;
            }
            Self::Pair | Self::PairFresh => {
                cli.model = Some(model.to_string());
                cli.pair = true;
                cli.no_pair = false;
                let mut pair = cfg.pair.clone().unwrap_or_default();
                pair.enabled = Some(true);
                pair.persistent = Some(self == Self::Pair);
                cfg.pair = Some(pair);
            }
        }
    }

    fn is_pair(self) -> bool {
        matches!(self, Self::Pair | Self::PairFresh)
    }
}

/// What a run cost, read back from its session log: the lead's own turns
/// (and keep-warm replays) at the lead models' prices, the partner's at
/// the partner's, and how many hand-offs the lead made.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunCost {
    pub lead_usd: f64,
    pub partner_usd: f64,
    pub handoffs: u32,
}

/// Price a session log with `price` (USD per million input and output
/// tokens). A `subagent (delegate: model)` entry is the partner's spend at
/// that model; any other entry is a lead turn at its own model. Unknown
/// models cost nothing rather than a made-up price.
pub fn run_cost(events: &[SessionEvent], price: &dyn Fn(&str) -> Option<(f64, f64)>) -> RunCost {
    let mut cost = RunCost::default();
    for event in events {
        match event {
            SessionEvent::Usage { model, usage } => {
                let (partner, priced_as) = match model.strip_prefix("subagent (") {
                    Some(rest) => (
                        true,
                        rest.trim_end_matches(')')
                            .split_once(": ")
                            .map(|(_, m)| m)
                            .unwrap_or(""),
                    ),
                    None => (false, model.as_str()),
                };
                let usd = price(priced_as)
                    .map(|p| teumi_core::usage_cost_usd(p, usage))
                    .unwrap_or(0.0);
                if partner {
                    cost.partner_usd += usd;
                } else {
                    cost.lead_usd += usd;
                }
            }
            SessionEvent::Message { message, .. } => {
                cost.handoffs += message
                    .tool_calls
                    .iter()
                    .filter(|c| c.name == "delegate")
                    .count() as u32;
            }
            _ => {}
        }
    }
    cost
}

pub fn load_suite(toml_text: &str) -> anyhow::Result<Vec<EvalTask>> {
    #[derive(Deserialize)]
    struct Suite {
        #[serde(rename = "task", default)]
        tasks: Vec<EvalTask>,
    }
    let suite: Suite = toml::from_str(toml_text)?;
    Ok(suite.tasks)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct EvalResult {
    pub id: String,
    pub model: String,
    pub passed: bool,
    pub turns: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    pub duration_ms: u128,
    /// Verify stdout/stderr tail on failure — the debugging breadcrumb.
    pub failure_note: Option<String>,
    /// Which edit arm ran (`edit` or `edit_lines`); empty for direct callers.
    #[serde(default)]
    pub edit_tool: String,
    /// Calls to the edit tool of the arm (`edit` or `edit_lines`).
    #[serde(default)]
    pub edit_calls: u32,
    /// Edit-tool calls whose result was a tool error (stale hash, string not
    /// found, read gate, ...).
    #[serde(default)]
    pub edit_errors: u32,
    /// Edit calls made after an earlier edit error in the same task.
    #[serde(default)]
    pub edit_retries: u32,
    /// First few edit error messages, truncated (for the write-up).
    #[serde(default)]
    pub edit_error_samples: Vec<String>,
    /// Which arm ran (`default`, `single`, `routed`, `pair`, `pair-fresh`).
    #[serde(default)]
    pub arm: String,
    /// Which repeat of the task this was (1-based).
    #[serde(default)]
    pub repeat: u32,
    /// Catalog-priced cost of the whole run (lead plus partner), USD.
    #[serde(default)]
    pub cost_usd: f64,
    /// The partner's share of `cost_usd`.
    #[serde(default)]
    pub partner_cost_usd: f64,
    /// `delegate` calls the lead made.
    #[serde(default)]
    pub handoffs: u32,
}

/// Edit-tool activity read back from a session log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditActivity {
    pub calls: u32,
    pub errors: u32,
    pub retries: u32,
    pub samples: Vec<String>,
}

/// Counts `edit` / `edit_lines` calls, their error results and retries in a
/// session log. A retry is an edit call made after an earlier edit error.
pub fn edit_activity(events: &[SessionEvent]) -> EditActivity {
    const SAMPLES: usize = 3;
    let mut activity = EditActivity::default();
    let mut edit_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failed_before = false;
    for event in events {
        match event {
            SessionEvent::Message { message, .. } => {
                for call in &message.tool_calls {
                    if matches!(call.name.as_str(), "edit" | "edit_lines") {
                        edit_ids.insert(call.id.clone());
                        activity.calls += 1;
                        if failed_before {
                            activity.retries += 1;
                        }
                    }
                }
            }
            SessionEvent::ToolResult { call_id, outcome }
                if edit_ids.contains(call_id) && outcome.is_error =>
            {
                activity.errors += 1;
                failed_before = true;
                if activity.samples.len() < SAMPLES {
                    activity.samples.push(short(outcome.content.trim(), 160));
                }
            }
            _ => {}
        }
    }
    activity
}

/// Workspace directory name for one (task, model) pair. The model id is
/// reduced to `[A-Za-z0-9._-]` so it is filesystem-safe, and including it
/// keeps models in a `--models a,b` comparison from sharing a workspace.
pub(crate) fn workspace_dir_name(task_id: &str, model: &str) -> String {
    let safe: String = model
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("eval-{task_id}-{safe}")
}

/// Create a clean workspace for one (task, model) run. Any directory left by
/// an earlier run with the same name is removed first, so a run never starts
/// inside a solved workspace from a previous run.
pub(crate) fn prepare_workspace(
    root: &Path,
    task_id: &str,
    model: &str,
) -> std::io::Result<PathBuf> {
    let workspace = root.join(workspace_dir_name(task_id, model));
    match std::fs::symlink_metadata(&workspace) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&workspace)?,
        Ok(_) => std::fs::remove_file(&workspace)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::create_dir_all(&workspace)?;
    Ok(workspace)
}

/// Run one eval task end-to-end in a fresh workspace for `model`.
pub async fn run_eval_task(
    engine: &Engine,
    task: &EvalTask,
    model: &str,
    workspaces: &Path,
) -> anyhow::Result<EvalResult> {
    use tokio::process::Command;

    let workspace = prepare_workspace(workspaces, &task.id, model)?;

    let started = Instant::now();
    let mut failure_note = None;

    // Setup (before the agent sees the workspace).
    if let Some(setup) = &task.setup {
        let output = Command::new("bash")
            .arg("-c")
            .arg(setup)
            .current_dir(&workspace)
            .output()
            .await?;
        if !output.status.success() {
            return Ok(EvalResult {
                id: task.id.clone(),
                model: String::new(),
                passed: false,
                turns: 0,
                tool_calls: 0,
                tokens: 0,
                duration_ms: started.elapsed().as_millis(),
                failure_note: Some(format!(
                    "setup failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )),
                edit_tool: String::new(),
                edit_calls: 0,
                edit_errors: 0,
                edit_retries: 0,
                edit_error_samples: Vec::new(),
                ..EvalResult::default()
            });
        }
    }

    // The agent works (full loop, real tools, mutations approved — the
    // verifier is the safety net and the workspace is disposable).
    let config = teumi_core::EngineConfig {
        working_dir: workspace.clone(),
        // The child inherits the run's provider/model defaults — otherwise
        // routing falls back to the engine defaults and the eval never
        // reaches the configured provider.
        default_provider: engine.config.default_provider.clone(),
        default_model: engine.config.default_model.clone(),
        approvals: teumi_core::ApprovalPolicy {
            mode: teumi_core::ApprovalMode::ApproveAll,
            non_interactive: true,
            ..teumi_core::ApprovalPolicy::default()
        },
        max_turns: task.max_turns.unwrap_or(16),
        max_total_tokens: task.budget_tokens.unwrap_or(300_000),
        // The run's agents, lead instructions and cache keep-warm (pair
        // mode), and its pricing, so an eval runs the way a session does.
        personas: engine.config.personas.clone(),
        role_prompt: engine.config.role_prompt.clone(),
        skills: engine.config.skills.clone(),
        keep_warm: engine.config.keep_warm,
        price_lookup: engine.config.price_lookup.clone(),
        provider_lookup: engine.config.provider_lookup.clone(),
        tier_fallbacks: engine.config.tier_fallbacks.clone(),
        effort: engine.config.effort,
        reasoning_summary: engine.config.reasoning_summary,
        ..teumi_core::EngineConfig::default()
    };
    let child_engine = Engine {
        selector: Arc::clone(&engine.selector),
        providers: engine.providers.clone(),
        tools: Arc::clone(&engine.tools),
        store: Arc::clone(&engine.store),
        config,
    };
    // Agent errors (provider failures, budget) count as unresolved, not a
    // crash — the eval must produce a score row either way.
    let summary: RunSummary = match child_engine.run_task(&task.prompt).await {
        Ok(summary) => summary,
        Err(e) => {
            return Ok(EvalResult {
                id: task.id.clone(),
                model: String::new(),
                passed: false,
                turns: 0,
                tool_calls: 0,
                tokens: 0,
                duration_ms: started.elapsed().as_millis(),
                failure_note: Some(format!("agent error: {e}")),
                edit_tool: String::new(),
                edit_calls: 0,
                edit_errors: 0,
                edit_retries: 0,
                edit_error_samples: Vec::new(),
                ..EvalResult::default()
            });
        }
    };

    // Verify (exit 0 = solved) — in the same workspace, after the agent.
    let (passed, verify_tail) = match Command::new("bash")
        .arg("-c")
        .arg(&task.verify)
        .current_dir(&workspace)
        .output()
        .await
    {
        Ok(output) => {
            let tail = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            (output.status.success(), tail)
        }
        Err(e) => (false, e.to_string()),
    };
    if !passed {
        failure_note = Some(verify_tail);
    }

    let RunSummary {
        session_id,
        turns,
        tool_calls,
        usage,
        ..
    } = summary;
    // Edit activity and cost come from the session log (the engine's own
    // record).
    let events = child_engine
        .store
        .load(session_id)
        .await
        .unwrap_or_default();
    let activity = edit_activity(&events);
    let cost = match &child_engine.config.price_lookup {
        Some(price) => run_cost(&events, price.as_ref()),
        None => run_cost(&events, &|_| None),
    };
    let _ = PathBuf::from(&workspace); // workspace kept for post-mortem until process exit
    Ok(EvalResult {
        id: task.id.clone(),
        model: String::new(),
        passed,
        turns,
        tool_calls,
        tokens: usage.total(),
        duration_ms: started.elapsed().as_millis(),
        failure_note,
        edit_tool: String::new(),
        edit_calls: activity.calls,
        edit_errors: activity.errors,
        edit_retries: activity.retries,
        edit_error_samples: activity.samples,
        cost_usd: cost.lead_usd + cost.partner_usd,
        partner_cost_usd: cost.partner_usd,
        handoffs: cost.handoffs,
        ..EvalResult::default()
    })
}

/// What `teumi eval` runs: which tasks, models, arms and how often.
pub(crate) struct EvalPlan<'a> {
    pub models: Option<&'a str>,
    pub filter: Option<&'a str>,
    pub suite: EvalSuite,
    pub edit_tool: EditArm,
    pub delay_ms: Option<u64>,
    pub arms: &'a [EvalArm],
    pub repeats: u32,
}

/// `teumi eval` (Phase 6c): run the suite (or a filter) across a model
/// list and arms, print the SWE-bench-style scorecard with cost per task,
/// persist to `~/.teumi/evals/<ts>.jsonl`.
pub(crate) async fn run_evals(
    cli: &Cli,
    cfg: &config::Config,
    plan: EvalPlan<'_>,
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let EvalPlan {
        models: models_arg,
        filter,
        suite,
        edit_tool,
        delay_ms,
        arms,
        repeats,
    } = plan;

    let tasks = load_suite(suite.toml())?;
    let tasks: Vec<_> = match filter {
        Some(f) => tasks.into_iter().filter(|t| t.id.contains(f)).collect(),
        None => tasks,
    };
    if tasks.is_empty() {
        anyhow::bail!("no eval tasks match the filter");
    }
    let models: Vec<String> = match models_arg {
        // Empty CSV segments must not become empty-string model names that
        // only fail later inside provider calls.
        Some(csv) => csv
            .split(',')
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(String::from)
            .collect(),
        None => vec![cfg
            .default_model
            .clone()
            .unwrap_or_else(|| "glm-5.3-flash".to_string())],
    };
    if models.is_empty() {
        anyhow::bail!("--models parsed to an empty list");
    }
    let arms: Vec<EvalArm> = if arms.is_empty() {
        vec![EvalArm::Default]
    } else {
        arms.to_vec()
    };
    let repeats = repeats.max(1);

    let mcp = crate::spawn_mcp_servers(cfg, &cli.working_dir).await;
    let stamp = teumi_types::Timestamp::now()
        .to_rfc3339()
        .replace([':', '+'], "-");
    let workspaces_root = std::env::temp_dir().join(format!("teumi-evals-{stamp}"));
    std::fs::create_dir_all(&workspaces_root)?;
    let mut all: Vec<EvalResult> = Vec::new();
    // (arm, model) in the order they ran, for the scorecard.
    let mut groups: Vec<(String, String)> = Vec::new();

    for arm in &arms {
        // The router picks every turn's model itself: one pass, not one
        // per listed model.
        let arm_models: Vec<String> = if *arm == EvalArm::Routed {
            vec!["router".to_string()]
        } else {
            models.clone()
        };
        for model in &arm_models {
            println!(
                "eval: {} tasks × {repeats} on {model} (arm {}, suite {suite:?}, edit tool {})",
                tasks.len(),
                arm.label(),
                edit_tool.label()
            );
            let mut arm_cli = cli.clone();
            let mut arm_cfg = cfg.clone();
            arm.apply(&mut arm_cli, &mut arm_cfg, model);
            arm_cli.approve_all = true;
            let mut agent = crate::build_agent_with(
                &arm_cli,
                &arm_cfg,
                false,
                AgentSinks::for_mode(crate::RunMode::HEADLESS),
                &mcp,
            )?;
            if arm.is_pair()
                && !agent
                    .engine
                    .config
                    .personas
                    .contains_key(teumi_router::pair::PARTNER_AGENT)
            {
                println!("    └ skipped: pair mode found no partner for {model}");
                continue;
            }
            if *arm == EvalArm::Single {
                let provider = teumi_router::lookup(model)
                    .map(|info| info.provider.clone())
                    .unwrap_or_else(|| agent.engine.config.default_provider.clone());
                agent.engine.selector = Arc::new(teumi_core::subagent::ForcedSelector::pin(
                    Arc::clone(&agent.engine.selector),
                    model.clone(),
                    provider,
                ));
            }
            if edit_tool == EditArm::EditLines {
                agent.engine.tools = Arc::new(teumi_tools::prefer_edit_lines(&agent.engine.tools));
            }
            groups.push((arm.label().to_string(), model.clone()));
            for task in &tasks {
                for repeat in 1..=repeats {
                    let mut task = task.clone();
                    if task.max_turns.is_none() {
                        task.max_turns = Some(16);
                    }
                    let slot = format!("{model}-{}-r{repeat}", arm.label());
                    let mut result =
                        run_eval_task(&agent.engine, &task, &slot, &workspaces_root).await?;
                    result.model = model.clone();
                    result.arm = arm.label().to_string();
                    result.repeat = repeat;
                    result.edit_tool = edit_tool.label().to_string();
                    println!(
                        "{:<3} {:<24} {:>4} turns {:>3} tools {:>7} tok ${:<7.4} {:>2} hand-offs {:>6} ms  edits {} (err {}, retry {})",
                        if result.passed { "✓" } else { "✗" },
                        result.id,
                        result.turns,
                        result.tool_calls,
                        result.tokens,
                        result.cost_usd,
                        result.handoffs,
                        result.duration_ms,
                        result.edit_calls,
                        result.edit_errors,
                        result.edit_retries
                    );
                    if let Some(note) = &result.failure_note {
                        if !result.passed {
                            println!("    └ {}", short(note, 110));
                        }
                    }
                    for sample in &result.edit_error_samples {
                        println!("    edit error: {sample}");
                    }
                    all.push(result);
                    if let Some(ms) = delay_ms {
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    }
                }
            }
        }
    }

    println!("\n=== eval scorecard (resolved = verifier exit 0) ===");
    for line in scorecard(&groups, &all) {
        println!("{line}");
    }

    // Persist (the accumulating eval record).
    if let Some(home) = dirs::home_dir() {
        let dir = teumi_core::brand::data_dir(&home).join("evals");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{stamp}.jsonl"));
        let mut file = tokio::io::BufWriter::new(tokio::fs::File::create(&path).await?);
        for record in &all {
            let line = serde_json::to_string(record)?;
            file.write_all(line.as_bytes()).await?;
            file.write_all(b"\n").await?;
        }
        file.flush().await?;
        println!("evals: {}", path.display());
    }

    Ok(())
}

/// One scorecard line per (arm, model): resolved share, mean cost per
/// task run (and the partner's share), mean lead turns, hand-offs.
pub fn scorecard(groups: &[(String, String)], results: &[EvalResult]) -> Vec<String> {
    groups
        .iter()
        .map(|(arm, model)| {
            let cases: Vec<&EvalResult> = results
                .iter()
                .filter(|r| &r.arm == arm && &r.model == model)
                .collect();
            let n = cases.len().max(1) as f64;
            let resolved = cases.iter().filter(|r| r.passed).count();
            let cost: f64 = cases.iter().map(|r| r.cost_usd).sum();
            let partner: f64 = cases.iter().map(|r| r.partner_cost_usd).sum();
            let turns: u32 = cases.iter().map(|r| r.turns).sum();
            let handoffs: u32 = cases.iter().map(|r| r.handoffs).sum();
            let tokens: u64 = cases.iter().map(|r| r.tokens).sum();
            format!(
                "{arm:<10} {model:<24} resolved {resolved}/{} ({:.0}%) · ${:.4}/run (partner ${:.4}) · {:.1} lead turns/run · {handoffs} hand-offs · {tokens} tok",
                cases.len(),
                100.0 * resolved as f64 / n,
                cost / n,
                partner / n,
                turns as f64 / n,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every long-suite task is solvable and checked: verify fails on the
    /// set-up workspace and passes after a known-good solution.
    #[cfg(unix)]
    #[test]
    fn long_suite_tasks_fail_before_and_pass_after_a_reference_solution() {
        let solutions: &[(&str, &str)] = &[
            (
                "rename-across-tree",
                "sed -i.bak 's/old_greet/greet_user/g' lib.sh tools/*.sh && rm -f lib.sh.bak tools/*.bak",
            ),
            (
                "todo-report",
                r#"grep -rn --include='*.txt' 'TODO(' src | awk -F: '{
  path = $1; line = $2; rest = substr($0, length(path) + length(line) + 3)
  owner = rest; sub(/^TODO\(/, "", owner); sub(/\).*/, "", owner)
  text = rest; sub(/^TODO\([a-z]+\): /, "", text)
  printf "%s\t%s:%s\t%s\n", owner, path, line, text
}' | LC_ALL=C sort -t "$(printf '\t')" -k1,1 -k2,2 > todo_report.tsv
[ "$(wc -l < todo_report.tsv | tr -d ' ')" = 18 ]"#,
            ),
            (
                "fix-three-bugs",
                r#"cat > lib/max.sh << 'INNER'
max_of() { local m=$1; for x in "$@"; do [ "$x" -gt "$m" ] && m=$x; done; echo $m; }
INNER
cat > lib/join.sh << 'INNER'
join_by() { local sep=$1; shift; local out=$1; shift; for x in "$@"; do out="$out$sep$x"; done; echo "$out"; }
INNER
cat > lib/words.sh << 'INNER'
count_words() { echo "$1" | wc -w | tr -d ' '; }
INNER
./tests.sh"#,
            ),
            (
                "docs-index",
                r#"for f in $(find docs -name '*.md'); do printf -- '- [%s](%s)\n' "$(head -n1 "$f" | sed 's/^# //')" "$f"; done | LC_ALL=C sort > INDEX.md
[ "$(wc -l < INDEX.md | tr -d ' ')" = 12 ]"#,
            ),
        ];
        let tasks = load_suite(LONG_SUITE_TOML).unwrap();
        assert_eq!(tasks.len(), solutions.len());
        let bash = |dir: &Path, script: &str| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .current_dir(dir)
                .output()
                .unwrap()
        };
        for task in &tasks {
            let (_, solution) = solutions
                .iter()
                .find(|(id, _)| *id == task.id)
                .unwrap_or_else(|| panic!("no reference solution for {}", task.id));
            let dir = tempfile::tempdir().unwrap();
            let setup = bash(dir.path(), task.setup.as_deref().unwrap_or(""));
            assert!(setup.status.success(), "{} setup: {setup:?}", task.id);
            assert!(
                !bash(dir.path(), &task.verify).status.success(),
                "{} is already solved before the agent runs",
                task.id
            );
            let solved = bash(dir.path(), solution);
            assert!(solved.status.success(), "{} solution: {solved:?}", task.id);
            let verify = bash(dir.path(), &task.verify);
            assert!(verify.status.success(), "{} verify: {verify:?}", task.id);
        }
    }

    #[test]
    fn run_cost_splits_lead_and_partner_and_counts_hand_offs() {
        use teumi_core::{Message, ToolCall};
        let price = |model: &str| match model {
            "lead" => Some((10.0, 50.0)),
            "partner" => Some((1.0, 5.0)),
            _ => None,
        };
        let usage = |input, output| Usage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: 0,
        };
        let mut handoff = Message::assistant("");
        handoff.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "delegate".into(),
            arguments: serde_json::json!({"task": "x", "agent": "partner"}),
        }];
        let events = vec![
            SessionEvent::Usage {
                model: "lead".into(),
                usage: usage(1_000_000, 0),
            },
            SessionEvent::Message {
                message: handoff,
                parent_id: None,
            },
            SessionEvent::Usage {
                model: "subagent (delegate: partner)".into(),
                usage: usage(1_000_000, 1_000_000),
            },
            SessionEvent::Usage {
                model: "unknown-model".into(),
                usage: usage(1_000_000, 0),
            },
        ];
        let cost = run_cost(&events, &price);
        assert!((cost.lead_usd - 10.0).abs() < 1e-9, "{cost:?}");
        assert!((cost.partner_usd - 6.0).abs() < 1e-9, "{cost:?}");
        assert_eq!(cost.handoffs, 1);
    }

    #[test]
    fn scorecard_groups_by_arm_and_model() {
        let row = |arm: &str, passed, cost| EvalResult {
            id: "t".into(),
            model: "m".into(),
            arm: arm.into(),
            passed,
            cost_usd: cost,
            turns: 4,
            ..EvalResult::default()
        };
        let results = vec![
            row("single", true, 1.0),
            row("single", false, 3.0),
            row("pair", true, 0.5),
        ];
        let groups = vec![
            ("single".to_string(), "m".to_string()),
            ("pair".to_string(), "m".to_string()),
        ];
        let lines = scorecard(&groups, &results);
        assert!(
            lines[0].contains("resolved 1/2 (50%)") && lines[0].contains("$2.0000/run"),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("resolved 1/1 (100%)") && lines[1].contains("$0.5000/run"),
            "{lines:?}"
        );
    }
    use teumi_core::testing::{MockProvider, StaticSelector};
    use teumi_core::{StopReason, ToolCall, TurnResponse, Usage};

    #[tokio::test]
    async fn eval_harness_scores_a_solved_task() {
        // The mock "solves" the task: writes the file the verifier checks.
        let provider = MockProvider::new()
            .then_response(TurnResponse {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "write".into(),
                    arguments: serde_json::json!({"path": "answer.txt", "content": "42"}),
                }],
                usage: Usage {
                    input_tokens: 100,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                },
                stop_reason: StopReason::ToolUse,
                provider_blocks: Vec::new(),
            })
            .then_response(TurnResponse {
                text: "done".into(),
                tool_calls: Vec::new(),
                usage: Usage {
                    input_tokens: 50,
                    output_tokens: 5,
                    cached_input_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
                provider_blocks: Vec::new(),
            });
        let mut registry = teumi_core::ToolRegistry::new();
        registry.register(Arc::new(teumi_tools::WriteTool));
        let engine = teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: [(
                "mock".to_string(),
                Arc::new(provider) as Arc<dyn teumi_core::ModelProvider>,
            )]
            .into_iter()
            .collect(),
            tools: Arc::new(registry),
            store: Arc::new(teumi_core::testing::InMemoryStore::default()),
            config: teumi_core::EngineConfig::default(),
        };
        let task = EvalTask {
            id: "answer".into(),
            prompt: "write 42 to answer.txt".into(),
            setup: None,
            verify: "grep -q 42 answer.txt".into(),
            max_turns: Some(4),
            budget_tokens: Some(50_000),
        };
        let dir = tempfile::tempdir().unwrap();
        let result = run_eval_task(&engine, &task, "mock-model", dir.path())
            .await
            .unwrap();
        assert!(result.passed, "solved: {:?}", result.failure_note);
    }

    #[tokio::test]
    async fn eval_harness_fails_an_unsolved_task() {
        // Mock says done without doing the work → verifier fails.
        let provider = MockProvider::new().then_text("I did nothing");
        let engine = teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: [(
                "mock".to_string(),
                Arc::new(provider) as Arc<dyn teumi_core::ModelProvider>,
            )]
            .into_iter()
            .collect(),
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store: Arc::new(teumi_core::testing::InMemoryStore::default()),
            config: teumi_core::EngineConfig::default(),
        };
        let task = EvalTask {
            id: "answer".into(),
            prompt: "write 42 to answer.txt".into(),
            setup: None,
            verify: "test -f answer.txt".into(),
            max_turns: Some(2),
            budget_tokens: Some(50_000),
        };
        let dir = tempfile::tempdir().unwrap();
        let result = run_eval_task(&engine, &task, "mock-model", dir.path())
            .await
            .unwrap();
        assert!(!result.passed, "uncompleted work must fail the verifier");
        assert!(result.failure_note.is_some());
    }

    #[test]
    fn workspace_is_per_model_and_starts_clean() {
        let root = tempfile::tempdir().unwrap();
        let a = prepare_workspace(root.path(), "answer", "model-a").unwrap();
        std::fs::write(a.join("answer.txt"), "42").unwrap();

        // Model b must not see model a's solved workspace.
        let b = prepare_workspace(root.path(), "answer", "model-b").unwrap();
        assert_ne!(a, b, "each model gets its own workspace path");
        assert!(!b.join("answer.txt").exists(), "model b starts clean");

        // A re-run for model a removes the stale file from its earlier run.
        let a_again = prepare_workspace(root.path(), "answer", "model-a").unwrap();
        assert_eq!(a, a_again);
        assert!(!a_again.join("answer.txt").exists(), "stale file removed");
        assert!(a_again.is_dir());
    }

    #[test]
    fn edit_suite_is_twelve_tasks_with_setup_and_verify() {
        let tasks = load_suite(EDIT_SUITE_TOML).unwrap();
        assert_eq!(tasks.len(), 12, "edit suite size");
        let mut ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 12, "unique task ids");
        for task in &tasks {
            assert!(task.setup.is_some(), "{} has a setup", task.id);
            assert!(!task.verify.is_empty(), "{} has a verifier", task.id);
        }
    }

    #[tokio::test]
    async fn edit_suite_verifiers_reject_the_untouched_workspace() {
        // A verifier that passes before any edit would score nothing.
        for task in load_suite(EDIT_SUITE_TOML).unwrap() {
            let dir = tempfile::tempdir().unwrap();
            let setup = task.setup.clone().unwrap();
            let setup_ok = std::process::Command::new("bash")
                .arg("-c")
                .arg(&setup)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success();
            assert!(setup_ok, "{} setup runs", task.id);
            let verified = std::process::Command::new("bash")
                .arg("-c")
                .arg(&task.verify)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success();
            assert!(!verified, "{} verifier rejects the setup state", task.id);
        }
    }

    #[test]
    fn edit_activity_counts_calls_errors_and_retries() {
        use teumi_core::{Message, ToolCall, ToolOutcome};
        let call = |id: &str, name: &str| {
            let mut m = Message::assistant("");
            m.tool_calls = vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: serde_json::json!({}),
            }];
            SessionEvent::Message {
                parent_id: None,
                message: m,
            }
        };
        let result = |id: &str, is_error: bool, content: &str| SessionEvent::ToolResult {
            call_id: id.into(),
            outcome: ToolOutcome {
                content: content.into(),
                is_error,
                usage: None,
                meta: None,
                pictures: Vec::new(),
            },
        };
        let events = vec![
            call("r1", "read"),
            result("r1", false, "ok"),
            call("e1", "edit_lines"),
            result("e1", true, "hash drift at line 3"),
            call("e2", "edit_lines"),
            result("e2", false, "ok"),
            call("e3", "edit"),
            // A non-edit tool error is not an edit error.
            call("b1", "bash"),
            result("b1", true, "exit 1"),
        ];
        assert_eq!(
            edit_activity(&events),
            EditActivity {
                calls: 3,
                errors: 1,
                // e2 and e3 both follow the failed e1.
                retries: 2,
                samples: vec!["hash drift at line 3".into()],
            }
        );
    }

    #[test]
    fn workspace_name_sanitizes_the_model_id() {
        assert_eq!(
            workspace_dir_name("answer", "vendor/model:v1.2 beta"),
            "eval-answer-vendor_model_v1.2_beta"
        );
        assert_eq!(workspace_dir_name("t", "a-b_c.d"), "eval-t-a-b_c.d");
    }

    #[test]
    fn suite_loads_from_committed_toml() {
        let tasks = load_suite(MINI_SWE_TOML).unwrap();
        assert!(tasks.len() >= 5, "mini-SWE suite: {}", tasks.len());
        assert!(tasks.iter().all(|t| !t.verify.is_empty()));
        assert!(tasks.iter().all(|t| !t.prompt.is_empty()));
    }
}
