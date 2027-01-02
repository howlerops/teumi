//! `bash` tool (LEDGER T1) — shell execution with output caps and timeouts.

use crate::common::{arg_str, internal_tool_error, opt_bool, opt_u64, tool_err};
use crate::compress;
use crate::file_changes::LOOK_LIMIT;
use crate::live_tail::LiveTail;
use crate::proc_watch::{self, Still};
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use teumi_core::fsguard;
use teumi_core::hooks::scrub_tokio_command;
use teumi_core::instruction_guard;
use teumi_core::leftover;
use teumi_core::{Result, Tool, ToolCtx, ToolOutcome, ToolSpec};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::JoinHandle;

/// Default command timeout.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Hard ceiling for `timeout_ms`.
pub const MAX_TIMEOUT_MS: u64 = 600_000;
/// Byte cap applied to command output before the exit-code line.
pub const MAX_BYTES: usize = 10 * 1024;

/// Runs a shell command (`sh -c`, `cmd /C` on Windows) with
/// `cwd = ctx.working_dir`. Captures stdout followed by stderr (blocking
/// readers on the tokio runtime), caps output at 10KB, and always appends an
/// `exit code: N` line. Non-zero exit codes and signal terminations are error
/// outcomes.
///
/// `background: true` starts the command beside the agent (see
/// [`teumi_core::jobs`]) and returns at once. A foreground command that
/// outlives its timeout moves there instead of dying, with the output so far
/// in the result, and so does one that hangs or is silent for minutes (see
/// [`crate::proc_watch`]). Only without a session (or with the session's
/// background slots full) does a timeout kill the command.
pub struct BashTool;

/// What the model is told of the shell. A Mac's own tools refuse options that
/// it takes for granted, and nothing else in the prompt names the system.
fn described(os: &str, text: &str) -> String {
    match os {
        "macos" => format!(
            "{text} This is macOS: its tools are BSD's, without GNU options (`cat -et`, not \
             `cat -A`)."
        ),
        _ => text.to_string(),
    }
}

