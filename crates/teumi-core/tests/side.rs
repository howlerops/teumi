//! Work beside the conversation: side questions, recaps, handoffs, subtasks
//! and the pause.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{subagent, Engine, EngineConfig, SessionEvent, ToolRegistry};
use teumi_types::SideTurn;

fn engine(provider: Arc<MockProvider>) -> Engine {
    Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers: HashMap::from([("mock".to_string(), provider as _)]),
        tools: Arc::new(ToolRegistry::new()),
        store: Arc::new(InMemoryStore::new()),
        config: EngineConfig {
            self_check_on_finish: false,
            ..EngineConfig::default()
        },
    }
}

/// The log without its accounting.
fn talk(events: &[SessionEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, SessionEvent::Task { .. } | SessionEvent::Message { .. }))
        .count()
}

/// The question sees the conversation under the same system prompt, its
/// follow-up sees the first answer, and the conversation sees neither.
#[tokio::test]
async fn a_side_question_sees_the_conversation_and_leaves_no_trace_in_it() {
    let model = Arc::new(
        MockProvider::new()
            .then_text("the port is 7123")
            .then_text("because 7000 was taken")
            .then_text("yes, by the bridge")
            .then_text("You asked for a port;\n it is set."),
    );
    let engine = engine(model.clone());
    let id = engine.run_task("pick a port").await.unwrap().session_id;
    let before = engine.store.load(id).await.unwrap();

    let answer = engine.side_question(id, &[], "why not 7000?").await;
    assert_eq!(answer.unwrap(), "because 7000 was taken");
    let earlier = [SideTurn {
        question: "why not 7000?".into(),
        answer: "because 7000 was taken".into(),
    }];
    engine
        .side_question(id, &earlier, "taken by us?")
        .await
        .unwrap();
    assert_eq!(
        engine.recap(id).await.unwrap(),
        "You asked for a port; it is set."
    );

    let requests = model.requests();
    let texts = |n: usize| -> Vec<String> {
        requests[n]
            .messages
            .iter()
            .map(|m| m.content.clone())
            .collect()
    };
    assert_eq!(requests[1].system, requests[0].system);
    assert_eq!(texts(1)[..2], ["pick a port", "the port is 7123"]);
    assert!(texts(1)[2].ends_with("why not 7000?"));
    assert_eq!(texts(2).len(), 5);
    assert_eq!(
        texts(2)[3..],
        ["because 7000 was taken", "taken by us?"],
        "the follow-up carries the side conversation"
    );
    assert_eq!(requests[2].uncached_tail, 3);
    let after = engine.store.load(id).await.unwrap();
    assert_eq!(talk(&after), talk(&before));
    let labels: Vec<&str> = after[before.len()..]
        .iter()
        .map(|e| match e {
            SessionEvent::Usage { model, .. } => model.as_str(),
            other => panic!("only the cost is logged, got {other:?}"),
        })
        .collect();
    assert_eq!(
        labels,
        ["btw (mock-model)", "btw (mock-model)", "recap (mock-model)"]
    );
}

#[tokio::test]
async fn a_handoff_is_a_summary_a_fresh_session_goes_on_from() {
    let model = Arc::new(
        MockProvider::new()
            .then_text("done")
            .then_text("GOAL: ship it")
            .then_text("shipping"),
    );
    let engine = engine(model.clone());
    let empty = engine.store.create_session("empty").await.unwrap().id;
    assert!(engine.handoff_state(empty, None).await.is_err());
    let id = engine.run_task("prepare the release").await.unwrap();
    let state = engine
        .handoff_state(id.session_id, Some("the changelog"))
        .await
        .unwrap();
    assert!(model.requests()[1].system.ends_with("the changelog"));
    let fresh = engine.store.create_session("fresh").await.unwrap().id;
    engine.store.append(fresh, &state).await.unwrap();
    engine.run_task_resuming(fresh, "go on").await.unwrap();
    let request = &model.requests()[2];
    assert_eq!(request.messages.len(), 2);
    assert!(request.messages[0].content.ends_with("GOAL: ship it"));
}

/// The copy knows the conversation, its answer comes back as the report,
/// and the original log gets nothing but what it would have had.
#[tokio::test]
async fn a_subtask_is_a_copy_that_knows_the_conversation() {
    let model = Arc::new(
        MockProvider::new()
            .then_text("the parser is done")
            .then_text("three tests added"),
    );
    let mut engine = engine(model.clone());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    engine.config.on_tool_event = Some(Arc::new(move |a| sink.lock().unwrap().push(a)));
    let id = engine.run_task("write a parser").await.unwrap().session_id;
    let before = engine.store.load(id).await.unwrap().len();
    let copy = engine.store.fork(id).await.unwrap();
    let label = subagent::subtask_label("add tests for it");
    assert_eq!(label, "subtask · add tests for it");
    let report = subagent::subtask(&engine, id, copy, &label, "add tests for it")
        .await
        .unwrap();
    assert_eq!(report.brief, "three tests added");
    assert_eq!(report.session, Some(copy));
    let asked = &model.requests()[1];
    assert_eq!(asked.system, model.requests()[0].system);
    assert_eq!(asked.messages[0].content, "write a parser");
    assert!(asked.messages[2].content.ends_with("add tests for it"));
    assert_eq!(engine.store.load(id).await.unwrap().len(), before);
    let seen = seen.lock().unwrap();
    assert!(seen.iter().any(|a| matches!(
        a,
        teumi_core::ToolActivity::SubagentFinished { session_id: Some(s), .. }
            if *s == copy.to_string()
    )));
}

#[tokio::test]
async fn a_paused_session_asks_the_model_nothing_until_it_is_released() {
    let model = Arc::new(MockProvider::new().then_text("on it"));
    let engine = engine(model.clone());
    engine.config.pause.set(true);
    let pause = engine.config.pause.clone();
    let mut run = tokio::spawn(async move { engine.run_task("go").await });
    let held = tokio::time::timeout(Duration::from_millis(80), &mut run).await;
    assert!(held.is_err() && model.requests().is_empty());
    pause.set(false);
    assert_eq!(run.await.unwrap().unwrap().answer, "on it");
}
