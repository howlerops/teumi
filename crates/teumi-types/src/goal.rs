//! A goal: what a session works toward until it is met (`/goal`, `--goal`).
//!
//! The engine keeps a run going until the agent claims the goal, then has a
//! reviewer in a fresh context check that claim (`teumi_core::goal`). Here is
//! what every reader of a session shares: the command as typed, the words the
//! agent claims with, and how the harness's own messages begin.

/// The line an agent ends its last message with to claim the goal.
pub const GOAL_COMPLETE: &str = "GOAL COMPLETE";
/// How the line begins that says only the user can take the next step.
pub const GOAL_BLOCKED: &str = "GOAL BLOCKED:";
/// How the harness's messages about a goal begin: the goal itself.
pub const GOAL_NOTE: &str = "Goal for this work:";
/// The agent stopped without a claim, so it goes on.
pub const GOAL_GO_ON: &str = "Goal not reported as met:";
/// The reviewer found something open.
pub const GOAL_OPEN: &str = "Goal check: not met yet.";

/// `/goal ...` as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoalCommand {
    /// `/goal <what is to be true>`: work toward it from now on.
    Set(String),
    /// `/goal off`.
    Clear,
    /// `/goal` alone: which goal is set.
    Show,
}

/// Reads a `/goal` command; `None` for any other text.
pub fn parse_command(text: &str) -> Option<GoalCommand> {
    let rest = text.trim().strip_prefix("/goal")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    Some(match rest.trim() {
        "" => GoalCommand::Show,
        "off" | "clear" | "none" => GoalCommand::Clear,
        goal => GoalCommand::Set(goal.to_string()),
    })
}

/// What the last lines of an answer say about the goal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    Met,
    /// Only the user can take the next step: what is needed.
    Blocked(String),
}

/// A line without the marks a model may put around it.
fn bare(line: &str) -> &str {
    line.trim().trim_matches(['*', '`', '_', '#', ' ', '.'])
}

/// Whether a line that is still being written may become a claim.
pub fn may_claim(line: &str) -> bool {
    let line = bare(line);
    let begins = |claim: &str| claim.starts_with(line);
    begins(GOAL_COMPLETE) || begins(GOAL_BLOCKED) || line.starts_with(GOAL_BLOCKED)
}

/// Lines from the end of an answer that may hold a claim.
const CLAIM_LINES: usize = 3;

/// The claim an answer ends with. Only its last lines count: the words
/// inside a sentence ("I will say GOAL COMPLETE when ...") claim nothing.
pub fn claim(answer: &str) -> Option<Claim> {
    let lines = answer.lines().rev().map(bare);
    let mut last = lines.filter(|line| !line.is_empty()).take(CLAIM_LINES);
    last.find_map(|line| {
        if line == GOAL_COMPLETE {
            return Some(Claim::Met);
        }
        let needs = line.strip_prefix(GOAL_BLOCKED)?;
        Some(Claim::Blocked(bare(needs).to_string()))
    })
}

/// An answer without the line that claims the goal: that one is for the
/// harness. What the agent needs from the user stays, in plain words.
pub fn without_claim(answer: &str) -> String {
    if !answer.contains(GOAL_COMPLETE) && !answer.contains(GOAL_BLOCKED) {
        return answer.to_string();
    }
    let total = answer.lines().count();
    let kept = answer.lines().enumerate().filter_map(|(at, line)| {
        let near_the_end = at + CLAIM_LINES >= total;
        if near_the_end && bare(line) == GOAL_COMPLETE {
            return None;
        }
        match bare(line).strip_prefix(GOAL_BLOCKED) {
            Some(needs) if near_the_end => Some(format!("I need you for this: {}", needs.trim())),
            _ => Some(line.to_string()),
        }
    });
    let text = kept.collect::<Vec<_>>().join("\n");
    text.trim_end().to_string()
}

/// How the work toward a goal stands when a run ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoalEnd {
    /// The agent claimed it, and a reviewer in a fresh context agreed.
    Met,
    /// The agent claimed it, but the reviewer could not run.
    Unchecked,
    /// Only the user can take the next step.
    Blocked(String),
    /// The most rounds were used up; what the last check found open.
    Rounds(u32, Vec<String>),
    /// Rounds in a row that changed nothing.
    NoProgress(u32),
}

