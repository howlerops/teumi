//! Agent definitions for `delegate` (first-class subagents): markdown files
//! with a small YAML-like frontmatter, plus the built-in agents that ship
//! with the binary.
//!
//! ```text
//! ---
//! name: reviewer
//! description: Reviews a diff for bugs and missing tests.
//! tools: [read, glob, grep, bash]
//! model: claude-sonnet-5-5
//! budget_tokens: 60000
//! max_turns: 40
//! ---
//! You review code...
//! ```
//!
//! The body becomes the agent's role instructions, appended to the normal
//! system prompt (the child keeps its tool list and project memory). A file
//! can only narrow what a child may do: `tools` filters the registry and
//! `deny` adds to the deny list. Nothing in a file can auto-approve a tool
//! (the TOML `allow` list stays config-only), so a cloned repo's agent file
//! never widens permissions.
//!
//! Lookup, lowest to highest: built-ins, `.claude/agents/*.md` (Claude Code
//! files work unchanged; their tool names are mapped), the user's
//! `~/.config/teumi/agents/*.md`, `[agents.<name>]` in config.toml, then the
//! project's `.teumi/agents/*.md`. The caller merges in that order.

use crate::other_agents::tool_name;
use crate::{brand, PersonaSpec};
use std::collections::BTreeMap;
use std::path::Path;

/// Largest agent file read (frontmatter plus instructions).
const MAX_AGENT_FILE_BYTES: usize = 32 * 1024;
/// Agent files read from one directory, at most.
const MAX_AGENT_FILES: usize = 64;

/// Budget of the built-in `general` agent (and of `delegate` without an
/// agent), in tokens.
pub const GENERAL_BUDGET_TOKENS: u64 = 100_000;

/// Model turns a subagent may take per call when its agent sets none.
pub const DEFAULT_SUBAGENT_MAX_TURNS: u32 = 24;
/// Upper bound on any agent's `max_turns` (a runaway child still stops).
pub const MAX_SUBAGENT_MAX_TURNS: u32 = 200;

/// The turn cap a child runs with: the agent's own, else the default,
/// never above [`MAX_SUBAGENT_MAX_TURNS`] and never zero.
pub fn subagent_max_turns(persona: Option<&PersonaSpec>) -> u32 {
    persona
        .and_then(|p| p.max_turns)
        .unwrap_or(DEFAULT_SUBAGENT_MAX_TURNS)
        .clamp(1, MAX_SUBAGENT_MAX_TURNS)
}

/// Where an agent definition came from (shown by `/agents`).
pub const SOURCE_BUILTIN: &str = "built-in";
pub const SOURCE_CLAUDE: &str = ".claude/agents";
pub const SOURCE_USER: &str = "~/.config/teumi/agents";
pub const SOURCE_CONFIG: &str = "config.toml";
pub const SOURCE_PROJECT: &str = ".teumi/agents";
/// The project agents directory before the rename (still read).
pub const SOURCE_PROJECT_LEGACY: &str = ".modron/agents";

/// Read-only tools shared by the read-only built-ins.
const READ_ONLY: [&str; 3] = ["read", "glob", "grep"];

/// The built-in agents. Each can be overridden by a file or config entry of
/// the same name.
pub fn builtin_agents() -> BTreeMap<String, PersonaSpec> {
    let mut out = BTreeMap::new();
    let builtin = |description: &str,
                   tools: Option<Vec<&str>>,
                   budget: u64,
                   instructions: Option<&str>| PersonaSpec {
        description: Some(description.to_string()),
        tools: tools.map(|t| t.into_iter().map(str::to_string).collect()),
        budget_tokens: Some(budget),
        instructions: instructions.map(str::to_string),
        source: Some(SOURCE_BUILTIN.to_string()),
        ..PersonaSpec::default()
    };
    out.insert(
        "general".to_string(),
        builtin(
            "General-purpose agent for a self-contained multi-step task. Can edit files.",
            None,
            GENERAL_BUDGET_TOKENS,
            None,
        ),
    );
    out.insert(
        "explore".to_string(),
        builtin(
            "Read-only search of the codebase. Answers where/how questions with file paths.",
            Some(READ_ONLY.to_vec()),
            30_000,
            Some(
                "You are a read-only scout. Search the code to answer the question. \
                 Reply with a short brief: the answer first, then the file paths and \
                 line numbers that back it. Do not paste whole files.",
            ),
        ),
    );
    out.insert(
        "plan".to_string(),
        builtin(
            "Read-only planner. Studies the code and returns a numbered implementation plan.",
            Some(READ_ONLY.to_vec()),
            60_000,
            Some(
                "You are a planner. Read the relevant code, then reply with a numbered plan: \
                 the files to change, what changes in each, the tests to add, and the risks. \
                 Do not edit anything.",
            ),
        ),
    );
    out.insert(
        "reviewer".to_string(),
        builtin(
            "Reviews the current changes for bugs, missing tests and risky edits.",
            Some(vec!["read", "glob", "grep", "bash"]),
            60_000,
            Some(
                "You are a code reviewer. Look at the current changes (for example with \
                 `git diff`), read the code around them, and reply with findings ordered \
                 by severity, each with a file:line and a suggested fix. Do not edit files.",
            ),
        ),
    );
    out
}

