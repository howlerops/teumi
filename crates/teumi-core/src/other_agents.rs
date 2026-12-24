//! What Teumi knows of other coding agents (Claude Code, Codex, opencode,
//! pi, ...), so that what `/sync` brings over from them works here alone:
//!
//! - their names for tools, as Teumi's ([`tool_name`], [`McpNames`]);
//! - a note under a skill, a command or an agent's role that names tools or
//!   programs which are called something else here ([`note`]);
//! - whether a shell command starts one of them ([`starts`]), and whether the
//!   user asked for that by name ([`asked_for`]).

use crate::{McpServerStatus, McpState, Role, SessionEvent, ToolRegistry};
use std::collections::BTreeSet;

/// Another coding agent with a program that takes a task.
#[derive(Debug, PartialEq, Eq)]
pub struct OtherAgent {
    /// The word that starts it in a shell.
    pub program: &'static str,
    pub name: &'static str,
    /// What a user calls it, in lower case.
    words: &'static [&'static str],
    /// Its packages, for `npx` and the like.
    packages: &'static [&'static str],
    /// Another well-known program has the name: it counts only with one of
    /// these arguments.
    only_with: &'static [&'static str],
}

const AGENTS: [OtherAgent; 8] = [
    OtherAgent {
        program: "claude",
        name: "Claude Code",
        words: &["claude"],
        packages: &["@anthropic-ai/claude-code"],
        only_with: &[],
    },
    OtherAgent {
        program: "codex",
        name: "Codex",
        words: &["codex"],
        packages: &["@openai/codex"],
        only_with: &[],
    },
    OtherAgent {
        program: "opencode",
        name: "opencode",
        words: &["opencode"],
        packages: &["opencode-ai"],
        only_with: &[],
    },
    OtherAgent {
        program: "omp",
        name: "oh my pi",
        words: &["omp", "oh-my-pi", "oh my pi"],
        packages: &["@oh-my-pi/pi-coding-agent"],
        only_with: &[],
    },
    OtherAgent {
        program: "pi",
        name: "pi",
        words: &["pi"],
        packages: &["@mariozechner/pi-coding-agent"],
        only_with: &[],
    },
    OtherAgent {
        program: "gemini",
        name: "Gemini CLI",
        words: &["gemini"],
        packages: &["@google/gemini-cli"],
        only_with: &[],
    },
    OtherAgent {
        program: "cursor-agent",
        name: "Cursor",
        words: &["cursor", "cursor-agent"],
        packages: &[],
        only_with: &[],
    },
    OtherAgent {
        program: "copilot",
        name: "Copilot CLI",
        words: &["copilot"],
        packages: &["@github/copilot"],
        only_with: &["-p", "--prompt", "-i", "--interactive"],
    },
];

// ---------------------------------------------------------------------------
// Tool names
// ---------------------------------------------------------------------------

/// Their name, and Teumi's (or [`ASK`]). The ones up to [`PLAIN`] are ordinary
/// words too.
const TOOLS: [(&str, &str); 71] = [
    ("Read", "read"),
    ("Write", "write"),
    ("Edit", "edit"),
    ("Glob", "glob"),
    ("Grep", "grep"),
    ("Bash", "bash"),
    ("LS", "glob"),
    ("Task", "delegate"),
    ("Agent", "delegate"),
    ("Skill", "skill"),
    ("LSP", "diagnostics"),
    ("shell", "bash"),
    ("python", "bash"),
    ("find", "glob"),
    ("list", "glob"),
    ("ls", "glob"),
    ("task", "delegate"),
    ("agent", "delegate"),
    ("fetch", "webfetch"),
    ("patch", "edit"),
    ("create", "write"),
    ("view", "read"),
    ("todo", "plan"),
    ("lsp", "diagnostics"),
    ("search", "grep"),
    ("ask", ASK),
    ("question", ASK),
    // From here on nobody means anything but the tool.
    ("NotebookRead", "read"),
    ("MultiEdit", "edit"),
    ("NotebookEdit", "edit"),
    ("BashOutput", "bash"),
    ("KillShell", "bash"),
    ("KillBash", "bash"),
    ("WebFetch", "webfetch"),
    ("WebSearch", "web_search"),
    ("TodoWrite", "plan"),
    ("TodoRead", "plan"),
    ("TaskCreate", "plan"),
    ("TaskUpdate", "plan"),
    ("TaskList", "plan"),
    ("SlashCommand", "skill"),
    ("ToolSearch", "tool_search"),
    ("AskUserQuestion", ASK),
    ("ExitPlanMode", ASK),
    ("exec_command", "bash"),
    ("shell_command", "bash"),
    ("local_shell", "bash"),
    ("apply_patch", "edit"),
    ("update_plan", "plan"),
    ("spawn_agent", "delegate"),
    ("request_user_input", ASK),
    ("view_image", "read"),
    ("web_fetch", "webfetch"),
    ("websearch", "web_search"),
    ("google_web_search", "web_search"),
    ("todowrite", "plan"),
    ("todo_write", "plan"),
    ("write_todos", "plan"),
    ("ask_user", ASK),
    ("read_file", "read"),
    ("read_many_files", "read"),
    ("write_file", "write"),
    ("edit_file", "edit"),
    ("search_replace", "edit"),
    ("str_replace", "edit"),
    ("run_shell_command", "bash"),
    ("run_terminal_cmd", "bash"),
    ("search_file_content", "grep"),
    ("grep_search", "grep"),
    ("list_directory", "glob"),
    ("list_dir", "glob"),
];
/// How many of [`TOOLS`] are ordinary words. In a text the first
/// [`CAPITALS`] count as `` `Read` `` or "the Read tool", the others never:
/// there `find` is the program.
const PLAIN: usize = 27;
const CAPITALS: usize = 11;
/// There is no such tool here: the answer is the place for it.
const ASK: &str = "";

