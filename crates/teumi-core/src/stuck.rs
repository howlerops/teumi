//! Notices a lead agent that goes round in circles (`stuck_check`).
//!
//! Nothing else ends such a run: a lead has no turn or token limit unless the
//! user sets one. After each turn's tools have run, [`Watch::turn`] compares
//! what they did with what this run did before. That is a few hashes and no
//! model call, and the model hears nothing while it gets anywhere.
//!
//! A turn gets somewhere when one of its calls
//! - changed something in a way the run has not changed it before (an edit
//!   that is new, not one that puts back and forth), or
//! - gave a line that the run has not seen since its last new change. So a
//!   test that fails the same way after an edit is a new result, and the same
//!   test run again without an edit is not, nor is a part of a file it has read.
//!
//! That a call succeeded says nothing. After a compaction the agent has to
//! read again what it needs, so that counts as new to it once more, but not to
//! the run: an agent whose history is shortened again and again while it only
//! reads the same things is stuck too.
//!
//! Waiting is not going round in circles: see [`Kind::Wait`].
//!
//! The first time a run is stuck it gets one message ([`Finding::question`])
//! at the end of its conversation, which leaves the prompt cache as it is. Is
//! it stuck again soon after, the run stops and the user is asked.

use crate::{ToolCall, ToolOutcome};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

/// The same call with the same result this often, and nothing new in between.
/// Two can be a second look; the third tells it nothing the second did not.
const SAME_CALLS: u32 = 3;
/// Turns in a row without anything new, whatever they called. An agent that
/// looks back at things after a long stretch needs a few, never this many.
const EMPTY_TURNS: u32 = 20;
/// Compactions with nothing new to the run between them. The second can come
/// from reading much again at once; the third means that it did so twice.
const SAME_GROUND: u32 = 3;
/// Turns in a row that waited for something that did not move. Asked about
/// once; waiting never stops a run.
const WAITS: u32 = 60;
/// Turns that got somewhere after which the question counts as answered.
/// Fewer and it is the same trouble: one new look between two circles.
const RECOVERED: u32 = 10;
/// How long a call takes that counts as waiting.
pub(crate) const A_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How each message of this check starts.
pub(crate) const PREFIX: &str = "[stuck check] ";

/// What the run is asked before it stops for the user.
pub(crate) const LAST_WORDS: &str = "You are still going round in circles, so this run stops here \
    and the user decides how it goes on. Without calling tools, tell the user in under 80 words: \
    what you were trying to do, what stops you, and the one thing you need from them.";

/// What a call was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// It looked at something: a read, a search, a test run, anything that
    /// failed.
    Look,
    /// It may have changed something, here or elsewhere.
    Change,
    /// It looked after something that goes on without the agent (a background
    /// command, a sub-agent, a program in `interact`), or it slept. `long`: it
    /// took [`A_WAIT`] or more, so what is looked at next may have moved.
    Wait { long: bool },
}

/// Why a run counts as stuck.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Finding {
    /// The same call, named here, with the same result.
    SameCall(String),
    /// Many turns without anything new.
    NothingNew,
    /// It read the same things again after each compaction.
    SameGround,
    /// What it waits for has not moved for long.
    LongWait,
}

impl Finding {
    /// What the agent is asked.
    pub(crate) fn question(&self) -> String {
        const THEN: &str = "Say in a sentence or two what you are stuck on and what you will try \
            differently, then do that. If you wait for something, wait inside one command (`sleep \
            60; ...`). If you repeat it on purpose, do the rest in one command. If only the user \
            can help, end your turn with your question to them.";
        match self {
            Self::SameCall(call) => format!(
                "{PREFIX}You made the same call {SAME_CALLS} times with the same result, and \
                 found or changed nothing new in between: {call}. {THEN}"
            ),
            Self::NothingNew => format!(
                "{PREFIX}Your last {EMPTY_TURNS} steps brought no new change, finding or test \
                 result. {THEN}"
            ),
            Self::SameGround => format!(
                "{PREFIX}Your history was shortened {SAME_GROUND} times, and in between you only \
                 read again what you had read before. Read just the parts you need, and act on \
                 them before you read more. {THEN}"
            ),
            Self::LongWait => format!(
                "{PREFIX}You looked {WAITS} times and what you wait for has not moved. Check that \
                 it still runs and can still end. If so, go on waiting, with longer pauses. If \
                 not, say what went wrong and do something else."
            ),
        }
    }
}

/// What to do after a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Advice {
    /// Put [`Finding::question`] to the agent.
    Ask(Finding),
    /// It was asked and is stuck again: stop, and ask the user.
    Pause(Finding),
}

/// One run's memory of what it did, as hashes.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    /// Every change this run made. Making one of them again is no news.
    changes: HashSet<u64>,
    /// Every line of a result since the last new change.
    lines: HashSet<u64>,
    /// Those of them that came after the last compaction.
    in_view: HashSet<u64>,
    /// Compactions since the run last got somewhere.
    compactions: u32,
    /// Calls with their results since the last news, and how often.
    repeats: HashMap<u64, u32>,
    empty_turns: u32,
    waits: u32,
    asked_about_wait: bool,
    /// The agent was asked, this many turns with news ago.
    asked: Option<u32>,
}

