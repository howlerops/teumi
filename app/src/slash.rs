//! Slash commands in the composer (Packet C3f). Target-neutral.
//!
//! The names, usage lines and descriptions come from the shared table
//! (`teumi_view::slash::SLASH_COMMANDS`). [`LOCAL`] lists the commands this
//! app serves beyond that table (the table has no `compact`, `effort`,
//! `plan`, `build` or `sessions` yet); they appear in the suggestions and in
//! help, after the table rows.
//!
//! [`run`] maps one submitted line to one [`UiAction`]: a screen step
//! (`UiAction::Nav`) for the commands that open a screen, a core call
//! otherwise, and a notice for an unknown word or a missing argument. Every
//! table command has a branch in [`run`]; the test
//! `every_table_command_is_mapped` iterates the table, so a new command
//! cannot be dropped silently.

use std::borrow::Cow;
use std::sync::Mutex;
use teumi_types::goal::GoalCommand;

use teumi_mobile_core::view::{
    plan_task, PROJECT_COMMAND_ABOUT, SECRET_INLINE_NOTE, SLASH_NEEDS_ARG_PREFIX,
    SLASH_UNKNOWN_LABEL,
};
use teumi_mobile_core::{ApprovalModeWire, Effort, Phase, SandboxPolicy};
use teumi_protocol::{CommandWire, McpAction, PageKind, MIN_CONTEXT_LIMIT};
use teumi_view::slash::{slash_lookup, SLASH_COMMANDS};

use crate::chat::{UiAction, Voice, WEB_CONTROLS};
use crate::nav::{NavStep, PickerKind, Screen};
use crate::theme::Choice;

/// One command row: what the suggestions and help show. `name` and `usage`
/// are owned for a project command (its name arrives at run time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Cow<'static, str>,
    pub usage: Cow<'static, str>,
    pub about: Cow<'static, str>,
}

/// The commands the server expands, from its last welcome: the project's
/// (`.claude/commands`) and the skills. Set from each snapshot; read by
/// [`run`], [`is_exact`] and the list functions. Empty until a welcome lists
/// some, so a `/word` is then a local notice (the safe default).
static PROJECT_COMMANDS: Mutex<Vec<CommandWire>> = Mutex::new(Vec::new());

/// Record the project commands and skills of the current server (a snapshot's
/// `project_commands`). An empty list clears them.
pub fn set_project_commands(names: &[CommandWire]) {
    if let Ok(mut known) = PROJECT_COMMANDS.lock() {
        if known.as_slice() != names {
            *known = names.to_vec();
        }
    }
}

/// The project commands and skills last recorded by [`set_project_commands`].
pub fn project_commands() -> Vec<CommandWire> {
    PROJECT_COMMANDS.lock().map(|known| known.clone()).unwrap_or_default()
}

/// A token count as typed: `500000`, `500_000`, `500k`, `1m` or `1.5m`
/// (case-insensitive). `None` for anything else, zero included.
pub fn parse_tokens(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase().replace(['_', ','], "");
    let (number, scale) = match text.strip_suffix('k') {
        Some(rest) => (rest, 1_000.0),
        None => match text.strip_suffix('m') {
            Some(rest) => (rest, 1_000_000.0),
            None => (text.as_str(), 1.0),
        },
    };
    let value: f64 = number.trim().parse().ok()?;
    let tokens = (value * scale).round();
    (value.is_finite() && tokens >= 1.0 && tokens <= u64::MAX as f64).then_some(tokens as u64)
}

/// One popup row per project command, in the given order. Usage takes the
/// command's arguments (`$ARGUMENTS` in the file), so completion adds a space.
pub fn project_entries(names: &[CommandWire]) -> Vec<Entry> {
    names
        .iter()
        .map(|command| Entry {
            name: Cow::Owned(command.name.clone()),
            usage: Cow::Owned(format!("/{} [args]", command.name)),
            about: if command.summary.is_empty() {
                Cow::Borrowed(PROJECT_COMMAND_ABOUT)
            } else {
                Cow::Owned(command.summary.clone())
            },
        })
        .collect()
}

/// Commands this app serves beyond the shared tables (`SLASH_COMMANDS`
/// and teumi-view's `APP_COMMANDS`).
pub const LOCAL: &[Entry] = &[
    Entry {
        name: Cow::Borrowed("agent"),
        usage: Cow::Borrowed("/agent [name]"),
        about: Cow::Borrowed("switch persona (bare: pick one)"),
    },
    Entry {
        name: Cow::Borrowed("exit"),
        usage: Cow::Borrowed("/exit"),
        about: Cow::Borrowed("leave the app"),
    },
    Entry {
        name: Cow::Borrowed("usage"),
        usage: Cow::Borrowed("/usage"),
        about: Cow::Borrowed("tokens and cost of this session and the last days, by model"),
    },
    Entry {
        name: Cow::Borrowed("memory"),
        usage: Cow::Borrowed("/memory [forget <title>]"),
        about: Cow::Borrowed("what the agent reads at the start and remembers between sessions"),
    },
    Entry {
        name: Cow::Borrowed("todo"),
        usage: Cow::Borrowed("/todo"),
        about: Cow::Borrowed("the agent's to-do list for this session, in full"),
    },
    Entry {
        name: Cow::Borrowed("debug"),
        usage: Cow::Borrowed("/debug"),
        about: Cow::Borrowed(
            "versions, settings and the last model calls, to find out what went wrong",
        ),
    },
    Entry {
        name: Cow::Borrowed("report"),
        usage: Cow::Borrowed("/report [advice]"),
        about: Cow::Borrowed(
            "how your last week went, counted on this machine; `advice` has a model read it",
        ),
    },
    Entry {
        name: Cow::Borrowed("mcp"),
        usage: Cow::Borrowed("/mcp [login [name] | logout <name> | reconnect]"),
        about: Cow::Borrowed("the MCP servers: which run, their tools, and signing in to them"),
    },
    Entry {
        name: Cow::Borrowed("browser"),
        usage: Cow::Borrowed("/browser [on | chrome | playwright | off]"),
        about: Cow::Borrowed("give the agent a browser: your own Chrome first"),
    },
    Entry {
        name: Cow::Borrowed("computer"),
        usage: Cow::Borrowed("/computer [on | off]"),
        about: Cow::Borrowed(
            "let the agent see and use this computer's screen; it asks you in each run",
        ),
    },
];