#[async_trait]
impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: described(
                std::env::consts::OS,
                "Run a shell command (`sh -c`) in the working dir. Returns stdout+stderr and \
                 the exit code, capped at 10KB (48KB, never trimmed, when it only prints \
                 files). Output of common commands is trimmed to what matters, with a pointer \
                 to the full text. A command still running after timeout_ms moves to the \
                 background, as does one silent for minutes. background: true starts it there \
                 at once (servers, watchers, long builds): you get its log file to read any \
                 time and a message when it ends, so go on with other work, never poll or \
                 sleep for it. Nothing else to do: `wait bg1`. Background \
                 commands stop when the session ends; a service that MUST outlive it: \
                 `setsid nohup CMD >log 2>&1 </dev/null &`. Not for file IO: \
                 read/edit/write/replace do that with diffs (cat, sed -i and heredocs are \
                 redirected). Tests: name the files or packages of the code you changed and \
                 of its callers; the whole suite only where nothing narrower will do, a long \
                 one once, at the end. Old failure or yours? Run only that test on the old \
                 code; a long suite there once at most, first, in the background. No \
                 tail or head behind tests: they hide progress and exit code, and output \
                 is trimmed anyway. After a failing test list, read every implicated file in \
                 one turn and fix them all before testing again.",
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_ms": {"type": "integer", "description": "Foreground ms (default 120000, max 600000)."},
                    "background": {"type": "boolean", "description": "Start it in background."},
                    "independent": {"type": "boolean", "description": "For long tests and scripts that change no project file, not even briefly, and need no other call of this turn: they run beside the others."},
                    "raw": {"type": "boolean", "description": "Do not trim the output."}
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        const NAME: &str = "bash";
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(command) = arg_str(&args, "command") else {
            return Ok(tool_err(NAME, "missing `command`", MAX_BYTES));
        };
        if let Some(wait) = crate::bash_wait::waits_for(command, ctx) {
            let limit = opt_u64(&args, "timeout_ms").unwrap_or(MAX_TIMEOUT_MS);
            let limit = Duration::from_millis(limit.clamp(1, MAX_TIMEOUT_MS));
            let (mut waited, over) = crate::bash_wait::wait(ctx, &wait.ids, limit).await;
            let Some(rest) = wait.rest else {
                return Ok(waited);
            };
            let why = if !over {
                NOT_RUN_YET
            } else if wait.if_ok && crate::bash_wait::failed(ctx, &wait.ids) {
                NOT_RUN_FAILED
            } else {
                ""
            };
            if !why.is_empty() {
                // No success: what follows may be a check, and it did not run.
                waited.is_error = true;
                waited.content.push_str(why);
                return Ok(waited);
            }
            let mut next = args.clone();
            next["command"] = json!(rest);
            return Ok(with_wait(waited, self.execute(next, ctx).await?));
        }
        let background = opt_bool(&args, "background").unwrap_or(false);
        let last = crate::bash_wait::at_the_end(command, ctx).filter(|_| !background);
        if let Some((first, wait)) = last {
            let started = std::time::Instant::now();
            let mut next = args.clone();
            next["command"] = json!(first);
            let done = self.execute(next, ctx).await?;
            let runs_on = done.meta.as_ref().is_some_and(|m| m.get("job").is_some());
            if runs_on || (wait.if_ok && done.is_error) {
                return Ok(done);
            }
            let limit = opt_u64(&args, "timeout_ms").unwrap_or(MAX_TIMEOUT_MS);
            let limit = Duration::from_millis(limit.clamp(1, MAX_TIMEOUT_MS));
            let left = limit.saturating_sub(started.elapsed());
            let (waited, _) = crate::bash_wait::wait(ctx, &wait.ids, left).await;
            return Ok(with_wait(waited, done));
        }
        if let Some(message) = crate::bash_wait::misplaced(command, ctx) {
            return Ok(tool_err(NAME, message, MAX_BYTES));
        }
        let raw = opt_bool(&args, "raw").unwrap_or(false);
        // Who a background command belongs to; `None` keeps it foreground.
        let owner = JobOwner::of(ctx);
        if background {
            if owner.is_none() {
                return Ok(tool_err(
                    NAME,
                    "background commands need a session; run it in the foreground",
                    MAX_BYTES,
                ));
            }
            if !owner.as_ref().is_some_and(JobOwner::has_room) {
                return Ok(tool_err(NAME, jobs_full(), MAX_BYTES));
            }
        }
        let timeout_ms = opt_u64(&args, "timeout_ms")
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1, MAX_TIMEOUT_MS);

        // Sandbox routing (A2, D6): under Seatbelt (macOS) or Bubblewrap
        // (Linux) the whole shell runs inside the OS sandbox (network denied,
        // writes fenced to the workspace + temp dirs). Both paths share the
        // spawn, capped capture, timeout and interrupt handling below.
        let sandboxed = !matches!(ctx.sandbox, teumi_core::SandboxPolicy::Off);
        // Holds the Seatbelt profile file until the child has exited.
        let mut prepared = if sandboxed {
            Some(
                teumi_core::sandbox::shell_command(ctx.sandbox, command, &ctx.working_dir)
                    .map_err(|err| internal_tool_error(NAME, err.to_string()))?,
            )
        } else {
            None
        };
        let mut plain;
        let cmd: &mut Command = match prepared.as_mut() {
            Some(prepared) => {
                // D9 holds for the sandboxed shell too (see the plain branch).
                scrub_tokio_command(&mut prepared.command);
                &mut prepared.command
            }
            None => {
                plain = Command::new(shell());
                // D9: provider secrets never reach the child environment.
                scrub_tokio_command(&mut plain);
                plain
                    .args(shell_args(command))
                    .current_dir(&ctx.working_dir);
                instruction_guard::mark(&mut plain, &ctx.working_dir);
                &mut plain
            }
        };
        // The session's own secrets, after the scrub: one may well be called
        // what the scrub removes.
        if let Some(engine) = &ctx.engine {
            cmd.envs(engine.config.secrets.env());
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Own process group: on timeout or interrupt the WHOLE tree
        // (grandchildren like `cargo`, pipelines, `cmd &`) is signaled, not
        // just the `sh`.
        #[cfg(unix)]
        cmd.process_group(0);

        // What the command changes on disk (see `file_changes`): taken
        // before it runs, compared once it has exited.
        let snapshot = {
            let (command, dir) = (command.to_string(), ctx.working_dir.clone());
            fsguard::run_within(&ctx.working_dir, LOOK_LIMIT, move || {
                crate::file_changes::Snapshot::take(&command, &dir)
            })
        };
        let snapshot = snapshot.await.ok();
        let child_started = std::time::Instant::now();
        let mut child = cmd.spawn().map_err(|e| {
            if sandboxed {
                internal_tool_error(
                    NAME,
                    teumi_core::sandbox::spawn_error(ctx.sandbox, &e).to_string(),
                )
            } else {
                internal_tool_error(NAME, format!("failed to spawn `{command}`: {e}"))
            }
        })?;
        // Armed until the child is reaped normally. If this future is dropped
        // mid-command (user interrupt), the guard kills the group on the way out.
        let mut group = GroupGuard::armed(&child);
        let child_pid = child.id();
        if guards(ctx) {
            instruction_guard::follow(&ctx.working_dir, child.id());
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| internal_tool_error(NAME, "stdout was not captured"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| internal_tool_error(NAME, "stderr was not captured"))?;

        // Shown while it runs, unless it goes to the background at once.
        let live = LiveTail::of(ctx).filter(|_| !background);
        // Readers run concurrently with `wait` so full pipes never deadlock.
        let out_reader = spawn_capture(stdout, live.clone());
        let err_reader = spawn_capture(stderr, live.clone());

        // Should Teumi be killed while it runs, the session says so later.
        let noted = ctx.engine.as_ref().zip(ctx.session_id).zip(child_pid);
        if let Some(owner) = owner.as_ref().filter(|_| background) {
            if let Some(((engine, session), pid)) = noted {
                leftover::note_now(engine.store.as_ref(), session, pid, command).await;
            }
            let ran = Duration::ZERO;
            return Ok(
                match owner.adopt(
                    command,
                    ran,
                    (child, group),
                    (out_reader, err_reader),
                    prepared,
                ) {
                    Ok(job) => job_outcome(
                        format!(
                            "started in the background as {}{}. Its output goes to {} (read it \
                             any time). You get a message when it ends.",
                            job.id,
                            pid_note(child_pid),
                            job.log.display()
                        ),
                        &job.id,
                    ),
                    Err(message) => tool_err(NAME, message, MAX_BYTES),
                },
            );
        }

        let ended = async {
            match &live {
                Some(live) => tokio::select! {
                    status = child.wait() => status,
                    never = live.tell() => match never {},
                },
                None => child.wait().await,
            }
        };
        let limit = Duration::from_millis(timeout_ms);
        // Only a command that can go on in the background is given back
        // before its time is up: nothing is killed for being slow.
        let owner = owner.filter(JobOwner::has_room);
        // One that took longer before and came to its end may do so again.
        let took = ctx
            .session_id
            .and_then(|id| teumi_core::jobs::took_before(id, command));
        let tests_took = ctx
            .session_id
            .and_then(|id| teumi_core::jobs::tests_took(id, command));
        let stuck = proc_watch::patience(took, tests_took);
        let pid = child_pid.filter(|_| owner.is_some());
        let still = async {
            match pid {
                Some(pid) => {
                    let printed = || lock(&out_reader.0).printed + lock(&err_reader.0).printed;
                    proc_watch::still(pid, printed, Some(stuck)).await
                }
                None => std::future::pending().await,
            }
        };
        let note = async {
            if let Some(((engine, session), pid)) = noted {
                leftover::note(engine.store.as_ref(), session, pid, command).await;
            }
            std::future::pending::<std::convert::Infallible>().await
        };
        // Bind first: the futures borrow `child`; the match must not.
        let waited = tokio::select! {
            biased;
            status = ended => Ok(status),
            never = note => match never {},
            still = still => Err(Some(still)),
            () = tokio::time::sleep(limit) => Err(None),
        };
        match waited {
            Ok(Ok(status)) => {
                group.disarm();
                let (out, err) = settle_readers(out_reader, err_reader).await;
                // The time the call spent on the child (spawn to the pipes
                // closing): not harness overhead (G7).
                let ran = child_started.elapsed();
                let wait_us = u64::try_from(ran.as_micros()).unwrap_or(u64::MAX);
                if let Some(session) = ctx.session_id.filter(|_| status.code().is_some()) {
                    teumi_core::jobs::note_tests(session, command, ran);
                }
                let truncated = out.truncated || err.truncated;
                let text = clean_output(ctx, merged_output(&out, &err));
                let code_line = match status.code() {
                    Some(code) => format!("exit code: {code}"),
                    None => "exit code: terminated by signal".to_string(),
                };
                // A command that only prints workspace files: the content is
                // what the model asked for, so no trimming and no relay
                // summary, only the larger file cap (see `file_output`).
                let file_prints =
                    teumi_core::bash_intercept::file_prints(command, Some(&ctx.working_dir));
                let capped_files = match &file_prints {
                    Some(prints) => {
                        let (prints, wd, text) =
                            (prints.clone(), ctx.working_dir.clone(), text.clone());
                        fsguard::run_within(&ctx.working_dir, LOOK_LIMIT, move || {
                            crate::file_output::cap_file_output(
                                &text,
                                &prints,
                                crate::file_output::cap(),
                                &|file| read_workspace_text(&wd, file),
                            )
                        })
                        .await
                        .ok()
                    }
                    None => None,
                };
                // Command-aware trimming (on by default; `raw: true` or the
                // process switch turns it off). The raw text is kept on disk.
                let trimmed = if raw || !compress::enabled() || capped_files.is_some() {
                    None
                } else {
                    trim_output(command, &text, status.code())
                };
                let shown = match &trimmed {
                    Some((body, _)) => body.as_str(),
                    None => text.as_str(),
                };
                // Read-before-edit gate: a file whose text stands whole in what
                // the model gets is read, as with the `read` tool.
                let whole = match &capped_files {
                    Some(capped) => !capped.was_cut(),
                    None => trimmed.is_none() && text.len() <= RELAY_THRESHOLD_BYTES,
                };
                if let Some(engine) = ctx.engine.as_ref().filter(|_| whole && !truncated) {
                    let mut files =
                        teumi_core::bash_intercept::files_to_print(command, Some(&ctx.working_dir));
                    if !files.is_empty() || crate::file_output::prints_found_files(command) {
                        let (wd, text) = (ctx.working_dir.clone(), text.clone());
                        let command = command.to_string();
                        let shown = fsguard::run_within(&ctx.working_dir, LOOK_LIMIT, move || {
                            files.extend(crate::file_output::found_files(&wd, &command, &text));
                            crate::file_output::shown_whole(&wd, &files, &text)
                        });
                        for (path, content) in shown.await.unwrap_or_default() {
                            let gate = &engine.tools.read_gate;
                            gate.saw_in(ctx.session_id, &path, content.as_bytes());
                        }
                    }
                }
                let body = match &capped_files {
                    // File content is passed through exactly (no ANSI or
                    // blank-line reduction): an exact-match edit may copy it.
                    Some(capped) => with_truncation_marker(capped.render(), truncated),
                    None => with_truncation_marker(
                        reduce_output(relay_oversized(shown), body_budget(truncated)),
                        truncated,
                    ),
                };
                let mut meta = json!({"wait_us": wait_us});
                if let Some((_, filter)) = trimmed {
                    meta["compression"] = json!({
                        "filter": filter,
                        "raw_bytes": untrimmed_view_len(&text, truncated),
                        "sent_bytes": body.len(),
                    });
                }
                let meta = Some(meta);
                let (changes, written) = changes_of(ctx, snapshot).await;
                // G8: files this command wrote count as claimed (or warn).
                let notes = claim_notes(ctx, &written);
                let content = [Some(body), notes, changes, Some(code_line)]
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(ToolOutcome {
                    content,
                    is_error: status.code().is_none_or(|c| c != 0),
                    usage: None,
                    meta,
                    pictures: Vec::new(),
                })
            }
            Ok(Err(e)) => Err(internal_tool_error(NAME, format!("wait failed: {e}"))),
            // Out of foreground time, or silent for too long: it goes on in
            // the background, and the result says what it printed so far.
            Err(why) if owner.is_some() => {
                let owner = owner.as_ref().ok_or_else(|| {
                    internal_tool_error(NAME, "a background command lost its session")
                })?;
                let (out, err) = (peek_captured(&out_reader.0), peek_captured(&err_reader.0));
                let truncated = out.truncated || err.truncated;
                let text = clean_output(ctx, merged_output(&out, &err));
                let body =
                    with_truncation_marker(reduce_output(text, body_budget(truncated)), truncated);
                let running = clean_output(ctx, now_running(child_pid).await);
                let ran = child_started.elapsed();
                match owner.adopt(
                    command,
                    ran,
                    (child, group),
                    (out_reader, err_reader),
                    prepared,
                ) {
                    Ok(job) => {
                        let advice = match why {
                            Some(Still::Idle(_)) => IDLE_ADVICE,
                            _ => "",
                        };
                        let mut outcome = job_outcome(
                            format!(
                                "{body}\n{}; moved to the background as {}{}. Output so far is \
                                 above; all of it goes to {}. You get a message when it ends; \
                                 with nothing else to do, run `wait {}`.{advice}{running}",
                                why_given_back(why, timeout_ms, tests_took),
                                job.id,
                                pid_note(child_pid),
                                job.log.display(),
                                job.id,
                            ),
                            &job.id,
                        );
                        if let Some(meta) = &mut outcome.meta {
                            meta["wait_us"] =
                                json!(u64::try_from(ran.as_micros()).unwrap_or(u64::MAX));
                        }
                        Ok(outcome)
                    }
                    // The log could not be created; the command was stopped.
                    Err(message) => Ok(ToolOutcome::err(format!(
                        "{body}\ncommand stopped after {} s ({message}); partial output above",
                        ran.as_secs()
                    ))),
                }
            }
            Err(_) => {
                kill_child_tree(&mut child).await;
                group.disarm();
                let (out, err) = settle_readers(out_reader, err_reader).await;
                let truncated = out.truncated || err.truncated;
                let text = clean_output(ctx, merged_output(&out, &err));
                let body =
                    with_truncation_marker(reduce_output(text, body_budget(truncated)), truncated);
                // What the killed command got done before the deadline.
                let (changes, _) = changes_of(ctx, snapshot).await;
                let note = format!(
                    "{body}\ncommand timed out after {timeout_ms} ms and was killed; partial output above"
                );
                Ok(ToolOutcome::err(match changes {
                    Some(changes) => format!("{note}\n{changes}"),
                    None => note,
                }))
            }
        }
    }
}

