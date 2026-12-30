//! Shell commands that outlive the Teumi that started them.
//!
//! A command is stopped with its turn or its session, but not when Teumi
//! itself is killed: it goes on, and nobody would know. So a command that
//! takes longer than a moment is noted in the session's log with its process
//! id. When the session goes on in another process, the ones that still run
//! are named to the model and to the user. Nothing stops them by itself.

use crate::{SessionEvent, SessionId, SessionStore};
use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use teumi_types::JOB_NOTICE_PREFIX;

/// How long a command runs before it is noted. Most are done by then and
/// cost nothing.
const NOTED_AFTER: Duration = Duration::from_secs(1);
/// Characters kept of a command, and commands named at once.
const COMMAND_CHARS: usize = 200;
const NAMED: usize = 10;

/// The commands of this process: they are not left over from another one.
static OWN: Mutex<Option<HashSet<(u32, u64)>>> = Mutex::new(None);

fn own() -> MutexGuard<'static, Option<HashSet<(u32, u64)>>> {
    OWN.lock().unwrap_or_else(|p| p.into_inner())
}

/// A command that runs without the Teumi that started it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// The shell's process id, which is also its process group.
    pub pid: u32,
    pub command: String,
}

/// Notes the command `pid` in the log once it has run for a moment.
pub async fn note(store: &dyn SessionStore, session: SessionId, pid: u32, command: &str) {
    tokio::time::sleep(NOTED_AFTER).await;
    note_now(store, session, pid, command).await;
}

/// [`note`] without the wait.
pub async fn note_now(store: &dyn SessionStore, session: SessionId, pid: u32, command: &str) {
    let Some(started) = started(pid) else { return };
    own().get_or_insert_default().insert((pid, started));
    let mut line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((cut, _)) = line.char_indices().nth(COMMAND_CHARS) {
        line.truncate(cut);
        line.push_str("...");
    }
    let event = SessionEvent::CommandStarted {
        pid,
        started,
        command: line,
    };
    if let Err(error) = store.append(session, &event).await {
        tracing::warn!(%session, pid, %error, "running command not noted");
    }
}

/// The commands in the log that still run without their Teumi, and that the
/// model was not told about.
pub fn leftovers(events: &[SessionEvent]) -> Vec<Leftover> {
    let own = own();
    let own = |pid: u32, at: u64| own.as_ref().is_some_and(|own| own.contains(&(pid, at)));
    let told = |event: &SessionEvent| match event {
        SessionEvent::Message { message, .. } => message.content.starts_with(&notice_head()),
        _ => false,
    };
    let from = events.iter().rposition(told).map_or(0, |at| at + 1);
    let mut left: Vec<Leftover> = Vec::new();
    for event in &events[from..] {
        if let SessionEvent::CommandStarted {
            pid,
            started: at,
            command,
        } = event
        {
            // The number may be another process's by now.
            let same = !own(*pid, *at) && started(*pid) == Some(*at);
            if same && left.iter().all(|l| l.pid != *pid) {
                left.push(Leftover {
                    pid: *pid,
                    command: command.clone(),
                });
            }
        }
    }
    left
}

fn notice_head() -> String {
    format!("{JOB_NOTICE_PREFIX}s from before still running]")
}

fn list(left: &[Leftover]) -> String {
    let mut lines: Vec<String> = left
        .iter()
        .take(NAMED)
        .map(|l| format!("- process {}: `{}`", l.pid, l.command))
        .collect();
    if left.len() > NAMED {
        lines.push(format!("- and {} more", left.len() - NAMED));
    }
    lines.join("\n")
}

/// What the model is told, once.
pub fn notice(left: &[Leftover]) -> Option<String> {
    let first = left.first()?.pid;
    Some(format!(
        "{}\n{}\nTeumi stopped while they ran, so no message comes when they end. Before you \
         start one again or change what it works on, wait for it (`kill -0 {first}` fails once \
         it is gone) or stop it (`kill -- -{first}`).",
        notice_head(),
        list(left)
    ))
}

/// What the user is told when the session is opened.
pub fn note_for_user(left: &[Leftover]) -> Option<String> {
    let first = left.first()?;
    let more = match left.len() - 1 {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    Some(format!(
        "still running from before Teumi stopped: `{}`{more}. `!kill -- -{}` stops it",
        first.command, first.pid
    ))
}

/// When process `pid` began, in a unit of the system's own; `None` when it is
/// gone. With the number it names one process.
#[cfg(target_os = "linux")]
pub fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (name) state ppid pgrp ...`; the name may hold anything.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(target_os = "macos")]
pub fn started(pid: u32) -> Option<u64> {
    // SAFETY: plain numbers and bytes, for which zero is a value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of_val(&info)).ok()?;
    let at: *mut libc::c_void = std::ptr::addr_of_mut!(info).cast();
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: the buffer is `size` long.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, at, size) };
    let runs = got == size && info.pbi_status != libc::SZOMB;
    runs.then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn started(_pid: u32) -> Option<u64> {
    None
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::testing::InMemoryStore;
    use crate::Message;
    use std::process::{Child, Command};

    /// A command as the log of a Teumi that is gone has it.
    fn of_another(child: &Child, command: &str) -> SessionEvent {
        SessionEvent::CommandStarted {
            pid: child.id(),
            started: started(child.id()).unwrap(),
            command: command.into(),
        }
    }

    fn sleeper() -> Child {
        Command::new("sleep").arg("30").spawn().unwrap()
    }

    #[test]
    fn only_what_still_runs_is_left_over_and_it_is_told_once() {
        let (mut runs, mut ends) = (sleeper(), sleeper());
        let mut log = vec![
            of_another(&runs, "npm run dev"),
            of_another(&ends, "cargo test"),
            // The number of a process that is another one by now.
            SessionEvent::CommandStarted {
                pid: std::process::id(),
                started: 1,
                command: "make".into(),
            },
        ];
        ends.kill().unwrap();
        ends.wait().unwrap();
        let left = leftovers(&log);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!((left[0].pid, &*left[0].command), (runs.id(), "npm run dev"));
        let text = notice(&left).unwrap();
        assert!(text.contains(&format!("process {}: `npm run dev`", runs.id())));
        assert!(text.contains(&format!("kill -- -{}", runs.id())));
        assert!(note_for_user(&left).unwrap().contains("npm run dev"));

        log.push(SessionEvent::Message {
            parent_id: None,
            message: Message::user(text),
        });
        assert!(leftovers(&log).is_empty());
        let mut later = sleeper();
        log.push(of_another(&later, "npm test"));
        assert_eq!(leftovers(&log)[0].command, "npm test");
        for child in [&mut runs, &mut later] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(leftovers(&log).is_empty() && notice(&[]).is_none());
    }

    #[tokio::test]
    async fn a_command_of_this_process_is_not_left_over() {
        let store = InMemoryStore::new();
        let id = store.create_session("t").await.unwrap().id;
        let mut child = sleeper();
        note_now(&store, id, child.id(), "sleep\n  30").await;
        let log = store.load(id).await.unwrap();
        assert!(
            matches!(&log[..], [SessionEvent::CommandStarted { command, .. }] if command == "sleep 30")
        );
        assert!(leftovers(&log).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
        // One that is gone already is not noted.
        note_now(&store, id, child.id(), "sleep 30").await;
        assert_eq!(store.load(id).await.unwrap().len(), 1);
    }
}
