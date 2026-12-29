//! `/report` and `teumi report`: how the last week's work went, from the saved
//! sessions on this machine. No model reads them unless the user asks for its
//! advice, and then it gets this page, not the sessions.

use std::collections::{BTreeMap, HashMap};

use teumi_core::{SessionEvent, SessionId, SessionStore};
use teumi_types::Timestamp;
use teumi_view::{sanitize_display, short};

use crate::pages::table;
use crate::usage::{cost_text, Spend};

const DAYS: i64 = 7;
/// Sessions read, the newest first.
const SESSIONS: usize = 300;
/// Rows of one list.
const ROWS: usize = 6;
/// Characters of a title, a message or an error shown.
const CHARS: usize = 70;
/// What has to happen this often before the page brings it up.
const OFTEN: usize = 3;
/// Uses of a command before its failures say something.
const TRIED: usize = 5;

/// Programs whose first word alone says little (`cargo test`, `git push`).
const TWO_WORDS: &[&str] = &[
    "cargo", "git", "npm", "pnpm", "yarn", "bun", "go", "docker", "make", "gh", "uv", "dotnet",
    "mix", "just",
];

/// How often something was done, and how often it failed.
#[derive(Clone, Copy, Default)]
struct Tries {
    all: usize,
    failed: usize,
}

impl Tries {
    fn add(&mut self, failed: bool) {
        self.all += 1;
        self.failed += usize::from(failed);
    }
}

/// What is counted over the sessions.
#[derive(Default)]
struct Week {
    spend: Spend,
    messages: usize,
    tools: BTreeMap<String, Tries>,
    commands: BTreeMap<String, Tries>,
    errors: BTreeMap<String, usize>,
    refused: BTreeMap<String, usize>,
    files: BTreeMap<String, usize>,
    /// The user's messages as compared, with the first one's words.
    asked: BTreeMap<String, (usize, String)>,
    /// Runs by how they ended, where a limit ended them.
    limits: BTreeMap<String, usize>,
    /// The project's own check at the end of a run.
    checks: Tries,
    compactions: usize,
}

impl Week {
    fn read(&mut self, events: &[SessionEvent]) {
        self.spend.add(events);
        for event in events {
            match event {
                SessionEvent::Task { text, .. } => self.message(text),
                SessionEvent::Compaction { .. } => self.compactions += 1,
                _ => {}
            }
        }
        self.work(events);
    }

    /// What was done, by whomever.
    fn work(&mut self, events: &[SessionEvent]) {
        // What each open tool call is: its tool, and a shell command's program.
        let mut calls: HashMap<&str, (&str, Option<String>)> = HashMap::new();
        for event in events {
            match event {
                SessionEvent::Message { message, .. } => {
                    for call in &message.tool_calls {
                        let command = call.arguments.get("command").and_then(|c| c.as_str());
                        let program = command.filter(|_| call.name == "bash").and_then(program);
                        calls.insert(&call.id, (&call.name, program));
                    }
                }
                SessionEvent::ToolResult { call_id, outcome } => {
                    if let Some((tool, program)) = calls.remove(call_id.as_str()) {
                        self.result(tool, program, outcome.is_error, &outcome.content);
                    }
                }
                SessionEvent::Checkpoint { path, .. } => {
                    *self.files.entry(path.clone()).or_default() += 1;
                }
                SessionEvent::TurnTrace {
                    verifier,
                    failure_label,
                    ..
                } => {
                    if let Some(verdict) = verifier {
                        self.checks.add(verdict != "pass");
                    }
                    if let Some(label) = failure_label.as_deref().filter(|l| *l != "end_turn") {
                        *self.limits.entry(label.to_string()).or_default() += 1;
                    }
                }
                _ => {}
            }
        }
    }

    fn message(&mut self, text: &str) {
        // Teumi's own words start like this: `[background command finished]`.
        if text.starts_with('[') {
            return;
        }
        self.messages += 1;
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        // A yes or a go-on is no request that a command could stand for.
        if words.starts_with('/') || words.split(' ').count() < 3 {
            return;
        }
        let same = words.to_lowercase();
        let entry = self.asked.entry(same).or_insert((0, words));
        entry.0 += 1;
    }

    fn result(&mut self, tool: &str, program: Option<String>, failed: bool, said: &str) {
        let name = program.as_deref().unwrap_or(tool).to_string();
        if said == "denied by the user" {
            *self.refused.entry(name).or_default() += 1;
            return;
        }
        self.tools.entry(tool.to_string()).or_default().add(failed);
        if let Some(program) = program {
            self.commands.entry(program).or_default().add(failed);
        } else if failed {
            let line = said.lines().find(|line| !line.trim().is_empty());
            let line = short(line.unwrap_or_default().trim(), CHARS);
            *self.errors.entry(format!("{tool}: {line}")).or_default() += 1;
        }
    }

