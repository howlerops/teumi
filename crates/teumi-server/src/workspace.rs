//! What a directory brings to a session besides its code: the `/name`
//! commands, the skills and the output styles; and `/reload`, which reads
//! config.toml, agents and MCP servers again without a restart.

use crate::hub::SessionHub;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use teumi_core::skills::SkillSettings;
use teumi_core::{estimate_tokens, Engine, McpState};
use teumi_protocol::{CommandWire, SkillWire, StyleWire};

/// A description on the wire, at most (chars).
const SUMMARY_CHARS: usize = 160;

type ReloadFuture = Pin<Box<dyn Future<Output = anyhow::Result<Engine>> + Send>>;

/// Rebuilds the engine from config.toml, the agent files and freshly started
/// MCP servers (set by `teumi serve`).
#[derive(Clone)]
pub struct WorkspaceReloader(pub Arc<dyn Fn() -> ReloadFuture + Send + Sync>);

impl std::fmt::Debug for WorkspaceReloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WorkspaceReloader")
    }
}

fn summary(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = teumi_view::sanitize_display(&line);
    if line.chars().count() <= SUMMARY_CHARS {
        return line;
    }
    let cut: String = line.chars().take(SUMMARY_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// Every `/name` the engine expands in `dir`: project commands, then skills
/// whose name can be typed and is not taken.
pub fn command_rows(dir: &Path, skills: &SkillSettings) -> Vec<CommandWire> {
    let mut rows: Vec<CommandWire> = teumi_core::context::project_command_names(dir, skills.home())
        .into_iter()
        .map(|name| CommandWire {
            summary: summary(
                &teumi_core::context::project_command_description(dir, skills.home(), &name)
                    .unwrap_or_default(),
            ),
            name,
        })
        .collect();
    for skill in skills.list(dir) {
        if skill.is_command() && !rows.iter().any(|r| r.name == skill.name) {
            rows.push(CommandWire {
                summary: summary(&skill.description),
                name: skill.name,
            });
        }
    }
    rows
}

/// The `/skills` rows of `dir`.
pub fn skill_rows(dir: &Path, skills: &SkillSettings) -> Vec<SkillWire> {
    skills
        .list(dir)
        .into_iter()
        .map(|skill| SkillWire {
            prompt_tokens: if skill.hidden {
                0
            } else {
                estimate_tokens(&skill.index_line())
            },
            body_tokens: estimate_tokens(&skill.body),
            summary: summary(&skill.description),
            command: skill.is_command(),
            hidden: skill.hidden,
            hidden_by_file: skill.hidden_by_file,
            name: skill.name,
            source: skill.source,
        })
        .collect()
}

/// The `/style` rows of `dir`.
pub fn style_rows(dir: &Path, skills: &SkillSettings) -> Vec<StyleWire> {
    teumi_core::output_styles::resolve_styles(dir, skills.home())
        .into_values()
        .map(|style| StyleWire {
            summary: summary(&style.description),
            name: style.name,
            source: style.source,
        })
        .collect()
}

/// `/reload`: rebuild, hand the new parts to every session, and say what is
/// loaded. On an error nothing changed.
pub async fn reload(hub: &SessionHub, dir: &Path) -> anyhow::Result<String> {
    let reloader = hub
        .workspace_reloader()
        .ok_or_else(|| anyhow::anyhow!("this server cannot reload; restart it instead"))?;
    let fresh = (reloader.0)().await?;
    hub.apply_workspace(&fresh);
    let skills = fresh.config.skills.list(dir).len();
    let home = fresh.config.skills.home();
    let commands = teumi_core::context::project_command_names(dir, home).len();
    let agents = fresh.config.personas.len();
    let count = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let mcp = fresh.tools.mcp();
    let ready = mcp.servers().into_iter().filter_map(|s| match s.state {
        McpState::Ready { tools, .. } => Some(tools.len()),
        _ => None,
    });
    let ready: Vec<usize> = ready.collect();
    let trouble = match crate::mcp::trouble_of(&mcp.servers()) {
        none if none.is_empty() => none,
        said => format!(" {}.", said.trim_end_matches('.')),
    };
    Ok(format!(
        "reloaded: {}, {}, {}, {} ({}).{trouble} Rules and AGENTS.md are read at every task.",
        count(skills, "skill"),
        count(commands, "command"),
        count(agents, "agent"),
        count(ready.len(), "MCP server"),
        count(ready.iter().sum(), "tool"),
    ))
}
