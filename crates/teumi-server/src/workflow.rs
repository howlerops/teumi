//! `/workflow`: a script that drives many agents, run as a background command
//! of the session (see [`teumi_core::workflow`] for how the two talk).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use teumi_core::subagent::{self, ChildOwner};
use teumi_core::workflow::{self, Answer, Ask, AT_ONCE, MOST_AGENTS};
use teumi_core::{jobs, SessionEvent, SessionId};
use teumi_view::sanitize_display;
use tokio::task::JoinSet;

use crate::dispatch::ServerState;
use crate::hub::SessionHandle;

/// How often the folder is looked at.
const LOOK: Duration = Duration::from_millis(100);
/// The agent that works when the script names none.
const DEFAULT_AGENT: &str = "general";
/// The least and the most tokens a script may give one agent.
const BUDGET: std::ops::RangeInclusive<u64> = 1_000..=1_000_000;

/// The `/workflow` page: what can run in `dir`.
pub(crate) fn page(dir: &Path) -> String {
    let mut lines = vec!["# Workflows".to_string()];
    for found in workflow::list(dir, dirs::home_dir().as_deref()) {
        let from = match &found.path {
            Some(path) => sanitize_display(&path.display().to_string()),
            None => "comes with Teumi".to_string(),
        };
        lines.push(format!("/workflow {}", sanitize_display(&found.name)));
        if !found.about.is_empty() {
            lines.push(format!("  {}", sanitize_display(&found.about)));
        }
        lines.push(format!("  {from}"));
    }
    lines.push(String::new());
    lines.push("# Your own".to_string());
    lines.push(
        "Any script in .teumi/workflows (this project) or ~/.teumi/workflows (everywhere) is \
         one; /workflow path/to/script.sh runs one from anywhere."
            .to_string(),
    );
    lines.push(
        "It starts agents with `teumi agent \"<task>\"`, which prints the answer. \
         /new-workflow <what it should do> has the agent write one."
            .to_string(),
    );
    lines.join("\n")
}

/// Start the workflow `text` names, with the rest as its arguments, in session
/// `id` or in a new one, which asks when a `guest` starts it. Answers with the
/// session and a note.
pub(crate) async fn start(
    state: &Arc<ServerState>,
    id: Option<SessionId>,
    text: &str,
    guest: bool,
) -> Result<(SessionId, String), String> {
    let program = std::env::current_exe()
        .ok()
        .filter(|path| path.file_stem().is_some_and(|name| name == "teumi"))
        .unwrap_or_else(|| PathBuf::from("teumi"));
    let id = match id {
        Some(id) => id,
        None => {
            // A typo leaves no empty session behind.
            find(&state.working_dir, text)?;
            let title = crate::hub::session_title(text);
            let meta = state.store.create_session(&title).await;
            let id = meta.map_err(|e| e.to_string())?.id;
            let handle = crate::dispatch::ensure_session_for(state, id);
            if guest {
                handle.hold_for_guest();
            }
            id
        }
    };
    let note = start_with(state, id, text, &program).await?;
    Ok((id, note))
}

/// The workflow's name, when there is one.
fn find<'a>(dir: &Path, text: &'a str) -> Result<&'a str, String> {
    let name = text
        .split_whitespace()
        .next()
        .ok_or("say which workflow; /workflow lists them")?;
    workflow::find(dir, dirs::home_dir().as_deref(), name).map(|_| name)
}

/// [`start`] in the session `id`, with the `teumi` to run.
pub async fn start_with(
    state: &Arc<ServerState>,
    id: SessionId,
    text: &str,
    program: &Path,
) -> Result<String, String> {
    let handle = crate::side::opened(state, id).await?;
    let engine = handle.engine_cell().clone();
    let name = find(&engine.config.working_dir, text)?;
    if state.store.event_count(id).await.is_ok_and(|n| n == 0) {
        crate::dispatch::name_new_session(state, id, text).await;
    }
    let folder = Folder(workflow::make_folder().map_err(|e| format!("no folder for it: {e}"))?);
    let program = program.display().to_string();
    let folder_name = folder.0.display().to_string();
    let command: Vec<String> = [&program, "workflow", "--folder", &folder_name, "--"]
        .into_iter()
        .chain(text.split_whitespace())
        .map(shell_word)
        .collect();
    let command = command.join(" ");
    let at_work = Arc::clone(&handle);
    let run: crate::hub::ShellRunFuture = Box::pin(async move {
        let outcome = engine.start_user_shell(id, &command).await;
        if outcome.as_ref().is_ok_and(|outcome| outcome.allowed) {
            tokio::spawn(serve(at_work, folder, command));
        }
        outcome
    });
    state.hub.start_shell_run(id, run)?;
    Ok(match name {
        "research" => "research started".into(),
        name => format!("workflow started: {name}"),
    })
}

/// The run's private folder; gone with it.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(folder = %self.0.display(), %error, "a workflow's folder stays");
        }
    }
}