/// Teumi's name for a tool as another agent's file has it: `Read` is `read`.
/// An MCP tool and a name of Teumi's own stay as they are; `None` is a tool
/// that has no equal here.
pub fn tool_name(name: &str) -> Option<String> {
    // Claude Code writes `Bash(git diff:*)` for a part of a tool.
    let name = name.split('(').next().unwrap_or_default().trim();
    if name.starts_with("mcp__") {
        return Some(name.to_string());
    }
    if let Some((_, ours)) = TOOLS.iter().find(|(theirs, _)| *theirs == name) {
        return (*ours != ASK).then(|| ours.to_string());
    }
    let own = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    (!name.is_empty() && name.chars().all(own)).then(|| name.to_string())
}

/// Whether an agent's list of tools has `tool`: by its name, or by its MCP
/// server's (`mcp__tracker`, `mcp__tracker__*`, and the longer names Claude
/// Code has for the servers of its plugins).
pub fn lists_tool(list: &[String], tool: &str) -> bool {
    list.iter().any(|entry| {
        if entry == tool || entry == "*" {
            return true;
        }
        let Some(entry) = entry.strip_prefix("mcp__") else {
            return false;
        };
        let Some((server, own)) = tool.strip_prefix("mcp__").and_then(|t| t.split_once("__"))
        else {
            return false;
        };
        match entry.trim_end_matches('*').trim_end_matches("__") {
            whole if !whole.contains("__") => same_server(whole, server),
            _ => entry
                .split_once("__")
                .is_some_and(|(theirs, name)| name == own && same_server(theirs, server)),
        }
    })
}

/// Whether an agent's list of tools has any tool of MCP server `server`.
pub fn lists_server(list: &[String], server: &str) -> bool {
    list.iter().any(|entry| {
        let theirs = entry.strip_prefix("mcp__");
        let theirs = theirs.map(|rest| rest.split("__").next().unwrap_or(rest));
        entry == "*"
            || theirs.is_some_and(|theirs| same_server(theirs.trim_end_matches('*'), server))
    })
}

/// `plain-name` and `plain_name` are one; so is what follows `plugin_x_`.
fn same_server(theirs: &str, ours: &str) -> bool {
    let (theirs, ours) = (flat(theirs), flat(ours));
    theirs == ours || ends_in(&theirs, &ours)
}

fn ends_in(long: &str, short: &str) -> bool {
    long.strip_suffix(short)
        .is_some_and(|front| !short.is_empty() && front.ends_with('_'))
}

/// Lower case, with one `_` for every run of anything else.
fn flat(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            c if c.is_ascii_alphanumeric() => out.push(c.to_ascii_lowercase()),
            _ if out.ends_with('_') => {}
            _ => out.push('_'),
        }
    }
    out
}

/// The MCP tools of a registry, to find one by another agent's name for it.
pub struct McpNames {
    tools: Vec<String>,
    /// A second name of a server, and the one it runs under.
    same: Vec<(String, String)>,
}

impl McpNames {
    pub fn of(tools: &ToolRegistry) -> Self {
        let names = tools.specs().into_iter().map(|spec| spec.name);
        let same = tools.mcp().servers().into_iter();
        Self {
            tools: names.filter(|name| name.starts_with("mcp__")).collect(),
            same: same
                .filter_map(|server| match server.state {
                    McpState::Same { name } => Some((server.name, name)),
                    _ => None,
                })
                .collect(),
        }
    }

