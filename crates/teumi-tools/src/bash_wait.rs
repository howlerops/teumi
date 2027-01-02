//! `wait bg1`: the command that waits for background commands.
//!
//! A shell cannot do it: they are no children of the shell that would wait,
//! and a sandboxed shell does not even see them. So the `bash` tool takes
//! these words itself.

use std::time::{Duration, Instant};

use serde_json::json;
use teumi_core::{jobs, JobState, SessionId, ToolCtx, ToolOutcome};

use crate::bash::{clean_output, now_running};
use crate::proc_watch::{self, Still};

/// How often the commands are looked at.
const EVERY: Duration = Duration::from_millis(100);

/// Redirections that change nothing about waiting.
const QUIET: [&str; 4] = ["2>/dev/null", ">/dev/null", "&>/dev/null", "2>&1"];

/// A `wait` for background commands.
#[derive(Debug, PartialEq, Eq)]
pub struct Wait {
    pub ids: Vec<String>,
    /// What the line does once they have ended.
    pub rest: Option<String>,
    /// It does so only when all went well: `wait bg1 && ...`.
    pub if_ok: bool,
}

/// The wait that `command` starts with: `wait bg1 bg2`, or a plain `wait` for
/// all that run, and what follows it (`wait bg1; cat out.txt`). `None`: the
/// line is for the shell.
pub fn waits_for(command: &str, ctx: &ToolCtx) -> Option<Wait> {
    let session = ctx.session_id?;
    let mut wait = parse(command)?;
    if wait.ids.is_empty() {
        wait.ids = jobs::running(session).into_iter().map(|j| j.id).collect();
    }
    (!wait.ids.is_empty()).then_some(wait)
}

/// Whether a command of `ids` did not end well.
pub fn failed(ctx: &ToolCtx, ids: &[String]) -> bool {
    let ok = JobState::Exited { code: Some(0) };
    let all = ctx.session_id.map(jobs::list).unwrap_or_default();
    all.iter()
        .any(|job| ids.contains(&job.id) && job.state != ok)
}

/// A `wait` for the session's commands at the very end of `command`, and what
/// stands before it: `make; wait bg1`. Only there it is certain without a
/// shell's reading that no quote, script or `if` holds it.
pub fn at_the_end<'a>(command: &'a str, ctx: &ToolCtx) -> Option<(&'a str, Wait)> {
    let known = jobs::list(ctx.session_id?);
    let (before, _) = command.rsplit_once("wait ")?;
    let mut wait = parse(command[before.len()..].trim_end())?;
    if wait.rest.is_some() || !wait.ids.iter().any(|id| known.iter().any(|j| j.id == *id)) {
        return None;
    }
    let before = before.trim_end_matches([' ', '\t']);
    wait.if_ok = before.ends_with("&&");
    let first = match before.strip_suffix("&&") {
        Some(first) => first,
        None => before.ends_with([';', '\n', '&']).then_some(before)?,
    };
    (!first.trim().is_empty()).then_some((first, wait))
}

/// A `wait` for one of the session's commands that stands between other
/// commands, where only the shell would see it: it knows none of them, says
/// so in a line that is easily missed, and goes on without waiting.
pub fn misplaced(command: &str, ctx: &ToolCtx) -> Option<String> {
    let known = jobs::list(ctx.session_id?);
    command
        .split([';', '\n', '&', '|'])
        .skip(1)
        .find_map(|part| {
            let id = part
                .trim()
                .strip_prefix("wait ")?
                .split_whitespace()
                .next()?;
            known.iter().any(|job| job.id == id).then(|| {
                format!(
                    "`wait {id}` has to come first in its call, with the other commands after it: \
                 `wait {id}; ...`. Nothing was run."
                )
            })
        })
}

/// The ids behind a leading `wait`, and what follows it.
fn parse(command: &str) -> Option<Wait> {
    let line = command.trim_start().strip_prefix("wait")?;
    let (first, after) = match line
        .find([';', '\n'])
        .into_iter()
        .chain(line.find("&&"))
        .min()
    {
        Some(at) => line.split_at(at),
        None => (line, ""),
    };
    let rest = after.trim_start_matches([';', '&', '\n']).trim();
    let first = first.trim_end();
    let whatever = ["|| true", "|| :"]
        .iter()
        .find_map(|or| first.strip_suffix(or));
    let if_ok = after.starts_with("&&") && whatever.is_none();
    let first = whatever.unwrap_or(first);
    if !(first.is_empty() || first.starts_with(char::is_whitespace)) {
        return None;
    }
    let ids: Vec<String> = first
        .split_whitespace()
        .filter(|word| !QUIET.contains(word))
        .map(str::to_string)
        .collect();
    ids.iter().all(|id| is_id(id)).then(|| Wait {
        ids,
        rest: (!rest.is_empty()).then(|| rest.to_string()),
        if_ok,
    })
}

fn is_id(word: &str) -> bool {
    word.strip_prefix("bg")
        .is_some_and(|n| n.parse::<u32>().is_ok())
}