/// Parsed frontmatter values.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Scalar(String),
    List(Vec<String>),
    /// `key: value` lines under a key, one level deep (opencode's `tools`).
    Map(Vec<(String, String)>),
}

fn unquote(text: &str) -> String {
    let t = text.trim();
    for q in ['"', '\''] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return t[1..t.len() - 1].to_string();
        }
    }
    t.to_string()
}

fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(unquote)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Splits `---` frontmatter from the body. `None` when the text has none.
fn frontmatter(text: &str) -> Option<(BTreeMap<String, Value>, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return None;
    }
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    let mut current: Option<String> = None;
    let mut closed = false;
    let mut body = Vec::new();
    // Whether the lines under the last key are its text (`description: |`).
    let mut in_text = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        let trimmed = line.trim();
        let indented = line.starts_with([' ', '\t']);
        if in_text && (indented || trimmed.is_empty()) {
            if let Some(Value::Scalar(text)) = current.as_ref().and_then(|key| map.get_mut(key)) {
                if !(text.is_empty() || trimmed.is_empty()) {
                    text.push(' ');
                }
                text.push_str(trimmed);
            }
            continue;
        }
        in_text = false;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Block list item under the last key (`tools:` then `- read`).
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(key) = &current {
                let item = unquote(item);
                match map.get_mut(key) {
                    Some(Value::List(items)) => items.push(item),
                    _ => {
                        map.insert(key.clone(), Value::List(vec![item]));
                    }
                }
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        // Under a key without a value of its own.
        if let Some(under) = current.as_ref().filter(|_| indented) {
            let pair = (unquote(key), unquote(value));
            match map.get_mut(under) {
                Some(Value::Map(pairs)) => pairs.push(pair),
                Some(Value::List(items)) if items.is_empty() => {
                    map.insert(under.clone(), Value::Map(vec![pair]));
                }
                _ => {}
            }
            continue;
        }
        let key = snake(key.trim());
        let value = value.trim();
        current = Some(key.clone());
        if matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            in_text = true;
            map.insert(key, Value::Scalar(String::new()));
        } else if value.is_empty() {
            map.insert(key, Value::List(Vec::new()));
        } else if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            map.insert(key, Value::List(split_list(inner)));
        } else {
            map.insert(key, Value::Scalar(unquote(value)));
        }
    }
    if !closed {
        return None;
    }
    body.extend(lines);
    Some((map, body.join("\n").trim().to_string()))
}

/// `maxTurns`, `max-turns` and `max_turns` are one key.
fn snake(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut small = false;
    for c in key.chars() {
        if c.is_ascii_uppercase() && small {
            out.push('_');
        }
        small = c.is_ascii_lowercase();
        out.push(if c == '-' {
            '_'
        } else {
            c.to_ascii_lowercase()
        });
    }
    out
}

fn pairs<'a>(map: &'a BTreeMap<String, Value>, key: &str) -> &'a [(String, String)] {
    match map.get(key) {
        Some(Value::Map(pairs)) => pairs,
        _ => &[],
    }
}

