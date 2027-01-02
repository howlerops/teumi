//! Background shell commands: the registry behind `bash {background: true}`
//! and behind a command that outlived its `timeout_ms`.
//!
//! The `bash` tool owns the process; this module owns what the rest of the
//! harness needs to know about it: the list per session, the stop switch,
//! and the notice the agent gets when a command ends.
//!
//! Delivery. When a command settles, a notice is queued for its session and
//! `ToolActivity::Job` fires. A live run picks the notice up between model
//! turns ([`take_notices`], see `Engine::drain_job_notices`), and does not
//! finish while one waits. An idle server session is woken by the hub. The
//! notice stays queued until a run takes it, so none is lost in between.
//!
//! Lifetime. Commands belong to their session. A run whose engine has
//! `jobs_outlive_run = false` (a one-shot `teumi "task"`, a sub-agent) stops
//! its commands when it ends ([`RunJobs`]); a server session keeps them
//! until they end, are stopped, or the session is deleted.
//!
//! The registry is process-wide and keyed by session, like the live
//! sub-agent map: the server clones one template config into every session,
//! so an engine-held map would be shared.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use teumi_types::{BackgroundJob, JobState, ToolActivity, JOB_NOTICE_PREFIX};
use tokio::sync::oneshot;

use crate::{SessionId, ToolActivitySink};

/// Commands one session may have running in the background at once.
pub const MAX_RUNNING: usize = 8;
/// Settled commands a session keeps listed.
const KEPT_SETTLED: usize = 20;
/// Bytes of a command's output its notice quotes from the end of the log.
const NOTICE_TAIL_BYTES: u64 = 2_000;
/// Characters of the command a notice repeats.
const NOTICE_COMMAND_CHARS: usize = 200;

struct Entry {
    job: BackgroundJob,
    /// The shell's pid, which is also its process group.
    pid: Option<u32>,
    /// Taken by the first stop; sending ends the process.
    stop: Option<oneshot::Sender<()>>,
    sink: Option<Arc<ToolActivitySink>>,
}

/// One settled command, as the agent hears of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobNotice {
    pub id: String,
    pub command: String,
    pub state: JobState,
    /// The message: what ended, how, the end of its output, where the rest is.
    pub text: String,
    /// The end of the log quoted in `text`.
    pub tail: String,
}

#[derive(Default)]
struct SessionJobs {
    next: u32,
    entries: Vec<Entry>,
    notices: Vec<JobNotice>,
    /// The longest that a command with tests took to its end, by what ran them.
    tests: BTreeMap<String, Duration>,
}

static JOBS: Mutex<BTreeMap<SessionId, SessionJobs>> = Mutex::new(BTreeMap::new());

fn jobs() -> MutexGuard<'static, BTreeMap<SessionId, SessionJobs>> {
    JOBS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether `session` may start another background command.
pub fn has_room(session: SessionId) -> bool {
    jobs()
        .get(&session)
        .is_none_or(|s| running_in(s) < MAX_RUNNING)
}

fn running_in(session: &SessionJobs) -> usize {
    session
        .entries
        .iter()
        .filter(|e| e.job.state == JobState::Running)
        .count()
}

/// List a running command under `session`; returns its id. `ran` is how long
/// it had been running before it came here. `stop` ends the process when it
/// fires (or when its sender is dropped).
pub fn register(
    session: SessionId,
    command: &str,
    log: PathBuf,
    pid: Option<u32>,
    ran: std::time::Duration,
    stop: oneshot::Sender<()>,
    sink: Option<Arc<ToolActivitySink>>,
) -> String {
    let job = {
        let mut all = jobs();
        let mine = all.entry(session).or_default();
        mine.next += 1;
        let job = BackgroundJob {
            id: format!("bg{}", mine.next),
            command: command.to_string(),
            started_unix: now_unix().saturating_sub(ran.as_secs()),
            ended_unix: None,
            log: log.display().to_string(),
            state: JobState::Running,
        };
        mine.entries.push(Entry {
            job: job.clone(),
            pid,
            stop: Some(stop),
            sink: sink.clone(),
        });
        job
    };
    let id = job.id.clone();
    if let Some(sink) = sink {
        sink(ToolActivity::Job { job });
    }
    id
}

