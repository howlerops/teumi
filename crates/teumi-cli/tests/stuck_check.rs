//! `stuck_check` with real tools in real runs and a scripted model: circles
//! are asked about and then stopped, long healthy work never hears of it.

use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use teumi_core::testing::{MockProvider, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, Role, RunSummary,
    SessionEvent, SteerInbox, StopReason, StreamDelta, ToolCall, TurnRequest, TurnResponse,
};
use teumi_store::JsonlSessionStore;

const CHECK: &str = "[stuck check] ";

fn call(name: &str, args: Value) -> TurnResponse {
    TurnResponse {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            arguments: args,
        }],
        usage: Default::default(),
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
}

fn bash(command: &str) -> TurnResponse {
    call("bash", json!({ "command": command }))
}

fn text(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.into(),
        tool_calls: Vec::new(),
        usage: Default::default(),
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }
}

struct Ran {
    summary: RunSummary,
    requests: Vec<Arc<TurnRequest>>,
    events: Vec<SessionEvent>,
}

impl Ran {
    /// What the check said to the agent.
    fn asked(&self) -> Vec<&str> {
        let said = self.events.iter().filter_map(|event| match event {
            SessionEvent::Message { message, .. } if message.role == Role::User => {
                Some(message.content.as_str())
            }
            _ => None,
        });
        said.filter(|text| text.starts_with(CHECK)).collect()
    }

    fn label(&self) -> Option<&str> {
        self.events.iter().rev().find_map(|event| match event {
            SessionEvent::TurnTrace { failure_label, .. } => failure_label.as_deref(),
            _ => None,
        })
    }

    fn undisturbed(&self, answer: &str) {
        assert_eq!(self.asked(), [""; 0]);
        assert_eq!(self.summary.answer, answer);
        assert!(!self.summary.stuck());
        assert_eq!(self.label(), Some("end_turn"));
    }
}

fn engine(dir: &Path, mock: &Arc<MockProvider>) -> Engine {
    Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: [("mock".to_string(), mock.clone() as Arc<dyn ModelProvider>)].into(),
        tools: Arc::new(teumi_tools::default_registry()),
        store: Arc::new(JsonlSessionStore::new(dir.join("../sessions"))),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..Default::default()
            },
            stuck_check: true,
            ..EngineConfig::default()
        },
    }
}

async fn run_with(script: Vec<TurnResponse>, config: impl FnOnce(&mut EngineConfig)) -> Ran {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("project");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    let mock = Arc::new(MockProvider::with_script(script));
    let mut engine = engine(&dir, &mock);
    config(&mut engine.config);
    let summary = engine.run_task("do it").await.unwrap();
    let events = engine.store.load(summary.session_id).await.unwrap();
    Ran {
        summary,
        requests: mock.requests(),
        events,
    }
}

async fn run(script: Vec<TurnResponse>) -> Ran {
    run_with(script, |_| {}).await
}

fn times(n: usize, turn: impl Fn() -> TurnResponse) -> Vec<TurnResponse> {
    std::iter::repeat_with(turn).take(n).collect()
}

/// A test that fails the same way each time, after a time of its own.
const FAILS: &str = "echo '1 failed'; date +%H:%M:%S; exit 1";

#[tokio::test]
async fn a_loop_is_asked_about_then_stopped_with_the_agents_question() {
    let mut script = times(6, || bash(FAILS));
    script.push(text("I need the password of the test database."));
    let ran = run(script).await;

    assert!(ran.summary.stuck());
    assert_eq!(ran.label(), Some("stuck"));
    assert_eq!(
        ran.summary.answer,
        "I need the password of the test database."
    );
    let asked = ran.asked();
    assert_eq!(asked.len(), 2, "{asked:#?}");
    assert!(asked[0].contains("same call 3 times"), "{}", asked[0]);
    assert!(asked[0].contains(FAILS), "{}", asked[0]);
    assert!(asked[1].contains("tell the user"), "{}", asked[1]);

    // Each request only adds to the one before, so the prompt cache holds.
    assert_eq!(ran.requests.len(), 7);
    let wire = |r: &TurnRequest| serde_json::to_value(&r.messages).unwrap();
    for pair in ran.requests.windows(2) {
        let (before, after) = (wire(&pair[0]), wire(&pair[1]));
        let (before, after) = (before.as_array().unwrap(), after.as_array().unwrap());
        assert_eq!(before[..], after[..before.len()]);
        assert_eq!(pair[0].system, pair[1].system);
        assert_eq!(pair[0].tools.len(), pair[1].tools.len());
    }
}