/// The app's own commands for this target: [`LOCAL`], the shared crate's
/// `APP_COMMANDS` (`/clear`, `/context`, `/theme`) and `/cloud` (on the web the
/// owner's Cloud screen, in the terminal runs of this repository), plus
/// `/restart`, `/alerts` and `/autoretry` on the terminal (the web has push notifications in
/// Settings).
pub fn local_entries() -> Vec<Entry> {
    let mut entries = LOCAL.to_vec();
    entries.extend(teumi_view::slash::APP_COMMANDS.iter().map(spec_entry));
    if WEB_CONTROLS {
        entries.push(spec_entry(&teumi_view::slash::CLOUD_COMMAND));
    } else {
        entries.push(Entry {
            name: Cow::Borrowed("cloud"),
            usage: Cow::Borrowed("/cloud [task | move | back | schedule <when> <task>]"),
            about: Cow::Borrowed(
                "work in your own cloud, also while this computer is off; bare lists the runs",
            ),
        });
        entries.push(Entry {
            name: Cow::Borrowed("restart"),
            usage: Cow::Borrowed("/restart"),
            about: Cow::Borrowed("start Teumi again in this session (installs a waiting update)"),
        });
        entries.push(Entry {
            name: Cow::Borrowed("statusline"),
            usage: Cow::Borrowed("/statusline [command|off]"),
            about: Cow::Borrowed(
                "a status line of your own: a command that reads the session as JSON",
            ),
        });
        entries.push(Entry {
            name: Cow::Borrowed("voice"),
            usage: Cow::Borrowed("/voice [setup [base|small|turbo]]"),
            about: Cow::Borrowed(
                "say it: f4 listens, f4 again writes it into the message box, on this computer",
            ),
        });
        entries.push(Entry {
            name: Cow::Borrowed("panel"),
            usage: Cow::Borrowed("/panel [on|off]"),
            about: Cow::Borrowed(
                "the side panel: the plan, the steps and the changes, when the window is wide",
            ),
        });
        entries.push(Entry {
            name: Cow::Borrowed("alerts"),
            usage: Cow::Borrowed("/alerts [on|off]"),
            about: Cow::Borrowed(
                "notify or ring when a turn ends or needs you while you are in another window",
            ),
        });
        entries.push(Entry {
            name: Cow::Borrowed("autoretry"),
            usage: Cow::Borrowed("/autoretry [on|off]"),
            about: Cow::Borrowed("go on with a turn by itself when Teumi's server crashed in it"),
        });
    }
    entries
}

fn spec_entry(c: &teumi_view::slash::SlashSpec) -> Entry {
    Entry {
        name: Cow::Borrowed(c.name),
        usage: Cow::Borrowed(c.usage),
        about: Cow::Borrowed(c.about),
    }
}

/// The shared table as entries, in its order.
fn table_entries() -> Vec<Entry> {
    SLASH_COMMANDS.iter().map(spec_entry).collect()
}

/// Merge the shared table with the app's own list, de-duplicated by name.
/// The shared entry wins for a name both lists have (its usage and copy are
/// the ones every client shows); the app's entry is dropped. Order: the
/// shared table first, then the app's remaining rows.
pub fn merge(shared: &[Entry], local: &[Entry]) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::with_capacity(shared.len() + local.len());
    for entry in shared.iter().chain(local.iter()) {
        if !out.iter().any(|e| e.name == entry.name) {
            out.push(entry.clone());
        }
    }
    out
}

/// The commands by what they are for, in the order of the `/` menu and of the
/// help page: what most people need most, first. The menu shows eight rows
/// before you type, so the first eight names here are the ones it opens on.
const GROUPS: &[(&str, &[&str])] = &[
    (
        "Most used",
        &[
            "plan", "model", "mode", "compact", "new", "sessions", "review", "goal", "rewind",
            "effort", "diff", "usage",
        ],
    ),
    // The project's own commands come here.
    (PROJECT_GROUP, &[]),
    (
        "This chat",
        &[
            "btw", "todo", "build", "pause", "retry", "recap", "handoff", "fork", "move", "copy",
            "export", "rename", "pin", "context", "clear",
        ],
    ),
    (
        "Longer work and helpers",
        &[
            "subtask",
            "research",
            "workflow",
            "new-workflow",
            "team",
            "helpers",
            "guided-goal",
            "loop",
            "schedule",
            "worktree",
            "tasks",
        ],
    ),
    (
        "What it knows",
        &[
            "init", "memory", "rules", "skills", "learn", "mcp", "browser", "computer", "secret",
            "sync", "reload",
        ],
    ),
    (
        "How it works",
        &[
            "agent",
            "style",
            "allow",
            "deny",
            "sandbox",
            "reasoning",
            "autocompact",
            "max-tokens",
            "trim",
            "autoretry",
        ],
    ),
    ("Elsewhere", &["share", "remote-control", "cloud"]),
    (
        "The app",
        &[
            "help",
            "settings",
            "auth",
            "theme",
            "panel",
            "voice",
            "alerts",
            "statusline",
            "restart",
            "release-notes",
            "feedback",
            "report",
            "debug",
            "exit",
        ],
    ),
];

const PROJECT_GROUP: &str = "Skills, and commands of your own";

/// Where a command stands: its group, and its place in that.
fn place(name: &str) -> (usize, usize) {
    let own = GROUPS.iter().position(|(title, _)| *title == PROJECT_GROUP);
    GROUPS
        .iter()
        .enumerate()
        .find_map(|(group, (_, names))| Some((group, names.iter().position(|n| *n == name)?)))
        .unwrap_or((own.unwrap_or(GROUPS.len()), 0))
}

/// The help page's rows: each group under its title.
pub fn help_lines() -> Vec<String> {
    let mut lines = Vec::new();
    let mut last = None;
    for entry in all() {
        let group = place(&entry.name).0;
        if last != Some(group) {
            if last.is_some() {
                lines.push(String::new());
            }
            lines.push(GROUPS.get(group).map(|(title, _)| title.to_string()).unwrap_or_default());
            last = Some(group);
        }
        lines.push(format!("{} - {}", entry.usage, entry.about));
    }
    lines
}

/// Every command, group by group ([`GROUPS`]): the shared table, the app's own
/// rows the table does not name, and the project commands the server listed.
/// Each name appears once.
pub fn all() -> Vec<Entry> {
    all_with(&project_commands())
}

/// [`all`] for an explicit project command list (the tests use this form).
pub fn all_with(commands: &[CommandWire]) -> Vec<Entry> {
    let mut out = merge(&table_entries(), &local_entries());
    for entry in project_entries(commands) {
        if !out.iter().any(|e| e.name == entry.name) {
            out.push(entry);
        }
    }
    out.sort_by_key(|entry| place(&entry.name));
    out
}

/// Whether Enter in the `/` menu only writes the command: it does nothing
/// without words of yours. `/goal` alone takes the goal off.
pub fn needs_words(name: &str) -> bool {
    // `[...]` can be left out, whatever is in it.
    let needed = |usage: &str| {
        let mut depth = 0;
        usage.chars().any(|c| {
            depth += i32::from(c == '[') - i32::from(c == ']');
            c == '<' && depth == 0
        })
    };
    name == "goal" || all().iter().any(|e| e.name == name && needed(&e.usage))
}

