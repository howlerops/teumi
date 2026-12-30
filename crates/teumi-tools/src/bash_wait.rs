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

/// The ids in `wait bg1 bg2`, or those of all that run for a plain `wait`.
/// `None`: the line is for the shell.
pub fn waits_for(command: &str, ctx: &ToolCtx) -> Option<Vec<String>> {
    let session = ctx.session_id?;
    let mut words = command.split_whitespace();
    if words.next() != Some("wait") {
        return None;
    }
    let ids: Vec<String> = words.map(str::to_string).collect();
    if ids.is_empty() {
        let running: Vec<String> = jobs::running(session).into_iter().map(|j| j.id).collect();
        return (!running.is_empty()).then_some(running);
    }
    let is_job = |id: &String| {
        id.strip_prefix("bg")
            .is_some_and(|n| n.parse::<u32>().is_ok())
    };
    ids.iter().all(is_job).then_some(ids)
}

/// Waits until all of `ids` have ended, one of them has been silent and idle
/// for too long, or the time is up. How they ended is not said here: each has a notice of its own (see
/// [`teumi_core::jobs`]), which comes next or has come.
pub async fn wait(ctx: &ToolCtx, ids: &[String], limit: Duration) -> ToolOutcome {
    let Some(session) = ctx.session_id else {
        return ToolOutcome::err("background commands need a session");
    };
    let known = jobs::list(session);
    if let Some(id) = ids.iter().find(|id| !known.iter().any(|j| j.id == **id)) {
        return ToolOutcome::err(format!("no background command `{id}` in this session"));
    }
    let started = Instant::now();
    let ended = async {
        while !left(session, ids).is_empty() {
            tokio::time::sleep(EVERY).await;
        }
    };
    let idle = futures::future::select_all(ids.iter().map(|id| Box::pin(idle(session, id))));
    let content = tokio::select! {
        biased;
        () = ended => format!("ended: {}. The message about each has its result.", ids.join(", ")),
        ((id, idle), _, _) = idle => {
            let running = now_running(jobs::pid(session, &id)).await;
            format!(
                "{id} still runs, but was silent for the last {} s, with no CPU used for it on \
                 this computer. That is normal when the work goes on elsewhere (a container, \
                 another machine, a daemon). Look there before you wait again: `ps`, twice, tells \
                 whether it uses the CPU. If it does, `wait {id}` goes on waiting. If not, find \
                 out what it waits for.{running}",
                idle.as_secs()
            )
        }
        () = tokio::time::sleep(limit) => {
            let mut text = format!("still running after {} s:", limit.as_secs());
            for id in left(session, ids) {
                let running = now_running(jobs::pid(session, &id)).await;
                text.push_str(&format!("\n{id}{running}"));
            }
            text
        }
    };
    let waited = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    ToolOutcome {
        content: clean_output(ctx, content),
        is_error: false,
        usage: None,
        meta: Some(json!({"wait_us": waited})),
    }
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

/// Ends when `id` has been silent and idle for too long.
async fn idle(session: SessionId, id: &str) -> (String, Duration) {
    let log = jobs::list(session)
        .into_iter()
        .find(|job| job.id == id)
        .map(|job| job.log);
    let (Some(log), Some(pid)) = (log, jobs::pid(session, id)) else {
        return std::future::pending().await;
    };
    let printed = || std::fs::metadata(&log).map_or(0, |meta| meta.len());
    loop {
        if let Still::Idle(idle) = proc_watch::still(pid, printed).await {
            return (id.to_string(), idle);
        }
    }
}
