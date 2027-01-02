//! Background commands of the `bash` tool, with a real session around it.

use super::*;
use tempfile::tempdir;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{jobs, Engine, EngineConfig, JobState, SessionId, ToolRegistry};

fn ctx(dir: &Path) -> (ToolCtx, SessionId) {
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: std::collections::HashMap::from([(
            "mock".to_string(),
            Arc::new(MockProvider::new()) as Arc<dyn teumi_core::ModelProvider>,
        )]),
        tools: Arc::new(ToolRegistry::new()),
        store: Arc::new(InMemoryStore::default()),
        config: EngineConfig::default(),
    };
    let session = SessionId::new_v4();
    let ctx = ToolCtx {
        engine: Some(Arc::new(engine)),
        sandbox: teumi_core::SandboxPolicy::Off,
        working_dir: dir.to_path_buf(),
        session_id: Some(session),
    };
    (ctx, session)
}

async fn bash(ctx: &ToolCtx, args: Value) -> ToolOutcome {
    BashTool.execute(args, ctx).await.expect("execute")
}

async fn settled(session: SessionId) -> Vec<jobs::JobNotice> {
    for _ in 0..200 {
        if jobs::has_notices(session) {
            return jobs::take_notices(session);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no notice within 10s: {:?}", jobs::list(session));
}

fn log_text(session: SessionId) -> String {
    std::fs::read_to_string(&jobs::list(session)[0].log).expect("log")
}

#[tokio::test]
async fn it_returns_at_once_and_reports_the_end() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let started = std::time::Instant::now();
    let command = "echo one; sleep 1; echo two >&2; exit 3";
    let out = bash(&ctx, json!({"command": command, "background": true})).await;
    assert!(started.elapsed() < Duration::from_millis(900));
    assert!(!out.is_error, "{out:?}");
    assert!(
        out.content.contains("started in the background as bg1"),
        "{out:?}"
    );
    assert_eq!(out.meta.unwrap()["job"], "bg1");
    assert_eq!(jobs::running(session).len(), 1);

    let notices = settled(session).await;
    assert_eq!(notices[0].state, JobState::Exited { code: Some(3) });
    assert!(notices[0].text.contains("one\ntwo"), "{}", notices[0].text);
    assert_eq!(log_text(session), "one\ntwo\n");
    jobs::forget(session);
}

#[tokio::test]
async fn a_command_out_of_time_goes_on_in_the_background() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let command = "echo before; sleep 1; echo after; touch done";
    let out = bash(&ctx, json!({"command": command, "timeout_ms": 300})).await;
    assert!(!out.is_error, "{out:?}");
    assert!(out.content.starts_with("before"), "{out:?}");
    assert!(
        out.content.contains("moved to the background as bg1"),
        "{out:?}"
    );
    assert!(!out.content.contains("exit code"), "no verdict: {out:?}");

    let notices = settled(session).await;
    assert_eq!(notices[0].state, JobState::Exited { code: Some(0) });
    assert!(dir.path().join("done").exists(), "it ran to its end");
    assert_eq!(log_text(session), "before\nafter\n", "nothing lost");
    jobs::forget(session);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stop_and_a_dropped_session_end_the_whole_process_tree() {
    fn alive(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.rsplit(')').next().unwrap_or("").starts_with(" Z"))
    }
    let dir = tempdir().unwrap();
    for forget in [false, true] {
        let (ctx, session) = ctx(dir.path());
        let pid_file = dir.path().join(format!("pid-{forget}"));
        let command = format!("sleep 300 & echo $! > {}; wait", pid_file.display());
        bash(&ctx, json!({"command": command, "background": true})).await;
        let mut pid = String::new();
        for _ in 0..200 {
            pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
            if pid.ends_with('\n') {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = pid.trim();
        assert!(alive(pid), "the grandchild started");
        if forget {
            assert_eq!(jobs::forget(session), 1);
        } else {
            jobs::stop(session, "bg1").unwrap();
            assert_eq!(settled(session).await[0].state, JobState::Stopped);
        }
        for _ in 0..200 {
            if !alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(pid), "forget={forget}: the grandchild is gone too");
        jobs::forget(session);
    }
}

#[tokio::test]
async fn a_full_session_refuses_more_and_kills_at_the_timeout() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let sleeper = json!({"command": "sleep 30", "background": true});
    for _ in 0..jobs::MAX_RUNNING {
        assert!(!bash(&ctx, sleeper.clone()).await.is_error);
    }
    let out = bash(&ctx, sleeper).await;
    assert!(
        out.is_error && out.content.contains("already run"),
        "{out:?}"
    );
    let out = bash(&ctx, json!({"command": "sleep 30", "timeout_ms": 200})).await;
    assert!(
        out.is_error && out.content.contains("was killed"),
        "{out:?}"
    );
    assert_eq!(jobs::forget(session), jobs::MAX_RUNNING);
}

#[tokio::test]
async fn without_a_session_there_is_no_background() {
    let dir = tempdir().unwrap();
    let ctx = ToolCtx {
        engine: None,
        sandbox: teumi_core::SandboxPolicy::Off,
        working_dir: dir.path().to_path_buf(),
        session_id: None,
    };
    let out = bash(&ctx, json!({"command": "sleep 1", "background": true})).await;
    assert!(
        out.is_error && out.content.contains("need a session"),
        "{out:?}"
    );
}

/// A command that hangs without a word: it waits for a line that never comes.
#[cfg(unix)]
const HANGS: &str = "echo before; mkfifo pipe && read line < pipe | tail -3";

#[cfg(unix)]
#[tokio::test]
async fn a_command_that_hangs_is_given_back_long_before_its_time_is_up() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let started = std::time::Instant::now();
    let out = bash(&ctx, json!({"command": HANGS, "timeout_ms": 600_000})).await;
    assert!(started.elapsed() < Duration::from_secs(30), "{out:?}");
    assert!(
        !out.is_error && out.content.starts_with("before"),
        "{out:?}"
    );
    assert!(
        out.content.contains("no CPU used for it on this computer"),
        "{out:?}"
    );
    assert!(out.content.contains("run `wait bg1`"), "{out:?}");
    assert!(
        out.content.contains("Running in it now:\n- pid "),
        "{out:?}"
    );
    assert_eq!(jobs::running(session).len(), 1, "it is not killed");

    // Asked to wait all the same, it does, for as long again.
    let started = std::time::Instant::now();
    let out = bash(&ctx, json!({"command": "wait bg1"})).await;
    assert!(started.elapsed() < Duration::from_secs(30), "{out:?}");
    assert!(
        out.content.starts_with("bg1 still runs, but was silent"),
        "{out:?}"
    );
    // The second time it is told to look before it waits once more.
    assert!(
        out.content.contains("Look there before you wait again"),
        "{out:?}"
    );
    let out = bash(&ctx, json!({"command": "wait bg1", "timeout_ms": 500})).await;
    assert!(
        out.content.starts_with("still running after 0 s:\nbg1"),
        "{out:?}"
    );
    jobs::forget(session);
}