    /// The tool here that `theirs` means: `mcp__plugin_dev_tracker__add`,
    /// `mcp_tracker_add` and `tracker_add` are all `mcp__tracker__add`.
    pub fn find(&self, theirs: &str) -> Option<&str> {
        let one = |theirs: &str| {
            let want = flat(theirs);
            let want = want.strip_prefix("mcp_").unwrap_or(&want).to_string();
            let long = theirs.starts_with("mcp__");
            let hit = self.tools.iter().find(|name| *name == theirs);
            hit.or_else(|| {
                self.tools.iter().find(|name| {
                    let own = flat(name.trim_start_matches("mcp__"));
                    want == own || (long && ends_in(&want, &own))
                })
            })
        };
        let hit = one(theirs).or_else(|| {
            let (server, tool) = theirs.strip_prefix("mcp__")?.split_once("__")?;
            let (_, runs_as) = self
                .same
                .iter()
                .find(|(name, _)| same_server(server, name))?;
            one(&format!("mcp__{runs_as}__{tool}"))
        });
        hit.map(String::as_str)
    }
}

// ---------------------------------------------------------------------------
// MCP servers, for the model
// ---------------------------------------------------------------------------

/// Why a server's tools are not there, and what the user can do about it.
/// `None` for one that runs.
pub fn left_out(server: &McpServerStatus) -> Option<String> {
    let name = &server.name;
    Some(match &server.state {
        McpState::Ready { .. } => return None,
        McpState::Starting => {
            format!(
                "the MCP server `{name}` is still starting; go on without it, or try again later"
            )
        }
        McpState::SignIn => {
            format!(
                "the MCP server `{name}` wants the user to sign in: they type /mcp login {name}"
            )
        }
        McpState::Failed { reason } => format!("the MCP server `{name}` is not running: {reason}"),
        McpState::Same { name: runs_as } => {
            format!("the MCP server `{name}` runs under the name `{runs_as}`")
        }
        McpState::Known { from } => format!(
            "the MCP server `{name}` is set up in {from} and not in Teumi: the user brings it in \
             with /sync"
        ),
    })
}

/// [`left_out`], and for a second name of a server what is wrong with that.
pub fn left_out_of(server: &McpServerStatus, servers: &[McpServerStatus]) -> Option<String> {
    let why = left_out(server)?;
    let McpState::Same { name } = &server.state else {
        return Some(why);
    };
    let runs = servers.iter().find(|other| other.name == *name);
    Some(match runs.and_then(left_out) {
        Some(more) => format!("{why}, and {more}"),
        None => why,
    })
}

/// The servers whose tools are missing, one to a line, for a tool's answer:
/// the ones that `about`, a name or a query, is about, and with none the ones
/// that the user wants here.
pub fn left_out_lines(servers: &[McpServerStatus], about: Option<&str>) -> String {
    let about = about.map(flat);
    let meant = |server: &&McpServerStatus| match &about {
        None => !matches!(
            server.state,
            McpState::Known { .. } | McpState::Same { .. } | McpState::Starting
        ),
        Some(text) => {
            let name = flat(&server.name);
            text.split('_')
                .any(|word| word.len() > 2 && name.split('_').any(|part| part == word))
        }
    };
    let lines: Vec<String> = servers
        .iter()
        .filter(meant)
        .filter_map(|server| left_out_of(server, servers))
        .map(|line| format!("- {line}"))
        .collect();
    lines.join("\n")
}

/// The system prompt's words on the MCP servers: which there are, and which
/// are missing. `has` says whether this agent has a server's tools. Nothing a
/// server said goes in here, only its name.
pub fn servers_section(servers: &[McpServerStatus], has: impl Fn(&str) -> bool) -> String {
    let mut ready = Vec::new();
    let mut out = Vec::new();
    let waiting = servers.iter().filter(|s| s.state == McpState::SignIn);
    let waiting = waiting.count();
    for server in servers {
        let also = servers.iter().filter_map(|other| match &other.state {
            McpState::Same { name } if *name == server.name => Some(other.name.as_str()),
            _ => None,
        });
        let also: Vec<&str> = also.collect();
        let also = match also.is_empty() {
            true => String::new(),
            false => format!(", also called {}", also.join(", ")),
        };
        match &server.state {
            McpState::Ready { tools, .. } if has(&server.name) => {
                ready.push(format!("{} ({}{also})", server.name, tools.len()));
            }
            McpState::Ready { .. }
            | McpState::Starting
            | McpState::Same { .. }
            | McpState::Known { .. } => {}
            McpState::SignIn => out.push(format!(
                "{} (the user has to sign in: /mcp login {0}{also})",
                server.name
            )),
            McpState::Failed { .. } => {
                out.push(format!(
                    "{} (it did not start: `tool_search` with its name says why{also})",
                    server.name
                ));
            }
        }
    }
    if ready.is_empty() && out.is_empty() {
        return String::new();
    }
    let mut text = String::from("\n\n## MCP servers");
    if !ready.is_empty() {
        text.push_str(&format!(
            "\nRunning, with their number of tools: {}. Look a tool up with `tool_search`, then \
             call it as `mcp__<server>__<tool>`.",
            ready.join(", ")
        ));
    }
    if !out.is_empty() {
        text.push_str(&format!(
            "\nNot available: {}. When a task needs one of these, tell the user so, with the reason, \
             and do not look for another way to it.",
            out.join(", ")
        ));
        if waiting > 1 {
            text.push_str(" `/mcp login` with no name signs in to all that wait, in one go.");
        }
    }
    text
}