#[tokio::test]
async fn an_agent_that_does_something_else_after_the_question_goes_on() {
    let mut script = times(3, || bash(FAILS));
    script.push(call(
        "write",
        json!({"path": "fix.txt", "content": "fix\n"}),
    ));
    script.push(bash("echo '1 passed'"));
    script.push(text("fixed"));
    let ran = run(script).await;
    assert_eq!(ran.asked().len(), 1);
    assert_eq!(ran.summary.answer, "fixed");
    assert!(!ran.summary.stuck());
}

#[tokio::test]
async fn a_tool_call_in_the_last_words_is_not_run() {
    let mut script = times(6, || bash(FAILS));
    let mut last = bash("touch made");
    last.text = "I am stuck on the test.".into();
    script.push(last);
    let ran = run(script).await;
    assert_eq!(ran.summary.answer, "I am stuck on the test.");
    assert_eq!(ran.summary.tool_calls, 6);
}

#[tokio::test]
async fn whoever_watches_sees_the_last_words() {
    let seen = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&seen);
    let mut script = times(6, || bash(FAILS));
    script.push(text("Which database?"));
    run_with(script, |config| {
        config.on_delta = Some(Arc::new(move |delta| {
            if let StreamDelta::Text(text) = delta {
                sink.lock().unwrap().push_str(&text);
            }
        }));
    })
    .await;
    assert!(seen.lock().unwrap().ends_with("Which database?"));
}

#[tokio::test]
async fn an_edit_made_and_undone_is_a_loop() {
    let edit = |old: &str, new: &str| {
        let args = json!({"path": "a.txt", "old_string": old, "new_string": new});
        call("edit", args)
    };
    let mut script = vec![call("read", json!({"path": "a.txt"}))];
    for _ in 0..3 {
        script.extend([edit("one", "two"), bash(FAILS)]);
        script.extend([edit("two", "one"), bash(FAILS)]);
    }
    script.push(text("done"));
    let ran = run(script).await;
    assert_eq!(ran.asked().len(), 1, "{:#?}", ran.asked());
}

/// A history that is shortened before every turn, with `reads` in between.
async fn shortened(reads: impl IntoIterator<Item = String>) -> Ran {
    let mut script = Vec::new();
    for command in reads {
        script.push(bash(&command));
        script.push(text(
            "TASK: do it\nDECISIONS: none\nEDITS: none\nOPEN ITEMS: none",
        ));
    }
    script.push(text("done"));
    run_with(script, |config| {
        config.compaction.threshold_frac = 0.000_001;
        config.compaction.min_interval_turns = 1;
        config.compaction.tail_messages = 1;
    })
    .await
}

#[tokio::test]
async fn reading_the_same_after_each_compaction_is_a_loop() {
    let same = |n: usize| match n % 2 {
        0 => "cat a.txt".to_string(),
        _ => "ls".to_string(),
    };
    let ran = shortened((0..12).map(same)).await;
    assert!(ran.summary.stuck());
    let asked = ran.asked();
    assert!(asked[0].contains("history was shortened"), "{asked:#?}");

    let new = |n: usize| format!("echo {n} | cat - a.txt");
    shortened((0..12).map(new)).await.undisturbed("done");
}

#[tokio::test]
async fn off_means_off() {
    let mut script = times(30, || bash(FAILS));
    script.push(text("done"));
    let ran = run_with(script, |config| config.stuck_check = false).await;
    ran.undisturbed("done");
}