    /// What the numbers say to do.
    fn advice(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (count, words) in self.asked.values().filter(|(count, _)| *count >= OFTEN) {
            out.push(format!(
                "You asked {count} times for \"{}\". As a skill it is one command: /learn in the \
                 session where it went well.",
                short(&sanitize_display(words), CHARS)
            ));
        }
        for (name, tries) in &self.commands {
            if tries.all >= TRIED && tries.failed * 5 >= tries.all * 2 {
                out.push(format!(
                    "`{}` failed {} of {} times. If the agent runs it the wrong way, AGENTS.md can \
                     say how: /init.",
                    sanitize_display(name),
                    tries.failed,
                    tries.all
                ));
            }
        }
        for (name, count) in self.refused.iter().filter(|(_, count)| **count >= OFTEN) {
            out.push(format!(
                "You said no to `{}` {count} times. A deny rule under [permissions] in config.toml \
                 says it for you.",
                sanitize_display(name)
            ));
        }
        for (label, count) in &self.limits {
            if label == "stuck" {
                let runs = count_of(*count, "run");
                out.push(format!(
                    "{runs} stopped because the agent went round in circles."
                ));
                continue;
            }
            let limit = match label.as_str() {
                "max_turns" => "the most turns a run may take (--max-turns)",
                "spend_cap" => "the spend cap (--max-cost)",
                "budget_exhausted" => "the token budget (--max-total-tokens)",
                _ => continue,
            };
            out.push(format!("{} ended at {limit}.", count_of(*count, "run")));
        }
        if self.checks.failed * 2 > self.checks.all && self.checks.all >= OFTEN {
            out.push(format!(
                "The project's own check failed at the end of {} of {} runs that changed files.",
                self.checks.failed, self.checks.all
            ));
        }
        if self.compactions >= OFTEN {
            out.push(format!(
                "Conversations were compacted {} times. /handoff goes on in a fresh one before it \
                 comes to that.",
                self.compactions
            ));
        }
        out
    }
}