/// Tests that ended in a moment before, and now one waits for what never
/// comes, as a new test does on the old code: nobody waits long for that.
#[cfg(unix)]
#[tokio::test]
async fn tests_that_hang_come_back_sooner_once_it_is_known_how_long_tests_take() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let runner = dir.path().join("pytest");
    std::fs::write(&runner, "#!/bin/sh\n[ -z \"$1\" ] || read line < \"$1\"\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&runner, mode).unwrap();
    let hangs = json!({"command": "[ -p p ] || mkfifo p; for i in 1 2; do ./pytest p; done"});

    let started = std::time::Instant::now();
    let out = bash(&ctx, hangs.clone()).await;
    let unknown = started.elapsed();
    assert!(out.content.contains("background as bg1"), "{out:?}");
    assert!(!out.content.contains("tests here ended"), "{out:?}");

    let out = bash(&ctx, json!({"command": "./pytest"})).await;
    assert!(out.content.contains("exit code: 0"), "{out:?}");
    let started = std::time::Instant::now();
    let out = bash(&ctx, hangs).await;
    let known = started.elapsed();
    assert!(
        out.content.contains("(tests here ended within 1 s before)"),
        "{out:?}"
    );
    assert!(
        known + Duration::from_millis(500) < unknown,
        "{known:?} {unknown:?}"
    );
    // Something else that waits is given its time.
    let out = bash(&ctx, json!({"command": "read line < p"})).await;
    assert!(!out.content.contains("tests here ended"), "{out:?}");
    jobs::forget(session);
}

