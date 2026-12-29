//! Background commands end to end below the UI: the real `bash` tool inside
//! real runs, with a scripted model.

use serde_json::json;
use std::sync::Arc;
use teumi_core::testing::{MockProvider, StaticSelector};
use teumi_core::{
    jobs, ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, SessionEvent,
    StopReason, ToolCall, TurnRequest, TurnResponse,
};
use teumi_store::JsonlSessionStore;

fn bash(args: serde_json::Value) -> TurnResponse {
    TurnResponse {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: args,
        }],
        usage: Default::default(),
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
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

fn engine(
    script: Vec<TurnResponse>,
    dir: &std::path::Path,
    outlive: bool,
) -> (Engine, Arc<MockProvider>) {
    let mock = Arc::new(MockProvider::with_script(script));
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: std::collections::HashMap::from([(
            "mock".to_string(),
            mock.clone() as Arc<dyn ModelProvider>,
        )]),
        tools: Arc::new(teumi_tools::default_registry()),
        store: Arc::new(JsonlSessionStore::new(dir.join("sessions"))),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..Default::default()
            },
            jobs_outlive_run: outlive,
            ..EngineConfig::default()
        },
    };
    (engine, mock)
}

/// The last message of a request.
fn last(request: &TurnRequest) -> &str {
    &request.messages.last().expect("a message").content
}

#[tokio::test]
async fn a_live_run_hears_of_the_end_between_turns() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mock) = engine(
        vec![
            bash(json!({"command": "echo built", "background": true})),
            bash(json!({"command": "sleep 1"})),
            text("done"),
        ],
        dir.path(),
        true,
    );
    let summary = engine.run_task("build it").await.unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    // Before the second or the third turn, whichever came after its end.
    let notice = requests[2]
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .find(|text| text.starts_with("[background command bg1 finished, exit code: 0"))
        .expect("a notice");
    assert!(notice.ends_with("Output:\nbuilt"), "{notice}");
    // Persisted as a harness message, so a resume keeps it and no client
    // shows it as something the user typed.
    let events = engine.store.load(summary.session_id).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::Message { message, .. } if message.content == notice
    )));
    let tasks = events
        .iter()
        .filter(|e| matches!(e, SessionEvent::Task { .. }))
        .count();
    assert_eq!(tasks, 1);
    jobs::forget(summary.session_id);
}

#[tokio::test]
async fn a_one_shot_run_is_warned_once_then_takes_its_commands_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mock) = engine(
        vec![
            bash(json!({"command": "sleep 60; touch late", "background": true})),
            text("started it"),
            text("done"),
        ],
        dir.path(),
        false,
    );
    let summary = engine.run_task("start it").await.unwrap();
    assert_eq!(summary.answer, "done");
    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "exactly one extra turn");
    let warning = last(&requests[2]);
    assert!(
        warning.starts_with("[background commands still running]"),
        "{warning}"
    );
    assert!(warning.contains("bg1: `sleep 60; touch late`"), "{warning}");
    assert_eq!(
        jobs::list(summary.session_id),
        vec![],
        "stopped with the run"
    );
}

#[tokio::test]
async fn each_command_left_running_is_told_of_once() {
    let dir = tempfile::tempdir().unwrap();
    let start = || bash(json!({"command": "sleep 60", "background": true}));
    let (engine, mock) = engine(
        vec![start(), text("one"), start(), text("two"), text("done")],
        dir.path(),
        false,
    );
    let summary = engine.run_task("start them").await.unwrap();
    assert_eq!(summary.answer, "done");
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    let warnings = [last(&requests[2]), last(&requests[4])];
    assert!(warnings[0].contains("bash: `wait bg1`"), "{warnings:?}");
    assert!(
        warnings[1].contains("bash: `wait bg2`") && !warnings[1].contains("bg1"),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_session_run_leaves_its_commands_running() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mock) = engine(
        vec![
            bash(json!({"command": "sleep 60", "background": true})),
            text("it runs"),
        ],
        dir.path(),
        true,
    );
    let summary = engine.run_task("start it").await.unwrap();
    assert_eq!(mock.requests().len(), 2, "no warning, no waiting");
    assert_eq!(jobs::running(summary.session_id).len(), 1);
    assert_eq!(jobs::forget(summary.session_id), 1);
}

/// The self-check turn is skipped after a passing check. A check still
/// running proves nothing; once it has passed, with no edit since, it does.
#[tokio::test]
async fn a_background_check_is_evidence_only_after_it_passed() {
    // A stand-in `cargo` in the working directory.
    let check = "sleep 0.5; ./cargo test";
    let write = || TurnResponse {
        tool_calls: vec![ToolCall {
            id: "w".into(),
            name: "write".into(),
            arguments: json!({"path": "a.txt", "content": "a"}),
        }],
        ..bash(json!({}))
    };
    let nudged = |mock: &MockProvider| {
        mock.requests()
            .iter()
            .any(|r| last(r).starts_with("Before finishing:"))
    };
    let run = |script: Vec<TurnResponse>| async move {
        let dir = tempfile::tempdir().unwrap();
        let cargo = dir.path().join("cargo");
        std::fs::write(
            &cargo,
            "#!/bin/sh\necho 'test result: ok. 1 passed; 0 failed'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (mut engine, mock) = engine(script, dir.path(), true);
        engine.config.self_check_on_finish = true;
        let summary = engine.run_task("write a").await.unwrap();
        jobs::forget(summary.session_id);
        mock
    };
    let passed = run(vec![
        write(),
        bash(json!({"command": check, "background": true})),
        bash(json!({"command": "sleep 1.5"})),
        text("done"),
        text("done"),
    ])
    .await;
    // Long enough that no machine finishes it before the run ends; `forget`
    // stops it.
    let running = run(vec![
        write(),
        bash(json!({"command": "sleep 60; ./cargo test", "background": true})),
        text("done"),
        text("done"),
        text("done"),
    ])
    .await;
    assert!(nudged(&running), "still running: no evidence yet");
    assert!(!nudged(&passed), "it passed after the last edit");
}