#[tokio::test]
async fn a_word_of_the_user_starts_the_count_over() {
    let steer = Arc::new(SteerInbox::new());
    let sent = Arc::clone(&steer);
    let count = Mutex::new(0);
    let mut script = times(4, || bash(FAILS));
    script.push(text("done"));
    let ran = run_with(script, |config| {
        config.steer = Some(steer);
        config.on_tool_event = Some(Arc::new(move |event| {
            if matches!(event, teumi_core::ToolActivity::Done { .. }) {
                let mut count = count.lock().unwrap();
                *count += 1;
                if *count == 2 {
                    sent.push("try once more".into());
                }
            }
        }));
    })
    .await;
    ran.undisturbed("done");
}

// ---- healthy work ---------------------------------------------------------

#[tokio::test]
async fn an_edit_and_a_failing_test_a_hundred_times_is_work() {
    let mut script = Vec::new();
    for n in 0..100 {
        let path = "b.txt";
        let content = format!("try {n}\n");
        let write = json!({"path": path, "content": content, "overwrite": true});
        script.push(call("write", write));
        if n % 10 == 0 {
            script.push(bash("cat b.txt a.txt"));
        }
        script.push(call("bash", json!({"command": "echo '1 failed'; exit 1"})));
    }
    script.push(text("done"));
    run(script).await.undisturbed("done");
}

/// The same in one command: a heredoc, and the test after it.
#[tokio::test]
async fn an_edit_and_a_failing_test_in_one_command_is_work() {
    let edit = |n: u32| format!("cat > b.txt <<'E'\ntry {n}\nE\nsh -c 'echo 1 failed; exit 1'");
    let mut script: Vec<TurnResponse> = (0..100).map(|n| bash(&edit(n))).collect();
    script.push(text("done"));
    run(script).await.undisturbed("done");
    // The very same edit again and again is none.
    let mut script = times(5, || bash(&edit(1)));
    script.push(text("done"));
    assert_eq!(run(script).await.asked().len(), 1);
}

#[tokio::test]
async fn reading_a_big_codebase_for_long_is_work() {
    let mut script = vec![bash(
        "for n in $(seq 150); do echo \"file $n\" > f$n.txt; done",
    )];
    for n in 1..=150 {
        script.push(call("read", json!({"path": format!("f{n}.txt")})));
        // Back to the plan every few files.
        if n % 5 == 0 {
            script.push(call("read", json!({"path": "a.txt"})));
        }
    }
    script.push(text("done"));
    run(script).await.undisturbed("done");
}

#[tokio::test]
async fn reading_a_file_again_after_it_changed_is_work() {
    let mut script = Vec::new();
    for n in 0..20 {
        script.push(bash(&format!("echo {n} >> a.txt")));
        script.push(bash("cat a.txt"));
    }
    script.push(text("done"));
    run(script).await.undisturbed("done");
}

#[cfg(unix)]
#[tokio::test]
async fn looking_after_a_background_command_is_work() {
    // The log's path is known only once the command runs, so the model of
    // this test reads it from the result.
    struct Looker(Mutex<usize>);
    #[async_trait::async_trait]
    impl ModelProvider for Looker {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(&self, request: Arc<TurnRequest>) -> teumi_core::Result<TurnResponse> {
            let mut n = self.0.lock().unwrap();
            *n += 1;
            if *n == 1 {
                let args = json!({"command": "echo building; sleep 60", "background": true});
                return Ok(call("bash", args));
            }
            let started = &request.messages[2].content;
            let log = started.split("output goes to ").nth(1).unwrap();
            let log = log.split(" (read it").next().unwrap();
            Ok(match *n {
                2..=40 if n.is_multiple_of(2) => bash(&format!("tail -n 5 {log}")),
                2..=40 => call("read", json!({ "path": log })),
                _ => text("done"),
            })
        }
    }
    let home = tempfile::tempdir().unwrap();
    let mut engine = engine(home.path(), &Arc::new(MockProvider::with_script(vec![])));
    let looker = Arc::new(Looker(Mutex::new(0))) as Arc<dyn ModelProvider>;
    engine.providers = [("mock".to_string(), looker)].into();
    engine.config.jobs_outlive_run = true;
    let summary = engine.run_task("build it").await.unwrap();
    let events = engine.store.load(summary.session_id).await.unwrap();
    teumi_core::jobs::forget(summary.session_id);
    let ran = Ran {
        summary,
        requests: Vec::new(),
        events,
    };
    ran.undisturbed("done");
}