/// The other words that run a command: the shared table's, and those of the
/// app's own commands.
fn aliases(name: &str) -> &'static [&'static str] {
    match name {
        "usage" => &["cost"],
        "todo" => &["todos"],
        _ => slash_lookup(name).map(|spec| spec.aliases).unwrap_or_default(),
    }
}

/// The suggestions for the composer text: none unless the text is a slash
/// word with no arguments yet.
pub fn suggestions_for(text: &str) -> Vec<Entry> {
    suggestions_with(text, &project_commands())
}

/// From how many letters on the descriptions are searched too.
const SEARCH_FROM: usize = 3;

/// [`suggestions_for`] for an explicit project command list: the commands
/// whose name starts with the word, then those with another name that does.
/// When there is none, those that have it inside the name or that say it in
/// their description: a person who types `/token` or `/permissions` does not
/// know what it is called here.
pub fn suggestions_with(text: &str, commands: &[CommandWire]) -> Vec<Entry> {
    let Some(rest) = text.strip_prefix('/') else {
        return Vec::new();
    };
    if rest.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    let token = rest.to_lowercase();
    let all = all_with(commands);
    let named = |e: &&Entry| e.name.to_lowercase().starts_with(&token);
    let also = |e: &&Entry| !named(e) && aliases(&e.name).iter().any(|a| a.starts_with(&token));
    let mut found: Vec<Entry> = all.iter().filter(named).cloned().collect();
    found.extend(all.iter().filter(also).cloned());
    if found.is_empty() && token.chars().count() >= SEARCH_FROM {
        let says = |e: &&Entry| {
            let about = e.about.to_lowercase();
            e.name.to_lowercase().contains(&token)
                || about.split(|c: char| !c.is_alphanumeric()).any(|word| word.starts_with(&token))
        };
        found.extend(all.iter().filter(says).cloned());
    }
    found
}

/// Whether the text is a slash word that no command fits, by its name, by
/// another one or by what it does. A path such as `/etc/hosts` is not a word.
pub fn fits_none(text: &str) -> bool {
    let word = text.strip_prefix('/').unwrap_or_default();
    word.chars().count() >= SEARCH_FROM
        && word.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        && suggestions_for(text).is_empty()
}

/// True when the text is exactly a command word (Enter then runs it
/// instead of completing the selected suggestion).
pub fn is_exact(text: &str) -> bool {
    is_exact_with(text, &project_commands())
}

/// [`is_exact`] for an explicit project command list (a project command's
/// name is matched as written: file names are case-sensitive).
pub fn is_exact_with(text: &str, commands: &[CommandWire]) -> bool {
    let Some(word) = text.strip_prefix('/') else {
        return false;
    };
    let is_project = commands.iter().any(|c| c.name == word);
    let word = word.to_lowercase();
    let own = |e: &Entry| e.name == word || aliases(&e.name).contains(&word.as_str());
    slash_lookup(&word).is_some() || local_entries().iter().any(own) || is_project
}

/// How a command is written and what it does, in one line.
pub fn how(name: &str) -> String {
    let entry = all().into_iter().find(|entry| entry.name == name);
    entry.map(|entry| format!("{}: {}", entry.usage, entry.about)).unwrap_or_default()
}

/// The composer text that completes `name`: the word, with a trailing space
/// when the usage takes an argument.
pub fn complete_text(name: &str) -> String {
    let takes_arg = all()
        .iter()
        .find(|e| e.name == name)
        .is_some_and(|e| e.usage.contains('[') || e.usage.contains('<'));
    if takes_arg {
        format!("/{name} ")
    } else {
        format!("/{name}")
    }
}

/// The action a submitted slash line means. `line` starts with `/`.
pub fn run(line: &str) -> UiAction {
    run_with(line, &project_commands())
}