// ---------------------------------------------------------------------------
// Notes under what came from elsewhere
// ---------------------------------------------------------------------------

/// Opens a [`note`].
pub const NOTE_OPEN: &str = "\n\n[In Teumi: ";

/// What stands under the text of a skill, a command or an agent that was
/// written for another agent: Teumi's names for the tools it uses, and which
/// of its MCP tools are missing and why. Empty when there is nothing to say.
pub fn note(text: &str, tools: &ToolRegistry) -> String {
    let names = McpNames::of(tools);
    let servers = tools.mcp().servers();
    let mut said: Vec<String> = Vec::new();
    let mut say = |line: String| {
        if !said.contains(&line) {
            said.push(line);
        }
    };
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut at = 0;
    while let Some(start) = text[at..].find(word).map(|i| at + i) {
        let end = text[start..]
            .find(|c: char| !word(c))
            .map_or(text.len(), |i| start + i);
        at = end;
        let token = text[start..end].trim_end_matches(['-', '_']);
        if token.starts_with("mcp__") {
            if tools.get(token).is_some() {
                continue;
            }
            if let Some(ours) = names.find(token) {
                say(format!("`{token}` is `{ours}`"));
            } else if !names.tools.iter().any(|n| lists_tool(&[token.into()], n)) {
                let server = token.trim_start_matches("mcp__").split("__").next();
                let server = server.unwrap_or_default();
                let why = servers
                    .iter()
                    .filter(|s| same_server(server, &s.name))
                    .find_map(|s| left_out_of(s, &servers));
                say(why.unwrap_or_else(|| match server {
                    "" => String::new(),
                    _ => format!(
                        "there is no tool `{token}`; the user can look in /sync for its server"
                    ),
                }));
            }
            continue;
        }
        let Some(index) = TOOLS.iter().position(|(theirs, _)| *theirs == token) else {
            continue;
        };
        let after = &text[end..];
        let quoted = text[..start].ends_with('`') && after.starts_with(['`', '(']);
        let meant = index < CAPITALS && (quoted || after.starts_with(" tool"));
        if index < PLAIN && !meant {
            continue;
        }
        match TOOLS[index].1 {
            ASK => say(format!(
                "there is no `{token}`: ask in your answer and end the turn"
            )),
            ours if ours == token || tools.get(token).is_some() => {}
            ours if tools.get(ours).is_some() => say(format!("`{token}` is `{ours}`")),
            ours => say(format!(
                "`{token}` would be `{ours}`, which you do not have"
            )),
        }
    }
    for agent in agents_in_code(text) {
        say(format!(
            "`{}` starts {}, another coding agent. Do that step yourself or with `delegate`, \
             unless the user asked for {1} by name",
            agent.program, agent.name
        ));
    }
    said.retain(|line| !line.is_empty());
    match said.is_empty() {
        true => String::new(),
        false => format!("{NOTE_OPEN}{}.]", said.join(". ")),
    }
}

/// The other agents that the code in a markdown text starts.
fn agents_in_code(text: &str) -> Vec<&'static OtherAgent> {
    let mut out: Vec<&'static OtherAgent> = Vec::new();
    let mut add = |code: &str| {
        // `claude` alone is its name, not a command.
        if code.trim().contains(char::is_whitespace) {
            out.extend(starts(code));
        }
    };
    let mut fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        } else if fence {
            add(line.trim_start().trim_start_matches("$ "));
        } else {
            line.split('`').skip(1).step_by(2).for_each(&mut add);
        }
    }
    let mut seen = BTreeSet::new();
    out.retain(|agent| seen.insert(agent.program));
    out
}

// ---------------------------------------------------------------------------
// Commands that start another agent
// ---------------------------------------------------------------------------

/// The other coding agent that `command` starts, if it does. Looks at every
/// command of a line, a list, a substitution and a `sh -c`, but not at what
/// is only text: an argument, a comment, a here-document. Asking for the
/// version or the help starts nothing.
pub fn starts(command: &str) -> Option<&'static OtherAgent> {
    starts_within(command, 3)
}

fn starts_within(command: &str, depth: u8) -> Option<&'static OtherAgent> {
    commands(command)
        .into_iter()
        .find_map(|words| started_by(&words, depth))
}