#[cfg(unix)]
#[tokio::test]
async fn a_silent_command_at_work_and_one_that_sleeps_run_on() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    // Silent, idle to the eye, and longer than what counts as stuck.
    let out = bash(&ctx, json!({"command": "sleep 3; echo done"})).await;
    assert!(out.content.contains("exit code: 0"), "{out:?}");
    // Busy for less than what counts as silent for too long.
    let busy = "end=$(($(date +%s) + 3)); while [ $(date +%s) -lt $end ]; do :; done; echo done";
    let out = bash(&ctx, json!({"command": busy})).await;
    assert!(out.content.contains("exit code: 0"), "{out:?}");
    // And for longer.
    let out = bash(&ctx, json!({"command": "while :; do :; done"})).await;
    assert!(out.content.contains("container, but silent for"), "{out:?}");
    jobs::forget(session);
}

#[tokio::test]
async fn wait_returns_when_the_commands_have_ended() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    for secs in ["1", "2"] {
        let command = format!("sleep {secs}; echo {secs}");
        bash(&ctx, json!({"command": command, "background": true})).await;
    }
    let started = std::time::Instant::now();
    let out = bash(&ctx, json!({"command": "wait bg1 bg2"})).await;
    assert!(started.elapsed() < Duration::from_secs(20), "{out:?}");
    assert!(out.content.starts_with("ended: bg1, bg2."), "{out:?}");
    // The results are left for the run to take.
    assert_eq!(jobs::take_notices(session).len(), 2);

    let out = bash(&ctx, json!({"command": "wait bg9"})).await;
    assert!(out.is_error && out.content.contains("no background command `bg9`"));
    // Nothing runs, or no id of ours: that is the shell's own `wait`.
    let out = bash(&ctx, json!({"command": "wait"})).await;
    assert!(out.content.contains("exit code: 0"), "{out:?}");
    jobs::forget(session);
}

#[cfg(unix)]
#[tokio::test]
async fn wait_comes_back_from_a_command_that_hangs() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    bash(&ctx, json!({"command": HANGS, "background": true})).await;
    let started = std::time::Instant::now();
    let out = bash(&ctx, json!({"command": "wait"})).await;
    assert!(started.elapsed() < Duration::from_secs(30), "{out:?}");
    assert!(out.content.starts_with("bg1 still runs, but"), "{out:?}");
    jobs::forget(session);
}

#[cfg(unix)]
#[tokio::test]
async fn commands_after_a_wait_run_once_it_is_over() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    bash(
        &ctx,
        json!({"command": "sleep 1; echo 42 > out.txt", "background": true}),
    )
    .await;
    let out = bash(
        &ctx,
        json!({"command": "wait bg1 2>/dev/null; cat out.txt; exit 3"}),
    )
    .await;
    assert!(out.content.starts_with("ended: bg1."), "{out:?}");
    assert!(out.content.contains("\n42\n"), "{out:?}");
    assert!(out.content.contains("exit code: 3"), "{out:?}");

    // `&&` asks for a good end.
    bash(&ctx, json!({"command": "exit 1", "background": true})).await;
    let out = bash(&ctx, json!({"command": "wait bg1 && echo well"})).await;
    assert!(out.content.contains("\nwell\n"), "{out:?}");
    let out = bash(&ctx, json!({"command": "wait bg1 bg2 && touch ran"})).await;
    assert!(
        out.is_error && out.content.ends_with(NOT_RUN_FAILED),
        "{out:?}"
    );

    // It came back too soon: what follows did not run, and that is no success.
    bash(&ctx, json!({"command": "sleep 30", "background": true})).await;
    let args = json!({"command": "wait bg3; touch ran", "timeout_ms": 300});
    let out = bash(&ctx, args).await;
    assert!(
        out.is_error && out.content.ends_with(NOT_RUN_YET),
        "{out:?}"
    );
    assert!(!dir.path().join("ran").exists());

    // Behind other commands only the shell would see it.
    let out = bash(&ctx, json!({"command": "touch ran; wait bg3; ls"})).await;
    assert!(
        out.is_error && out.content.contains("`wait bg3; ...`"),
        "{out:?}"
    );
    assert!(!dir.path().join("ran").exists());
    jobs::forget(session);
}

