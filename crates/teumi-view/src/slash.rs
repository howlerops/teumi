//! The shared slash-command table (2026-11-11): one canonical list the
//! TUI, desktop GUI, and the web/mobile shell all serve. The names and
//! wordings are the contract (AGENTS.md parity): each client implements
//! what its surface can do and renders `/help` from the same strings,
//! so a command typed on any client means the same thing.
//!
//! The rows follow the old TUI's `SlashCommand::CATALOG`
//! (crates/modron-tui/src/lib.rs). Its "alias of" rows are carried in
//! [`SlashSpec::aliases`]; the TUI-only words are listed, with reasons, in
//! the test `every_tui_catalog_command_is_shared_or_tui_only`.
//!
//! The canned task text that `/plan <task>` and `/learn`
//! submit also lives here, so every client sends the same words.

/// One slash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SlashSpec {
    /// The word after `/` (no slash, no args). The canonical name.
    pub name: &'static str,
    /// Usage line, e.g. `/mode [ask|yolo|deny]`.
    pub usage: &'static str,
    /// One-line description (the shared copy clients render verbatim).
    pub about: &'static str,
    /// Other words that run this command (the old TUI's "alias of" rows),
    /// e.g. `exit` has `quit` and `q`. Empty for most commands.
    pub aliases: &'static [&'static str],
    /// What carries the effect.
    pub scope: Scope,
}

/// Where a command's effect lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Mutates the session over the wire (config, fork, tasks).
    Session,
    /// A one-shot server request (publish a page, open a tunnel).
    Server,
    /// Pure client UI (open settings, show help).
    Client,
}