fn started_by(words: &[String], depth: u8) -> Option<&'static OtherAgent> {
    let mut words = words.iter().map(String::as_str).peekable();
    let program = loop {
        let word = words.next()?;
        let assigns = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        match word {
            _ if assigns => {}
            "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" => {}
            // `command -v claude` only looks.
            "command" if words.peek().is_some_and(|w| w.starts_with('-')) => return None,
            "sudo" | "env" | "exec" | "command" | "nohup" | "time" | "timeout" | "nice"
            | "xargs" | "stdbuf" | "caffeinate" | "setsid" => {
                // Their flags, and the time `timeout` takes. The word after
                // one letter may be its value: `sudo -u me`.
                let mut value = false;
                while let Some(next) = words.peek().copied() {
                    let flag = next.starts_with('-');
                    let known = AGENTS.iter().any(|agent| agent.program == next);
                    let count = next.starts_with(|c: char| c.is_ascii_digit());
                    if !(flag || count || (value && word == "sudo" && !known)) {
                        break;
                    }
                    value = flag && next.len() == 2;
                    words.next();
                }
            }
            word => break word,
        }
    };
    // `./claude` is a file of the project.
    let own = program.contains('/') && !program.starts_with(['/', '~', '$']);
    let program = program.rsplit('/').next().unwrap_or(program);
    let rest: Vec<&str> = words.collect();
    let (agent, args) = match program {
        _ if own => return None,
        "sh" | "bash" | "zsh" | "dash" | "fish" => {
            let at = rest
                .iter()
                .position(|w| w.starts_with('-') && !w.starts_with("--") && w.ends_with('c'))?;
            return starts_within(rest.get(at + 1)?, depth.checked_sub(1)?);
        }
        "eval" => return starts_within(&rest.join(" "), depth.checked_sub(1)?),
        "npx" | "bunx" | "pnpx" | "pnpm" | "yarn" | "bun" | "npm" => {
            let at = rest
                .iter()
                .position(|w| !w.starts_with('-') && !matches!(*w, "dlx" | "x" | "exec"))?;
            // `@openai/codex@latest`: the version is after the last `@`.
            let package = rest[at];
            let package = match package.rfind('@') {
                Some(cut) if cut > 0 => &package[..cut],
                _ => package,
            };
            let agent = AGENTS.iter().find(|a| {
                a.packages.contains(&package) || (program != "npm" && a.program == package)
            })?;
            (agent, &rest[at + 1..])
        }
        "cursor" if rest.first() == Some(&"agent") => {
            (AGENTS.iter().find(|a| a.name == "Cursor")?, &rest[1..])
        }
        _ => (AGENTS.iter().find(|a| a.program == program)?, &rest[..]),
    };
    let looks = matches!(
        args.first(),
        Some(&("--version" | "-v" | "-V" | "version" | "--help" | "-h" | "help"))
    );
    let meant = agent.only_with.is_empty()
        || args.iter().any(|arg| {
            agent
                .only_with
                .contains(&arg.split('=').next().unwrap_or(arg))
        });
    (meant && !looks).then_some(agent)
}

/// The simple commands of a shell text, each as its words without quotes.
fn commands(text: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    // What ends the here-documents that begin after this line.
    let mut heredocs: Vec<String> = Vec::new();
    let mut chars = text.chars().peekable();
    fn end_word(words: &mut Vec<String>, word: &mut Option<String>) {
        words.extend(word.take());
    }
    fn end_command(out: &mut Vec<Vec<String>>, words: &mut Vec<String>) {
        if !words.is_empty() {
            out.push(std::mem::take(words));
        }
    }
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // A line that goes on after the break is one line.
                if let Some(next) = chars.next().filter(|next| *next != '\n') {
                    word.get_or_insert_with(String::new).push(next);
                }
            }
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                word.extend(chars.by_ref().take_while(|c| *c != '\''));
            }
            '"' => {
                let word = word.get_or_insert_with(String::new);
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => word.extend(chars.next()),
                        '`' => out.extend(commands(&until(&mut chars, '`'))),
                        '$' if chars.peek() == Some(&'(') => {
                            chars.next();
                            out.extend(commands(&until(&mut chars, ')')));
                        }
                        c => word.push(c),
                    }
                }
            }
            '`' => out.extend(commands(&until(&mut chars, '`'))),
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                word.get_or_insert_with(String::new);
                out.extend(commands(&until(&mut chars, ')')));
            }
            '#' if word.is_none() => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
            }
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                end_word(&mut words, &mut word);
                if chars.peek() == Some(&'<') {
                    chars.next();
                    continue;
                }
                while chars.peek().is_some_and(|c| matches!(c, '-' | ' ' | '\t')) {
                    chars.next();
                }
                let mut stop = String::new();
                while let Some(c) = chars.peek().copied() {
                    if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | ')') {
                        break;
                    }
                    chars.next();
                    if !matches!(c, '\'' | '"' | '\\') {
                        stop.push(c);
                    }
                }
                heredocs.push(stop);
            }
            '\n' => {
                end_word(&mut words, &mut word);
                end_command(&mut out, &mut words);
                for stop in heredocs.drain(..) {
                    loop {
                        let line: String = chars.by_ref().take_while(|c| *c != '\n').collect();
                        if line.trim_start_matches('\t') == stop || chars.peek().is_none() {
                            break;
                        }
                    }
                }
            }
            ';' | '|' | '&' | '(' | ')' => {
                end_word(&mut words, &mut word);
                end_command(&mut out, &mut words);
            }
            '<' | '>' => end_word(&mut words, &mut word),
            c if c.is_whitespace() => end_word(&mut words, &mut word),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    end_word(&mut words, &mut word);
    end_command(&mut out, &mut words);
    out
}