/// The process behind `id` ended. Queues the notice, then tells the client.
/// No effect when the session's commands were already dropped.
pub fn settle(session: SessionId, id: &str, state: JobState) {
    let (job, sink) = {
        let mut all = jobs();
        let Some(mine) = all.get_mut(&session) else {
            return;
        };
        let Some(entry) = mine.entries.iter_mut().find(|e| e.job.id == id) else {
            return;
        };
        entry.job.state = state;
        entry.job.ended_unix = Some(now_unix());
        entry.stop = None;
        let (job, sink) = (entry.job.clone(), entry.sink.take());
        mine.notices.push(notice(&job));
        let settled = mine.entries.len() - running_in(mine);
        let mut drop_oldest = settled.saturating_sub(KEPT_SETTLED);
        mine.entries.retain(|e| {
            let old = drop_oldest > 0 && e.job.state != JobState::Running;
            drop_oldest -= usize::from(old);
            !old
        });
        (job, sink)
    };
    // Outside the lock: the sink may read the registry.
    if let Some(sink) = sink {
        sink(ToolActivity::Job { job });
    }
}

/// `session`'s background commands, oldest first, settled ones included.
pub fn list(session: SessionId) -> Vec<BackgroundJob> {
    jobs()
        .get(&session)
        .map(|s| s.entries.iter().map(|e| e.job.clone()).collect())
        .unwrap_or_default()
}

/// The process group of a command of `session` that still runs.
pub fn pid(session: SessionId, id: &str) -> Option<u32> {
    let all = jobs();
    let entry = all.get(&session)?.entries.iter().find(|e| e.job.id == id)?;
    entry.pid.filter(|_| entry.job.state == JobState::Running)
}

/// The longest that `command` took to run to its end in `session` so far.
pub fn took_before(session: SessionId, command: &str) -> Option<std::time::Duration> {
    list(session)
        .iter()
        .filter(|job| job.command == command)
        .filter(|job| matches!(job.state, JobState::Exited { code: Some(_) }))
        .map(ran)
        .max()
}

/// `command` ran to its end in the foreground of `session`: how long its tests
/// take here ([`tests_took`]).
pub fn note_tests(session: SessionId, command: &str, took: Duration) {
    let runners = crate::review::test_runners(command);
    if runners.is_empty() {
        return;
    }
    let mut all = jobs();
    let tests = &mut all.entry(session).or_default().tests;
    for runner in runners {
        let longest = tests.entry(runner).or_default();
        *longest = took.max(*longest);
    }
}

/// The longest that commands with the same kind of tests as `command` took in
/// `session`. `None` when it runs none, or one that has not ended here yet.
pub fn tests_took(session: SessionId, command: &str) -> Option<Duration> {
    let runners = crate::review::test_runners(command);
    let all = jobs();
    let tests = &all.get(&session)?.tests;
    let took = runners.iter().map(|runner| tests.get(runner).copied());
    took.collect::<Option<Vec<_>>>()?.into_iter().max()
}

/// How long a command ran, or has been running.
pub fn ran(job: &BackgroundJob) -> std::time::Duration {
    let until = job.ended_unix.unwrap_or_else(now_unix);
    std::time::Duration::from_secs(until.saturating_sub(job.started_unix))
}

/// `session`'s commands that still run.
pub fn running(session: SessionId) -> Vec<BackgroundJob> {
    let mut all = list(session);
    all.retain(|job| job.state == JobState::Running);
    all
}

/// Stop one command. Its settlement follows on the process's own task.
pub fn stop(session: SessionId, id: &str) -> Result<(), String> {
    let mut all = jobs();
    let entry = all
        .get_mut(&session)
        .and_then(|s| s.entries.iter_mut().find(|e| e.job.id == id))
        .ok_or_else(|| format!("no background command `{id}` in this session"))?;
    match entry.stop.take() {
        Some(stop) => {
            let _ = stop.send(());
            Ok(())
        }
        None => Err(format!("background command `{id}` has already ended")),
    }
}

/// Stop and forget everything `session` has: the run or the session is over,
/// so nobody is left to tell. Dropping the stop switches ends the processes.
pub fn forget(session: SessionId) -> usize {
    let gone = jobs().remove(&session);
    gone.map_or(0, |s| running_in(&s))
}