/// One word as `sh` reads it.
fn shell_word(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=,@%+".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// Runs the agents the script asks for until its command ends.
async fn serve(handle: Arc<SessionHandle>, folder: Folder, command: String) {
    let run = uuid::Uuid::new_v4();
    let runs = || {
        jobs::running(handle.id)
            .iter()
            .any(|job| job.command == command)
    };
    let mut waiting: VecDeque<(String, Ask)> = VecDeque::new();
    let mut agents: JoinSet<()> = JoinSet::new();
    let mut asked = 0;
    while runs() {
        workflow::still_here(&folder.0);
        for (id, ask) in workflow::take_asks(&folder.0) {
            asked += 1;
            if asked <= MOST_AGENTS {
                waiting.push_back((id, ask));
            } else {
                let text = format!("a workflow may start {MOST_AGENTS} agents, not more");
                reply(&folder.0, &id, false, text);
            }
        }
        while agents.len() < AT_ONCE {
            let Some((id, ask)) = waiting.pop_front() else {
                break;
            };
            let (handle, folder) = (Arc::clone(&handle), folder.0.clone());
            agents.spawn(async move {
                let (ok, text) = match agent(&handle, run, ask).await {
                    Ok(text) => (true, text),
                    Err(text) => (false, text),
                };
                reply(&folder, &id, ok, text);
            });
        }
        tokio::select! {
            _ = tokio::time::sleep(LOOK) => {}
            Some(_) = agents.join_next() => {}
        }
    }
    // Agents nobody waits for any more. One that just starts is not listed
    // yet, so ask until all are gone.
    while !agents.is_empty() {
        for label in subagent::stop_workflow(run) {
            handle.withdraw_asks_of(&label);
        }
        let _ = tokio::time::timeout(LOOK, agents.join_next()).await;
    }
}

fn reply(folder: &Path, id: &str, ok: bool, text: String) {
    if let Err(error) = workflow::answer(folder, id, &Answer { ok, text }) {
        tracing::warn!(%error, "a workflow does not hear from its agent");
    }
}

/// One agent's work: what it answers, or why there is no answer.
async fn agent(handle: &Arc<SessionHandle>, run: uuid::Uuid, ask: Ask) -> Result<String, String> {
    let engine = handle.engine_beside();
    let personas = &engine.config.personas;
    let named = ask.agent.as_deref();
    let persona = personas.get(named.unwrap_or(DEFAULT_AGENT));
    if let (Some(name), None) = (named, persona) {
        let known: Vec<&str> = personas.keys().map(String::as_str).collect();
        return Err(format!("no agent `{name}`; there is {}", known.join(", ")));
    }
    let own_tools = persona.and_then(|persona| persona.tools.clone());
    let tools = match (ask.tools, own_tools) {
        // The script can narrow an agent's tools, never widen them.
        (Some(asked), Some(own)) => Some(asked.into_iter().filter(|t| own.contains(t)).collect()),
        (asked, own) => asked.or(own),
    };
    let tools = tools.map(|mut tools: Vec<String>| {
        // Reads the full description of a tool the prompt only names.
        if !tools.is_empty() {
            tools.push("tool_search".into());
        }
        tools
    });
    let budget = ask
        .budget_tokens
        .or(persona.and_then(|persona| persona.budget_tokens))
        .unwrap_or(teumi_core::agents::GENERAL_BUDGET_TOKENS)
        .clamp(*BUDGET.start(), *BUDGET.end());
    let what = ask.name.as_deref().or(named);
    // Named after the task itself, not after a file ahead of it.
    let own = ask.task.rsplit_once("## Your task\n");
    let own = own.map_or(ask.task.as_str(), |(_, own)| own);
    let label = subagent::child_label(teumi_types::WORKFLOW_AGENT, what, own);
    let slot = handle.beside(label);
    let done = subagent::delegate_labeled(
        ChildOwner::for_workflow(handle.id, run),
        &slot.label,
        &engine,
        &ask.task,
        persona,
        tools.as_deref(),
        budget,
        None,
    )
    .await;
    drop(slot);
    let report = done.map_err(|error| error.to_string())?;
    let cost = SessionEvent::Usage {
        model: format!("{} ({})", teumi_types::WORKFLOW_AGENT, report.model),
        usage: report.usage,
    };
    if let Err(error) = engine.store.append(handle.id, &cost).await {
        tracing::warn!(session = %handle.id, %error, "a workflow's cost is not saved");
    }
    if report.killed {
        return Err("stopped by the user".to_string());
    }
    Ok(report.brief)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_reach_the_script_as_typed() {
        assert_eq!(shell_word("src/a.rs"), "src/a.rs");
        assert_eq!(shell_word("what's"), r"'what'\''s'");
        assert_eq!(shell_word("$(rm)"), "'$(rm)'");
        assert_eq!(shell_word("a;b"), "'a;b'");
    }
}
