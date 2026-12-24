//! `tool_search` tool (Phase 13 dynamic discovery) — find and surface tools
//! on demand so the system prompt stays lean.
//!
//! MCP servers and other heavy tool sources register as usual but are
//! marked on-demand (hidden from the prompt). The model discovers them
//! through this tool: a keyword query returns matching tool names,
//! descriptions, and parameter shapes — enough to call them correctly
//! without paying their schema weight on every single turn.

use crate::common::{arg_str, tool_err};
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use async_trait::async_trait;
use serde_json::{json, Value};
use teumi_core::mcp_set::TOOL_WAIT;
use teumi_core::other_agents::left_out_lines;
use teumi_core::{Result, Tool, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec};

const REDUCE_CAP: usize = 4 * 1024;
const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 10;
/// Characters of a tool's description, so that one tool does not crowd out
/// the others.
const DESCRIPTION_CAP: usize = 400;
/// Cap on one tool's parameters, as [`parameters`] writes them.
const PARAMS_CAP: usize = 600;

/// Search every registered tool (including on-demand ones).
pub struct ToolSearchTool;

#[async_trait]
impl Tool for ToolSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tool_search".into(),
            description: "Find available tools by keyword — including tools hidden from this \
                          prompt (MCP servers, skills). Args: query (keywords), optional limit. \
                          Returns each tool's name, description and parameters so you can call \
                          it directly. Search before assuming a capability is missing."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Keywords to match against tool names and descriptions."},
                    "limit": {"type": "integer", "description": "Max results (1-10, default 5)."}
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        const NAME: &str = "tool_search";
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                REDUCE_CAP,
            ));
        }
        let Some(query) = arg_str(&args, "query") else {
            return Ok(tool_err(NAME, "missing `query`", REDUCE_CAP));
        };
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|v| v.clamp(1, MAX_LIMIT as u64) as usize)
            .unwrap_or(DEFAULT_LIMIT);
        let Some(engine) = &ctx.engine else {
            return Ok(tool_err(
                NAME,
                "no engine attached — tool discovery needs the registry",
                REDUCE_CAP,
            ));
        };

        let tokens: Vec<String> = query
            .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
            .filter(|t| !t.is_empty())
            .map(|t| t.to_lowercase())
            .collect();
        if tokens.is_empty() {
            return Ok(tool_err(NAME, "`query` must not be empty", REDUCE_CAP));
        }

        // A server that is still starting may bring the tool: wait when it is
        // the one asked for, or when nothing else fits.
        let mcp = engine.tools.mcp();
        mcp.wait(Some(TOOL_WAIT), |mcp| {
            let starting = engine.tools.starting_mcp();
            let asked_for = starting.iter().any(|name| {
                let name = name.to_lowercase();
                tokens
                    .iter()
                    .any(|t| t.len() > 2 && name.contains(t.as_str()))
            });
            let settled = !mcp.is_looking() && starting.is_empty();
            settled || (!asked_for && !matches(&engine.tools, &tokens).is_empty())
        })
        .await;
        let mut lines = matches(&engine.tools, &tokens);
        let starting = match engine.tools.starting_mcp() {
            names if names.is_empty() => String::new(),
            names => format!(
                "\n(still starting, search again for their tools: {})",
                names.join(", ")
            ),
        };

        // A server that is meant but has no tools here is said with its
        // reason, or the model looks for another way to it.
        let servers = mcp.servers();
        let mut out = left_out_lines(&servers, Some(query));
        if lines.is_empty() {
            if out.is_empty() {
                out = left_out_lines(&servers, None);
            }
            if !out.is_empty() {
                out = format!("\nNot available (tell the user when the task needs one):\n{out}");
            }
            return Ok(ToolOutcome::ok(reduce_output(
                format!(
                    "no tools matched {query:?} — the registry has {} tools{starting}{out}",
                    engine.tools.specs().len()
                ),
                REDUCE_CAP,
            )));
        }
        if !out.is_empty() {
            out = format!("\nNot available:\n{out}");
        }
        lines.sort_by_key(|a| std::cmp::Reverse(a.0));
        let more = match lines.len().saturating_sub(limit) {
            0 => String::new(),
            n => format!("\n({n} more match: search with other words or a higher limit)"),
        };
        let mut rendered = String::new();
        for (_, line) in lines.into_iter().take(limit) {
            if !rendered.is_empty() {
                rendered.push('\n');
            }
            rendered.push_str(&line);
        }
        let tail = format!("{more}{starting}{out}");
        let room = REDUCE_CAP.saturating_sub(tail.len()).max(REDUCE_CAP / 2);
        Ok(ToolOutcome::ok(reduce_output(rendered, room) + &tail))
    }
}

