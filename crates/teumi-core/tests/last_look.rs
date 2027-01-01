//! What a small job ends on (`[verify] recheck = "auto"`): Teumi looks at it
//! itself, and asks the model once, and only about what that look found.

use async_trait::async_trait;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, Result, StopReason, Tool,
    ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec, TurnResponse, Usage,
};

/// `write` writes a file, and `bash` says what the test wants it to say.
struct Hand(&'static str);

#[async_trait]
impl Tool for Hand {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: self.0.into(),
            parameters: json!({ "type": "object" }),
        }
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        if self.0 == "bash" {
            let failed = args["command"].as_str().unwrap().contains("fails");
            let out = if failed {
                "exit code: 1"
            } else {
                "exit code: 0"
            };
            return Ok(ToolOutcome {
                is_error: failed,
                ..ToolOutcome::ok(out)
            });
        }
        let text = |key: &str| args[key].as_str().unwrap().to_string();
        std::fs::write(ctx.working_dir.join(text("path")), text("content")).unwrap();
        Ok(ToolOutcome::ok("wrote"))
    }
}

enum Act {
    Write(&'static str, &'static str),
    Run(&'static str),
    Say(&'static str),
}
use Act::*;

fn turn(act: &Act) -> TurnResponse {
    let (text, call) = match act {
        Write(path, content) => (
            "",
            Some(("write", json!({"path": path, "content": content}))),
        ),
        Run(command) => ("", Some(("bash", json!({ "command": command })))),
        Say(text) => (*text, None),
    };
    TurnResponse {
        text: text.into(),
        stop_reason: match call {
            Some(_) => StopReason::ToolUse,
            None => StopReason::EndTurn,
        },
        tool_calls: Vec::from_iter(call.map(|(name, arguments)| ToolCall {
            id: format!("{name}-{arguments}"),
            name: name.into(),
            arguments,
        })),
        usage: Usage::default(),
        provider_blocks: Vec::new(),
    }
}

/// The answer of the job, and what the model was asked after it had answered.
async fn job(dir: &Path, task: &str, acts: &[Act]) -> (String, Vec<String>) {
    job_after(dir, None, task, acts).await
}

/// The same in a chat that goes on from the summary of a handoff.
async fn job_after(
    dir: &Path,
    handoff: Option<&str>,
    task: &str,
    acts: &[Act],
) -> (String, Vec<String>) {
    let mock = Arc::new(MockProvider::with_script(acts.iter().map(turn).collect()));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Hand("write")));
    tools.register(Arc::new(Hand("bash")));
    let provider = Arc::clone(&mock) as Arc<dyn ModelProvider>;
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: [("mock".to_string(), provider)].into(),
        tools: Arc::new(tools),
        store: Arc::new(InMemoryStore::default()),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            catch_corners: true,
            self_check_on_finish: true,
            look_first: true,
            spec_checks: teumi_core::SpecChecks::Auto,
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        },
    };
    let run = match handoff {
        Some(summary) => {
            let id = engine.store.create_session("fresh").await.unwrap().id;
            let event = teumi_core::SessionEvent::Compaction {
                summary: summary.into(),
                summarized_events: 9,
            };
            engine.store.append(id, &event).await.unwrap();
            engine.run_task_resuming(id, task).await
        }
        None => engine.run_task(task).await,
    }
    .unwrap();
    let answer = run.answer;
    let asked = mock.requests();
    let last = asked.iter().map(|r| r.messages.last().unwrap());
    let asked = last.filter(|m| m.content.starts_with("Before") || m.content.starts_with("Spec"));
    (answer, asked.map(|m| m.content.clone()).collect())
}