impl Watch {
    /// Takes in one turn's calls and their results. `Some` when the run is
    /// stuck.
    pub(crate) fn turn<'a>(
        &mut self,
        calls: impl IntoIterator<Item = (&'a ToolCall, &'a ToolOutcome, Kind)>,
    ) -> Option<Advice> {
        // New to the agent as it is now, and new to the run.
        let (mut news, mut progress) = (false, false);
        let mut kinds = Vec::new();
        let mut made: Vec<(u64, &ToolCall)> = Vec::new();
        for (call, outcome, kind) in calls {
            let result = steady(&outcome.content);
            let whole = hash(&(&call.name, essence(call), &result));
            // Twice in one turn is one look.
            if !made.iter().any(|(other, _)| *other == whole) {
                made.push((whole, call));
            }
            if kind == Kind::Change {
                if self.changes.insert(whole) {
                    self.lines.clear();
                    self.in_view.clear();
                    (news, progress) = (true, true);
                }
            } else {
                for line in result.lines().map(|line| hash(&line)) {
                    news |= self.in_view.insert(line);
                    progress |= self.lines.insert(line);
                }
            }
            kinds.push(kind);
        }
        if made.is_empty() {
            return None;
        }
        let waited = kinds.iter().any(|kind| matches!(kind, Kind::Wait { .. }));
        if progress {
            self.asked = self.asked.map(|n| n + 1).filter(|n| *n < RECOVERED);
        }
        if progress || waited {
            self.compactions = 0;
        } else if self.compactions >= SAME_GROUND {
            return Some(self.stuck(Finding::SameGround));
        }
        if news {
            self.empty_turns = 0;
            self.waits = 0;
            self.asked_about_wait = false;
            self.repeats = made.into_iter().map(|(whole, _)| (whole, 1)).collect();
            return None;
        }
        if waited {
            if kinds.contains(&Kind::Wait { long: true }) {
                self.repeats.clear();
                self.empty_turns = 0;
            }
            self.waits += 1;
            if self.waits < WAITS || self.asked_about_wait {
                return None;
            }
            self.asked_about_wait = true;
            return Some(Advice::Ask(Finding::LongWait));
        }
        self.empty_turns += 1;
        let mut same = None;
        for (whole, call) in made {
            let times = self.repeats.entry(whole).or_default();
            *times += 1;
            if *times >= SAME_CALLS {
                same.get_or_insert(call);
            }
        }
        let finding = match same {
            Some(call) => Finding::SameCall(shown(call)),
            None if self.empty_turns >= EMPTY_TURNS => Finding::NothingNew,
            None => return None,
        };
        Some(self.stuck(finding))
    }

    fn stuck(&mut self, finding: Finding) -> Advice {
        self.repeats.clear();
        self.empty_turns = 0;
        self.compactions = 0;
        match self.asked.replace(0) {
            None => Advice::Ask(finding),
            Some(_) => Advice::Pause(finding),
        }
    }

    /// Something reached the agent from outside: a background command ended,
    /// a partner said something. What it looks at next may differ.
    pub(crate) fn told(&mut self) {
        self.lines.clear();
        self.look_again();
        self.compactions = 0;
        self.waits = 0;
    }

    /// The history was shortened: the agent has to read again what it needs.
    pub(crate) fn compacted(&mut self) {
        self.look_again();
        self.compactions += 1;
    }

    fn look_again(&mut self) {
        self.in_view.clear();
        self.repeats.clear();
        self.empty_turns = 0;
    }
}

/// What makes two calls the same: a shell command is its text, however long
/// it may take and whatever it is called.
fn essence(call: &ToolCall) -> String {
    match command(call) {
        Some(command) => command.trim().to_string(),
        None => call.arguments.to_string(),
    }
}

fn command(call: &ToolCall) -> Option<&str> {
    (call.name == "bash").then(|| call.arguments.get("command")?.as_str())?
}

/// Whether a shell command waits for something, by its words.
pub(crate) fn waits(command: &str) -> bool {
    command
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| matches!(word, "sleep" | "wait" | "watch"))
}

/// A result without what differs from one run of the same thing to the next:
/// how long it took, the time of day, addresses, thread numbers, the file that
/// keeps the whole of a long output, and the order of the lines, which tests
/// side by side mix.
fn steady(text: &str) -> String {
    static NOISE: OnceLock<regex::Regex> = OnceLock::new();
    let noise = NOISE.get_or_init(|| {
        regex::Regex::new(
            r"(?x)
            \b\d{1,2}:\d{2}:\d{2}([.,]\d+)?\b
            | \b(\d+m)?\d+([.,]\d+)?\s?(ns|us|\u{b5}s|\u{3bc}s|ms|s|secs?|seconds?|m|mins?|minutes?)\b
            | \b0x[0-9a-fA-F]+\b
            | (?:full\ output:|relayed\ to)\ \S+
            | '\ \(\d+\)\ panicked",
        )
        .expect("a fixed pattern")
    });
    let text = noise.replace_all(text, "#");
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    lines.join("\n")
}

/// The call as the question names it.
fn shown(call: &ToolCall) -> String {
    const CHARS: usize = 120;
    let what = essence(call);
    let what = what.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = what.chars().take(CHARS).collect();
    if short.len() < what.len() {
        short.push_str("...");
    }
    format!("{} `{short}`", call.name)
}

fn hash(value: &impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
#[path = "stuck_tests.rs"]
mod tests;