/// Waits until all of `ids` have ended, one of them has been silent and idle
/// for too long, or the time is up. How they ended is not said here: each has
/// a notice of its own (see [`teumi_core::jobs`]), which comes next or has
/// come. The flag: whether they have ended.
pub async fn wait(ctx: &ToolCtx, ids: &[String], limit: Duration) -> (ToolOutcome, bool) {
    let Some(session) = ctx.session_id else {
        let none = ToolOutcome::err("background commands need a session");
        return (none, false);
    };
    let known = jobs::list(session);
    if let Some(id) = ids.iter().find(|id| !known.iter().any(|j| j.id == **id)) {
        let none = ToolOutcome::err(format!("no background command `{id}` in this session"));
        return (none, false);
    }
    let started = Instant::now();
    let ended = async {
        while !left(session, ids).is_empty() {
            tokio::time::sleep(EVERY).await;
        }
    };
    let idle = futures::future::select_all(ids.iter().map(|id| Box::pin(idle(session, id))));
    let (content, over) = tokio::select! {
        biased;
        () = ended => {
            let ids = ids.join(", ");
            (format!("ended: {ids}. The message about each has its result."), true)
        }
        ((id, idle), _, _) = idle => {
            let running = now_running(jobs::pid(session, &id)).await;
            let text = format!(
                "{id} still runs, but was silent for the last {} s, with no CPU used for it on \
                 this computer. That is normal when the work goes on elsewhere (a container, \
                 another machine, a daemon). Look there before you wait again: `ps`, twice, tells \
                 whether it uses the CPU. If it does, `wait {id}` goes on waiting. If not, find \
                 out what it waits for.{running}",
                idle.as_secs()
            );
            (text, false)
        }
        () = tokio::time::sleep(limit) => {
            let mut text = format!("still running after {} s:", limit.as_secs());
            for id in left(session, ids) {
                let running = now_running(jobs::pid(session, &id)).await;
                text.push_str(&format!("\n{id}{running}"));
            }
            (text, false)
        }
    };
    let waited = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let outcome = ToolOutcome {
        content: clean_output(ctx, content),
        is_error: false,
        usage: None,
        meta: Some(json!({"wait_us": waited})),
        pictures: Vec::new(),
    };
    (outcome, over)
}

/// Those of `ids` that still run.
fn left(session: SessionId, ids: &[String]) -> Vec<String> {
    let running = |job: &teumi_core::BackgroundJob| job.state == JobState::Running;
    let all = jobs::list(session);
    ids.iter()
        .filter(|id| all.iter().any(|job| job.id == **id && running(job)))
        .cloned()
        .collect()
}

/// Ends when `id` has been silent and idle for too long. One that ran to its
/// end before in this session may take as long again: that it is silent for
/// that time is no news.
async fn idle(session: SessionId, id: &str) -> (String, Duration) {
    let job = jobs::list(session).into_iter().find(|job| job.id == id);
    let (Some(job), Some(pid)) = (job, jobs::pid(session, id)) else {
        return std::future::pending().await;
    };
    let usual = jobs::took_before(session, &job.command);
    let printed = || std::fs::metadata(&job.log).map_or(0, |meta| meta.len());
    loop {
        if let Still::Idle(idle) = proc_watch::still(pid, printed, None).await {
            if usual.is_none_or(|usual| jobs::ran(&job) >= usual) {
                return (id.to_string(), idle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leading_wait_is_told_from_the_shells_own() {
        let is = |command: &str, ids: &[&str], rest: Option<&str>| {
            let got = parse(command).unwrap_or_else(|| panic!("{command}"));
            assert_eq!(got.ids, ids, "{command}");
            assert_eq!(got.rest.as_deref(), rest, "{command}");
            assert_eq!(got.if_ok, command.contains("bg1 &&"), "{command}");
        };
        is("wait", &[], None);
        is("wait;", &[], None);
        is("wait bg1 bg22", &["bg1", "bg22"], None);
        is("wait bg1; cat out.txt", &["bg1"], Some("cat out.txt"));
        is("wait bg1 && a && b; c", &["bg1"], Some("a && b; c"));
        is("wait bg1\nx=1; echo $x", &["bg1"], Some("x=1; echo $x"));
        is(
            "wait bg4 2>/dev/null; go test ./...",
            &["bg4"],
            Some("go test ./..."),
        );
        is("wait bg4 >/dev/null 2>&1 || true; ls", &["bg4"], Some("ls"));
        is("wait bg4 || true && ls", &["bg4"], Some("ls"));
        is("wait bg1; wait bg2; ls", &["bg1"], Some("wait bg2; ls"));
        for shell in [
            "waiting bg1",
            "wait 123",
            "wait $!",
            "wait bg1 | cat",
            "wait bg1 || echo no; ls",
            "wait bg1 &",
            "echo wait bg1",
        ] {
            assert_eq!(parse(shell), None, "{shell}");
        }
    }
}