/// A job that ends well, and one with a planted fault that Teumi has to name.
async fn plays(task: &str, before: &[(&str, &str)], good: &[Act], bad: &[Act], names: &str) {
    for (acts, fault) in [(good, false), (bad, true)] {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in before {
            std::fs::write(dir.path().join(path), text).unwrap();
        }
        let (answer, asked) = job(dir.path(), task, acts).await;
        if fault {
            assert_eq!(asked.len(), 1, "once: {asked:#?}");
            assert!(asked[0].contains(names), "{}", asked[0]);
        } else {
            assert!(asked.is_empty(), "nothing to doubt here: {asked:#?}");
            let Some(Say(said)) = acts.last() else {
                panic!("a job ends on an answer")
            };
            assert_eq!(&answer, said);
        }
    }
}

const PY: &str = "def total(items):\n    return sum(items)\n";
const PY_2: &str = "def total(items, rounding=0):\n    return round(sum(items), rounding)\n";
const OK: Act = Say("All as asked.");

#[tokio::test]
async fn code_that_nothing_ran_is_doubted() {
    let (write, done) = (|| Write("bill.py", PY_2), || Say("total() rounds now."));
    let shop = || Write("shop.py", "import bill\n");
    let good = [write(), shop(), Run("python3 -c 'import bill'"), done()];
    let task = "let total() take `rounding`";
    let before = [("bill.py", PY)];
    let names = "Nothing was run since `bill.py` and 1 more changed";
    let bad = [write(), shop(), done(), OK];
    plays(task, &before, &good, &bad, names).await;
    // Looking at it is no try, and neither is one from before the change.
    let looks = [write(), shop(), Run("cat bill.py; git diff"), done(), OK];
    plays(task, &before, &good, &looks, names).await;
    let early = [Run("python3 -c 'import bill'"), write(), shop(), done(), OK];
    plays(task, &before, &good, &early, names).await;
    // One small write needs none, and a note changes nothing that was tried.
    let note = Write("notes.txt", "Rounds.\n");
    let noted = [
        write(),
        shop(),
        Run("python3 shop.py; grep x shop.py fails"),
        note,
        done(),
    ];
    plays(task, &before, &[write(), done()], &bad, names).await;
    plays(task, &before, &noted, &bad, names).await;
}

#[tokio::test]
async fn a_check_that_failed_is_doubted() {
    let write = || Write("bill.py", PY_2);
    let done = || Say("total() rounds now.");
    let good = [write(), Run("pytest -q"), done()];
    let bad = [write(), Run("pytest -q fails"), done(), OK];
    let names = "`pytest -q fails` did not pass";
    plays("round it", &[("bill.py", PY)], &good, &bad, names).await;
}

#[tokio::test]
async fn a_text_needs_no_try() {
    let good = [
        Write("README.md", "# Bills\n\nRounds.\n"),
        Say("It says so."),
    ];
    let bad = [
        Write("README.md", "# Bills\n"),
        Say("It says so, and the tests pass."),
        OK,
    ];
    plays("say it rounds", &[], &good, &bad, "claims tests pass").await;
}

#[tokio::test]
async fn a_wrong_line_number_is_found_without_a_change() {
    let jobs =
        "import time\n\n\ndef run(job):\n    wait = job.wait\n    if wait > 60:\n        stop()\n";
    let before = [("jobs.py", jobs)];
    let good = [
        Run("git log -p"),
        Say("It stops too early: `jobs.py:6` has `if wait > 60:`, and `jobs.py:4` is `run()`."),
    ];
    let bad = [
        Run("git log -p"),
        Say("It stops too early: `jobs.py:7` has `if wait > 60:`."),
        Say("It stops too early: `jobs.py:6` has `if wait > 60:`."),
    ];
    let names = "`if wait > 60:` stands in line 6";
    plays("Which line stops it?", &before, &good, &bad, names).await;
    let beyond = [Say("See `jobs.py:70`."), OK];
    plays("Where?", &before, &good, &beyond, "the file has 7 lines").await;
    let empty = [Say("See jobs.py:2."), OK];
    plays("Where?", &before, &good, &empty, "no text in that line").await;
}