pub const SLASH_COMMANDS: &[SlashSpec] = &[
    SlashSpec {
        name: "model",
        usage: "/model [name]",
        about: "switch the model for this session by any part of its name; bare opens the picker",
        aliases: &["switch"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "mode",
        usage: "/mode [ask|yolo|plan|deny]",
        about: "what it may do: ask you first, work without asking, plan first, or only read (permissions)",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "sandbox",
        usage: "/sandbox [off|seatbelt|bwrap]",
        about: "keep commands inside this folder (seatbelt on a Mac, bwrap on Linux), or off",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "new",
        usage: "/new",
        about: "start a fresh chat",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "sessions",
        usage: "/sessions",
        about: "your earlier chats",
        aliases: &[],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "rename",
        usage: "/rename <title>",
        about: "name this session",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "pin",
        usage: "/pin",
        about: "keep this session at the top of the list, or let it go again",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "retry",
        usage: "/retry",
        about: "go on with the last turn after it failed or was interrupted",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "rewind",
        usage: "/rewind",
        about: "go back to before one of your messages (conversation, files or both), or to a branch you left",
        aliases: &["undo", "tree"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "fork",
        usage: "/fork [turn]",
        about: "copy this chat, whole or up to one of your messages; /sessions has the copy, and you stay in this one",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "move",
        usage: "/move [folder | -]",
        about: "go on with this chat in another folder or worktree; - goes back, bare says where it is",
        aliases: &["cd"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "tasks",
        usage: "/tasks",
        about: "all that runs beside the chat: commands, work in its own copy of the folder, loops, schedules, automations; see, stop, merge, add",
        aliases: &["automations"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "helpers",
        usage: "/helpers",
        about: "every helper: what it does now, its time and tokens; pick one for its steps",
        aliases: &["subagents"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "worktree",
        usage: "/worktree [title]",
        about: "have a task done in its own copy of the folder; bare opens /tasks",
        aliases: &["worktrees"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "compact",
        usage: "/compact [focus]",
        about: "make room: sum up the older messages now; a focus says what to keep in detail",
        aliases: &["compress"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "copy",
        usage: "/copy [code]",
        about: "copy the last answer, or its last code block, to the clipboard",
        aliases: &[],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "export",
        usage: "/export [file]",
        about: "save this session as a Markdown file",
        aliases: &[],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "autocompact",
        usage: "/autocompact [on|off|<percent>]",
        about: "make room by itself once the context reaches a percent of the window (default 80); bare shows it",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "trim",
        usage: "/trim [on|off]",
        about: "trim noisy command output (git, cargo, tests, installs, docker) before the model reads it; bare shows it",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "max-tokens",
        usage: "/max-tokens [tokens]",
        about: "how much context to use from the next message on, like 500k or 1m; bare shows it",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "effort",
        usage: "/effort [low|medium|high|xhigh|max|off]",
        about: "how hard it thinks, from the next message; off leaves it to the model",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "reasoning",
        usage: "/reasoning",
        about: "show or hide what the model thinks",
        aliases: &["thinking"],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "goal",
        usage: "/goal [what is to be true | off]",
        about: "work until it is true and a reviewer agrees; bare: which goal is set",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "guided-goal",
        usage: "/guided-goal [rough idea]",
        about: "a few questions, then a goal with a check that a long run works toward",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "plan",
        usage: "/plan [task]",
        about: "plan first and change nothing until you say so; with a task, plan it now",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "build",
        usage: "/build",
        about: "stop planning: it may change files again",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "team",
        usage: "/team [N] <task>",
        about: "split the task across N workers at once (default 3, max 5), then merge, check and fix; commits to your branch",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "btw",
        usage: "/btw [question]",
        about: "ask on the side: answered from the conversation, never part of it; bare reopens it",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "subtask",
        usage: "/subtask <task>",
        about: "a copy of the agent that knows the conversation does this in the background",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "workflow",
        usage: "/workflow [name] [what to give it]",
        about: "run a script that drives many agents, in the background; bare lists them",
        aliases: &["workflows"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "new-workflow",
        usage: "/new-workflow <what it should do>",
        about: "have the agent write a workflow of your own",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "research",
        usage: "/research <question>",
        about: "answer it from many web sources, checked against each other, as a report in research/",
        aliases: &["deep-research"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "recap",
        usage: "/recap",
        about: "where the conversation stands, in one sentence",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "handoff",
        usage: "/handoff [focus]",
        about: "go on in a fresh session that starts from a summary of this one; its loop or schedule goes along",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "pause",
        usage: "/pause",
        about: "hold the agent and its sub-agents before their next step; again lets them go on",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "loop",
        usage: "/loop [5m] [x10] <what to do> [until `<command>`]",
        about: "do it again and again until the command succeeds; bare shows it in /tasks, off stops it",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "schedule",
        usage: "/schedule <30m|17:30|daily 9:00|reset> <what to do>",
        about: "do it at a time, or when the rate limit ends (reset); bare shows it in /tasks, off removes it",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "review",
        usage: "/review [plan | security] [pull request, branch or commit]",
        about: "a reviewer in a fresh context ranks what is wrong; bare: the uncommitted changes, or the branch; plan: the plan is read and updated",
        aliases: &["code-review"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "release-notes",
        usage: "/release-notes",
        about: "what the latest versions of Teumi changed",
        aliases: &["changelog"],
        scope: Scope::Server,
    },
    SlashSpec {
        name: "feedback",
        usage: "/feedback <text>",
        about: "tell Teumi's makers: looks for an issue like it first, and posts only what you pick",
        aliases: &[],
        scope: Scope::Server,
    },
    SlashSpec {
        name: "diff",
        usage: "/diff [pull request, branch or commit]",
        about: "read a change here, pin notes on its lines and send them; bare: the uncommitted changes, or the branch",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "init",
        usage: "/init [what to add]",
        about: "write AGENTS.md for this repo, or bring it up to date; asks before each write",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "learn",
        usage: "/learn [title]",
        about: "turn what worked in this session into a skill for next time",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "agent",
        usage: "/agent [name]",
        about: "work as another persona, like a reviewer or a planner; bare lists them",
        aliases: &["persona", "agents"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "style",
        usage: "/style [name]",
        about: "how answers are written: concise, explanatory, learning or your own; bare lists them",
        aliases: &["output-style"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "skills",
        usage: "/skills",
        about: "what each skill costs, and which ones the model may use",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "rules",
        usage: "/rules [what the rule is]",
        about: "house rules the agent hears when it breaks them; words make a new one",
        aliases: &["rule"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "sync",
        usage: "/sync",
        about: "use the skills, commands and MCP servers of your other coding agents",
        aliases: &["import"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "reload",
        usage: "/reload",
        about: "read config, agents, skills and MCP servers again without a restart",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "allow",
        usage: "/allow [tool]",
        about: "a tool that never has to ask, by its name; bare lists them",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "deny",
        usage: "/deny [tool]",
        about: "a tool it may never use, by its name; bare lists them",
        aliases: &[],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "secret",
        usage: "/secret [name]",
        about: "give commands a value the agent never sees (bare: list)",
        aliases: &["secrets"],
        scope: Scope::Session,
    },
    SlashSpec {
        name: "share",
        usage: "/share [file]",
        about: "publish a page of the project (.html, .md), or the transcript, on the web",
        aliases: &["publish"],
        scope: Scope::Server,
    },
    SlashSpec {
        name: "remote-control",
        usage: "/remote-control <bridge-url>",
        about: "watch and drive this chat from another device, through a bridge",
        aliases: &["rc"],
        scope: Scope::Server,
    },
    SlashSpec {
        name: "auth",
        usage: "/auth",
        about: "your AI accounts: a subscription or an API key",
        aliases: &["login"],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "settings",
        usage: "/settings",
        about: "everything you can set, in one list",
        aliases: &[],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "help",
        usage: "/help",
        about: "the keys and all commands",
        aliases: &["?"],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "exit",
        usage: "/exit",
        about: "quit this client (the session keeps running on the server)",
        aliases: &["quit", "q"],
        scope: Scope::Client,
    },
];

/// Commands only the NSH app (`app/`) serves, in its popup's order after
/// the shared table. They are kept out of [`SLASH_COMMANDS`] because every
/// client lists that table, and these act on the app's own view. The copy
/// lives here so no client retypes it.
pub const APP_COMMANDS: &[SlashSpec] = &[
    SlashSpec {
        name: "clear",
        usage: "/clear",
        about: "clear the transcript view (nothing is sent)",
        aliases: &[],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "context",
        usage: "/context [drop]",
        about: "what fills the context; drop: take old tool output out, no model call",
        aliases: &[],
        scope: Scope::Client,
    },
    SlashSpec {
        name: "theme",
        usage: "/theme [dark|light|system]",
        about: "dark, light or the terminal's own; bare picks",
        aliases: &[],
        scope: Scope::Client,
    },
];

/// `/cloud`: the owner's Cloud screen, offered by the app's web target only
/// (AGENTS.md divergence table, cloud runs).
pub const CLOUD_COMMAND: SlashSpec = SlashSpec {
    name: "cloud",
    usage: "/cloud",
    about: "cloud runs: github accounts, runs",
    aliases: &[],
    scope: Scope::Client,
};

/// Slash names only, canonical names only (for parsers). Aliases are
/// reached through [`slash_lookup`].
pub fn slash_names() -> Vec<&'static str> {
    SLASH_COMMANDS.iter().map(|c| c.name).collect()
}

/// The `/help` body, as `usage - about` lines (shared copy).
pub fn slash_help_lines() -> Vec<String> {
    SLASH_COMMANDS
        .iter()
        .map(|c| format!("{} - {}", c.usage, c.about))
        .collect()
}

/// Look up a command by the word after the slash, canonical name or alias.
pub fn slash_lookup(name: &str) -> Option<&'static SlashSpec> {
    SLASH_COMMANDS
        .iter()
        .find(|c| c.name == name || c.aliases.contains(&name))
}

/// Completion candidates for a typed `/token` (prefix match against the
/// name or any alias - the desktop's original semantics; canonical table
/// order). Each command appears once, under its canonical name, even when
/// both the name and an alias match the prefix.
pub fn suggestions(token: &str) -> Vec<&'static str> {
    let token = token.trim_start_matches('/').to_lowercase();
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&token) || c.aliases.iter().any(|a| a.starts_with(&token)))
        .map(|c| c.name)
        .collect()
}

// ---------------------------------------------------------------------------
// Canned task text. One home for the words the old TUI submitted
// (crates/modron-tui/src/lib.rs, `SlashCommand::{CodeReview, Btw, Plan,
// Learn}` arms, roughly lines 2570-2715). The old TUI's em dashes are
// written as `\u{2014}` so this source stays plain ASCII; the strings are
// byte-identical to the TUI's.
// ---------------------------------------------------------------------------

/// The suffix `/plan <task>` appends to the task.
pub use teumi_types::PLAN_SUFFIX;

/// `/plan <task>`: the task with the plan-first suffix.
pub fn plan_task(task: &str) -> String {
    format!("{task}\n\n{PLAN_SUFFIX}")
}

/// What `/retry` says when the last turn finished.
pub const RETRY_NOTHING: &str = "nothing to retry: the last turn finished";

/// What `/retry` says during a turn.
pub const RETRY_RUNNING: &str = "a turn is running: stop it first (Esc), then /retry";

/// `/retry`: go on with the last request after a failed or interrupted turn.
/// The request is repeated, so model routing and the finish check see it;
/// what the turn already did is in the history.
pub fn retry_task(request: &str) -> String {
    format!(
        "{} The last turn stopped before it finished. Go on from where it stopped; do not redo \
         finished work. The request was:\n\n{request}",
        teumi_types::RETRY_PREFIX
    )
}

/// The skill-name slug `/learn` uses: ASCII letters and digits lowercased,
/// runs of anything else collapsed to one dash, trimmed, at most 48 chars.
pub fn skill_slug(text: &str) -> String {
    let mut out = String::new();
    for ch in text.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(48).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command name the old TUI's `SlashCommand::CATALOG` lists, with
    /// aliases, as literal copies (crates/modron-tui/src/lib.rs lines
    /// 184-219). teumi-view cannot import the frozen TUI crate.
    const TUI_CATALOG: &[&str] = &[
        "help",
        "?",
        "exit",
        "quit",
        "q",
        "clear",
        "compact",
        "compress",
        "model",
        "context",
        "sessions",
        "sandbox",
        "reasoning",
        "thinking",
        "btw",
        "agent",
        "persona",
        "allow",
        "deny",
        "mode",
        "tasks",
        "worktree",
        "worktrees",
        "issues",
        "fork",
        "plan",
        "review",
        "code-review",
        "goal",
        "learn",
        "theme",
        "auth",
        "login",
        "settings",
        "new",
        "share",
        "publish",
        "remote-control",
        "rc",
        "automations",
    ];

    /// The TUI's alias rows ("alias of /X"), as literal copies of the same
    /// CATALOG lines: (alias, canonical name).
    const TUI_ALIASES: &[(&str, &str)] = &[
        ("?", "help"),
        ("quit", "exit"),
        ("q", "exit"),
        ("compress", "compact"),
        ("thinking", "reasoning"),
        ("persona", "agent"),
        ("worktrees", "worktree"),
        ("code-review", "review"),
        ("login", "auth"),
        ("publish", "share"),
        ("rc", "remote-control"),
    ];

    /// Words the old TUI serves only in-process. Each needs a reason; the
    /// test checks none of them is in the shared table.
    const TUI_ONLY: &[(&str, &str)] = &[
        (
            "clear",
            "clears the terminal scrollback; a view action of the alt-screen TUI only",
        ),
        (
            "context",
            "prints the local token total; every client shows cumulative tokens in its status surface (invariant 4), so no command is needed",
        ),
        (
            "theme",
            "switches ratatui palette themes; desktop and mobile follow system appearance (AGENTS.md divergence table, Theming)",
        ),
        (
            "issues",
            "reads the TUI's project issue store through its run loop; no protocol frame or other client serves it yet",
        ),
    ];

    #[test]
    fn table_is_sorted_and_unique() {
        let mut names: Vec<&str> = slash_names();
        let len = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), len, "duplicate slash names");
    }

    #[test]
    fn lookup_and_help_agree() {
        let model = slash_lookup("model").expect("model command");
        assert!(model.usage.contains("/model"));
        let lines = slash_help_lines();
        assert_eq!(lines.len(), SLASH_COMMANDS.len());
        assert!(lines.iter().any(|l| l.contains("opens the picker")));
    }

    #[test]
    fn no_two_commands_share_a_name() {
        let mut names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "two commands share a name");
        // Every usage line leads with its own name, so `/help` never lists
        // one command under another's word.
        for spec in SLASH_COMMANDS {
            assert!(
                spec.usage.starts_with(&format!("/{}", spec.name)),
                "usage {:?} does not lead with /{}",
                spec.usage,
                spec.name
            );
        }
    }

    #[test]
    fn no_name_or_alias_is_shared_between_commands() {
        let mut words: Vec<&str> = Vec::new();
        for spec in SLASH_COMMANDS {
            words.push(spec.name);
            words.extend_from_slice(spec.aliases);
        }
        let total = words.len();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), total, "a name or alias is used twice");
        for spec in SLASH_COMMANDS {
            for alias in spec.aliases {
                assert!(
                    !SLASH_COMMANDS.iter().any(|c| c.name == *alias),
                    "alias {alias:?} equals a command name"
                );
            }
        }
    }

    #[test]
    fn every_alias_resolves_to_its_command() {
        for spec in SLASH_COMMANDS {
            assert_eq!(slash_lookup(spec.name), Some(spec), "name /{}", spec.name);
            for alias in spec.aliases {
                assert_eq!(slash_lookup(alias), Some(spec), "alias /{alias}");
            }
        }
        assert!(slash_lookup("nope").is_none());
    }

    #[test]
    fn aliases_match_the_old_tui_alias_rows() {
        for (alias, canonical) in TUI_ALIASES {
            let spec = slash_lookup(alias).unwrap_or_else(|| panic!("/{alias} missing"));
            assert_eq!(spec.name, *canonical, "/{alias} should run /{canonical}");
        }
    }

    #[test]
    fn every_tui_catalog_command_is_shared_or_tui_only() {
        for word in TUI_CATALOG {
            let shared = slash_lookup(word).is_some();
            let tui_only = TUI_ONLY.iter().any(|(name, _)| name == word);
            assert!(
                shared || tui_only,
                "/{word} is in the TUI CATALOG but neither shared nor TUI_ONLY"
            );
        }
        for (name, reason) in TUI_ONLY {
            assert!(!reason.is_empty(), "/{name} has no reason");
            assert!(
                slash_lookup(name).is_none(),
                "/{name} is in TUI_ONLY but also in the shared table"
            );
        }
    }

    #[test]
    fn new_remote_commands_lookup_with_scope_and_usage() {
        let cases: &[(&str, &str, Scope)] = &[
            ("sessions", "/sessions", Scope::Client),
            ("compact", "/compact [focus]", Scope::Session),
            (
                "autocompact",
                "/autocompact [on|off|<percent>]",
                Scope::Session,
            ),
            ("max-tokens", "/max-tokens [tokens]", Scope::Session),
            ("trim", "/trim [on|off]", Scope::Session),
            (
                "effort",
                "/effort [low|medium|high|xhigh|max|off]",
                Scope::Session,
            ),
            ("plan", "/plan [task]", Scope::Session),
            ("build", "/build", Scope::Session),
            ("team", "/team [N] <task>", Scope::Session),
        ];
        for (name, usage, scope) in cases {
            let spec = slash_lookup(name).unwrap_or_else(|| panic!("/{name} missing"));
            assert_eq!(spec.usage, *usage, "usage for /{name}");
            assert_eq!(spec.scope, *scope, "scope for /{name}");
            assert!(!spec.about.is_empty(), "/{name} has no description");
            assert!(
                slash_help_lines().iter().any(|l| l.starts_with(usage)),
                "/{name} missing from /help"
            );
        }
        assert!(slash_lookup("nope").is_none());
    }

    #[test]
    fn suggestions_complete_the_new_commands() {
        assert_eq!(suggestions("/sess"), vec!["sessions"]);
        assert_eq!(suggestions("com"), vec!["compact"]);
        assert_eq!(suggestions("/eff"), vec!["effort"]);
        assert_eq!(suggestions("/pl"), vec!["plan"]);
        assert_eq!(suggestions("/bu"), vec!["build"]);
        assert_eq!(suggestions("/te"), vec!["team"]);
        // Shared prefixes keep canonical table order.
        assert_eq!(
            suggestions("/s"),
            vec![
                "model", "sandbox", "sessions", "helpers", "subtask", "schedule", "style",
                "skills", "sync", "secret", "share", "settings"
            ]
        );
        assert!(suggestions("/zzz").is_empty());
        assert_eq!(suggestions("").len(), SLASH_COMMANDS.len());
    }

    #[test]
    fn suggestions_match_aliases_and_return_each_command_once() {
        // Name and alias both match the prefix: one canonical row.
        assert_eq!(suggestions("/co"), vec!["compact", "copy", "review"]);
        assert_eq!(suggestions("/compr"), vec!["compact"]);
        assert_eq!(suggestions("/comp"), vec!["compact"]);
        assert_eq!(suggestions("/exit"), vec!["exit"]);
        // Alias-only prefixes return the canonical name.
        assert_eq!(suggestions("/th"), vec!["reasoning"]);
        assert_eq!(suggestions("/per"), vec!["agent"]);
        assert_eq!(suggestions("/pub"), vec!["share"]);
        assert_eq!(suggestions("/rc"), vec!["remote-control"]);
        assert_eq!(suggestions("/log"), vec!["auth"]);
        assert_eq!(suggestions("/code"), vec!["review"]);
        assert_eq!(suggestions("/workt"), vec!["worktree"]);
        assert_eq!(suggestions("/q"), vec!["exit"]);
        assert_eq!(suggestions("?"), vec!["help"]);
        // Every command appears at most once for the empty token.
        let all = suggestions("");
        let mut unique = all.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), all.len());
    }

    #[test]
    fn canned_prompts_match_the_old_tui_text() {
        // Literal copies of the old TUI's task text (crates/modron-tui/src/
        // lib.rs, Plan / Learn arms, ~2570-2715).
        assert_eq!(
            plan_task("add tests"),
            "add tests\n\n(Plan first: produce a concrete, step-by-step plan with file references. Do NOT edit any files yet \u{2014} wait for approval.)"
        );
        assert_eq!(
            teumi_types::typed_task(&plan_task("add tests")),
            "add tests"
        );
        assert_eq!(skill_slug("  a -- b  "), "a-b");
        assert_eq!(skill_slug(&"x".repeat(80)).len(), 48);
    }
}