/// What the command changed on disk: the section of its result and the paths.
/// The session log gets what each file held before, for `/rewind`.
async fn changes_of(
    ctx: &ToolCtx,
    snapshot: Option<crate::file_changes::Snapshot>,
) -> (Option<String>, Vec<PathBuf>) {
    if guards(ctx) {
        // What nobody said yes to is no change of the command's.
        let dir = ctx.working_dir.clone();
        let _ = fsguard::run_within(&ctx.working_dir, LOOK_LIMIT, move || {
            instruction_guard::put_back_now(&dir);
        })
        .await;
    }
    let Some(snapshot) = snapshot else {
        return (None, Vec::new());
    };
    let changes = fsguard::run_within(&ctx.working_dir, LOOK_LIMIT, move || snapshot.changes())
        .await
        .unwrap_or_default();
    let written = changes.files.iter().map(|f| f.path.clone()).collect();
    crate::common::record_prior_files(ctx, changes.files).await;
    (changes.section, written)
}

/// Whether changes to `AGENTS.md` and `CLAUDE.md` wait for a person's yes.
fn guards(ctx: &ToolCtx) -> bool {
    ctx.engine
        .as_ref()
        .is_some_and(|engine| engine.config.guard_instructions)
}

/// The session (and its client) a background command of this call belongs to.
struct JobOwner {
    session: teumi_core::SessionId,
    /// Only a session whose commands outlive the run reports them to its
    /// client: a sub-agent's sink is its parent's, which has jobs of its own.
    sink: Option<Arc<teumi_core::ToolActivitySink>>,
}

/// A command handed over to the background.
struct Adopted {
    id: String,
    log: PathBuf,
}

type Reader = (SharedCapture, JoinHandle<()>);

impl JobOwner {
    fn of(ctx: &ToolCtx) -> Option<Self> {
        let config = &ctx.engine.as_ref()?.config;
        Some(Self {
            session: ctx.session_id?,
            sink: config
                .on_tool_event
                .clone()
                .filter(|_| config.jobs_outlive_run),
        })
    }

    fn has_room(&self) -> bool {
        teumi_core::jobs::has_room(self.session)
    }

    /// Take over a running child: its output so far and from now on goes to
    /// a private log file, and a task waits for its end or for a stop. On an
    /// error the child is killed (`group` drops here).
    fn adopt(
        &self,
        command: &str,
        ran: Duration,
        (mut child, mut group): (tokio::process::Child, GroupGuard),
        readers: (Reader, Reader),
        sandbox: Option<teumi_core::sandbox::SandboxedCommand>,
    ) -> std::result::Result<Adopted, String> {
        let (out, err) = readers;
        let log =
            redirect_to_log(command, &out.0, &err.0).ok_or("its log file could not be created")?;
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let session = self.session;
        let id = teumi_core::jobs::register(
            session,
            command,
            log.clone(),
            child.id(),
            ran,
            stop,
            self.sink.clone(),
        );
        let job = id.clone();
        tokio::spawn(async move {
            // Holds the Seatbelt profile file until the child has exited.
            let _sandbox = sandbox;
            let ended = tokio::select! {
                status = child.wait() => Some(status),
                // A stop, or the session is gone (the sender was dropped).
                _ = &mut stopped => None,
            };
            let state = match ended {
                Some(status) => teumi_core::JobState::Exited {
                    code: status.ok().and_then(|s| s.code()),
                },
                None => {
                    kill_child_tree(&mut child).await;
                    teumi_core::JobState::Stopped
                }
            };
            group.disarm();
            let _ = settle_readers(out, err).await;
            teumi_core::jobs::settle(session, &job, state);
        });
        Ok(Adopted { id, log })
    }
}