#[cfg(unix)]
#[tokio::test]
async fn a_wait_at_the_end_follows_what_stands_before_it() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let sleeper = json!({"command": "sleep 1; echo 42 > out.txt", "background": true});
    bash(&ctx, sleeper.clone()).await;
    let command = "cat > a.sh <<'E'\necho hi; exit 3\nE\nsh a.sh; wait bg1\n";
    let out = bash(&ctx, json!({"command": command})).await;
    assert!(out.content.starts_with("ended: bg1."), "{out:?}");
    assert!(
        out.is_error && out.content.ends_with("exit code: 3"),
        "{out:?}"
    );
    assert!(out.content.contains("\nhi\n"), "{out:?}");
    assert!(dir.path().join("out.txt").exists(), "it waited");
    let spent = out.meta.unwrap()["wait_us"].as_u64().unwrap();
    assert!(spent > 500_000, "the wait is no time of ours: {spent}");

    // `&&`: no wait after what failed. No time left is no wait either.
    bash(&ctx, json!({"command": "sleep 30", "background": true})).await;
    let out = bash(&ctx, json!({"command": "false && wait bg2"})).await;
    assert!(!out.content.contains("bg2"), "{out:?}");
    let args = json!({"command": "touch ran; wait bg2", "timeout_ms": 500});
    let out = bash(&ctx, args).await;
    assert!(out.content.starts_with("still running after"), "{out:?}");
    assert!(dir.path().join("ran").exists());
    // What stands before it is out of time itself: two still run.
    let args = json!({"command": "sleep 31; wait bg2", "timeout_ms": 300});
    let out = bash(&ctx, args).await;
    assert!(out.content.contains("background as bg3"), "{out:?}");
    assert!(!out.content.contains("still running after 0"), "{out:?}");
    jobs::forget(session);
}

/// A suite that is silent for as long as it was the time before is no news.
#[cfg(unix)]
#[tokio::test]
async fn a_silent_command_may_take_as_long_as_it_took_before() {
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    // `read` from a pipe that opens late: silent, idle, and no `sleep` here.
    let suite = "rm -f p; mkfifo p; read line < p";
    let feed = |secs: u64| {
        let pipe = dir.path().join("p");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            let _ = std::fs::write(pipe, "done\n");
        })
    };
    let first = feed(6);
    bash(&ctx, json!({"command": suite, "background": true})).await;
    let out = bash(&ctx, json!({"command": "wait bg1"})).await;
    assert!(out.content.starts_with("bg1 still runs"), "{out:?}");
    first.join().unwrap();
    settled(session).await;

    let second = feed(5);
    bash(&ctx, json!({"command": suite, "background": true})).await;
    let out = bash(&ctx, json!({"command": "wait bg2"})).await;
    assert!(out.content.starts_with("ended: bg2."), "{out:?}");
    second.join().unwrap();
    // Longer than ever, it is given back as before.
    bash(&ctx, json!({"command": suite, "background": true})).await;
    let out = bash(&ctx, json!({"command": "wait bg3"})).await;
    assert!(out.content.starts_with("bg3 still runs"), "{out:?}");
    jobs::forget(session);
}

/// The work goes on elsewhere (a container, another machine), and all there
/// is to see here is a client that waits for its answer.
#[cfg(unix)]
#[tokio::test]
async fn healthy_work_elsewhere_is_not_called_a_hang_and_runs_to_its_end() {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let _ = client.read(&mut [0; 4096]);
        std::thread::sleep(Duration::from_secs(5));
        let _ = client.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 9\r\n\r\n42 passed");
    });
    let dir = tempdir().unwrap();
    let (ctx, session) = ctx(dir.path());
    let command = format!("curl -s --noproxy '*' http://127.0.0.1:{port}/ 2>&1 | tail -5");
    let args = json!({"command": command, "timeout_ms": 600_000});
    let mut said = bash(&ctx, args).await.content;
    assert!(said.contains("moved to the background as bg1"), "{said}");
    for _ in 0..10 {
        assert!(
            said.contains("normal when the work goes on elsewhere"),
            "{said}"
        );
        assert!(!said.contains("hang"), "{said}");
        said = bash(&ctx, json!({"command": "wait bg1"})).await.content;
        if said.starts_with("ended: bg1") {
            break;
        }
    }
    let notices = jobs::take_notices(session);
    assert_eq!(notices[0].state, JobState::Exited { code: Some(0) });
    assert!(notices[0].text.contains("42 passed"), "{}", notices[0].text);
    jobs::forget(session);
}