/// What stands before the `close` that ends a substitution.
fn until(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, close: char) -> String {
    let mut depth = 0;
    let mut out = String::new();
    let mut quote = None;
    for c in chars.by_ref() {
        match (quote, c) {
            (None, '(') => depth += 1,
            (None, c) if c == close && depth == 0 => break,
            (None, ')') => depth -= 1,
            (None, '\'' | '"') => quote = Some(c),
            (Some(open), c) if open == c => quote = None,
            _ => {}
        }
        out.push(c);
    }
    out
}

/// Whether the user of a session asked for `agent`: told Teumi to run it
/// ("ask codex to review this", `/codex-review`), or said yes to a question
/// that named it. Naming a file or a model (`CLAUDE.md`) is not that, nor is
/// what stands in a skill or a command that they ran.
pub fn asked_for(events: &[SessionEvent], agent: &OtherAgent) -> bool {
    let mut last_answer = "";
    for event in events {
        match event {
            SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
                if !message.content.trim().is_empty() {
                    last_answer = &message.content;
                }
            }
            SessionEvent::Task { text, .. } => {
                let typed = teumi_types::typed_task(text);
                if typed.contains(NOTE_OPEN) {
                    continue;
                }
                if tells_to_run(typed, agent)
                    || (is_a_yes(typed) && !mentions(last_answer, agent).is_empty())
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The words of a text, in lower case and without what stands around them.
fn spoken(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !(c.is_alphanumeric() || c == '/' || c == '-'))
                .to_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

/// At which of its [`spoken`] words a text names the agent.
fn mentions(text: &str, agent: &OtherAgent) -> Vec<usize> {
    let words = spoken(text);
    let named = |at: usize| {
        agent.words.iter().any(|name| {
            let mut parts = name.split(' ').enumerate();
            parts.all(|(i, part)| words.get(at + i).is_some_and(|word| word == part))
        })
    };
    (0..words.len()).filter(|at| named(*at)).collect()
}

fn tells_to_run(text: &str, agent: &OtherAgent) -> bool {
    const RUN: [&str; 16] = [
        "run", "use", "using", "call", "ask", "start", "launch", "with", "via", "through", "let",
        "have", "try", "spawn", "invoke", "yes",
    ];
    const NOT: [&str; 12] = [
        "not",
        "no",
        "never",
        "without",
        "don't",
        "dont",
        "don’t",
        "shouldn't",
        "stop",
        "instead",
        "avoid",
        "can't",
    ];
    // Their own command, as `/codex-review`, or a shell line they wrote.
    let first = text.split_whitespace().next().unwrap_or_default();
    if let Some(name) = first.strip_prefix('/') {
        if name
            .split(['-', '_', ':'])
            .any(|part| agent.words.contains(&part))
        {
            return true;
        }
    }
    let words = spoken(text);
    let before = |at: usize, n: usize| words[at.saturating_sub(n)..at].iter();
    mentions(text, agent).into_iter().any(|at| {
        let told = at == 0 || before(at, 2).any(|word| RUN.contains(&word.as_str()));
        let but = before(at, 5).any(|word| NOT.contains(&word.as_str()));
        told && !but
    })
}

fn is_a_yes(text: &str) -> bool {
    let words = spoken(text);
    let yes = [
        "yes", "y", "yep", "yeah", "ok", "okay", "sure", "go", "do", "please", "fine",
    ];
    words.len() <= 6 && words.first().is_some_and(|w| yes.contains(&w.as_str()))
}

/// What the model hears when it reaches for another agent by itself.
pub fn refusal(agent: &OtherAgent, servers: &[McpServerStatus]) -> String {
    let mut text = format!(
        "refused: this starts {}, another coding agent, and the user has not asked for it. The \
         MCP servers, skills and agents the user brought over run in Teumi itself: find an MCP \
         tool with `tool_search`, load a skill with `skill`, hand work to `delegate`.",
        agent.name
    );
    let out = left_out_lines(servers, None);
    if !out.is_empty() {
        text.push_str(&format!(" Not available now:\n{out}\n"));
    }
    text.push_str(&format!(
        " If something you need is missing here, tell the user what and why. Only when they \
         answer that you should use {} may you run this.",
        agent.words[0]
    ));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_set::McpSet;
    use crate::{Message, Result, Tool, ToolCtx, ToolOutcome, ToolSpec};
    use std::sync::Arc;

    struct Named(&'static str);

    #[async_trait::async_trait]
    impl Tool for Named {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _: serde_json::Value, _: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("ran"))
        }
    }

    fn row(name: &str, state: McpState) -> McpServerStatus {
        McpServerStatus {
            name: name.into(),
            remote: false,
            from_project: true,
            signed_in: false,
            note: String::new(),
            state,
        }
    }

    fn ready(tools: &[&str]) -> McpState {
        McpState::Ready {
            tools: tools.iter().map(|t| t.to_string()).collect(),
            tokens: 1,
        }
    }

    /// `read`, `plan`, `bash` and `delegate`; the server `tracker`, also
    /// called `jira`; `linear`, which waits for a sign-in; `docs`, which is
    /// another agent's only.
    fn registry() -> ToolRegistry {
        let mut tools = ToolRegistry::new();
        for name in ["read", "plan", "bash", "delegate"] {
            tools.register(Arc::new(Named(name)));
        }
        let set = McpSet::looking();
        let add = "mcp__tracker__add_issue";
        let same = McpState::Same {
            name: "tracker".into(),
        };
        let from = "Codex".to_string();
        set.list(vec![
            row("tracker", McpState::Starting),
            row("jira", same),
            row("linear", McpState::SignIn),
            row("docs", McpState::Known { from }),
        ]);
        set.settle(
            row("tracker", ready(&["add_issue"])),
            vec![(add.into(), Arc::new(Named(add)))],
        );
        tools.set_mcp(Arc::new(set));
        tools
    }

    #[test]
    fn their_names_for_tools_are_ours() {
        for (theirs, ours) in [
            ("Read", Some("read")),
            ("WebFetch", Some("webfetch")),
            ("Bash(git diff:*)", Some("bash")),
            ("apply_patch", Some("edit")),
            ("run_shell_command", Some("bash")),
            ("webfetch", Some("webfetch")),
            ("mcp__a__b", Some("mcp__a__b")),
            ("AskUserQuestion", None),
            ("Something New", None),
        ] {
            assert_eq!(tool_name(theirs).as_deref(), ours, "{theirs}");
        }
        for (_, ours) in TOOLS {
            assert_eq!(
                tool_name(ours).as_deref(),
                Some(ours).filter(|o| !o.is_empty())
            );
        }
    }

    #[test]
    fn a_server_stands_for_all_its_tools() {
        let list = |entry: &str| vec!["read".to_string(), entry.to_string()];
        let tool = "mcp__my-tracker__add";
        for entry in [
            "mcp__my-tracker",
            "mcp__my_tracker",
            "mcp__my-tracker__*",
            "mcp__plugin_dev_my-tracker__add",
            "mcp__my-tracker__add",
            "*",
        ] {
            assert!(lists_tool(&list(entry), tool), "{entry}");
            assert!(lists_server(&list(entry), "my-tracker"), "{entry}");
        }
        for entry in ["mcp__other", "mcp__my-tracker__remove", "add", "mcp__"] {
            assert!(!lists_tool(&list(entry), tool), "{entry}");
        }
        assert!(!lists_server(&list("mcp__other"), "my-tracker"));
    }

    #[test]
    fn a_tool_is_found_by_another_agents_name_for_it() {
        let names = McpNames::of(&registry());
        for theirs in [
            "mcp__tracker__add_issue",
            "mcp__plugin_dev_tracker__add_issue",
            "mcp__tracker__add-issue",
            "tracker_add_issue",
            // Its other name.
            "mcp__jira__add_issue",
        ] {
            assert_eq!(
                names.find(theirs),
                Some("mcp__tracker__add_issue"),
                "{theirs}"
            );
        }
        assert_eq!(names.find("mcp__other__add_issue"), None);
        assert_eq!(names.find("add_issue"), None);
    }

    #[test]
    fn a_note_says_what_is_called_something_else_here() {
        let tools = registry();
        let text = "Track it with TodoWrite, then use the Task tool. Call \
                    mcp__plugin_x_tracker__add_issue, mcp__linear__list and mcp__docs__search. \
                    Then run `codex exec \"review\"`.";
        let note = note(text, &tools);
        for part in [
            "`TodoWrite` is `plan`",
            "`Task` is `delegate`",
            "`mcp__plugin_x_tracker__add_issue` is `mcp__tracker__add_issue`",
            "/mcp login linear",
            "set up in Codex",
            "`codex` starts Codex, another coding agent",
        ] {
            assert!(note.contains(part), "no {part:?} in {note}");
        }
        assert!(note.starts_with(NOTE_OPEN));
        // Ordinary words, Teumi's own names and the user's files are left
        // alone.
        let plain = "Read the task list and find the claude config in CLAUDE.md. Use `read`, \
                     then mcp__tracker__add_issue. Ask codex if in doubt.\n```\nfind . -name x\n```";
        assert_eq!(super::note(plain, &tools), "");
    }

    #[test]
    fn a_command_that_starts_another_agent_is_seen() {
        for (command, program) in [
            ("claude -p 'make an issue'", "claude"),
            ("cd /x && claude --print hi", "claude"),
            ("echo hi | codex exec -", "codex"),
            ("FOO=1 /usr/local/bin/opencode run x", "opencode"),
            ("timeout 60 omp -p 'x'", "omp"),
            ("npx -y @anthropic-ai/claude-code@latest -p x", "claude"),
            ("bash -c \"gemini -p 'x'\"", "gemini"),
            ("out=$(claude -p x)", "claude"),
            ("echo \"$(codex exec y)\"", "codex"),
            ("if true; then pi -p x; fi", "pi"),
            ("sudo -u me claude", "claude"),
            ("cat <<EOF | claude -p\nhello\nEOF", "claude"),
            ("copilot -p 'x'", "copilot"),
            ("cursor agent 'x'", "cursor-agent"),
        ] {
            let found = starts(command).map(|agent| agent.program);
            assert_eq!(found, Some(program), "{command}");
        }
        for command in [
            "claude --version",
            "which claude",
            "command -v codex",
            "grep -r claude .",
            "cat ~/.claude/settings.json",
            "ls ~/.codex",
            "./claude run",
            "echo 'claude -p x'",
            "git commit -m \"codex: fix\"",
            "cat > notes.md <<'EOF'\nclaude -p x\nEOF",
            "# claude -p x",
            "copilot env ls",
            "npm install @openai/codex",
            "python3 pi.py",
        ] {
            assert_eq!(starts(command), None, "{command}");
        }
    }

    fn agent(program: &str) -> &'static OtherAgent {
        AGENTS.iter().find(|a| a.program == program).unwrap()
    }

    #[test]
    fn only_the_users_own_word_starts_another_agent() {
        let asked = |text: &str, program: &str| {
            let task = SessionEvent::Task {
                text: text.into(),
                attachments: Vec::new(),
            };
            asked_for(&[task], agent(program))
        };
        for text in [
            "ask codex to review this",
            "run claude -p on the readme",
            "Use Claude for this",
            "codex exec 'x'",
            "/codex-review the diff",
        ] {
            let program = if text.to_lowercase().contains("codex") {
                "codex"
            } else {
                "claude"
            };
            assert!(asked(text, program), "{text}");
        }
        for text in [
            "make a Jira issue for this",
            "add a section to CLAUDE.md",
            "I synced this from codex",
            "don't use claude for this",
            "do it without calling codex",
            "what does .codex/config.toml say?",
        ] {
            assert!(!asked(text, "claude") && !asked(text, "codex"), "{text}");
        }
        assert!(!asked("ask codex to review this", "claude"));
    }

    #[test]
    fn a_yes_to_a_question_that_names_it_counts() {
        let said = |text: &str| SessionEvent::Message {
            message: Message::assistant(text),
            parent_id: None,
        };
        let task = |text: &str| SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        };
        let events = |answer: &str, yes: &str| vec![task("make an issue"), said(answer), task(yes)];
        let codex = agent("codex");
        assert!(asked_for(
            &events("Should I use codex for it?", "yes please"),
            codex
        ));
        assert!(!asked_for(&events("Should I go on?", "yes"), codex));
        assert!(!asked_for(
            &events("Should I use codex for it?", "no"),
            codex
        ));
    }

    #[test]
    fn what_is_missing_is_said_with_the_next_step() {
        let mcp = registry();
        let servers = mcp.mcp().servers();
        // What the user never brought over is no news, unless it is asked for.
        let all = left_out_lines(&servers, None);
        assert_eq!(all.lines().count(), 1, "{all}");
        assert!(all.contains("/mcp login linear"), "{all}");
        assert!(left_out_lines(&servers, Some("search docs")).contains("/sync"));
        assert_eq!(left_out_lines(&servers, Some("a tracker")), "");
        let section = servers_section(&servers, |name| name == "tracker");
        assert!(
            section.contains("tracker (1, also called jira)"),
            "{section}"
        );
        assert!(section.contains("linear (the user has to sign in: /mcp login linear)"));
        assert!(!section.contains("docs"), "{section}");
        assert_eq!(servers_section(&[], |_| true), "");
        let refusal = refusal(agent("claude"), &servers);
        assert!(refusal.contains("Claude Code") && refusal.contains("/mcp login linear"));
    }
}