/// Kill every session's commands at once, without waiting for their tasks:
/// for a process that is about to call `exit`, which drops nothing.
pub fn stop_all_now() {
    for entry in jobs().values().flat_map(|s| &s.entries) {
        // A running entry's shell is not reaped yet, so its pid is its own.
        if let (JobState::Running, Some(pid)) = (entry.job.state, entry.pid) {
            kill_group(pid);
        }
    }
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: plain syscall; a negative pid names the process group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}
#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

/// Whether a command that still runs writes to `path`.
pub fn is_live_log(path: &std::path::Path) -> bool {
    jobs()
        .values()
        .flat_map(|s| &s.entries)
        .any(|e| e.job.state == JobState::Running && std::path::Path::new(&e.job.log) == path)
}

/// Whether a settled command of `session` has not been reported to the agent.
///
/// What [`tell`] left is not one of them: it waits for the next turn.
pub fn has_notices(session: SessionId) -> bool {
    jobs()
        .get(&session)
        .is_some_and(|s| s.notices.iter().any(|n| !n.command.is_empty()))
}

/// Tell `session`'s agent something that is no command's end (a `/subtask`
/// finished), before its next model request.
pub fn tell(session: SessionId, text: String) {
    let notice = JobNotice {
        id: String::new(),
        command: String::new(),
        state: JobState::Exited { code: Some(0) },
        text,
        tail: String::new(),
    };
    jobs().entry(session).or_default().notices.push(notice);
}

/// Take the notices waiting for `session`'s agent, oldest first.
pub fn take_notices(session: SessionId) -> Vec<JobNotice> {
    jobs()
        .get_mut(&session)
        .map(|s| std::mem::take(&mut s.notices))
        .unwrap_or_default()
}

/// The task text that wakes an idle session; the details follow from the
/// notices the run takes in its first turn.
pub fn wake_text() -> String {
    format!("{JOB_NOTICE_PREFIX} finished] Continue with its result.")
}

/// What a run is told when it would finish while its commands still run and
/// would be stopped with it.
pub fn unfinished_text(running: &[BackgroundJob]) -> String {
    let list: Vec<String> = running
        .iter()
        .map(|job| format!("- {}: `{}` (log: {})", job.id, short(&job.command), job.log))
        .collect();
    let ids: Vec<&str> = running.iter().map(|job| job.id.as_str()).collect();
    format!(
        "{JOB_NOTICE_PREFIX}s still running]\n{}\nThey stop when this run ends. If the task \
         needs a result, wait for it now (bash: `wait {}`); if a service must keep running after this run, \
         restart it detached (`setsid nohup`). Otherwise finish.",
        list.join("\n"),
        ids.join(" ")
    )
}

/// Stops the commands of a run's session when the run ends, on every path.
pub struct RunJobs(Option<SessionId>);

impl RunJobs {
    /// `outlive`: leave the commands running (a server session).
    pub fn new(session: SessionId, outlive: bool) -> Self {
        Self((!outlive).then_some(session))
    }
}

impl Drop for RunJobs {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            forget(session);
        }
    }
}

fn short(command: &str) -> String {
    let line = command.trim().replace('\n', " ");
    if line.chars().count() <= NOTICE_COMMAND_CHARS {
        return line;
    }
    let cut: String = line.chars().take(NOTICE_COMMAND_CHARS).collect();
    format!("{cut}...")
}

fn notice(job: &BackgroundJob) -> JobNotice {
    let how = match job.state {
        JobState::Running => "still running".to_string(),
        JobState::Exited { code: Some(code) } => format!("finished, exit code: {code}"),
        JobState::Exited { code: None } => "ended by a signal".to_string(),
        JobState::Stopped => "stopped by the user".to_string(),
    };
    let secs = ran(job).as_secs();
    let (tail, cut) = log_tail(std::path::Path::new(&job.log), NOTICE_TAIL_BYTES);
    let output = match (tail.trim().is_empty(), cut) {
        (true, _) => "No output.".to_string(),
        (false, true) => format!(
            "End of its output (all of it: {}):\n{}",
            job.log,
            tail.trim_end()
        ),
        (false, false) => format!("Output:\n{}", tail.trim_end()),
    };
    JobNotice {
        id: job.id.clone(),
        command: job.command.clone(),
        state: job.state,
        text: format!(
            "{JOB_NOTICE_PREFIX} {} {how}, after {secs}s] `{}`\n{output}",
            job.id,
            short(&job.command)
        ),
        tail,
    }
}

