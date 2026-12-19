//! G1/G7 engine-level acceptance: the `replace` tool's gates (approval,
//! checkpoints, finish gate) and parallel dispatch of independent edits.

use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use teumi_core::testing::{MockProvider, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, SessionEvent, SessionStore,
    StopReason, ToolCall, TurnResponse, Usage,
};
use teumi_store::JsonlSessionStore;
use teumi_tools::default_registry;

fn calls_response(calls: Vec<(&str, &str, serde_json::Value)>) -> TurnResponse {
    TurnResponse {
        text: String::new(),
        tool_calls: calls
            .into_iter()
            .map(|(id, name, arguments)| ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            })
            .collect(),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 10,
            cached_input_tokens: 0,
        },
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
}

fn text_response(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.to_string(),
        tool_calls: Vec::new(),
        usage: Usage {
            input_tokens: 120,
            output_tokens: 8,
            cached_input_tokens: 0,
        },
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }
}

fn engine(
    provider: MockProvider,
    store: Arc<dyn SessionStore>,
    dir: &std::path::Path,
    mode: ApprovalMode,
) -> Engine {
    let mut providers = HashMap::new();
    providers.insert(
        "mock".to_string(),
        Arc::new(provider) as Arc<dyn ModelProvider>,
    );
    Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools: Arc::new(default_registry()),
        store,
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            approvals: ApprovalPolicy {
                mode,
                non_interactive: true,
                allow: Vec::new(),
                deny: Vec::new(),
                ..Default::default()
            },
            ..EngineConfig::default()
        },
    }
}

fn tool_results(events: &[SessionEvent]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { outcome, .. } => {
                Some((outcome.content.clone(), outcome.is_error))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn replace_is_approval_gated_and_checkpoints_every_changed_file() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old one\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "old two\nold three\n").unwrap();
    std::fs::write(dir.path().join("c.txt"), "untouched\n").unwrap();
    let args = json!({"pattern": "old", "replacement": "new", "expected": 3});

    // Ask mode with no approver: blocked, nothing written, no checkpoint.
    let store: Arc<dyn SessionStore> =
        Arc::new(JsonlSessionStore::new(sessions.path().join("one")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![("c1", "replace", args.clone())]))
        .then_response(text_response("blocked"));
    let blocked = engine(provider, Arc::clone(&store), dir.path(), ApprovalMode::Ask)
        .run_task("sweep")
        .await
        .unwrap();
    let events = store.load(blocked.session_id).await.unwrap();
    assert!(tool_results(&events)[0]
        .0
        .contains("blocked by approval mode"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "old one\n"
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, SessionEvent::Checkpoint { .. })));

    // Approve-all: runs, one checkpoint per changed file, with prior bytes.
    let store: Arc<dyn SessionStore> =
        Arc::new(JsonlSessionStore::new(sessions.path().join("two")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![("c1", "replace", args)]))
        .then_response(text_response("done"));
    let summary = engine(
        provider,
        Arc::clone(&store),
        dir.path(),
        ApprovalMode::ApproveAll,
    )
    .run_task("sweep")
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "new one\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "new two\nnew three\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("c.txt")).unwrap(),
        "untouched\n"
    );
    let events = store.load(summary.session_id).await.unwrap();
    let mut checkpoints: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Checkpoint {
                path,
                prior_content_b64,
                ..
            } => {
                assert!(
                    prior_content_b64.is_some(),
                    "prior bytes captured for {path}"
                );
                Some(path.clone())
            }
            _ => None,
        })
        .collect();
    checkpoints.sort();
    assert_eq!(checkpoints, vec!["a.txt", "b.txt"]);
    let (content, is_error) = &tool_results(&events)[0];
    assert!(!is_error, "{content}");
    assert!(
        content.starts_with("replaced 3 occurrence(s) in 2 file(s)"),
        "{content}"
    );
}

#[tokio::test]
async fn a_dry_run_or_refused_replace_records_no_checkpoint_effect_on_files() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
    let store: Arc<dyn SessionStore> =
        Arc::new(JsonlSessionStore::new(sessions.path().join("one")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![(
            "c1",
            "replace",
            json!({"pattern": "old", "replacement": "new", "dry_run": true}),
        )]))
        .then_response(calls_response(vec![(
            "c2",
            "replace",
            json!({"pattern": "old", "replacement": "new", "expected": 9}),
        )]))
        .then_response(text_response("done"));
    let summary = engine(
        provider,
        Arc::clone(&store),
        dir.path(),
        ApprovalMode::ApproveAll,
    )
    .run_task("sweep")
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "old\n"
    );
    let events = store.load(summary.session_id).await.unwrap();
    let results = tool_results(&events);
    assert!(
        results[0].0.starts_with("dry run: would replace"),
        "{}",
        results[0].0
    );
    assert!(
        results[1].1 && results[1].0.contains("nothing was changed"),
        "{}",
        results[1].0
    );
}