/// [`run`] for an explicit project command list. A built-in word always wins;
/// a listed project command is sent as the task (the engine expands it); any
/// other word is the local unknown-command notice, not a model turn.
pub fn run_with(line: &str, commands: &[CommandWire]) -> UiAction {
    let body = line.trim().strip_prefix('/').unwrap_or(line.trim());
    let (word, args) = match body.split_once(char::is_whitespace) {
        Some((word, args)) => (word, args.trim()),
        None => (body, ""),
    };
    // Project command names are case-sensitive file names: matched as written.
    let raw_word = word.to_string();
    // The shared table resolves first (a shared alias or renamed entry maps
    // to its own name); the arms below are the app's dispatch, including the
    // aliases the table does not carry.
    let word = word.to_lowercase();
    let word = slash_lookup(&word).map(|spec| spec.name.to_string()).unwrap_or(word);
    let usage = |name: &str| {
        all_with(commands)
            .iter()
            .find(|e| e.name == name)
            .map(|e| UiAction::Notice(format!("{SLASH_NEEDS_ARG_PREFIX}{}", e.usage)))
            .unwrap_or_else(|| UiAction::Notice(SLASH_UNKNOWN_LABEL.to_string()))
    };
    match word.as_str() {
        "new" => UiAction::NewSession,
        "compact" | "compress" => UiAction::Compact(args.to_string()),
        "retry" => UiAction::Retry,
        "copy" => match args {
            "" => UiAction::Copy { code: false },
            "code" => UiAction::Copy { code: true },
            _ => usage("copy"),
        },
        "export" => UiAction::Export(Some(args.to_string()).filter(|name| !name.is_empty())),
        "rename" if args.is_empty() => usage("rename"),
        "rename" => UiAction::Rename(args.to_string()),
        "pin" => UiAction::TogglePin,
        "restart" if !WEB_CONTROLS => match args {
            "" => UiAction::Restart { now: false },
            "now" => UiAction::Restart { now: true },
            _ => usage("restart"),
        },
        "statusline" if !WEB_CONTROLS => UiAction::Statusline(args.to_string()),
        "voice" if !WEB_CONTROLS => UiAction::Voice(match args.split_once(' ') {
            None if args.is_empty() => Voice::Toggle,
            None if args == "setup" => Voice::Setup(String::new()),
            Some(("setup", model)) => Voice::Setup(model.trim().to_string()),
            _ => return usage("voice"),
        }),
        "panel" if !WEB_CONTROLS => match args {
            "" => UiAction::SidePanel(None),
            "on" => UiAction::SidePanel(Some(true)),
            "off" => UiAction::SidePanel(Some(false)),
            _ => usage("panel"),
        },
        "alerts" if !WEB_CONTROLS => match args {
            "" => UiAction::Alerts(None),
            "on" => UiAction::Alerts(Some(true)),
            "off" => UiAction::Alerts(Some(false)),
            _ => usage("alerts"),
        },
        "autoretry" if !WEB_CONTROLS => match args {
            "" => UiAction::Autoretry(None),
            "on" => UiAction::Autoretry(Some(true)),
            "off" => UiAction::Autoretry(Some(false)),
            _ => usage("autoretry"),
        },
        "sessions" => UiAction::Nav(NavStep::Open(Screen::Sessions)),
        "settings" => UiAction::Nav(NavStep::Open(Screen::Settings)),
        "login" => UiAction::Nav(NavStep::Open(Screen::Auth)),
        "auth" => match args {
            "" | "add" | "manage" => UiAction::Nav(NavStep::Open(Screen::Auth)),
            // `/auth <provider> ...`: the first word names the provider (the
            // old terminal's `<provider> <key>` form pre-fills nothing here).
            rest => {
                let provider = rest.split_whitespace().next().unwrap_or_default();
                // `teumi auth login --provider chatgpt` names the row the
                // server lists as `openai-compat` ("OpenAI / ChatGPT").
                let id = if provider == "chatgpt" { "openai-compat" } else { provider };
                UiAction::Nav(NavStep::AuthFor(id.to_string()))
            }
        },
        "help" => UiAction::Nav(NavStep::Open(Screen::Help)),
        "model" if args.is_empty() => UiAction::Nav(NavStep::Open(Screen::Models)),
        "model" => UiAction::Nav(NavStep::SwitchModel(args.to_string())),
        "mode" => match args {
            "" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Mode)),
            "ask" => UiAction::SetApprovalMode(ApprovalModeWire::Ask),
            "yolo" => UiAction::SetApprovalMode(ApprovalModeWire::ApproveAll),
            "deny" => UiAction::SetApprovalMode(ApprovalModeWire::Deny),
            "plan" => UiAction::SetPhase(Phase::Plan),
            _ => usage("mode"),
        },
        "sandbox" => match args {
            "" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Sandbox)),
            "off" => UiAction::SetSandbox(SandboxPolicy::Off),
            "seatbelt" => UiAction::SetSandbox(SandboxPolicy::Seatbelt),
            "bwrap" | "bubblewrap" => UiAction::SetSandbox(SandboxPolicy::Bubblewrap),
            _ => usage("sandbox"),
        },
        "effort" => match args {
            "" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Effort)),
            "low" => UiAction::SetEffort(Some(Effort::Low)),
            "medium" => UiAction::SetEffort(Some(Effort::Medium)),
            "high" => UiAction::SetEffort(Some(Effort::High)),
            "xhigh" => UiAction::SetEffort(Some(Effort::Xhigh)),
            "max" => UiAction::SetEffort(Some(Effort::Max)),
            "off" | "unset" => UiAction::SetEffort(None),
            _ => usage("effort"),
        },
        "reasoning" | "thinking" => UiAction::ToggleReasoning,
        "plan" if args.is_empty() => UiAction::SetPhase(Phase::Plan),
        "plan" => UiAction::Plan(plan_task(args)),
        "review" | "code-review" if args.split_whitespace().next() == Some("plan") => {
            UiAction::Send(format!("/review {args}"))
        }
        "review" | "code-review" => UiAction::Review(args.to_string()),
        "diff" => UiAction::Nav(NavStep::OpenDiff(args.to_string())),
        "release-notes" | "changelog" => page(PageKind::ReleaseNotes),
        "feedback" if args.is_empty() => usage("feedback"),
        "feedback" => UiAction::Nav(NavStep::Feedback(args.to_string())),
        "btw" if args.is_empty() => UiAction::ShowSide(true),
        "btw" => UiAction::AskSide(args.to_string()),
        "subtask" if args.is_empty() => usage("subtask"),
        "subtask" => UiAction::Subtask(args.to_string()),
        "workflow" | "workflows" if args.is_empty() => page(PageKind::Workflows),
        "workflow" | "workflows" => UiAction::Workflow(args.to_string()),
        "report" if args.is_empty() => page(PageKind::Report),
        "report" if args == "advice" => page(PageKind::ReportAdvice),
        "report" => usage("report"),
        "cloud" if WEB_CONTROLS => UiAction::Nav(NavStep::Open(Screen::Cloud)),
        "cloud" if args.is_empty() => page(PageKind::Cloud),
        "cloud" => UiAction::Cloud(args.to_string()),
        "research" | "deep-research" if args.is_empty() => usage("research"),
        "research" | "deep-research" => UiAction::Workflow(format!("research {args}")),
        "new-workflow" if args.is_empty() => usage("new-workflow"),
        "loop" | "schedule" if args.is_empty() => UiAction::Nav(NavStep::ShowTimer(word == "loop")),
        "loop" => UiAction::Timer(true, args.to_string()),
        "schedule" => UiAction::Timer(false, args.to_string()),
        "recap" => UiAction::Recap,
        "move" | "cd" => UiAction::Move(args.to_string()),
        "handoff" => UiAction::Handoff((!args.is_empty()).then(|| args.to_string())),
        "pause" => UiAction::Pause,
        // Skills the engine expands from the typed line.
        "init" | "learn" | "new-workflow" | "guided-goal" => {
            UiAction::Send(line.trim().to_string())
        }
        // The engine reads it off the task, and keeps it with the session.
        "goal" => match teumi_types::goal::parse_command(&format!("/goal {args}")) {
            Some(GoalCommand::Set(goal)) => UiAction::Send(format!("/goal {goal}")),
            Some(GoalCommand::Clear) => UiAction::SetGoal(String::new()),
            _ => UiAction::ShowGoal,
        },
        "agent" | "persona" if args.is_empty() => {
            UiAction::Nav(NavStep::OpenPicker(PickerKind::Agent))
        }
        "agent" | "persona" => UiAction::SetPersona(args.to_string()),
        "style" if args.is_empty() => UiAction::Nav(NavStep::OpenPicker(PickerKind::Style)),
        "style" => UiAction::SetStyle(args.to_string()),
        "skills" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Skills)),
        "rules" | "rule" if args.is_empty() => {
            UiAction::Nav(NavStep::OpenPicker(PickerKind::Rules))
        }
        "rules" | "rule" => UiAction::Nav(NavStep::Rule(args.to_string())),
        "sync" | "import" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Sync)),
        "reload" => UiAction::Reload,
        "browser" => UiAction::Mcp(McpAction::Browser, args.to_string()),
        "computer" => UiAction::Mcp(McpAction::Computer, args.to_string()),
        "mcp" => {
            let (what, name) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
            let act = |action| UiAction::Mcp(action, name.trim().to_string());
            match what {
                "" => page(PageKind::Mcp),
                "login" => act(McpAction::Login),
                "logout" => act(McpAction::Logout),
                "reconnect" => act(McpAction::Reconnect),
                _ => usage("mcp"),
            }
        }
        "rewind" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Rewind)),
        "exit" | "quit" | "q" => UiAction::Exit,
        "clear" => UiAction::Clear,
        "context" => match args {
            "" => page(PageKind::Context),
            "drop" => UiAction::DropOutput,
            _ => usage("context"),
        },
        "usage" | "cost" => page(PageKind::Usage),
        "memory" => match args.split_once(' ') {
            None if args.is_empty() => page(PageKind::Memory),
            Some(("forget", title)) if !title.trim().is_empty() => {
                UiAction::ForgetFact(title.trim().to_string())
            }
            _ => usage("memory"),
        },
        "todo" | "todos" => page(PageKind::Todo),
        "debug" => page(PageKind::Debug),
        // Bare forms show the current settings through the /context note.
        "max-tokens" => match args {
            "" => UiAction::Context,
            text => match parse_tokens(text) {
                Some(tokens) if tokens >= MIN_CONTEXT_LIMIT => UiAction::SetContextLimit(tokens),
                Some(_) => UiAction::Notice(format!(
                    "the context limit must be at least {}",
                    teumi_view::compact_tokens(MIN_CONTEXT_LIMIT)
                )),
                None => usage("max-tokens"),
            },
        },
        "autocompact" => match args.to_ascii_lowercase().as_str() {
            "" => UiAction::Context,
            "on" => UiAction::SetAutoCompact { on: Some(true), percent: None },
            "off" => UiAction::SetAutoCompact { on: Some(false), percent: None },
            text => match text.trim_end_matches('%').trim().parse::<u8>() {
                // A percent turns it on as well: setting a trigger means wanting it.
                Ok(pct) if (1..=99).contains(&pct) => {
                    UiAction::SetAutoCompact { on: Some(true), percent: Some(pct) }
                }
                _ => usage("autocompact"),
            },
        },
        // Bare `/trim` shows the setting through the /context note.
        "trim" => match args.to_ascii_lowercase().as_str() {
            "" => UiAction::Context,
            "on" => UiAction::SetTrimOutput(true),
            "off" => UiAction::SetTrimOutput(false),
            _ => usage("trim"),
        },
        "theme" => match args {
            "" => UiAction::Nav(NavStep::OpenPicker(PickerKind::Theme)),
            name => match Choice::parse(name) {
                Some(choice) => UiAction::Nav(NavStep::SetTheme(choice)),
                None => usage("theme"),
            },
        },
        "build" => UiAction::SetPhase(Phase::Build),
        // Team mode runs on the server: the line goes out as the task and the
        // engine reads the `/team [N] <task>` form (a bare `/team` is usage).
        "team" if args.is_empty() => usage("team"),
        "team" => UiAction::Send(format!("/team {args}")),
        // `/fork` forks the tip; `/fork <n>` forks after user turn n. The
        // number is sent as is: the server refuses 0 and out-of-range turns.
        "fork" if args.is_empty() => UiAction::Fork(None),
        "fork" => match args.parse::<u32>() {
            Ok(turn) => UiAction::Fork(Some(turn)),
            Err(_) => usage("fork"),
        },
        "tasks" | "automations" => UiAction::Nav(NavStep::Open(Screen::Tasks)),
        "helpers" | "subagents" => UiAction::Nav(NavStep::OpenHelpers),
        "allow" | "deny" if args.is_empty() => {
            UiAction::Nav(NavStep::OpenToolList(word == "allow"))
        }
        "allow" => UiAction::AddToolRule { allow: true, tool: args.to_string() },
        "deny" => UiAction::AddToolRule { allow: false, tool: args.to_string() },
        "secret" | "secrets" => {
            let words: Vec<&str> = args.split_whitespace().collect();
            match words[..] {
                [] => UiAction::Nav(NavStep::OpenSecrets(None)),
                ["remove", name] => UiAction::ForgetSecret(name.to_string()),
                [name] => match teumi_types::secret::name_problem(name) {
                    Some(problem) => UiAction::Notice(problem),
                    None => UiAction::Nav(NavStep::OpenSecrets(Some(name.to_string()))),
                },
                // A value on the line would stay in the input history.
                _ => UiAction::Notice(SECRET_INLINE_NOTE.to_string()),
            }
        }
        // Bare `/worktree` opens the tasks screen; with a title it creates the task.
        "worktree" | "worktrees" if args.is_empty() => UiAction::Nav(NavStep::Open(Screen::Tasks)),
        "worktree" | "worktrees" => UiAction::CreateTask(args.to_string()),
        "share" | "publish" if args.is_empty() => UiAction::Share,
        "share" | "publish" => UiAction::ShareFile(args.to_string()),
        "remote-control" | "rc" if args.is_empty() => usage("remote-control"),
        "remote-control" | "rc" => UiAction::RemoteControl(args.to_string()),
        // Not a built-in. A project command or skill the server listed is a
        // task (the engine expands it); any other word is a typo, so it gets the local notice rather than a model turn.
        _ if commands.iter().any(|c| c.name == raw_word) => UiAction::Send(line.trim().to_string()),
        _ => UiAction::Notice(SLASH_UNKNOWN_LABEL.to_string()),
    }
}