impl GoalEnd {
    /// Whether the goal is over, so that later messages are not held to it.
    pub fn is_over(&self) -> bool {
        matches!(self, Self::Met | Self::Unchecked)
    }
}

/// What the user is told about a goal when a run ends (shared by all clients).
pub fn end_note(end: &GoalEnd) -> String {
    let stays = "The goal stays set: write what to do and it goes on, or /goal off.";
    match end {
        GoalEnd::Met => "Goal met: a reviewer who had not seen the work checked it.".to_string(),
        GoalEnd::Unchecked => "The agent says the goal is met. The reviewer who checks that could \
                               not run, so look for yourself."
            .to_string(),
        GoalEnd::Blocked(needs) if needs.is_empty() => {
            format!("The goal is not met yet, and the agent needs you. {stays}")
        }
        GoalEnd::Blocked(needs) => {
            format!("The goal is not met yet, and the agent needs you: {needs} {stays}")
        }
        GoalEnd::Rounds(rounds, open) if open.is_empty() => {
            format!("Stopped after {rounds} rounds, and the goal is not met. {stays}")
        }
        GoalEnd::Rounds(rounds, open) => format!(
            "Stopped after {rounds} rounds, and the goal is not met. Still open:\n- {}\n{stays}",
            open.join("\n- ")
        ),
        GoalEnd::NoProgress(rounds) => format!(
            "Stopped: {rounds} rounds in a row changed nothing, and the goal is not met. {stays}"
        ),
    }
}

/// What `/goal` alone answers.
pub fn shown(goal: Option<&str>) -> String {
    match goal.map(str::trim).filter(|goal| !goal.is_empty()) {
        Some(goal) => format!("The goal: {goal}\n/goal off ends it."),
        None => "No goal is set. /goal and what is to be true at the end sets one: the agent \
                 goes on until a reviewer agrees that it is met."
            .to_string(),
    }
}

/// What `/goal off` answers.
pub const CLEARED: &str = "The goal is off.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_is_read_as_typed() {
        let set = |goal: &str| Some(GoalCommand::Set(goal.into()));
        assert_eq!(parse_command("/goal ship it"), set("ship it"));
        assert_eq!(
            parse_command("  /goal\nall tests pass "),
            set("all tests pass")
        );
        assert_eq!(parse_command("/goal"), Some(GoalCommand::Show));
        assert_eq!(parse_command("/goal off"), Some(GoalCommand::Clear));
        assert_eq!(parse_command("/goals"), None);
        assert_eq!(parse_command("what is /goal ship it"), None);
    }

    #[test]
    fn only_the_last_lines_claim_the_goal() {
        assert_eq!(claim("Done.\n\nGOAL COMPLETE"), Some(Claim::Met));
        assert_eq!(claim("Done.\n**GOAL COMPLETE**\n"), Some(Claim::Met));
        assert_eq!(claim("I will say GOAL COMPLETE when it is"), None);
        assert_eq!(claim("GOAL COMPLETE\none\ntwo\nthree\nfour"), None);
        assert_eq!(
            claim("I can't.\nGOAL BLOCKED: the password of the test database"),
            Some(Claim::Blocked("the password of the test database".into()))
        );
        assert_eq!(claim(""), None);
    }

    #[test]
    fn the_claim_is_not_for_the_user() {
        assert_eq!(without_claim("Done.\n\nGOAL COMPLETE"), "Done.");
        assert_eq!(without_claim("Done."), "Done.");
        assert_eq!(
            without_claim("No.\nGOAL BLOCKED: a key"),
            "No.\nI need you for this: a key"
        );
        let told = "The line is GOAL COMPLETE, as asked.\na\nb\nc\nd";
        assert_eq!(without_claim(told), told);
    }

    #[test]
    fn the_end_says_what_is_open() {
        let end = GoalEnd::Rounds(10, vec!["no test for a tie".into()]);
        assert!(end_note(&end).contains("Still open:\n- no test for a tie"));
        assert!(!end.is_over());
        assert!(GoalEnd::Met.is_over());
    }
}