/// The last `max` bytes of a log on whole lines, and whether more came
/// before. An unreadable log reads as empty.
pub fn log_tail(path: &std::path::Path, max: u64) -> (String, bool) {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let read = || -> std::io::Result<(Vec<u8>, bool)> {
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let from = len.saturating_sub(max);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(max).read_to_end(&mut bytes)?;
        Ok((bytes, from > 0))
    };
    let Ok((bytes, cut)) = read() else {
        return (String::new(), false);
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    match (cut, text.split_once('\n')) {
        // The first line is most likely torn.
        (true, Some((_, rest))) if !rest.is_empty() => (rest.to_string(), true),
        _ => (text, cut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(
        session: SessionId,
        command: &str,
        log: &std::path::Path,
    ) -> (String, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        (
            register(
                session,
                command,
                log.to_path_buf(),
                None,
                std::time::Duration::ZERO,
                tx,
                None,
            ),
            rx,
        )
    }

    #[test]
    fn a_settled_command_leaves_one_notice_with_the_end_of_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.log");
        let lines: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&log, lines).unwrap();
        let session = uuid::Uuid::new_v4();
        let (id, _rx) = start(session, "make all", &log);
        assert_eq!(id, "bg1");
        assert!(!has_notices(session));

        settle(session, &id, JobState::Exited { code: Some(2) });
        assert!(has_notices(session));
        let notices = take_notices(session);
        assert_eq!(notices.len(), 1);
        let text = &notices[0].text;
        assert!(
            text.starts_with("[background command bg1 finished, exit code: 2"),
            "{text}"
        );
        assert!(text.contains("`make all`"), "{text}");
        assert!(text.ends_with("line 999"), "{text}");
        assert!(text.contains(&log.display().to_string()), "{text}");
        assert!(!text.contains("line 0\n"), "only the end: {text}");
        assert!(!has_notices(session), "taken once");
        assert_eq!(running(session), vec![]);
        assert_eq!(list(session).len(), 1, "a settled command stays listed");
        forget(session);
    }

    #[test]
    fn the_time_counts_from_the_start_of_the_command() {
        let session = uuid::Uuid::new_v4();
        let ran = std::time::Duration::from_secs(120);
        let (tx, _rx) = oneshot::channel();
        let id = register(session, "make", "/none.log".into(), None, ran, tx, None);
        settle(session, &id, JobState::Exited { code: Some(0) });
        let text = &take_notices(session)[0].text;
        // The clock may tick over in between.
        assert!(
            text.contains("after 120s") || text.contains("after 121s"),
            "{text}"
        );
        forget(session);
    }

    #[test]
    fn stop_reaches_only_its_own_session_and_only_once() {
        let log = std::path::Path::new("/nonexistent.log");
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let (id, mut rx) = start(a, "sleep 9", log);
        assert!(stop(b, &id).is_err());
        assert!(rx.try_recv().is_err());
        stop(a, &id).unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(stop(a, &id).unwrap_err().contains("already ended"));
        forget(a);
    }

    #[test]
    fn a_finished_run_drops_its_commands_unless_they_outlive_it() {
        let log = std::path::Path::new("/nonexistent.log");
        let session = uuid::Uuid::new_v4();
        let (id, mut rx) = start(session, "sleep 9", log);
        drop(RunJobs::new(session, true));
        assert_eq!(running(session).len(), 1);
        drop(RunJobs::new(session, false));
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        settle(session, &id, JobState::Stopped);
        assert!(!has_notices(session), "nobody is left to tell");
        assert_eq!(list(session), vec![]);
    }

    #[test]
    fn old_settled_commands_fall_off_the_list_and_running_ones_stay() {
        let log = std::path::Path::new("/nonexistent.log");
        let session = uuid::Uuid::new_v4();
        let (first, _keep) = start(session, "server", log);
        for _ in 0..KEPT_SETTLED + 5 {
            let (id, _rx) = start(session, "true", log);
            settle(session, &id, JobState::Exited { code: Some(0) });
        }
        let listed = list(session);
        assert_eq!(listed.len(), KEPT_SETTLED + 1);
        assert_eq!(listed[0].id, first);
        assert_eq!(listed[1].id, "bg7", "the oldest settled ones went");
        forget(session);
    }
}