/// An engine whose model calls these commands in one turn, with the real
/// `bash`. `jest` and `eslint` are scripts in `dir`.
#[cfg(unix)]
fn one_turn(dir: &Path, jest: &str, eslint: &str, calls: &[Value]) -> Engine {
    use std::os::unix::fs::PermissionsExt as _;
    for (name, script) in [("jest", jest), ("eslint", eslint)] {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let calls = calls.iter().enumerate();
    let calls = calls.map(|(n, args)| teumi_core::ToolCall {
        id: format!("c{n}"),
        name: "bash".into(),
        arguments: args.clone(),
    });
    let answer = |text: &str, tool_calls, stop_reason| teumi_core::TurnResponse {
        text: text.into(),
        tool_calls,
        usage: Default::default(),
        stop_reason,
        provider_blocks: Vec::new(),
    };
    let turn = answer("", calls.collect(), teumi_core::StopReason::ToolUse);
    // Said twice where a command in the background ends after the first.
    let done = answer("done", Vec::new(), teumi_core::StopReason::EndTurn);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BashTool));
    let model = Arc::new(MockProvider::with_script(vec![turn, done.clone(), done]));
    Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: std::collections::HashMap::from([(
            "mock".to_string(),
            model as Arc<dyn teumi_core::ModelProvider>,
        )]),
        tools: Arc::new(tools),
        store: Arc::new(InMemoryStore::default()),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            approvals: teumi_core::ApprovalPolicy {
                mode: teumi_core::ApprovalMode::ApproveAll,
                ..Default::default()
            },
            ..EngineConfig::default()
        },
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_a_turn_kills_every_command_that_runs_side_by_side() {
    let dir = tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let script = |name: &str| format!("echo $$ > {name}.pid; sleep 60; touch {name}.survived");
    let calls = [
        json!({"command": "./eslint src"}),
        json!({"command": "./jest"}),
    ];
    let engine = one_turn(&path, &script("jest"), &script("eslint"), &calls);
    let run = tokio::spawn(async move { engine.run_task("go").await.map(|_| ()) });
    let pid = |name: &str| {
        let text = std::fs::read_to_string(path.join(format!("{name}.pid"))).ok()?;
        text.trim().parse::<i32>().ok()
    };
    let mut both = None;
    for _ in 0..200 {
        both = pid("jest").zip(pid("eslint"));
        if both.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (jest, eslint) = both.expect("both run at the same time");
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    // SAFETY: signal 0 only asks whether the process is there.
    let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
    for _ in 0..100 {
        if !alive(jest) && !alive(eslint) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("a command outlived its turn");
}

/// One of two overlapping commands goes on in the background: the other one's
/// result and the message at the end are as ever.
#[cfg(unix)]
#[tokio::test]
async fn a_command_beside_another_can_move_to_the_background() {
    let dir = tempdir().unwrap();
    let calls = [
        json!({"command": "./jest", "timeout_ms": 400}),
        json!({"command": "./eslint src"}),
        json!({"command": "echo late > made; cat made"}),
    ];
    let engine = one_turn(dir.path(), "sleep 1; echo tested", "echo linted", &calls);
    let id = engine.run_task("go").await.unwrap().session_id;
    let events = engine.store.load(id).await.unwrap();
    let mut results: Vec<(String, ToolOutcome)> = events
        .iter()
        .filter_map(|event| match event {
            teumi_core::SessionEvent::ToolResult { call_id, outcome } => {
                Some((call_id.clone(), outcome.clone()))
            }
            _ => None,
        })
        .collect();
    // Each is saved as its command ends, and the linter ends first.
    assert_eq!(results[0].0, "c1");
    results.sort_by(|a, b| a.0.cmp(&b.0));
    let results: Vec<ToolOutcome> = results.into_iter().map(|(_, outcome)| outcome).collect();
    assert_eq!(results.len(), 3);
    let first = &results[0];
    assert!(first.content.contains("moved to the background as bg1"));
    assert_eq!(first.meta.as_ref().unwrap()["job"], "bg1");
    assert!(results[1].content.starts_with("linted"), "{results:?}");
    assert!(results[2].content.contains("late"), "{results:?}");
    jobs::forget(id);
}