/// A line on each tool that has one of `tokens`, with how many it has.
fn matches(tools: &ToolRegistry, tokens: &[String]) -> Vec<(u32, String)> {
    let mut lines = Vec::new();
    for tool in tools.specs() {
        let hay = format!("{} {}", tool.name, tool.description).to_lowercase();
        let score = tokens.iter().filter(|t| hay.contains(t.as_str())).count() as u32;
        if score == 0 {
            continue;
        }
        lines.push((
            score,
            format!(
                "- {}{}: {} [params: {}]",
                tool.name,
                if tools.is_on_demand(&tool.name) {
                    " (on-demand)"
                } else {
                    ""
                },
                first_line(&tool.description),
                parameters(&tool.parameters),
            ),
        ));
    }
    lines
}

/// A schema's parameters in few words, enough for a right call:
/// `repo: string, labels?: string[], state?: open|closed`.
fn parameters(schema: &Value) -> String {
    let text = fields(schema, 2);
    if text.is_empty() {
        return "none".into();
    }
    match text.char_indices().nth(PARAMS_CAP) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text,
    }
}

fn fields(schema: &Value, depth: u8) -> String {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let required = schema.get("required").and_then(Value::as_array);
    let needs = |name: &str| required.is_some_and(|r| r.iter().any(|n| n == name));
    // The ones a call must have come first, so that a cut leaves them.
    let mut names: Vec<&String> = props.keys().collect();
    names.sort_by_key(|name| !needs(name));
    let one = |name: &String| {
        let mark = if needs(name) { "" } else { "?" };
        format!("{name}{mark}: {}", kind(&props[name], depth))
    };
    names.into_iter().map(one).collect::<Vec<_>>().join(", ")
}

fn kind(schema: &Value, depth: u8) -> String {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let values: Vec<String> = values
            .iter()
            .take(12)
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect();
        return values.join("|");
    }
    for either in ["anyOf", "oneOf"] {
        if let Some(kinds) = schema.get(either).and_then(Value::as_array) {
            let kinds: Vec<String> = kinds.iter().map(|k| kind(k, depth)).collect();
            return kinds.join("|");
        }
    }
    match schema.get("type") {
        Some(Value::String(t)) if t == "array" => {
            let items = schema.get("items").map(|items| kind(items, depth));
            format!("{}[]", items.unwrap_or_else(|| "any".into()))
        }
        Some(Value::String(t)) if t == "object" && depth > 0 => match fields(schema, depth - 1) {
            fields if fields.is_empty() => "object".into(),
            fields => format!("{{{fields}}}"),
        },
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(kinds)) => {
            let kinds: Vec<&str> = kinds.iter().filter_map(Value::as_str).collect();
            kinds.join("|")
        }
        _ => "any".into(),
    }
}