/// What to make of [`Still::Idle`], without a guess at which it is.
const IDLE_ADVICE: &str = " Such silence is normal when the work goes on elsewhere (a \
     container, another machine, a daemon), and then it is no reason to stop it. If it takes \
     longer than it should, look at what runs there (`ps`) before you decide.";

/// The result of a call that waited and ran a command: the wait first, since
/// the exit code is the last line, and the time spent in both.
fn with_wait(waited: ToolOutcome, mut ran: ToolOutcome) -> ToolOutcome {
    ran.content = format!("{}\n{}", waited.content, ran.content);
    let spent = |meta: &Option<Value>| meta.as_ref()?.get("wait_us")?.as_u64();
    let both = spent(&waited.meta).unwrap_or(0) + spent(&ran.meta).unwrap_or(0);
    if let Some(meta) = &mut ran.meta {
        meta["wait_us"] = json!(both);
    }
    ran
}

/// Follows on a `wait` that came back too soon for the commands after it.
const NOT_RUN_YET: &str = "\nWhat follows `wait` in this call was not run.";

/// Follows on `wait bg1 && ...` when bg1 failed.
const NOT_RUN_FAILED: &str = "\nNot all went well there, so what follows `&&` was not run.";

/// Why a command that still runs is no longer waited for.
fn why_given_back(why: Option<Still>, timeout_ms: u64, tests_took: Option<Duration>) -> String {
    match why {
        None => format!("still running after {timeout_ms} ms"),
        Some(Still::Idle(idle)) => format!(
            "still running, but silent for {} s, with no CPU used for it on this computer",
            idle.as_secs()
        ),
        Some(Still::Stuck(idle)) => format!(
            "still running, but silent for {} s, with no CPU used and no connection open: it \
             hangs, or waits for a timer or a lock{}",
            idle.as_secs(),
            tests_took.map_or(String::new(), |took| format!(
                " (tests here ended within {} s before)",
                took.as_secs() + 1
            ))
        ),
        Some(Still::Busy(silent)) => format!(
            "still running and at work, here or in a container, but silent for {} s",
            silent.as_secs()
        ),
    }
}

/// What a command runs at the moment, as the end of a result.
pub(crate) async fn now_running(pid: Option<u32>) -> String {
    let Some(pid) = pid else {
        return String::new();
    };
    let lines = tokio::task::spawn_blocking(move || proc_watch::running(pid)).await;
    match lines.unwrap_or_default() {
        lines if lines.is_empty() => lines,
        lines => format!("\nRunning in it now:\n{lines}"),
    }
}

fn jobs_full() -> String {
    format!(
        "{} background commands already run in this session; wait for one to end or stop one \
         (`kill -- -PID`)",
        teumi_core::jobs::MAX_RUNNING
    )
}

/// How to stop it: the shell leads its own process group.
fn pid_note(pid: Option<u32>) -> String {
    pid.map(|pid| format!(" (stop it with `kill -- -{pid}`)"))
        .unwrap_or_default()
}

/// A result that is not a verdict: the command still runs. `meta.job` tells
/// the engine so, whatever the output so far looks like.
fn job_outcome(content: String, id: &str) -> ToolOutcome {
    ToolOutcome {
        content: content.trim_start().to_string(),
        is_error: false,
        usage: None,
        meta: Some(json!({"job": id})),
        pictures: Vec::new(),
    }
}

/// G8 (`[pair] intercom = "claims"`): after a partner's command wrote files,
/// claim the free ones and name the ones another live partner holds (the
/// command already ran, so this can only warn and tell the lead).
fn claim_notes(ctx: &ToolCtx, written: &[PathBuf]) -> Option<String> {
    let intercom = ctx.engine.as_ref()?.config.intercom.as_ref()?;
    let seat = intercom.seat.as_ref()?;
    if intercom.mode() != teumi_core::board::IntercomMode::Claims || written.is_empty() {
        return None;
    }
    let warnings = seat.board.note_written(&seat.author, written);
    (!warnings.is_empty()).then(|| format!("claim conflicts:\n{}", warnings.join("\n")))
}

/// Text of a workspace file for the file-output cap's boundary math: UTF-8
/// files up to 4 MiB, relative to `dir`.
fn read_workspace_text(dir: &Path, file: &str) -> Option<String> {
    let path = crate::common::resolve_path(dir, file);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Kills the child's process group when dropped, unless disarmed. The group
/// is only signaled while the child is unreaped, so its pgid cannot have been
/// recycled. A bare `kill_on_drop` would leave grandchildren running.
struct GroupGuard {
    pgid: Option<i32>,
}

impl GroupGuard {
    fn armed(child: &tokio::process::Child) -> Self {
        Self {
            pgid: child.id().map(|pid| pid as i32),
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            kill_group(pgid);
        }
    }
}

/// SIGKILL every process in the group `pgid` (the spawned shell's pid).
#[cfg(unix)]
fn kill_group(pgid: i32) {
    // Negative pid = the whole group (we spawned with group 0).
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
}
#[cfg(not(unix))]
fn kill_group(_pgid: i32) {}

/// Kill the spawned shell AND its process group (grandchildren included),
/// then reap. `child.kill()` alone would leave `cargo`, pipelines, and
/// background spawns running as orphans.
async fn kill_child_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        kill_group(pid as i32);
    }
    // A process that waits for a drive that does not answer cannot be killed
    // until it does: signal it and go on. The runtime reaps it when it ends.
    let _ = child.start_kill();
    let _ = tokio::time::timeout(KILL_WAIT, child.wait()).await;
}

/// How long a killed command may take to go away.
const KILL_WAIT: Duration = Duration::from_secs(2);

/// Runs the command-aware filter over `text`. On a trim, the full text is
/// saved to the private relay directory and the body ends with a footer
/// naming the filter and that file. Returns the body and the filter label.
fn trim_output(command: &str, text: &str, code: Option<i32>) -> Option<(String, &'static str)> {
    let trimmed = compress::compress(command, text, code)?;
    let full = relay_to_dir(&relay_dir(), text);
    let footer = compress::footer(&trimmed, full.as_deref());
    let body = if trimmed.text.trim().is_empty() {
        footer
    } else {
        format!("{}\n{footer}", trimmed.text)
    };
    Some((body, trimmed.filter))
}

/// How many bytes of output the model would have seen without trimming:
/// the same relay summary and cap the untrimmed path applies, so savings
/// are counted against what really would have been sent.
fn untrimmed_view_len(text: &str, truncated: bool) -> usize {
    const PLACEHOLDER: &str = "/run/user/1000/teumi-relay/1766000000-12345-1-0123abcd.txt";
    let shown = if text.len() > RELAY_THRESHOLD_BYTES {
        summarize_relayed(text, Path::new(PLACEHOLDER))
    } else {
        text.to_string()
    };
    with_truncation_marker(reduce_output(shown, body_budget(truncated)), truncated).len()
}