fn page(page: PageKind) -> UiAction {
    UiAction::Nav(NavStep::OpenPage(page))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_unknown(action: &UiAction) -> bool {
        *action == UiAction::Notice(SLASH_UNKNOWN_LABEL.to_string())
    }

    /// The line a non-built-in `/word` sends as a task.
    fn sent(line: &str) -> UiAction {
        UiAction::Send(line.to_string())
    }

    #[test]
    fn every_table_command_is_mapped() {
        for spec in SLASH_COMMANDS {
            let action = run(&format!("/{}", spec.name));
            assert!(!is_unknown(&action), "table command /{} has no branch", spec.name);
        }
    }

    #[test]
    fn every_local_command_is_mapped() {
        for entry in local_entries() {
            assert!(!is_unknown(&run(&format!("/{}", entry.name))), "/{}", entry.name);
        }
    }

    #[test]
    fn auth_chatgpt_names_the_openai_compat_row() {
        assert_eq!(run("/auth chatgpt"), UiAction::Nav(NavStep::AuthFor("openai-compat".into())));
        assert_eq!(run("/auth anthropic"), UiAction::Nav(NavStep::AuthFor("anthropic".into())));
    }

    #[test]
    fn fork_takes_an_optional_turn() {
        assert_eq!(run("/fork"), UiAction::Fork(None));
        assert_eq!(run("/fork 2"), UiAction::Fork(Some(2)));
        // Zero and out-of-range turns are the server's to refuse, so they go out as numbers.
        assert_eq!(run("/fork 0"), UiAction::Fork(Some(0)));
        // Not a number: the usage line, nothing sent.
        assert!(matches!(run("/fork two"), UiAction::Notice(_)));
    }

    fn names(list: &[&str]) -> Vec<CommandWire> {
        list.iter().map(|s| CommandWire { name: s.to_string(), ..Default::default() }).collect()
    }

    #[test]
    fn a_listed_project_command_is_sent_and_an_unlisted_word_is_a_notice() {
        let known = names(&["deploy", "triage"]);
        assert_eq!(run_with("/deploy staging", &known), sent("/deploy staging"));
        assert_eq!(run_with("  /triage ", &known), sent("/triage"));
        // A typo reaches no model: it is the local notice.
        assert!(is_unknown(&run_with("/depoly staging", &known)));
        // Project command names are case-sensitive file names.
        assert!(is_unknown(&run_with("/Deploy", &known)));
    }

    #[test]
    fn an_old_server_lists_nothing_so_every_unknown_word_is_a_notice() {
        // A welcome without `commands` reads as an empty list.
        assert!(is_unknown(&run_with("/deploy", &[])));
        assert!(!is_exact_with("/deploy", &[]));
    }

    #[test]
    fn a_built_in_word_wins_over_a_project_command_of_the_same_name() {
        let known = names(&["help"]);
        assert_eq!(run_with("/help", &known), run("/help"));
        assert!(!matches!(run_with("/help", &known), UiAction::Send(_)));
    }

    #[test]
    fn project_commands_list_after_the_most_used_and_complete_with_args() {
        let known = names(&["deploy"]);
        let all = all_with(&known);
        let most = GROUPS[0].1.len();
        assert_eq!(all[most].name, "deploy");
        let deploy = &all[most];
        assert_eq!(deploy.usage, "/deploy [args]");
        assert_eq!(deploy.about, PROJECT_COMMAND_ABOUT);
        // The popup filters the merged list by prefix, project rows included.
        let rows: Vec<String> =
            suggestions_with("/dep", &known).iter().map(|e| e.name.to_string()).collect();
        assert_eq!(rows, vec!["deploy"]);
        // Exact match: Enter runs it instead of completing.
        assert!(is_exact_with("/deploy", &known));
        assert!(!is_exact_with("/depl", &known));
    }

    /// A new command needs a place: without one it would stand among the
    /// project's own.
    #[test]
    fn the_menu_opens_on_the_most_used_and_every_command_has_its_group() {
        let named: Vec<&str> = GROUPS.iter().flat_map(|(_, names)| names.iter().copied()).collect();
        for entry in all_with(&[]) {
            assert!(named.contains(&entry.name.as_ref()), "{} is in no group", entry.name);
        }
        for (at, name) in named.iter().enumerate() {
            assert!(!named[..at].contains(name), "{name} is in two groups");
        }
        let first: Vec<String> =
            suggestions_with("/", &[]).iter().take(3).map(|e| e.name.to_string()).collect();
        assert_eq!(first, ["plan", "model", "mode"]);
        // The same order among the names that begin alike.
        let re = suggestions_with("/re", &[]);
        assert_eq!((re[0].name.as_ref(), re[1].name.as_ref()), ("review", "rewind"));
    }

    #[test]
    fn enter_writes_a_command_that_needs_words_and_runs_the_others() {
        for name in ["rename", "subtask", "research", "loop", "team", "goal"] {
            assert!(needs_words(name), "{name}");
        }
        for name in ["model", "plan", "compact", "sessions", "autocompact", "cloud", "memory"] {
            assert!(!needs_words(name), "{name}");
        }
    }

    #[test]
    fn a_skill_shows_its_own_description_and_the_new_commands_run() {
        let skill = CommandWire { name: "ship".into(), summary: "Ships it.".into() };
        assert_eq!(suggestions_with("/ship", &[skill])[0].about, "Ships it.");
        assert_eq!(run("/style"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Style)));
        assert_eq!(run("/style Concise"), UiAction::SetStyle("Concise".into()));
        assert_eq!(run("/sync"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Sync)));
        assert_eq!(run("/rules"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Rules)));
        assert_eq!(run("/rules no TODOs"), UiAction::Nav(NavStep::Rule("no TODOs".into())));
        assert_eq!(run("/skills"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Skills)));
        assert_eq!(run("/reload"), UiAction::Reload);
        assert_eq!(run("/mcp"), run("/mcp "));
        assert_eq!(run("/mcp login  jira"), UiAction::Mcp(McpAction::Login, "jira".into()));
        assert_eq!(run("/mcp reconnect"), UiAction::Mcp(McpAction::Reconnect, "".into()));
        assert_eq!(run("/browser on"), UiAction::Mcp(McpAction::Browser, "on".into()));
        assert_eq!(run("/computer off"), UiAction::Mcp(McpAction::Computer, "off".into()));
    }

    #[test]
    fn the_recorded_list_is_set_and_cleared_as_one_snapshot_changes() {
        set_project_commands(&names(&["deploy"]));
        assert_eq!(project_commands(), names(&["deploy"]));
        set_project_commands(&[]);
        assert!(project_commands().is_empty());
    }

    #[test]
    fn the_listed_commands_are_unique() {
        let mut names: Vec<String> = all().iter().map(|e| e.name.to_string()).collect();
        let len = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), len);
    }

    #[test]
    fn a_shared_entry_wins_over_a_local_one_with_the_same_name() {
        let shared = [Entry {
            name: Cow::Borrowed("review"),
            usage: Cow::Borrowed("/review [focus]"),
            about: Cow::Borrowed("shared"),
        }];
        let local = [
            Entry {
                name: Cow::Borrowed("review"),
                usage: Cow::Borrowed("/review"),
                about: Cow::Borrowed("local"),
            },
            Entry {
                name: Cow::Borrowed("exit"),
                usage: Cow::Borrowed("/exit"),
                about: Cow::Borrowed("leave"),
            },
        ];
        let merged = merge(&shared, &local);
        let names: Vec<&str> = merged.iter().map(|e| e.name.as_ref()).collect();
        assert_eq!(names, vec!["review", "exit"]);
        assert_eq!(merged[0].about, "shared");
    }

    #[test]
    fn suggestions_never_show_a_name_twice() {
        let names: Vec<String> = suggestions_for("/").iter().map(|e| e.name.to_string()).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(names.len(), unique.len());
    }

    #[test]
    fn unknown_words_are_local_notices_unless_listed() {
        // Only a listed project command (`.claude/commands/<word>.md`) is sent;
        // the engine expands it at submit time. Any other word is a typo and
        // must not reach the model.
        let known = names(&["fix-bug"]);
        assert!(is_unknown(&run_with("/nope", &known)));
        assert_eq!(run_with("/fix-bug 123 now", &known), sent("/fix-bug 123 now"));
        assert!(is_unknown(&run_with("/fix-bugs 123", &known)));
        assert!(is_unknown(&run_with("/nope", &[])));
    }

    #[cfg(terminal)]
    #[test]
    fn everyday_commands_map_to_their_actions() {
        assert_eq!(run("/compact the retry bug"), UiAction::Compact("the retry bug".into()));
        assert_eq!(run("/compress"), UiAction::Compact(String::new()));
        assert_eq!(run("/switch opus"), run("/model opus"));
        assert_eq!(run("/copy"), UiAction::Copy { code: false });
        assert_eq!(run("/copy code"), UiAction::Copy { code: true });
        assert!(matches!(run("/copy all"), UiAction::Notice(s) if s.contains("/copy [code]")));
        assert_eq!(run("/export"), UiAction::Export(None));
        assert_eq!(run("/export my notes.md"), UiAction::Export(Some("my notes.md".into())));
        assert_eq!(run("/rename  Release plan "), UiAction::Rename("Release plan".into()));
        assert!(matches!(run("/rename"), UiAction::Notice(_)));
        assert_eq!(run("/pin"), UiAction::TogglePin);
        assert_eq!(run("/retry"), UiAction::Retry);
        assert_eq!(run("/alerts off"), UiAction::Alerts(Some(false)));
        assert_eq!(run("/autoretry off"), UiAction::Autoretry(Some(false)));
    }

    #[test]
    fn team_is_a_server_task_and_bare_team_shows_usage() {
        assert_eq!(run("/team 4 refactor the parser"), sent("/team 4 refactor the parser"));
        assert_eq!(run("/team fix it"), sent("/team fix it"));
        assert!(matches!(run("/team"), UiAction::Notice(s) if s.starts_with("use ")));
        assert!(is_exact("/team"));
    }

    #[test]
    fn model_bare_opens_the_picker_and_with_a_name_switches() {
        assert_eq!(run("/model"), UiAction::Nav(NavStep::Open(Screen::Models)));
        assert_eq!(
            run("/model claude-haiku-5-5"),
            UiAction::Nav(NavStep::SwitchModel("claude-haiku-5-5".into()))
        );
    }

    #[test]
    fn max_tokens_and_autocompact_parse_their_arguments() {
        assert_eq!(run("/max-tokens 500k"), UiAction::SetContextLimit(500_000));
        assert_eq!(run("/max-tokens 1M"), UiAction::SetContextLimit(1_000_000));
        assert_eq!(run("/max-tokens 1.5m"), UiAction::SetContextLimit(1_500_000));
        assert_eq!(run("/max-tokens 200_000"), UiAction::SetContextLimit(200_000));
        assert_eq!(run("/max-tokens"), UiAction::Context);
        assert!(matches!(run("/max-tokens 100"), UiAction::Notice(n) if n.contains("at least 8k")));
        assert!(matches!(run("/max-tokens lots"), UiAction::Notice(_)));
        assert_eq!(run("/autocompact"), UiAction::Context);
        assert_eq!(
            run("/autocompact off"),
            UiAction::SetAutoCompact { on: Some(false), percent: None }
        );
        assert_eq!(
            run("/autocompact ON"),
            UiAction::SetAutoCompact { on: Some(true), percent: None }
        );
        assert_eq!(
            run("/autocompact 90%"),
            UiAction::SetAutoCompact { on: Some(true), percent: Some(90) }
        );
        assert!(matches!(run("/autocompact 100"), UiAction::Notice(_)));
        assert_eq!(run("/trim"), UiAction::Context);
        assert_eq!(run("/trim OFF"), UiAction::SetTrimOutput(false));
        assert_eq!(run("/trim on"), UiAction::SetTrimOutput(true));
        assert!(matches!(run("/trim maybe"), UiAction::Notice(_)));
        assert!(matches!(run("/autocompact 0"), UiAction::Notice(_)));
        assert_eq!(parse_tokens("0"), None);
        assert_eq!(parse_tokens("-5k"), None);
    }

    #[test]
    fn theme_bare_opens_the_picker_and_a_name_applies_it() {
        assert_eq!(run("/theme"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Theme)));
        assert_eq!(run("/theme dark"), UiAction::Nav(NavStep::SetTheme(Choice::Dark)));
        assert_eq!(run("/theme Oculus Light"), UiAction::Nav(NavStep::SetTheme(Choice::Light)));
        assert_eq!(run("/theme system"), UiAction::Nav(NavStep::SetTheme(Choice::System)));
        assert!(matches!(run("/theme dracula"), UiAction::Notice(_)));
    }

    #[test]
    fn reasoning_and_thinking_both_toggle_the_reasoning_tail() {
        assert_eq!(run("/reasoning"), UiAction::ToggleReasoning);
        assert_eq!(run("/thinking"), UiAction::ToggleReasoning);
    }

    #[test]
    fn the_picker_commands_open_their_pickers_and_their_arguments_apply_directly() {
        assert_eq!(run("/mode"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Mode)));
        assert_eq!(run("/sandbox"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Sandbox)));
        assert_eq!(run("/effort"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Effort)));
        assert_eq!(run("/agent"), UiAction::Nav(NavStep::OpenPicker(PickerKind::Agent)));
        assert_eq!(run("/mode yolo"), UiAction::SetApprovalMode(ApprovalModeWire::ApproveAll));
        assert_eq!(run("/effort high"), UiAction::SetEffort(Some(Effort::High)));
        assert_eq!(run("/agent reviewer"), UiAction::SetPersona("reviewer".to_string()));
    }

    #[cfg(terminal)]
    #[test]
    fn local_commands_map_to_their_actions() {
        assert_eq!(run("/compact"), UiAction::Compact(String::new()));
        assert_eq!(run("/new"), UiAction::NewSession);
        assert_eq!(run("/settings"), UiAction::Nav(NavStep::Open(Screen::Settings)));
        assert_eq!(run("/mode yolo"), UiAction::SetApprovalMode(ApprovalModeWire::ApproveAll));
        assert_eq!(run("/effort max"), UiAction::SetEffort(Some(Effort::Max)));
        assert_eq!(run("/build"), UiAction::SetPhase(Phase::Build));
        assert_eq!(run("/exit"), UiAction::Exit);
        assert_eq!(run("/clear"), UiAction::Clear);
        assert_eq!(run("/q"), UiAction::Exit);
        assert_eq!(run("/restart"), UiAction::Restart { now: false });
        assert_eq!(run("/restart now"), UiAction::Restart { now: true });
        assert_eq!(run("/login"), UiAction::Nav(NavStep::Open(Screen::Auth)));
        assert_eq!(run("/auth add"), UiAction::Nav(NavStep::Open(Screen::Auth)));
        assert_eq!(run("/auth openai"), UiAction::Nav(NavStep::AuthFor("openai".into())));
        assert_eq!(run("/secret"), UiAction::Nav(NavStep::OpenSecrets(None)));
        assert_eq!(
            run("/secret DEPLOY_TOKEN"),
            UiAction::Nav(NavStep::OpenSecrets(Some("DEPLOY_TOKEN".into())))
        );
        assert_eq!(run("/secret remove X"), UiAction::ForgetSecret("X".into()));
        for refused in ["/secret DEPLOY_TOKEN hunter2", "/secret PATH", "/secret A=hunter2"] {
            assert!(matches!(run(refused), UiAction::Notice(_)), "{refused}");
        }
        assert_eq!(run("/allow"), UiAction::Nav(NavStep::OpenToolList(true)));
        assert_eq!(run("/deny"), UiAction::Nav(NavStep::OpenToolList(false)));
        assert_eq!(run("/sandbox bubblewrap"), UiAction::SetSandbox(SandboxPolicy::Bubblewrap));
        assert_eq!(run("/sandbox bwrap"), UiAction::SetSandbox(SandboxPolicy::Bubblewrap));
        assert_eq!(run("/rc ws://x"), UiAction::RemoteControl("ws://x".into()));
        assert_eq!(run("/goal ship it"), UiAction::Send("/goal ship it".into()));
        assert_eq!(run("/goal off"), UiAction::SetGoal(String::new()));
        assert_eq!(run("/goal"), UiAction::ShowGoal);
        assert_eq!(run("/review plan the undo"), UiAction::Send("/review plan the undo".into()));
        assert_eq!(run("/agent reviewer"), UiAction::SetPersona("reviewer".into()));
        assert_eq!(run("/review"), UiAction::Review(String::new()));
        assert_eq!(run("/changelog"), UiAction::Nav(NavStep::OpenPage(PageKind::ReleaseNotes)));
        assert_eq!(run("/feedback it hangs"), UiAction::Nav(NavStep::Feedback("it hangs".into())));
        assert!(matches!(run("/feedback"), UiAction::Notice(_)));
        assert_eq!(run("/context"), page(PageKind::Context));
        assert_eq!(run("/context drop"), UiAction::DropOutput);
        assert_eq!(run("/memory forget build notes"), UiAction::ForgetFact("build notes".into()));
        for unclear in ["/memory forget", "/memory x", "/context all"] {
            assert!(matches!(run(unclear), UiAction::Notice(_)), "{unclear}");
        }
        assert_eq!(run("/diff main"), UiAction::Nav(NavStep::OpenDiff("main".into())));
        assert_eq!(run("/learn Fix Parser"), UiAction::Send("/learn Fix Parser".into()));
        assert_eq!(run("/code-review security 12"), UiAction::Review("security 12".into()));
        assert_eq!(run("/plan add tests"), UiAction::Plan(plan_task("add tests")));
        assert_eq!(run("/plan"), UiAction::SetPhase(Phase::Plan));
        assert_eq!(run("/btw why"), UiAction::AskSide("why".into()));
        assert_eq!(run("/btw"), UiAction::ShowSide(true));
        assert_eq!(run("/loop x3 go"), UiAction::Timer(true, "x3 go".into()));
        assert_eq!(run("/schedule 9am go"), UiAction::Timer(false, "9am go".into()));
        assert_eq!(run("/subtask fix it"), UiAction::Subtask("fix it".into()));
        assert_eq!(
            run("/research why is it blue?"),
            UiAction::Workflow("research why is it blue?".into())
        );
        assert_eq!(run("/workflow a b"), UiAction::Workflow("a b".into()));
        assert_eq!(run("/cloud"), UiAction::Nav(NavStep::OpenPage(PageKind::Cloud)));
        assert_eq!(run("/cloud move"), UiAction::Cloud("move".into()));
        assert!(matches!(run("/research"), UiAction::Notice(_)));
        assert!(matches!(run("/subtask"), UiAction::Notice(_)));
        assert_eq!(run("/handoff"), UiAction::Handoff(None));
        assert_eq!(run("/handoff the UI"), UiAction::Handoff(Some("the UI".into())));
        assert_eq!(run("/move ../my app"), UiAction::Move("../my app".into()));
        assert_eq!(run("/cd -"), UiAction::Move("-".into()));
        assert_eq!(run("/move"), UiAction::Move(String::new()));
        assert_eq!(run("/pause"), UiAction::Pause);
        assert_eq!(run("/remote-control ws://x"), UiAction::RemoteControl("ws://x".into()));
        assert_eq!(run("/automations"), UiAction::Nav(NavStep::Open(Screen::Tasks)));
        assert_eq!(run("/tasks"), UiAction::Nav(NavStep::Open(Screen::Tasks)));
        assert_eq!(run("/worktree"), UiAction::Nav(NavStep::Open(Screen::Tasks)));
        assert_eq!(run("/worktree fix parser"), UiAction::CreateTask("fix parser".into()));
    }

    #[test]
    fn bad_arguments_show_the_usage_line() {
        assert_eq!(run("/mode maybe"), UiAction::Notice("use /mode [ask|yolo|plan|deny]".into()));
        assert!(matches!(run("/remote-control"), UiAction::Notice(s) if s.starts_with("use ")));
    }

    #[test]
    fn typing_co_suggests_compact_and_completion_keeps_the_word() {
        let names: Vec<String> =
            suggestions_for("/co").iter().map(|e| e.name.to_string()).collect();
        // The names first, then /review (code-review) and /usage (cost).
        assert_eq!(names, vec!["compact", "copy", "context", "computer", "review", "usage"]);
        assert_eq!(complete_text("model"), "/model ");
        assert_eq!(complete_text("help"), "/help");
    }

    #[test]
    fn a_command_is_found_by_another_name_and_by_what_it_does() {
        let found = |text: &str| -> Vec<String> {
            suggestions_with(text, &[]).iter().map(|e| e.name.to_string()).collect()
        };
        assert_eq!(found("/und"), ["rewind"]);
        assert_eq!(found("/cos"), ["usage"]);
        assert!(is_exact("/cost") && is_exact("/undo"));
        assert_eq!(found("/permissions"), ["mode"]);
        assert!(found("/token").contains(&"usage".to_string()));
        assert!(found("/workflow").iter().all(|name| name == "workflow"), "a name is enough");
        assert!(fits_none("/zzzz") && !fits_none("/zz") && !fits_none("/etc/hosts"));
        // Too short to search, and nothing at all.
        assert!(found("/zz").is_empty() && found("/zzzz").is_empty());
    }

    #[test]
    fn arguments_close_the_list_and_exact_words_are_marked() {
        assert!(suggestions_for("/model x").is_empty());
        assert!(suggestions_for("hello").is_empty());
        assert!(is_exact("/help"));
        assert!(!is_exact("/he"));
    }
}