fn count_of(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// The program of a command, for counting: `cargo test`, `python3`.
fn program(command: &str) -> Option<String> {
    let step = command
        .split(['\n', ';', '|'])
        .flat_map(|part| part.split("&&"))
        .map(str::trim)
        .find(|part| {
            let first = part.split_whitespace().next().unwrap_or_default();
            !matches!(first, "" | "cd" | "export" | "set" | "source" | ".")
        })?;
    let mut words = step
        .split_whitespace()
        .skip_while(|word| word.contains('=') && !word.starts_with('-'));
    let first = words.next()?.rsplit('/').next()?.to_string();
    let second = words
        .next()
        .filter(|word| TWO_WORDS.contains(&first.as_str()) && !word.starts_with('-'));
    Some(second.map_or(first.clone(), |second| format!("{first} {second}")))
}

/// The most frequent entries first, ties by name.
fn most<T: Copy>(map: &BTreeMap<String, T>, size: impl Fn(T) -> usize) -> Vec<(&str, T)> {
    let mut rows: Vec<(&str, T)> = map.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    rows.sort_by_key(|(_, value)| std::cmp::Reverse(size(*value)));
    rows.truncate(ROWS);
    rows
}

/// The page, as of `now`.
pub async fn text(store: &dyn SessionStore, now: Timestamp) -> Result<String, String> {
    let all = store.list().await.map_err(|e| e.to_string())?;
    let recent: Vec<_> = all
        .into_iter()
        .filter(|meta| (now - meta.updated_at).as_hours() < DAYS * 24)
        .collect();
    let mut week = Week::default();
    let mut big: Vec<(SessionId, String, f64, usize)> = Vec::new();
    for meta in recent.iter().take(SESSIONS) {
        let events = store.load(meta.id).await.unwrap_or_default();
        if meta.agent_of.is_some() {
            // A sub-agent's: its brief is not the user's message, and its cost
            // stands in its lead's log.
            week.work(&events);
            continue;
        }
        let mut own = Week::default();
        own.read(&events);
        if own.messages > 0 {
            let cost = own.spend.total().1;
            big.push((meta.id, meta.title.clone(), cost, own.messages));
        }
        week.read(&events);
    }
    if big.is_empty() {
        return Ok(format!("No work in the last {DAYS} days on this machine."));
    }

    let mut out = format!(
        "# last {DAYS} days\n{}, {} of yours, {} by the agent, {}\n",
        count_of(big.len(), "session"),
        count_of(week.messages, "message"),
        count_of(week.tools.values().map(|t| t.all).sum(), "step"),
        cost_text(week.spend.total().1)
    );
    out.push_str("\n# worth a look\n");
    let advice = week.advice();
    if advice.is_empty() {
        out.push_str("Nothing stands out.\n");
    }
    for line in advice {
        out.push_str(&format!("- {line}\n"));
    }

    big.sort_by(|a, b| b.2.total_cmp(&a.2).then(b.3.cmp(&a.3)));
    let mut rows = vec![["", "messages", "cost"].map(String::from).to_vec()];
    for (_, title, cost, messages) in big.iter().take(ROWS) {
        let title = short(&sanitize_display(title), CHARS);
        rows.push(vec![title, messages.to_string(), cost_text(*cost)]);
    }
    out.push_str(&format!("\n# the biggest sessions\n{}", table(&rows)));

    let tried = |rows: Vec<(&str, Tries)>| {
        let mut out = vec![["", "times", "failed"].map(String::from).to_vec()];
        for (name, tries) in rows {
            let name = sanitize_display(name);
            out.push(vec![name, tries.all.to_string(), tries.failed.to_string()]);
        }
        table(&out)
    };
    if !week.tools.is_empty() {
        out.push_str(&format!(
            "\n# what the agent used\n{}",
            tried(most(&week.tools, |t| t.all))
        ));
    }
    if !week.commands.is_empty() {
        out.push_str(&format!(
            "\n# commands\n{}",
            tried(most(&week.commands, |t| t.all))
        ));
    }
    for (title, map) in [
        ("what failed, but for commands", &week.errors),
        ("files changed most", &week.files),
        ("what you said no to", &week.refused),
    ] {
        if map.is_empty() {
            continue;
        }
        out.push_str(&format!("\n# {title}\n"));
        for (name, count) in most(map, |n| n) {
            out.push_str(&format!("{count}  {}\n", sanitize_display(name)));
        }
    }
    out.push_str(
        "\nCounted from the sessions saved on this machine; nothing left it. /report advice has a \
         model read this page. Costs are list prices.\n",
    );
    if recent.len() > SESSIONS {
        out.push_str(&format!(
            "Only the newest {SESSIONS} sessions are counted.\n"
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use teumi_core::testing::InMemoryStore;
    use teumi_types::{Message, Role, ToolCall, ToolOutcome};

    #[test]
    fn a_command_counts_under_its_program() {
        for (command, name) in [
            ("cd app && cargo test --lib", Some("cargo test")),
            ("RUST_LOG=debug ./target/debug/teumi serve", Some("teumi")),
            ("git -C x status", Some("git")),
            ("export A=1; python3 x.py | tail", Some("python3")),
            ("cd app", None),
        ] {
            assert_eq!(program(command).as_deref(), name, "{command}");
        }
    }

    #[tokio::test]
    async fn the_page_counts_and_says_what_stands_out() {
        let store = InMemoryStore::default();
        let id = store.create_session("Fix the login").await.unwrap().id;
        let mut events = Vec::new();
        for i in 0..5 {
            let id = format!("c{i}");
            events.push(SessionEvent::Task {
                text: "Run the  release checks".into(),
                attachments: Vec::new(),
            });
            events.push(SessionEvent::Message {
                parent_id: None,
                message: Message {
                    role: Role::Assistant,
                    tool_calls: vec![ToolCall {
                        id: id.clone(),
                        name: "bash".into(),
                        arguments: serde_json::json!({ "command": "cargo test" }),
                    }],
                    ..Message::user("")
                },
            });
            let outcome = match i {
                0 | 1 => ToolOutcome::err("exit code: 101"),
                4 => ToolOutcome::err("denied by the user"),
                _ => ToolOutcome::ok("ok"),
            };
            events.push(SessionEvent::ToolResult {
                call_id: id,
                outcome,
            });
        }
        for event in &events {
            store.append(id, event).await.unwrap();
        }
        let agent = store.create_session("Look into a.rs").await.unwrap().id;
        store.set_agent_of(agent, id).await.unwrap();
        store.append(agent, &events[0]).await.unwrap();
        let told = SessionEvent::Task {
            text: "[background command finished] Go on.".into(),
            attachments: Vec::new(),
        };
        store.append(id, &told).await.unwrap();

        let page = text(&store, Timestamp::now()).await.unwrap();
        for part in [
            "1 session, 5 messages of yours, 4 steps by the agent",
            "You asked 5 times for \"Run the release checks\"",
            "Fix the login",
            "cargo test      4       2",
            "# what you said no to\n1  cargo test",
        ] {
            assert!(page.contains(part), "{part} is not in\n{page}");
        }
        assert!(
            !page.contains("failed 2 of 4"),
            "too few to say so:\n{page}"
        );

        let later = Timestamp::now() + jiff::SignedDuration::from_hours(8 * 24);
        assert!(text(&store, later).await.unwrap().starts_with("No work"));
    }
}