/// Phase 13 token-efficient I/O: output above this size is relayed to disk
/// and the model sees only a head+tail summary — the full text stays one
/// `read` away instead of flooding the context window.
pub const RELAY_THRESHOLD_BYTES: usize = 8 * 1024;
const RELAY_HEAD_LINES: usize = 30;
const RELAY_TAIL_LINES: usize = 15;

/// Relay oversized output to a temp file and return a head+tail summary
/// with the relay path. Under the threshold, the text passes through
/// unchanged.
fn relay_oversized(text: &str) -> String {
    if text.len() <= RELAY_THRESHOLD_BYTES {
        return text.to_string();
    }
    match relay_to_dir(&relay_dir(), text) {
        Some(path) => summarize_relayed(text, &path),
        // Relay is best-effort: fall back to the old hard cap.
        None => text.to_string(),
    }
}

/// Relay directory for this user. `$XDG_RUNTIME_DIR` is already private to
/// the user; otherwise a per-user name under the temp dir, so another local
/// user cannot pre-create the directory the relay writes into.
fn relay_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(base) => PathBuf::from(base).join("teumi-relay"),
        None => std::env::temp_dir().join(format!("teumi-relay-{}", owner_tag())),
    }
}

#[cfg(unix)]
fn owner_tag() -> String {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }.to_string()
}
#[cfg(not(unix))]
fn owner_tag() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// Relay files older than this are pruned when a new one is written.
const RELAY_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Writes `text` as a new 0600 file in the private relay directory `dir`,
/// pruning old relay files first. `None` when the directory fails
/// verification or the write fails.
fn relay_to_dir(dir: &Path, text: &str) -> Option<PathBuf> {
    if !prepare_private_dir(dir) {
        return None;
    }
    prune_old_relays(dir, RELAY_RETENTION);
    let path = dir.join(relay_name(text, "txt"));
    create_private_file(&path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()))
        .ok()?;
    Some(path)
}

/// A file name nobody else in the relay directory takes. Every Teumi of this
/// user writes there, and one Teumi writes there from several commands at a
/// time, so the time and the content alone can be the same twice.
fn relay_name(content: &str, extension: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "{}-{}-{}-{}.{extension}",
        chrono_now_compact(),
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        fnv8(content.as_bytes())
    )
}

/// Bytes of output a background command's log keeps. A chatty server left
/// running for days must not fill the disk.
const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024;

/// Last line of a log that reached [`MAX_LOG_BYTES`].
const LOG_FULL: &str = "\n[log stopped at 32 MB; the command keeps running]\n";

/// The log file of a background command, shared by its two pipe readers.
struct JobLog {
    file: std::fs::File,
    room: u64,
}

impl JobLog {
    fn write(&mut self, bytes: &[u8]) {
        use std::io::Write as _;
        if self.room == 0 {
            return;
        }
        let take = bytes
            .len()
            .min(usize::try_from(self.room).unwrap_or(usize::MAX));
        self.room -= take as u64;
        let _ = self.file.write_all(&bytes[..take]);
        if self.room == 0 {
            let _ = self.file.write_all(LOG_FULL.as_bytes());
        }
    }
}

/// Send both streams of a running command to a new private log file: what
/// they captured so far first, then everything that follows.
fn redirect_to_log(command: &str, out: &SharedCapture, err: &SharedCapture) -> Option<PathBuf> {
    let dir = relay_dir();
    if !prepare_private_dir(&dir) {
        return None;
    }
    prune_old_relays(&dir, RELAY_RETENTION);
    let path = dir.join(relay_name(command, "log"));
    let log = Arc::new(Mutex::new(JobLog {
        file: create_private_file(&path).ok()?,
        room: MAX_LOG_BYTES,
    }));
    for stream in [out, err] {
        let mut captured = lock(stream);
        let bytes = std::mem::take(&mut captured.bytes);
        captured.log = Some(Arc::clone(&log));
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(&bytes);
    }
    Some(path)
}

/// Creates `dir` with mode 0700 and verifies it: a real directory (not a
/// symlink), owned by the current uid. A loose mode is tightened only on a
/// directory we own; anything else is refused.
fn prepare_private_dir(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
        // AlreadyExists is expected; the verification below decides.
        let _ = std::fs::DirBuilder::new().mode(0o700).create(dir);
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return false;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return false;
        }
        // SAFETY: getuid has no preconditions and cannot fail.
        if meta.uid() != unsafe { libc::getuid() } {
            return false;
        }
        if meta.mode() & 0o077 != 0 {
            if std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_err() {
                return false;
            }
            let Ok(meta) = std::fs::symlink_metadata(dir) else {
                return false;
            };
            if meta.mode() & 0o077 != 0 {
                return false;
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(dir);
        dir.is_dir()
    }
}

/// Creates a new file that is readable and writable by the owner only.
/// `create_new` never opens or follows an existing path.
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Best effort: removes regular files in `dir` last modified more than
/// `max_age` ago. Symlinks and directories are left alone.
fn prune_old_relays(dir: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // A quiet server's log can be older than `max_age` and still in use.
        if !meta.is_file() || teumi_core::jobs::is_live_log(&path) {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > max_age) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Head + tail of the relayed text, with the path the full output lives at.
fn summarize_relayed(text: &str, path: &Path) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let head: Vec<&str> = lines.iter().take(RELAY_HEAD_LINES).copied().collect();
    let tail: Vec<&str> = lines
        .iter()
        .rev()
        .take(RELAY_TAIL_LINES)
        .rev()
        .copied()
        .collect();
    format!(
        "{}\n… [+{} of {} lines relayed to {} — read it with the `read` tool] …\n{}",
        head.join("\n"),
        lines.len().saturating_sub(head.len() + tail.len()),
        lines.len(),
        path.display(),
        tail.join("\n"),
    )
}

fn chrono_now_compact() -> String {
    // std::time only: seconds since the epoch keep the filename sortable.
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    )
}

fn fnv8(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", hash & 0xffff_ffff)
}

/// Hard capture ceiling for one stream: the 10KB model-facing cap and the
/// 8KB relay threshold bound what the model sees, this bounds what the
/// agent BUFFERS — a runaway `yes` piped for the full timeout window must
/// not OOM the process. Output past the cap is dropped (the relay file
/// then holds at most the first 1MB).
pub const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// Model-facing marker appended when a stream hit `MAX_CAPTURE_BYTES`.
pub const TRUNCATED_MARKER: &str = "[output truncated at 1 MB]";

/// How long the pipe readers may keep draining after the child has exited. A
/// backgrounded grandchild can hold the pipe open indefinitely; past this
/// window the readers are abandoned and whatever arrived is returned.
const READER_GRACE: Duration = Duration::from_secs(2);

/// One drained pipe. Shared with the reader task so the bytes survive if the
/// task is abandoned during the grace window.
#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    /// Bytes printed in all, those not kept included.
    printed: u64,
    truncated: bool,
    /// Set when the command moved to the background: later output goes
    /// here instead of into `bytes`.
    log: Option<Arc<Mutex<JobLog>>>,
}

type SharedCapture = Arc<Mutex<Captured>>;

fn lock(shared: &SharedCapture) -> MutexGuard<'_, Captured> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts draining `reader` in the background into a capped buffer.
fn spawn_capture<R>(reader: R, live: Option<Arc<LiveTail>>) -> (SharedCapture, JoinHandle<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let shared = SharedCapture::default();
    let task = tokio::spawn(drain_capped(reader, Arc::clone(&shared), live));
    (shared, task)
}