#[tokio::test]
async fn a_name_of_the_request_that_never_came_up_is_doubted() {
    let task = "Add --quiet and --log-file to it. Never touch old_config.";
    let both = "import sys\nquiet = '--quiet' in sys.argv\nlog = '--log-file' in sys.argv\n";
    let one = "import sys\nquiet = '--quiet' in sys.argv\n";
    let run = || Run("python3 cli.py --quiet");
    let good = [Write("cli.py", both), run(), Say("Both are in.")];
    let bad = [Write("cli.py", one), run(), Say("Done."), OK];
    plays(task, &[], &good, &bad, "names `--log-file`").await;
}

#[tokio::test]
async fn shortcuts_and_doubts_come_in_one_message() {
    let dir = tempfile::tempdir().unwrap();
    let code = "def total(items):\n    raise NotImplementedError\n";
    let acts = [
        Write("bill.py", code),
        Write("shop.py", PY),
        Say("Written."),
        Say("It stays empty, as you asked for the frame only."),
    ];
    let (answer, asked) = job(dir.path(), "Write bill.py", &acts).await;
    assert_eq!(asked.len(), 1, "{asked:#?}");
    assert!(
        asked[0].contains("- bill.py:2: not finished"),
        "{}",
        asked[0]
    );
    assert!(asked[0].contains("- Nothing was run since"), "{}", asked[0]);
    // The reason is for the user, so it goes along.
    let whole = "Written.\n\nIt stays empty, as you asked for the frame only.";
    assert_eq!(answer, whole);
}

/// What the look leaves to the other checks is asked as before.
#[tokio::test]
async fn a_large_job_and_a_spec_keep_their_checks() {
    let large = "def f():\n    return 1\n".repeat(80);
    let large: &'static str = Box::leak(large.into_boxed_str());
    for (task, code) in [("Write it", large), ("Write it as SPEC.md says", PY)] {
        let dir = tempfile::tempdir().unwrap();
        let run = || Run("python3 -c 'import a'");
        let acts = [Write("a.py", code), run(), Say("Done."), OK, OK];
        let (_, asked) = job(dir.path(), task, &acts).await;
        assert!(asked[0].contains("re-check the ORIGINAL"), "{asked:#?}");
    }
}

/// A large job is looked at once more though its tests pass, and once only.
#[tokio::test]
async fn a_large_job_is_asked_about_once_though_its_tests_pass() {
    let code = |end: &str| -> &'static str {
        let text = format!("{}{end}", "def f():\n    return 1\n".repeat(80));
        Box::leak(text.into_boxed_str())
    };
    let done = || Say("Written, and the tests pass.");
    for (text, starts) in [
        (code(""), "Before finishing: silently re-check"),
        (
            code("def g():\n    raise NotImplementedError\n"),
            "Before you finish: these places",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let acts = [Write("a.py", text), Run("pytest -q"), done(), OK, OK];
        let (_, asked) = job(dir.path(), "Write it", &acts).await;
        assert_eq!(asked.len(), 1, "{asked:#?}");
        assert!(asked[0].starts_with(starts), "{}", asked[0]);
    }
}