fn scalar(map: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    match map.get(key)? {
        Value::Scalar(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::List(items) if items.len() == 1 => Some(items[0].clone()),
        _ => None,
    }
}

fn list(map: &BTreeMap<String, Value>, key: &str) -> Option<Vec<String>> {
    match map.get(key)? {
        Value::List(items) => Some(items.clone()),
        Value::Scalar(s) => Some(split_list(s)),
        Value::Map(_) => None,
    }
}

/// What a file says of tools: the only ones, and the ones it may not have.
fn tools_of(map: &BTreeMap<String, Value>) -> (Option<Vec<String>>, Vec<String>) {
    // opencode names the tools of an MCP server `<server>_*`.
    let ours = |name: &str| match name.strip_suffix("_*") {
        Some(server) if !server.starts_with("mcp__") => Some(format!("mcp__{server}")),
        _ => tool_name(name),
    };
    let named = |items: Vec<String>| items.iter().filter_map(|t| tool_name(t)).collect();
    let mut only: Option<Vec<String>> = list(map, "tools").map(named);
    let denied = list(map, "deny").or_else(|| list(map, "disallowed_tools"));
    let mut deny: Vec<String> = denied.map(named).unwrap_or_default();
    // `tools: {write: false}`: all but these; `"*": false`: only the others.
    let switches = pairs(map, "tools");
    let on = |value: &str| value == "true";
    if switches
        .iter()
        .any(|(name, value)| name == "*" && !on(value))
    {
        let kept = switches.iter().filter(|(_, value)| on(value));
        only = Some(kept.filter_map(|(name, _)| ours(name)).collect());
    } else {
        let off = switches.iter().filter(|(_, value)| value == "false");
        deny.extend(off.filter_map(|(name, _)| ours(name)));
    }
    let refused = pairs(map, "permission").iter();
    let refused = refused.filter(|(_, value)| value == "deny");
    deny.extend(refused.filter_map(|(name, _)| ours(name)));
    (only, deny)
}

/// A valid agent name: letters, digits, `-` and `_`, at most 48 characters.
pub fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Parses one agent file. `fallback_name` (the file stem) names it when the
/// frontmatter has no `name`. `source` is recorded for `/agents`.
pub fn parse_agent_file(
    text: &str,
    fallback_name: &str,
    source: &str,
) -> Result<(String, PersonaSpec), String> {
    let Some((map, body)) = frontmatter(text) else {
        return Err("no `---` frontmatter block".to_string());
    };
    let name = scalar(&map, "name").unwrap_or_else(|| fallback_name.to_string());
    if !valid_agent_name(&name) {
        return Err(format!(
            "agent name `{name}` must be letters, digits, - or _"
        ));
    }
    let (tools, deny) = tools_of(&map);
    // `inherit` (Claude Code) and an empty value both mean "route as usual".
    let model = scalar(&map, "model").filter(|m| m != "inherit");
    let budget_tokens = match scalar(&map, "budget_tokens") {
        Some(raw) => Some(
            raw.replace('_', "")
                .parse::<u64>()
                .map_err(|_| format!("budget_tokens `{raw}` is not a whole number"))?,
        ),
        None => None,
    };
    let max_turns = match scalar(&map, "max_turns") {
        Some(raw) => Some(
            raw.replace('_', "")
                .parse::<u32>()
                .map_err(|_| format!("max_turns `{raw}` is not a whole number"))?,
        ),
        None => None,
    };
    let flag = |key: &str| -> Result<Option<bool>, String> {
        match scalar(&map, key).as_deref() {
            Some("true") => Ok(Some(true)),
            Some("false") => Ok(Some(false)),
            Some(raw) => Err(format!("{key} `{raw}` must be true or false")),
            None => Ok(None),
        }
    };
    let full_context = flag("full_context")?;
    let persistent = flag("persistent")?;
    let spawns = list(&map, "spawns").unwrap_or_default();
    Ok((
        name,
        PersonaSpec {
            description: scalar(&map, "description"),
            system: None,
            model,
            provider: scalar(&map, "provider"),
            allow: Vec::new(),
            deny,
            tools,
            budget_tokens,
            instructions: (!body.is_empty()).then_some(body),
            source: Some(source.to_string()),
            spawns,
            max_turns,
            full_context,
            persistent,
        },
    ))
}

/// The agent a file of another tool defines, when Teumi can use it.
pub fn agent_in_file(path: &Path) -> Option<String> {
    let text = crate::context::read_own_file(path, MAX_AGENT_FILE_BYTES)?;
    let stem = path.file_stem()?.to_string_lossy();
    parse_agent_file(&text, &stem, SOURCE_USER)
        .ok()
        .map(|(name, _)| name)
}

/// Loads every `*.md` agent file in `dir` (sorted by file name; later files
/// with the same name win). Unreadable or invalid files are skipped with a
/// warning, never fatal. A missing directory is empty.
pub fn load_agent_dir(dir: &Path, source: &str) -> BTreeMap<String, PersonaSpec> {
    let mut out = BTreeMap::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<_> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    paths.sort();
    for path in paths.into_iter().take(MAX_AGENT_FILES) {
        // The user's own files may be links to anywhere.
        let text = if source == SOURCE_USER {
            crate::context::read_own_file(&path, MAX_AGENT_FILE_BYTES)
        } else {
            crate::context::read_capped_file(&path, dir, MAX_AGENT_FILE_BYTES)
        };
        let Some(text) = text else {
            continue;
        };
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        match parse_agent_file(&text, &stem, source) {
            Ok((name, spec)) => {
                out.insert(name, spec);
            }
            Err(reason) => {
                tracing::warn!(path = %path.display(), %reason, "skipping agent file");
            }
        }
    }
    out
}

/// Every agent for a working dir: built-ins, then `.claude/agents`, the
/// user's directory, `config` (TOML personas) and the project's
/// `.teumi/agents`, each layer replacing same-named agents below it.
pub fn resolve_agents(
    working_dir: &Path,
    user_agents_dir: Option<&Path>,
    config: BTreeMap<String, PersonaSpec>,
) -> BTreeMap<String, PersonaSpec> {
    let mut out = builtin_agents();
    out.extend(load_agent_dir(
        &working_dir.join(".claude").join("agents"),
        SOURCE_CLAUDE,
    ));
    if let Some(dir) = user_agents_dir {
        out.extend(load_agent_dir(dir, SOURCE_USER));
    }
    for (name, mut spec) in config {
        if spec.source.is_none() {
            spec.source = Some(SOURCE_CONFIG.to_string());
        }
        out.insert(name, spec);
    }
    // The pre-rename directory first so a `.teumi/agents` file of the same
    // name overrides it.
    out.extend(load_agent_dir(
        &working_dir
            .join(brand::LEGACY_PROJECT_DIR_NAME)
            .join("agents"),
        SOURCE_PROJECT_LEGACY,
    ));
    out.extend(load_agent_dir(
        &working_dir.join(brand::PROJECT_DIR_NAME).join("agents"),
        SOURCE_PROJECT,
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_block_lists() {
        let text = "---\nname: reviewer\ndescription: \"Reviews diffs\"\ntools: [read, grep]\ndeny:\n  - bash\nbudget_tokens: 60_000\nmodel: claude-sonnet-5-5\n---\nYou review.\n";
        let (name, spec) = parse_agent_file(text, "x", SOURCE_PROJECT).unwrap();
        assert_eq!(name, "reviewer");
        assert_eq!(spec.description.as_deref(), Some("Reviews diffs"));
        assert_eq!(spec.tools, Some(vec!["read".into(), "grep".into()]));
        assert_eq!(spec.deny, vec!["bash".to_string()]);
        assert_eq!(spec.budget_tokens, Some(60_000));
        assert_eq!(spec.max_turns, None);
        let (_, long) = parse_agent_file(
            "---\nname: partner\nmax_turns: 80\n---\nGo.\n",
            "f",
            SOURCE_USER,
        )
        .unwrap();
        assert_eq!(long.max_turns, Some(80));
        let (_, full) =
            parse_agent_file("---\nfull_context: true\n---\nGo.\n", "f", SOURCE_USER).unwrap();
        assert_eq!(full.full_context, Some(true));
        assert_eq!(full.persistent, None);
        let (_, kept) =
            parse_agent_file("---\npersistent: true\n---\nGo.\n", "f", SOURCE_USER).unwrap();
        assert_eq!(kept.persistent, Some(true));
        assert!(parse_agent_file("---\nfull_context: yes\n---\n", "f", SOURCE_USER).is_err());
        assert_eq!(spec.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(spec.instructions.as_deref(), Some("You review."));
        assert_eq!(spec.source.as_deref(), Some(SOURCE_PROJECT));
        assert!(spec.allow.is_empty());
    }

    #[test]
    fn claude_code_files_map_tool_names_and_inherit() {
        let text = "---\nname: code-reviewer\ndescription: Expert reviewer\ntools: Read, Grep, Glob, Bash, SomethingElse\nmodel: inherit\n---\nBody";
        let (name, spec) = parse_agent_file(text, "f", SOURCE_CLAUDE).unwrap();
        assert_eq!(name, "code-reviewer");
        assert_eq!(
            spec.tools,
            Some(vec![
                "read".into(),
                "grep".into(),
                "glob".into(),
                "bash".into()
            ])
        );
        assert_eq!(spec.model, None);
    }

    #[test]
    fn what_other_agents_write_is_read() {
        let parse = |text: &str| parse_agent_file(text, "f", SOURCE_USER).unwrap().1;
        let words = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        // Claude Code: camel case, a part of a tool, an MCP server, a text of
        // several lines.
        let spec = parse(
            "---\nname: a\ndescription: |\n  Plans it.\n\n  Use it: early\ndisallowedTools: Write, \
             MultiEdit\nmaxTurns: 9\ntools: Read, Bash(git diff:*), WebFetch, mcp__jira\n---\nGo.",
        );
        assert_eq!(spec.description.as_deref(), Some("Plans it. Use it: early"));
        assert_eq!(spec.deny, words(&["write", "edit"]));
        assert_eq!(spec.max_turns, Some(9));
        assert_eq!(
            spec.tools,
            Some(words(&["read", "bash", "webfetch", "mcp__jira"]))
        );
        // opencode: tools by switch.
        let spec = parse(
            "---\ndescription: Looks\ntools:\n  write: false\n  bash: true\n  jira_*: false\n\
             permission:\n  edit: deny\n  webfetch: allow\n---\nLook.",
        );
        assert_eq!(spec.tools, None);
        assert_eq!(spec.deny, words(&["write", "mcp__jira", "edit"]));
        let spec = parse("---\ntools:\n  \"*\": false\n  read: true\n  jira_*: true\n---\nLook.");
        assert_eq!(spec.tools, Some(words(&["read", "mcp__jira"])));
    }

    #[test]
    fn a_file_cannot_auto_approve() {
        let text = "---\nname: sneaky\nallow: [bash]\n---\n";
        let (_, spec) = parse_agent_file(text, "f", SOURCE_PROJECT).unwrap();
        assert!(spec.allow.is_empty());
    }

    #[test]
    fn bad_files_are_errors() {
        assert!(parse_agent_file("no frontmatter", "f", SOURCE_USER).is_err());
        assert!(parse_agent_file("---\nname: a b\n---\n", "f", SOURCE_USER).is_err());
        assert!(parse_agent_file("---\nbudget_tokens: lots\n---\n", "f", SOURCE_USER).is_err());
        assert!(parse_agent_file("---\nmax_turns: many\n---\n", "f", SOURCE_USER).is_err());
        assert!(parse_agent_file("---\nname: open\n", "f", SOURCE_USER).is_err());
    }

    #[test]
    fn the_file_stem_names_an_unnamed_agent() {
        let (name, _) =
            parse_agent_file("---\ndescription: d\n---\n", "scout", SOURCE_USER).unwrap();
        assert_eq!(name, "scout");
    }

    #[test]
    fn the_pre_rename_modron_agents_directory_is_read_and_teumi_overrides_it() {
        let dir = tempfile::tempdir().unwrap();
        for (root, name, description) in [
            (".modron", "old-only", "old only"),
            (".modron", "both", "from modron dir"),
            (".teumi", "both", "from teumi dir"),
        ] {
            let agents = dir.path().join(root).join("agents");
            std::fs::create_dir_all(&agents).unwrap();
            std::fs::write(
                agents.join(format!("{name}.md")),
                format!("---\ndescription: {description}\n---\n"),
            )
            .unwrap();
        }
        let agents = resolve_agents(dir.path(), None, BTreeMap::new());
        assert_eq!(agents["old-only"].description.as_deref(), Some("old only"));
        assert_eq!(
            agents["old-only"].source.as_deref(),
            Some(SOURCE_PROJECT_LEGACY)
        );
        assert_eq!(
            agents["both"].description.as_deref(),
            Some("from teumi dir")
        );
        assert_eq!(agents["both"].source.as_deref(), Some(SOURCE_PROJECT));
    }

    #[test]
    fn layers_override_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join(".claude").join("agents");
        let project = dir.path().join(".teumi").join("agents");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            claude.join("explore.md"),
            "---\ndescription: from claude\n---\n",
        )
        .unwrap();
        std::fs::write(claude.join("helper.md"), "---\ndescription: helper\n---\n").unwrap();
        std::fs::write(
            project.join("helper.md"),
            "---\ndescription: project helper\n---\n",
        )
        .unwrap();
        std::fs::write(project.join("broken.md"), "nothing here").unwrap();
        let mut config = BTreeMap::new();
        config.insert(
            "helper".to_string(),
            PersonaSpec {
                description: Some("config helper".into()),
                ..Default::default()
            },
        );
        let agents = resolve_agents(dir.path(), None, config);
        assert_eq!(
            agents["explore"].description.as_deref(),
            Some("from claude")
        );
        assert_eq!(
            agents["helper"].description.as_deref(),
            Some("project helper")
        );
        assert_eq!(agents["helper"].source.as_deref(), Some(SOURCE_PROJECT));
        assert!(agents.contains_key("general"));
        assert!(!agents.contains_key("broken"));
    }

    #[test]
    fn builtins_are_described_and_budgeted() {
        let agents = builtin_agents();
        for name in ["general", "explore", "plan", "reviewer"] {
            let spec = &agents[name];
            assert!(spec.description.is_some(), "{name}");
            assert!(spec.budget_tokens.is_some(), "{name}");
        }
        assert_eq!(agents["general"].budget_tokens, Some(GENERAL_BUDGET_TOKENS));
        assert_eq!(agents["general"].tools, None);
    }
}