/// Reads to EOF. Past `MAX_CAPTURE_BYTES` the bytes are discarded but the pipe
/// is still drained, so the child keeps running to its real exit status
/// instead of dying of SIGPIPE when we stop reading.
async fn drain_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    shared: SharedCapture,
    live: Option<Arc<LiveTail>>,
) {
    let mut chunk = [0u8; 16384];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if let Some(live) = &live {
            live.push(&chunk[..n]);
        }
        let mut cap = lock(&shared);
        cap.printed += n as u64;
        if let Some(log) = &cap.log {
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write(&chunk[..n]);
            continue;
        }
        let room = MAX_CAPTURE_BYTES.saturating_sub(cap.bytes.len());
        if n > room {
            cap.truncated = true;
        }
        cap.bytes.extend_from_slice(&chunk[..n.min(room)]);
    }
}

/// Waits up to `READER_GRACE` for both readers to reach EOF, then aborts any
/// still reading and returns what each captured.
async fn settle_readers(
    out: (SharedCapture, JoinHandle<()>),
    err: (SharedCapture, JoinHandle<()>),
) -> (Captured, Captured) {
    let (out_shared, mut out_task) = out;
    let (err_shared, mut err_task) = err;
    let _ = tokio::time::timeout(READER_GRACE, async {
        let _ = (&mut out_task).await;
        let _ = (&mut err_task).await;
    })
    .await;
    out_task.abort();
    err_task.abort();
    (take_captured(&out_shared), take_captured(&err_shared))
}

/// What a stream captured so far, left in place.
fn peek_captured(shared: &SharedCapture) -> Captured {
    let captured = lock(shared);
    Captured {
        bytes: captured.bytes.clone(),
        printed: captured.printed,
        truncated: captured.truncated,
        log: None,
    }
}

fn take_captured(shared: &SharedCapture) -> Captured {
    std::mem::take(&mut *lock(shared))
}

/// `text` without the session's secrets. The engine hides them from the
/// model and the log in any case; doing it here as well keeps them out of
/// the saved full output, and a cut from leaving half of one.
pub(crate) fn clean_output(ctx: &ToolCtx, text: String) -> String {
    ctx.engine
        .as_ref()
        .and_then(|engine| engine.config.secrets.clean_text(&text))
        .unwrap_or(text)
}

/// Merges captured streams: stdout, then stderr on its own line if non-empty.
fn merged_output(stdout: &Captured, stderr: &Captured) -> String {
    let mut text = String::from_utf8_lossy(&stdout.bytes).into_owned();
    let err_text = String::from_utf8_lossy(&stderr.bytes);
    if !err_text.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&err_text);
    }
    text
}

/// Byte budget for the reduced body, leaving room for the marker when
/// output was truncated so the final body stays within `MAX_BYTES`.
fn body_budget(truncated: bool) -> usize {
    if truncated {
        MAX_BYTES - TRUNCATED_MARKER.len() - 1
    } else {
        MAX_BYTES
    }
}

/// Appends the truncation marker as the last line of the body.
fn with_truncation_marker(body: String, truncated: bool) -> String {
    match (truncated, body.is_empty()) {
        (false, _) => body,
        (true, true) => TRUNCATED_MARKER.to_string(),
        (true, false) => format!("{body}\n{TRUNCATED_MARKER}"),
    }
}

#[cfg(unix)]
fn shell() -> &'static str {
    "sh"
}
#[cfg(unix)]
fn shell_args(command: &str) -> Vec<String> {
    vec!["-c".into(), command.into()]
}
#[cfg(windows)]
fn shell() -> &'static str {
    "cmd"
}
#[cfg(windows)]
fn shell_args(command: &str) -> Vec<String> {
    vec!["/C".into(), command.into()]
}