/// The checks that are there anyway ask about what is stated, in one of them
/// and never in two. A small job with nothing to doubt and a goal, which has
/// a reviewer, are not asked at all.
#[tokio::test]
async fn what_is_stated_is_asked_about_once_and_by_no_check_of_its_own() {
    let large =
        || -> &'static str { Box::leak("def f():\n    return 1\n".repeat(80).into_boxed_str()) };
    let met = || Say("Written.\nGOAL COMPLETE");
    let pass = Say("VERDICT: PASS");
    let (small, list) = ("def f():\n    return 1\n", "a, b and c are safe");
    for (after, task, text, done, next, asks) in [
        (None, "Write f()", small, Say("Done."), OK, None),
        (
            None,
            list,
            large(),
            Say("Done."),
            OK,
            Some("Before finishing:"),
        ),
        (
            None,
            "As SPEC.md says",
            small,
            Say("Done."),
            OK,
            Some("Spec check:"),
        ),
        (
            None,
            "As SPEC.md says",
            large(),
            Say("Done."),
            OK,
            Some("Spec check:"),
        ),
        (
            Some(list),
            "go on",
            large(),
            Say("Done."),
            OK,
            Some("Before finishing:"),
        ),
        (
            None,
            "/goal a, b and c are safe",
            large(),
            met(),
            pass,
            None,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let acts = [Write("a.py", text), Run("pytest -q"), done, next, OK, OK];
        let (_, asked) = job_after(dir.path(), after, task, &acts).await;
        let stated = |ask: &&String| ask.contains("write its sentence beside each answer");
        assert_eq!(asked.iter().filter(stated).count(), asked.len(), "{task}");
        assert_eq!(
            asked.len(),
            usize::from(asks.is_some()),
            "{task}: {asked:#?}"
        );
        if let Some(start) = asks {
            assert!(asked[0].starts_with(start), "{task}: {}", asked[0]);
            assert!(asked[0].contains("none, one and one too many"), "{task}");
        }
    }
}

/// What a check takes out because no list names it is told in the answer,
/// however the model words its reply, and with no turn more than the check had.
#[tokio::test]
async fn what_a_check_takes_out_is_named_in_the_answer() {
    const DONE: &str = "Written: a, b and c are safe.\n\nThe tests pass.";
    const GONE: &str = "I took out `d`, which your list does not name.";
    let whole = format!("{DONE}\n{GONE}");
    let whole: &'static str = Box::leak(whole.into_boxed_str());
    let code = |end: &str| -> &'static str {
        Box::leak(format!("{}{end}", "def f():\n    return 1\n".repeat(80)).into_boxed_str())
    };
    let (with, without) = (code("SAFE = 'abcd'\n"), code("SAFE = 'abc'\n"));
    for (after, task) in [
        (None, "a, b and c are safe"),
        (None, "As SPEC.md says"),
        (Some("a, b and c are safe"), "go on"),
    ] {
        let first = || [Write("a.py", with), Run("pytest -q"), Say(DONE)];
        for reply in [GONE, whole] {
            let dir = tempfile::tempdir().unwrap();
            let fix = [Write("a.py", without), Run("pytest -q"), Say(reply), OK];
            let acts: Vec<Act> = first().into_iter().chain(fix).collect();
            let (answer, asked) = job_after(dir.path(), after, task, &acts).await;
            assert_eq!(asked.len(), 1, "{task}: {asked:#?}");
            assert!(
                asked[0].contains("took out something useful because a list"),
                "{task}"
            );
            assert!(answer.starts_with(DONE), "{task}: {answer}");
            assert!(answer.ends_with(GONE), "{task}: {answer}");
        }
        // Nothing was taken out, so the answer stays as it was.
        let dir = tempfile::tempdir().unwrap();
        let acts: Vec<Act> = first().into_iter().chain([OK]).collect();
        let (answer, _) = job_after(dir.path(), after, task, &acts).await;
        assert_eq!(answer, DONE, "{task}");
    }
}

/// Nor does it say that all is well where it cannot see it.
#[tokio::test]
async fn settings_and_the_system_are_asked_about_as_ever() {
    let conf = || Write("app.toml", "port = 8080\n");
    let note = || Write("notes.md", "The port is 8080.\n");
    let serve = || Run("cp app.conf /etc/nginx/conf.d/app.conf && nginx -s reload");
    for (acts, generic) in [
        (vec![conf(), note(), Say("Done."), OK], true),
        (vec![note(), serve(), Say("Done."), OK], true),
        (vec![note(), note(), Say("Done.")], false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (_, asked) = job(dir.path(), "Set the port", &acts).await;
        assert_eq!(asked.len(), usize::from(generic), "{asked:#?}");
        assert!(asked.iter().all(|a| a.contains("re-check the ORIGINAL")));
    }
}