fn first_line(description: &str) -> String {
    let line = description.lines().next().unwrap_or("").trim();
    match line.char_indices().nth(DESCRIPTION_CAP) {
        Some((cut, _)) => format!("{}...", &line[..cut]),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use teumi_core::testing::{MockProvider, StaticSelector};
    use teumi_core::{Engine, EngineConfig, SessionStore};

    fn engine_with_tools() -> Engine {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ToolSearchTool));
        registry.register(Arc::new(FakeMcp {
            name: "mcp__github__create_issue",
            description: "Open a GitHub issue in a repository.",
        }));
        registry.register(Arc::new(FakeMcp {
            name: "mcp__slack__post",
            description: "Post a message to a Slack channel.",
        }));
        registry.register(Arc::new(FakeMcp {
            name: "read",
            description: "Read a file from disk.",
        }));
        registry.mark_on_demand("mcp__github__create_issue");
        registry.mark_on_demand("mcp__slack__post");

        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::new(MockProvider::new()));
        let store: Arc<dyn SessionStore> = Arc::new(teumi_core::testing::InMemoryStore::default());
        Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store,
            config: EngineConfig::default(),
        }
    }

    struct FakeMcp {
        name: &'static str,
        description: &'static str,
    }

    #[async_trait]
    impl Tool for FakeMcp {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: self.description.into(),
                parameters: json!({"type": "object", "properties": {"repo": {"type": "string"}}}),
            }
        }
        async fn execute(&self, _args: Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("unused"))
        }
    }

    async fn run(args: Value, engine: &Engine) -> ToolOutcome {
        let ctx = ToolCtx {
            engine: Some(Arc::new(engine.clone())),
            sandbox: teumi_core::SandboxPolicy::Off,
            working_dir: std::env::temp_dir(),
            session_id: None,
        };
        ToolSearchTool.execute(args, &ctx).await.expect("execute")
    }

    #[tokio::test]
    async fn finds_on_demand_tools_the_prompt_stubs() {
        let engine = engine_with_tools();
        // On-demand tools ride the prompt as STUBS (declared, minimal
        // schema) — not full schemas…
        let prompt_specs = engine.tools.specs_prompt();
        let stub = prompt_specs
            .iter()
            .find(|s| s.name == "mcp__github__create_issue")
            .expect("on-demand tools stay declared as stubs");
        assert!(stub.description.contains("on-demand tool"), "{stub:?}");
        assert_eq!(stub.parameters, serde_json::json!({"type": "object"}));
        // …but they stay callable…
        assert!(engine.tools.get("mcp__github__create_issue").is_some());
        // …and searchable.
        let out = run(json!({"query": "github issue"}), &engine).await;
        assert!(!out.is_error, "{out:?}");
        assert!(
            out.content
                .contains("mcp__github__create_issue (on-demand)"),
            "{out:?}"
        );
        assert!(out.content.contains("[params: repo?: string]"), "{out:?}");
        assert!(!out.content.contains("slack"), "{out:?}");
    }

    #[tokio::test]
    async fn a_search_waits_for_the_server_that_may_have_the_tool() {
        use teumi_core::{mcp_set::McpSet, McpServerStatus, McpState};
        let row = |state| McpServerStatus {
            name: "notion".into(),
            remote: false,
            from_project: false,
            signed_in: false,
            note: String::new(),
            state,
        };
        let set = Arc::new(McpSet::looking());
        let mut engine = engine_with_tools();
        let mut registry = (*engine.tools).clone();
        registry.set_mcp(Arc::clone(&set));
        engine.tools = Arc::new(registry);
        set.list(vec![row(McpState::Starting)]);
        // Something fits already: no wait, and a word on what may come.
        let out = run(json!({"query": "github issue"}), &engine).await;
        assert!(out.content.contains("create_issue"), "{out:?}");
        assert!(
            out.content.contains("search again for their tools: notion"),
            "{out:?}"
        );
        // The server's own name: its tools are what is asked for.
        let later = {
            let set = Arc::clone(&set);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let name = "mcp__notion__find";
                let tool = FakeMcp {
                    name,
                    description: "Finds pages.",
                };
                let ready = McpState::Ready {
                    tools: vec!["find".into()],
                    tokens: 1,
                };
                set.settle(row(ready), vec![(name.into(), Arc::new(tool))]);
            })
        };
        let out = run(json!({"query": "notion"}), &engine).await;
        later.await.unwrap();
        assert!(out.content.contains("mcp__notion__find"), "{out:?}");
        assert!(!out.content.contains("still starting"), "{out:?}");
    }

    #[tokio::test]
    async fn a_server_without_tools_is_named_with_the_reason() {
        use teumi_core::{mcp_set::McpSet, McpServerStatus, McpState};
        let row = |name: &str, state| McpServerStatus {
            name: name.into(),
            remote: true,
            from_project: false,
            signed_in: false,
            note: String::new(),
            state,
        };
        let set = Arc::new(McpSet::looking());
        let mut engine = engine_with_tools();
        let mut registry = (*engine.tools).clone();
        registry.set_mcp(Arc::clone(&set));
        engine.tools = Arc::new(registry);
        let from = "oh my pi".to_string();
        set.list(vec![
            row("atlassian", McpState::SignIn),
            row("linear", McpState::Known { from }),
        ]);
        let out = run(json!({"query": "atlassian jira"}), &engine).await;
        assert!(out.content.contains("/mcp login atlassian"), "{out:?}");
        assert!(!out.content.contains("linear"), "{out:?}");
        let out = run(json!({"query": "linear issue"}), &engine).await;
        // Another server's tool fits a word of it; the one meant is named too.
        assert!(out.content.contains("create_issue"), "{out:?}");
        assert!(out.content.contains("set up in oh my pi"), "{out:?}");
        // Nothing fits: what the user wants here and is missing, not what
        // they never brought over.
        let out = run(json!({"query": "zzz"}), &engine).await;
        assert!(out.content.contains("/mcp login atlassian"), "{out:?}");
        assert!(!out.content.contains("linear"), "{out:?}");
    }

    #[test]
    fn parameters_say_what_a_call_needs() {
        let schema = json!({
            "type": "object",
            "required": ["title", "where"],
            "properties": {
                "labels": {"type": "array", "items": {"type": "string"}},
                "state": {"enum": ["open", "closed"]},
                "title": {"type": "string"},
                "where": {
                    "type": "object",
                    "required": ["project"],
                    "properties": {"project": {"type": ["string", "null"]}}
                }
            }
        });
        assert_eq!(
            parameters(&schema),
            "title: string, where: {project: string|null}, labels?: string[], state?: open|closed"
        );
        assert_eq!(parameters(&json!({"type": "object"})), "none");
    }

    #[tokio::test]
    async fn core_tools_are_searchable_too() {
        let engine = engine_with_tools();
        let out = run(json!({"query": "read file"}), &engine).await;
        assert!(out.content.contains("- read:"), "{out:?}");
    }

    #[tokio::test]
    async fn no_match_is_clean() {
        let engine = engine_with_tools();
        let out = run(json!({"query": "zzz"}), &engine).await;
        assert!(
            !out.is_error && out.content.contains("no tools matched"),
            "{out:?}"
        );
    }
}