#[cfg(test)]
#[path = "bash_background_tests.rs"]
mod background_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn run(args: Value, dir: &std::path::Path) -> ToolOutcome {
        let ctx = ToolCtx {
            engine: None,
            sandbox: teumi_core::SandboxPolicy::Off,
            working_dir: dir.to_path_buf(),
            session_id: None,
        };
        BashTool.execute(args, &ctx).await.expect("execute")
    }

    #[test]
    fn a_mac_is_named_and_nothing_else_is() {
        assert_eq!(described("linux", "Run."), "Run.");
        let mac = described("macos", "Run.");
        assert!(mac.starts_with("Run. This is macOS") && mac.contains("not `cat -A`"));
    }

    #[tokio::test]
    async fn captures_output_and_exit_code() {
        let dir = tempdir().unwrap();
        let out = run(json!({"command": "echo hello"}), dir.path()).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("hello"), "{out:?}");
        assert!(out.content.ends_with("exit code: 0"), "{out:?}");
    }

    #[tokio::test]
    async fn printed_files_are_never_elided_below_the_file_cap() {
        let dir = tempdir().unwrap();
        // Six 3KB files: 18KB in all, past the 10KB cap and the 8KB relay.
        for name in ["a", "b", "c", "d", "e", "f"] {
            let text: String = (1..=100)
                .map(|i| format!("{name} line {i:03} padding padding\n"))
                .collect();
            std::fs::write(dir.path().join(format!("{name}.ts")), text).unwrap();
        }
        let out = run(
            json!({"command": "cd . && cat a.ts b.ts c.ts d.ts e.ts f.ts"}),
            dir.path(),
        )
        .await;
        assert!(!out.is_error, "{out:?}");
        assert!(
            !out.content.contains('\u{2026}'),
            "no elision: {}",
            out.content
        );
        for name in ["a", "b", "c", "d", "e", "f"] {
            assert!(out.content.contains(&format!("{name} line 050 ")), "{name}");
            assert!(out.content.contains(&format!("{name} line 100 ")), "{name}");
        }
    }

    #[tokio::test]
    async fn printed_files_past_the_cap_are_cut_at_a_file_and_named() {
        let dir = tempdir().unwrap();
        for name in ["a", "b", "c"] {
            let text: String = (1..=2000)
                .map(|i| format!("{name} line {i:05} padding padding padding\n"))
                .collect();
            std::fs::write(dir.path().join(format!("{name}.ts")), text).unwrap();
        }
        // Each file is ~86KB: the first alone is over 48KB.
        let out = run(json!({"command": "cd . && cat a.ts b.ts c.ts"}), dir.path()).await;
        assert!(
            out.content.contains("file output capped"),
            "{}",
            out.content
        );
        assert!(out.content.contains("a.ts (lines "), "{}", out.content);
        assert!(
            out.content.contains("b.ts (lines 1-2000)"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("c.ts (lines 1-2000)"),
            "{}",
            out.content
        );
        assert!(out.content.ends_with("exit code: 0"));
    }

    #[tokio::test]
    async fn other_output_keeps_its_trimming_and_cap() {
        let dir = tempdir().unwrap();
        let out = run(
            json!({"command": "for i in $(seq 1 3000); do echo \"test output line $i\"; done"}),
            dir.path(),
        )
        .await;
        assert!(out.content.len() < 11 * 1024, "{}", out.content.len());
    }

    #[tokio::test]
    async fn captures_stderr() {
        let dir = tempdir().unwrap();
        let out = run(json!({"command": "echo oops >&2"}), dir.path()).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("oops"), "{out:?}");
    }

    #[tokio::test]
    async fn a_command_that_edits_a_tracked_file_reports_a_per_file_diff() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "old\nkeep\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        let out = run(
            json!({"command": "printf 'new\\nkeep\\n' > a.txt"}),
            dir.path(),
        )
        .await;
        assert!(!out.is_error, "{out:?}");
        assert!(
            out.content.contains(
                "files changed by this command:\na.txt:1 (+1 -1)\n- old\n+ new\nexit code: 0"
            ),
            "{out:?}"
        );

        // A command that changes nothing, and a read-only one, carry no
        // section.
        let quiet = run(json!({"command": "true"}), dir.path()).await;
        assert!(!quiet.content.contains("files changed"), "{quiet:?}");
        let ls = run(json!({"command": "ls"}), dir.path()).await;
        assert!(!ls.content.contains("files changed"), "{ls:?}");
    }

    #[tokio::test]
    async fn a_command_killed_at_its_deadline_still_reports_what_it_changed() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
        let out = run(
            json!({"command": "echo new > a.txt; sleep 30", "timeout_ms": 400}),
            dir.path(),
        )
        .await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("timed out"), "{out:?}");
        assert!(
            out.content
                .contains("files changed by this command:\na.txt:1 (+1 -1)\n- old\n+ new"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn runs_in_working_dir() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "here").unwrap();
        let out = run(json!({"command": "cat marker.txt"}), dir.path()).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("here"), "{out:?}");
    }

    #[tokio::test]
    async fn nonzero_exit_is_error_outcome() {
        let dir = tempdir().unwrap();
        let out = run(json!({"command": "exit 3"}), dir.path()).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.ends_with("exit code: 3"), "{out:?}");
    }

    #[tokio::test]
    async fn oversized_output_is_relayed_to_disk_with_head_and_tail() {
        let dir = tempdir().unwrap();
        // ~700KB of numbered lines — over the relay threshold.
        let out = run(json!({"command": "seq 1 100000"}), dir.path()).await;
        assert!(!out.is_error, "{out:?}");
        // Head and tail survive, the middle is relayed to a file.
        assert!(out.content.starts_with("1\n"), "head first lines: {out:?}");
        assert!(out.content.contains("100000"), "tail last lines: {out:?}");
        assert!(out.content.contains("relayed to"), "relay marker: {out:?}");
        assert!(
            out.content.contains("read it with the `read` tool"),
            "{out:?}"
        );
        assert!(
            out.content.len() < RELAY_THRESHOLD_BYTES,
            "summary stays lean: {} bytes",
            out.content.len()
        );
        // The relay file exists and holds the full output.
        let marker = "relayed to ";
        let start = out.content.find(marker).expect("relay path") + marker.len();
        let end = out.content[start..].find(" —").expect("relay path end");
        let full = std::fs::read_to_string(&out.content[start..start + end]).unwrap_or_default();
        assert!(full.lines().count() == 100_000, "full output relayed");
    }

    #[cfg(unix)]
    #[test]
    fn relay_directory_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempdir().unwrap();
        let dir = base.path().join("relay");
        let file = relay_to_dir(&dir, &"line\n".repeat(3000)).expect("relayed");
        let dir_mode = std::fs::symlink_metadata(&dir)
            .unwrap()
            .permissions()
            .mode();
        let file_mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700, "dir mode");
        assert_eq!(file_mode & 0o777, 0o600, "file mode");
    }

    #[cfg(unix)]
    #[test]
    fn loose_directory_we_own_is_tightened_before_use() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempdir().unwrap();
        let dir = base.path().join("relay");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let file = relay_to_dir(&dir, &"x\n".repeat(5000)).expect("relayed");
        let dir_mode = std::fs::symlink_metadata(&dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o077, 0, "group/other bits must be cleared");
        assert!(file.starts_with(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_relay_directory_is_refused() {
        let base = tempdir().unwrap();
        let target = base.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let link = base.path().join("relay");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(relay_to_dir(&link, &"x\n".repeat(5000)).is_none());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn old_relay_files_are_pruned() {
        let base = tempdir().unwrap();
        let dir = base.path().join("relay");
        std::fs::create_dir(&dir).unwrap();
        let old = dir.join("old.txt");
        std::fs::write(&old, "stale").unwrap();
        let two_days_ago = std::time::SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();
        let fresh = dir.join("fresh.txt");
        std::fs::write(&fresh, "recent").unwrap();

        let made = relay_to_dir(&dir, &"x\n".repeat(5000)).expect("relayed");
        assert!(!old.exists(), "stale relay file removed");
        assert!(fresh.exists(), "recent relay file kept");
        assert!(made.exists());
    }

    /// Two commands (of two Teumis, or of two sub-agents) that print the same
    /// long text in the same second each keep all of it.
    #[test]
    fn the_same_output_twice_in_a_second_is_kept_twice() {
        let base = tempdir().unwrap();
        let dir = base.path().join("relay");
        let text = "same line\n".repeat(3000);
        let files: std::collections::HashSet<_> = (0..20)
            .map(|_| relay_to_dir(&dir, &text).expect("every copy is kept"))
            .collect();
        assert_eq!(files.len(), 20, "a file each");
        for file in files {
            assert_eq!(std::fs::read_to_string(file).unwrap(), text);
        }
    }

    #[tokio::test]
    async fn small_output_is_not_relayed() {
        let dir = tempdir().unwrap();
        let out = run(json!({"command": "echo tiny"}), dir.path()).await;
        assert!(out.content.contains("tiny"), "{out:?}");
        assert!(!out.content.contains("relayed"), "{out:?}");
    }

    #[tokio::test]
    async fn timeout_kills_and_reports_partial_output() {
        let dir = tempdir().unwrap();
        let out = run(
            json!({"command": "echo partial; sleep 5", "timeout_ms": 300}),
            dir.path(),
        )
        .await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("partial"), "{out:?}");
        assert!(out.content.contains("timed out after 300 ms"), "{out:?}");
    }

    /// Reads a pid written by the shell under test.
    #[cfg(unix)]
    fn read_pid(path: &std::path::Path) -> Option<i32> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    }

    /// True while the pid names a live process (zombies count as gone).
    #[cfg(unix)]
    fn is_alive(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with('Z'),
            Err(_) => true,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backgrounded_child_holding_the_pipe_does_not_hang_the_tool() {
        let dir = tempdir().unwrap();
        let bg_pid = dir.path().join("bg.pid");
        let command = format!("sleep 300 & echo $! > {}; echo started", bg_pid.display());
        let started = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            run(json!({"command": command, "timeout_ms": 10000}), dir.path()),
        )
        .await;
        if let Some(pid) = read_pid(&bg_pid) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let out = out.expect("tool hung on a backgrounded child that holds stdout");
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("started"), "{out:?}");
        assert!(out.content.ends_with("exit code: 0"), "{out:?}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_tool_future_kills_the_whole_process_group() {
        let dir = tempdir().unwrap();
        let sh_pid = dir.path().join("sh.pid");
        let child_pid = dir.path().join("child.pid");
        let command = format!(
            "echo $$ > {}; sleep 300 & echo $! > {}; wait",
            sh_pid.display(),
            child_pid.display()
        );
        let ctx = ToolCtx {
            engine: None,
            sandbox: teumi_core::SandboxPolicy::Off,
            working_dir: dir.path().to_path_buf(),
            session_id: None,
        };
        // The caller drops the tool future while the command is still
        // running, as an interrupt does.
        let fut = BashTool.execute(json!({"command": command, "timeout_ms": 60000}), &ctx);
        let _ = tokio::time::timeout(Duration::from_millis(1500), fut).await;

        let pids: Vec<i32> = [read_pid(&sh_pid), read_pid(&child_pid)]
            .into_iter()
            .flatten()
            .collect();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && pids.iter().any(|p| is_alive(*p)) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let alive: Vec<i32> = pids.iter().copied().filter(|p| is_alive(*p)).collect();
        for pid in &alive {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        assert_eq!(pids.len(), 2, "shell and background pids were recorded");
        assert!(
            alive.is_empty(),
            "processes survived the interrupt: {alive:?}"
        );
    }

    /// D6: the sandboxed path shares the capped capture, the exit-code
    /// reporting and the write fence. Skipped where bwrap cannot run.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sandboxed_bash_is_fenced_capped_and_reports_exit_codes() {
        // Not under /tmp: the sandbox mounts a private tmpfs there.
        let Ok(dir) = tempfile::tempdir_in(std::env::var("HOME").unwrap_or("/var/tmp".into()))
        else {
            return;
        };
        let ctx = ToolCtx {
            engine: None,
            sandbox: teumi_core::SandboxPolicy::Bubblewrap,
            working_dir: dir.path().to_path_buf(),
            session_id: None,
        };
        let run = |command: &'static str| {
            let ctx = &ctx;
            async move { BashTool.execute(json!({ "command": command }), ctx).await }
        };
        match run("true").await {
            Ok(out) if !out.is_error => {}
            other => {
                eprintln!("skipping: bwrap not usable here ({other:?})");
                return;
            }
        }
        let out = run("echo hi > ok.txt && cat ok.txt").await.unwrap();
        assert!(out.content.starts_with("hi"), "{out:?}");
        assert!(dir.path().join("ok.txt").exists());

        let out = run("echo x > /usr/teumi-sbx-bash-test").await.unwrap();
        assert!(
            out.is_error,
            "write outside the workspace must fail: {out:?}"
        );

        let out = run("yes | head -c 5000000; exit 3").await.unwrap();
        assert!(
            out.content.contains("[output truncated at 1 MB]"),
            "{out:?}"
        );
        assert!(out.content.ends_with("exit code: 3"), "{out:?}");

        // Provider secrets are scrubbed inside the sandbox too (D9).
        std::env::set_var("TEUMI_TEST_SBX_API_KEY", "sekrit-sbx");
        let out = run("echo \"[${TEUMI_TEST_SBX_API_KEY-unset}]\"")
            .await
            .unwrap();
        std::env::remove_var("TEUMI_TEST_SBX_API_KEY");
        assert!(out.content.contains("[unset]"), "{out:?}");

        // A backgrounded child cannot hold the tool open or outlive it.
        let started = std::time::Instant::now();
        let out = run("sleep 300 & echo started").await.unwrap();
        assert!(out.content.contains("started"), "{out:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn truncated_output_reports_marker_with_real_exit_status() {
        let dir = tempdir().unwrap();
        let out = run(json!({"command": "yes | head -c 5000000"}), dir.path()).await;
        assert!(!out.is_error, "{out:?}");
        assert!(
            out.content.contains("[output truncated at 1 MB]"),
            "{out:?}"
        );
        assert!(out.content.ends_with("exit code: 0"), "{out:?}");
        assert!(!out.content.contains("terminated by signal"), "{out:?}");
    }

    #[tokio::test]
    async fn truncated_output_keeps_nonzero_exit_status() {
        let dir = tempdir().unwrap();
        let out = run(
            json!({"command": "yes | head -c 5000000; exit 3"}),
            dir.path(),
        )
        .await;
        assert!(out.is_error, "{out:?}");
        assert!(
            out.content.contains("[output truncated at 1 MB]"),
            "{out:?}"
        );
        assert!(out.content.ends_with("exit code: 3"), "{out:?}");
    }

    #[tokio::test]
    async fn invalid_args_are_tool_error() {
        let dir = tempdir().unwrap();
        let out = run(json!({"command": 42}), dir.path()).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("must be of type string"), "{out:?}");
        let out = run(json!({}), dir.path()).await;
        assert!(
            out.is_error && out.content.contains("missing required argument `command`"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn child_env_never_carries_provider_secrets() {
        // Unique name: no other test reads or sets it.
        std::env::set_var("TEUMI_TEST_FAKE_API_KEY", "sekrit");
        let dir = tempdir().unwrap();
        // `env` filtered to the two names under test: the full environment
        // is long and the tool's output relay may cut the middle, which
        // would hide a leak. The filter keeps the check deterministic.
        let out = run(
            json!({"command": "env | grep -E '^(PATH|TEUMI_TEST_FAKE_API_KEY)='"}),
            dir.path(),
        )
        .await;
        std::env::remove_var("TEUMI_TEST_FAKE_API_KEY");
        assert!(out.content.contains("PATH="), "{out:?}");
        assert!(!out.content.contains("sekrit"), "{out:?}");
        assert!(!out.content.contains("TEUMI_TEST_FAKE_API_KEY"), "{out:?}");
    }

    /// A stand-in `cargo` that prints a build with 60 `Compiling` lines.
    #[cfg(unix)]
    fn fake_cargo(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("cargo");
        std::fs::write(
            &path,
            "#!/bin/sh\ni=0\nwhile [ $i -lt 60 ]; do echo \"   Compiling dep-$i v1.0.$i\"; i=$((i+1)); done\n\
             echo 'error: could not compile `app`'\nexit 101\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn known_commands_are_trimmed_with_a_way_back() {
        let dir = tempdir().unwrap();
        fake_cargo(dir.path());
        let out = run(json!({"command": "./cargo build"}), dir.path()).await;
        assert!(out.is_error, "exit 101 stays an error: {out:?}");
        assert!(!out.content.contains("Compiling"), "{}", out.content);
        assert!(out.content.contains("error: could not compile `app`"));
        assert!(out.content.ends_with("exit code: 101"), "{}", out.content);
        let footer = out
            .content
            .lines()
            .find(|l| l.starts_with("[teumi trimmed 60 of 61 lines of cargo build output"))
            .unwrap_or_else(|| panic!("footer missing: {}", out.content));
        let path = footer
            .split("full output: ")
            .nth(1)
            .and_then(|rest| rest.split(" (or rerun").next())
            .expect("footer names the saved file");
        let saved = std::fs::read_to_string(path).expect("saved raw output");
        assert!(saved.contains("   Compiling dep-59 v1.0.59"));
        let meta = out.meta.expect("savings recorded");
        assert_eq!(meta["compression"]["filter"], "cargo build");
        let raw = meta["compression"]["raw_bytes"].as_u64().unwrap();
        let sent = meta["compression"]["sent_bytes"].as_u64().unwrap();
        assert!(sent < raw / 2, "raw {raw} sent {sent}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn raw_true_skips_trimming() {
        let dir = tempdir().unwrap();
        fake_cargo(dir.path());
        let out = run(json!({"command": "./cargo build", "raw": true}), dir.path()).await;
        assert!(out.content.contains("   Compiling dep-0 v1.0.0"));
        assert!(!out.content.contains("[teumi trimmed"));
        assert!(out
            .meta
            .as_ref()
            .is_none_or(|m| m.get("compression").is_none()));
    }
}
