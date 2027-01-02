//! Offline end-to-end engine tests (LEDGER C1). A mock provider scripts a
//! tool-calling run through the real engine loop with an in-memory store and
//! a dummy tool registry. No network, no real filesystem.

use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{
    Engine, EngineConfig, Error, ModelProvider, Result, Role, SessionEvent, SessionStore,
    StopReason, Tool, ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec, TurnResponse, Usage,
};

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo_tool".into(),
            description: "Echoes the working directory.".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        Ok(ToolOutcome::ok(format!(
            "echo from {}",
            ctx.working_dir.display()
        )))
    }
}

struct BoomTool;

#[async_trait]
impl Tool for BoomTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "boom_tool".into(),
            description: "Always fails to run.".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
        Err(Error::Other(anyhow::anyhow!("kaboom")))
    }
}

fn registry(with_boom: bool) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(EchoTool));
    if with_boom {
        registry.register(Arc::new(BoomTool));
    }
    Arc::new(registry)
}

fn engine(
    provider: Arc<dyn ModelProvider>,
    config: EngineConfig,
    tools: Arc<ToolRegistry>,
) -> Engine {
    let mut providers = HashMap::new();
    providers.insert("mock".to_string(), provider);
    Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools,
        store: Arc::new(InMemoryStore::new()),
        config,
    }
}

fn base_config() -> EngineConfig {
    EngineConfig {
        working_dir: PathBuf::from("/tmp/teumi-engine-test"),
        ..EngineConfig::default()
    }
}

fn tool_call_response(id: &str, name: &str, usage: Usage) -> TurnResponse {
    TurnResponse {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({}),
        }],
        usage,
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
}

#[tokio::test]
async fn full_tool_loop_end_to_end() {
    let provider = Arc::new(
        MockProvider::new()
            .then_response(tool_call_response(
                "call_1",
                "echo_tool",
                Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cached_input_tokens: 10,
                },
            ))
            .then_response(TurnResponse {
                text: "All done.".into(),
                tool_calls: vec![],
                usage: Usage {
                    input_tokens: 150,
                    output_tokens: 30,
                    cached_input_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
                provider_blocks: Vec::new(),
            }),
    );
    let engine = engine(provider.clone(), base_config(), registry(false));
    let summary = engine.run_task("list the rust files").await.unwrap();

    // Summary accounting.
    assert_eq!(summary.answer, "All done.");
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.tool_calls, 1);
    assert_eq!(summary.usage.input_tokens, 250);
    assert_eq!(summary.usage.output_tokens, 50);
    assert_eq!(summary.usage.cached_input_tokens, 10);
    assert_eq!(summary.models_used, vec!["mock-model".to_string()]);

    // Transcript as seen by the provider: task, assistant+tool_calls, tool result.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0].role, Role::User);
    assert!(
        !requests[0].system.is_empty(),
        "system prompt must be assembled"
    );
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(requests[1].messages[1].role, Role::Assistant);
    assert_eq!(requests[1].messages[1].tool_calls.len(), 1);
    assert_eq!(requests[1].messages[2].role, Role::Tool);
    assert_eq!(
        requests[1].messages[2].tool_call_id.as_deref(),
        Some("call_1")
    );
    assert!(requests[1].messages[2]
        .content
        .contains("echo from /tmp/teumi-engine-test"));

    // Session events appended as they happened.
    // Session events appended as they happened. TurnTrace observability
    // records ride along between the structural events — assert on the
    // structural subsequence so the ordering intent stays readable.
    let events = engine.store.load(summary.session_id).await.unwrap();
    let mut structural: Vec<&SessionEvent> = events
        .iter()
        .filter(|e| !matches!(e, SessionEvent::TurnTrace { .. }))
        .collect();
    // The call may change something, so its start is noted.
    let started = structural.remove(4);
    assert!(matches!(started, SessionEvent::ToolStarted { call_id } if call_id == "call_1"));
    assert_eq!(structural.len(), 8, "Task + 2×(MS,U,M) + TR");
    assert!(
        matches!(structural[0], SessionEvent::Task { ref text, .. } if text == "list the rust files")
    );
    assert!(
        matches!(structural[1], SessionEvent::ModelSelected { ref model, .. } if model == "mock-model")
    );
    assert!(matches!(structural[2], SessionEvent::Usage { .. }));
    assert!(
        matches!(structural[3], SessionEvent::Message { ref message, ..
        }
        if message.role == Role::Assistant && message.tool_calls.len() == 1)
    );
    assert!(
        matches!(structural[4], SessionEvent::ToolResult { ref call_id, ref outcome }
        if call_id == "call_1" && !outcome.is_error)
    );
    assert!(matches!(structural[5], SessionEvent::ModelSelected { .. }));
    assert!(matches!(structural[6], SessionEvent::Usage { .. }));
    assert!(
        matches!(structural[7], SessionEvent::Message { ref message, ..
        }
        if message.role == Role::Assistant && message.content == "All done.")
    );

    // Session title = first line of the task.
    let listed = engine.store.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "list the rust files");
}

/// A response cut off by the output cap does not end the run and does not
/// run (or leave dangling) its tool calls: the model is told and continues.
#[tokio::test]
async fn output_capped_turn_is_nudged_and_its_tool_calls_never_run() {
    let mut capped = tool_call_response("call_cut", "echo_tool", Usage::default());
    capped.stop_reason = StopReason::MaxTokens;
    capped.text = String::new();
    let provider = Arc::new(
        MockProvider::new()
            .then_response(capped)
            .then_text("Finished in smaller steps."),
    );
    let engine = engine(provider.clone(), base_config(), registry(false));
    let summary = engine.run_task("write the big file").await.unwrap();

    assert_eq!(summary.answer, "Finished in smaller steps.");
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.tool_calls, 0, "a cut-off call must not run");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].messages;
    assert_tool_pairs_balanced(second);
    assert_eq!(second[1].role, Role::Assistant);
    assert!(second[1].tool_calls.is_empty());
    assert!(
        !second[1].content.is_empty(),
        "never an empty assistant message"
    );
    assert_eq!(second[2].role, Role::User);
    assert!(second[2].content.contains("output token limit"));
}

/// The nudge is bounded: a model that keeps hitting the cap ends the run
/// with the stand-in text instead of looping to max_turns.
#[tokio::test]
async fn output_cap_nudges_are_bounded() {
    let capped = TurnResponse {
        text: String::new(),
        tool_calls: vec![],
        usage: Usage::default(),
        stop_reason: StopReason::MaxTokens,
        provider_blocks: Vec::new(),
    };
    let provider = Arc::new(MockProvider::new().then_response(capped).then_repeat_last());
    let engine = engine(provider.clone(), base_config(), registry(false));
    let summary = engine.run_task("think forever").await.unwrap();
    assert_eq!(
        summary.turns, 4,
        "one capped turn plus three nudged retries"
    );
    assert!(summary.answer.contains("cut off by the output token limit"));
}

/// An answer in several parts, each but the last cut off by the output cap,
/// is the run's answer as a whole, which a one-off run prints and a sub-agent
/// reports. A part of nothing but thinking adds no words.
#[tokio::test]
async fn an_answer_cut_off_by_the_output_cap_is_reported_whole() {
    let cut = |text: &str| TurnResponse {
        text: text.into(),
        tool_calls: vec![],
        usage: Usage::default(),
        stop_reason: StopReason::MaxTokens,
        provider_blocks: Vec::new(),
    };
    let provider = Arc::new(
        MockProvider::new()
            .then_response(cut("Steps 1 to 5. "))
            .then_response(cut(""))
            .then_response(cut("Steps 6 to 8."))
            .then_text(" Step 9."),
    );
    let engine = engine(provider.clone(), base_config(), registry(false));
    let summary = engine.run_task("list the steps").await.unwrap();
    assert_eq!(summary.answer, "Steps 1 to 5.\nSteps 6 to 8.\nStep 9.");
    // The model is told the same as before: its own part, then the nudge.
    let second = &provider.requests()[1].messages;
    assert_eq!(second[1].content, "Steps 1 to 5. ");
    assert!(second[2].content.contains("output token limit"));
}

/// Only an answer that goes on is joined: not one that the model begins again,
/// and not words from before it went back to work.
#[tokio::test]
async fn a_cut_off_text_joins_only_the_answer_that_goes_on_from_it() {
    let cut = TurnResponse {
        text: "The report: one".into(),
        tool_calls: vec![],
        usage: Usage::default(),
        stop_reason: StopReason::MaxTokens,
        provider_blocks: Vec::new(),
    };
    let again = MockProvider::new()
        .then_response(cut.clone())
        .then_text("The report: one, two.");
    let work = MockProvider::new()
        .then_response(cut)
        .then_response(tool_call_response("c1", "echo_tool", Usage::default()))
        .then_text("Wrote the report to a file.");
    for (provider, answer) in [
        (again, "The report: one, two."),
        (work, "Wrote the report to a file."),
    ] {
        let engine = engine(Arc::new(provider), base_config(), registry(false));
        let summary = engine.run_task("write the report").await.unwrap();
        assert_eq!(summary.answer, answer);
    }
}

#[tokio::test]
async fn stops_at_max_turns() {
    let provider = Arc::new(
        MockProvider::new()
            .then_response(tool_call_response("c1", "echo_tool", Usage::default()))
            .then_response(tool_call_response("c2", "echo_tool", Usage::default()))
            .then_response(tool_call_response("c3", "echo_tool", Usage::default())),
    );
    let mut config = base_config();
    config.max_turns = 2;
    let engine = engine(provider.clone(), config, registry(false));

    let summary = engine.run_task("loop forever").await.unwrap();
    assert_eq!(summary.turns, 2);
    assert_eq!(summary.tool_calls, 2);
    assert_eq!(summary.answer, "");
    assert_eq!(
        provider.requests().len(),
        2,
        "no third turn after max_turns"
    );
}

#[tokio::test]
async fn preflight_budget_error_is_budget() {
    let provider = Arc::new(MockProvider::new().then_text("never reached"));
    let mut config = base_config();
    config.max_input_tokens = 5; // the assembled system prompt alone is larger
    let engine = engine(provider, config, registry(false));

    let err = engine.run_task("hello").await.unwrap_err();
    assert!(matches!(err, Error::Budget(_)), "got: {err}");
}

#[tokio::test]
async fn cumulative_budget_stops_the_loop_gracefully() {
    let provider = Arc::new(
        MockProvider::new()
            .then_response(tool_call_response(
                "c1",
                "echo_tool",
                Usage {
                    input_tokens: 90,
                    output_tokens: 20,
                    cached_input_tokens: 0,
                },
            ))
            .then_response(tool_call_response("c2", "echo_tool", Usage::default()))
            .then_text("never reached"),
    );
    let mut config = base_config();
    config.max_total_tokens = 100;
    let engine = engine(provider.clone(), config, registry(false));

    let summary = engine.run_task("spendy task").await.unwrap();
    assert_eq!(
        summary.turns, 1,
        "cumulative cap stops after the over-budget turn"
    );
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(summary.usage.total(), 110);
}

#[tokio::test]
async fn unknown_tool_and_tool_crash_become_error_outcomes() {
    let provider = Arc::new(
        MockProvider::new()
            .then_response(tool_call_response("c1", "missing_tool", Usage::default()))
            .then_response(tool_call_response("c2", "boom_tool", Usage::default()))
            .then_text("recovered"),
    );
    let engine = engine(provider.clone(), base_config(), registry(true));

    let summary = engine.run_task("exercise failures").await.unwrap();
    assert_eq!(summary.tool_calls, 2);
    assert_eq!(summary.answer, "recovered");

    let requests = provider.requests();
    assert!(
        requests[1].messages[2].content.contains("unknown tool"),
        "got: {}",
        requests[1].messages[2].content
    );
    assert!(
        requests[2].messages[4].content.contains("failed to run"),
        "got: {}",
        requests[2].messages[4].content
    );
}

#[tokio::test]
async fn unregistered_provider_falls_back_to_default() {
    let provider = Arc::new(MockProvider::new().then_text("fallback ok"));
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    providers.insert("mock".to_string(), provider);
    let mut config = base_config();
    config.default_provider = "mock".into();
    config.default_model = "mock-model".into();
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "nonexistent")),
        providers,
        tools: registry(false),
        store: Arc::new(InMemoryStore::new()),
        config,
    };

    let summary = engine.run_task("fallback").await.unwrap();
    assert_eq!(summary.answer, "fallback ok");
    // Fell back to the configured default model.
    assert_eq!(summary.models_used, vec!["mock-model".to_string()]);
}

#[tokio::test]
async fn empty_task_is_config_error() {
    let engine = engine(
        Arc::new(MockProvider::new()),
        base_config(),
        registry(false),
    );
    let err = engine.run_task("   ").await.unwrap_err();
    assert!(matches!(err, Error::Config(_, _)), "got: {err}");
}

#[tokio::test]
async fn resume_reconstructs_transcript_and_continues_same_session() {
    // Fresh run: one tool call, then a final answer.
    let provider = Arc::new(
        MockProvider::new()
            .then_response(tool_call_response(
                "r1",
                "echo_tool",
                Usage {
                    input_tokens: 50,
                    output_tokens: 10,
                    cached_input_tokens: 0,
                },
            ))
            .then_text("first answer"),
    );
    let engine = engine(provider.clone(), base_config(), registry(false));
    let summary = engine.run_task("start work").await.unwrap();
    assert_eq!(summary.answer, "first answer");
    let events_before = engine.store.load(summary.session_id).await.unwrap().len();

    // Resume with a NEW provider in the SAME session id.
    let provider2 = Arc::new(MockProvider::new().then_text("second answer"));
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    providers.insert(
        "mock".to_string(),
        provider2.clone() as Arc<dyn ModelProvider>,
    );
    let engine2 = Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools: registry(false),
        store: Arc::clone(&engine.store),
        config: base_config(),
    };
    let summary2 = engine2
        .run_task_resuming(summary.session_id, "keep going")
        .await
        .unwrap();

    assert_eq!(
        summary2.session_id, summary.session_id,
        "resume continues the SAME session"
    );
    assert_eq!(summary2.answer, "second answer");

    // The resumed turn saw the full reconstructed transcript: original task,
    // assistant tool call, tool result, first final message, new task.
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    let messages = &requests[0].messages;
    assert_eq!(
        messages.len(),
        5,
        "task + assistant(call) + tool + assistant + new task"
    );
    assert_eq!(messages[0].content, "start work");
    assert_eq!(messages[1].tool_calls.len(), 1);
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("r1"));
    assert_eq!(messages[3].content, "first answer");
    assert_eq!(messages[4].role, Role::User);
    assert_eq!(messages[4].content, "keep going");

    // Events keep accumulating in the same session log (+ TurnTrace
    // records for the resumed turn and its terminal stop label).
    let events_after = engine2.store.load(summary.session_id).await.unwrap();
    assert_eq!(
        events_after.len(),
        events_before + 6,
        "Task + ModelSelected + Usage + TurnTrace + Message + terminal TurnTrace"
    );
    assert!(
        matches!(events_after.first(), Some(SessionEvent::Task { ref text, .. }) if text == "start work")
    );
    assert!(events_after
        .iter()
        .any(|e| matches!(e, SessionEvent::Message { ref message, .. }
                if message.content == "second answer")));
}

#[tokio::test]
async fn resume_of_unknown_session_is_session_error() {
    let engine = engine(
        Arc::new(MockProvider::new()),
        base_config(),
        registry(false),
    );
    let ghost = uuid::Uuid::new_v4();
    let err = engine.run_task_resuming(ghost, "hi").await.unwrap_err();
    assert!(matches!(err, Error::Session(_)), "got: {err}");
}

#[tokio::test]
async fn resume_with_empty_task_is_config_error() {
    let engine = engine(
        Arc::new(MockProvider::new().then_text("seeded")),
        base_config(),
        registry(false),
    );
    let summary = engine.run_task("seed").await.unwrap();
    let err = engine
        .run_task_resuming(summary.session_id, "  ")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Config(_, _)), "got: {err}");
}

/// Assert that no provider-bound message carries a tool call without its
/// result, and no tool result lacks the assistant call that produced it.
fn assert_tool_pairs_balanced(messages: &[teumi_core::Message]) {
    let mut called: Vec<&str> = Vec::new();
    let mut answered: Vec<&str> = Vec::new();
    for m in messages {
        for c in &m.tool_calls {
            called.push(c.id.as_str());
        }
        if let Some(id) = m.tool_call_id.as_deref() {
            answered.push(id);
        }
    }
    for id in &called {
        assert!(
            answered.contains(id),
            "tool call {id} has no result in transcript: {messages:?}"
        );
    }
    for id in &answered {
        assert!(
            called.contains(id),
            "tool result {id} has no call in transcript: {messages:?}"
        );
    }
}

fn resume_engine(provider: Arc<dyn ModelProvider>, store: Arc<InMemoryStore>) -> Engine {
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    providers.insert("mock".to_string(), provider);
    Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools: registry(false),
        store,
        config: base_config(),
    }
}

/// A session that stopped in the middle of the turn that asked for `calls`,
/// with `after` in the log behind it, goes on with "keep going": what the
/// model gets for each call, in the order it gets them, and the session.
async fn after_a_cut(calls: &[(&str, &str)], after: Vec<SessionEvent>) -> Vec<(String, String)> {
    after_a_cut_later_on(Vec::new(), calls, after).await
}

/// The same, with `before` in the log in front of it.
async fn after_a_cut_later_on(
    before: Vec<SessionEvent>,
    calls: &[(&str, &str)],
    after: Vec<SessionEvent>,
) -> Vec<(String, String)> {
    let store = Arc::new(InMemoryStore::new());
    let id = store.create_session("interrupted").await.unwrap().id;
    let mut asks = teumi_core::Message::assistant("");
    let calls = calls.iter().map(|(id, name)| ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: json!({}),
    });
    asks.tool_calls = calls.collect();
    let task = SessionEvent::Task {
        text: "start work".into(),
        attachments: Vec::new(),
    };
    let asks = SessionEvent::Message {
        parent_id: None,
        message: asks,
    };
    let cut = [task, asks].into_iter().chain(after);
    for event in before.into_iter().chain(cut) {
        store.append(id, &event).await.unwrap();
    }
    let provider = Arc::new(MockProvider::new().then_text("one").then_text("two"));
    let engine = resume_engine(provider.clone(), Arc::clone(&store));
    engine.run_task_resuming(id, "keep going").await.unwrap();
    engine.run_task_resuming(id, "and again").await.unwrap();

    let requests = provider.requests();
    let [first, second] = &requests[..] else {
        panic!("two requests, one a run");
    };
    assert_tool_pairs_balanced(&first.messages);
    assert_eq!(first.messages.last().unwrap().content, "keep going");
    // It is told once, and the prompt cache holds the next time too.
    let same = &second.messages[..first.messages.len()];
    assert_eq!(
        serde_json::to_string(same).unwrap(),
        serde_json::to_string(&first.messages).unwrap()
    );
    let results = first.messages.iter().skip_while(|m| m.role != Role::Tool);
    let results = results.take_while(|m| m.role == Role::Tool);
    results
        .map(|m| (m.tool_call_id.clone().unwrap(), m.content.clone()))
        .collect()
}

fn started(call_id: &str) -> SessionEvent {
    SessionEvent::ToolStarted {
        call_id: call_id.into(),
    }
}

fn result(call_id: &str, text: &str) -> SessionEvent {
    SessionEvent::ToolResult {
        call_id: call_id.into(),
        outcome: ToolOutcome::ok(text),
    }
}

const MAY_HAVE_RUN: &str = "It may have done some or all of its work";
const CHANGED_NOTHING: &str = "It changed nothing";

/// The model hears of every call a stop cut off, by how far it came.
#[tokio::test]
async fn a_resume_tells_the_model_what_was_cut_off() {
    let calls = [
        ("c1", "bash"),
        ("c2", "bash"),
        ("c3", "bash"),
        ("c4", "read"),
    ];
    let after = vec![started("c1"), result("c1", "first"), started("c2")];
    let told = after_a_cut(&calls, after).await;
    let expected = [
        ("c1", "first"),
        ("c2", MAY_HAVE_RUN),
        ("c3", CHANGED_NOTHING),
        ("c4", CHANGED_NOTHING),
    ];
    assert_eq!(told.len(), expected.len(), "{told:?}");
    for ((id, text), (call, says)) in told.iter().zip(expected) {
        assert!(id == call && text.contains(says), "{call}: {told:?}");
    }
}

/// A log from before starts were noted says nothing about them, so nothing is
/// promised about a call that can change things.
#[tokio::test]
async fn a_cut_off_call_of_an_older_log_may_have_run() {
    let told = after_a_cut(&[("c1", "bash"), ("c2", "read")], Vec::new()).await;
    assert!(told[0].1.contains(MAY_HAVE_RUN), "{told:?}");
    assert!(told[1].1.contains(CHANGED_NOTHING), "{told:?}");
}

fn trace(version: &str) -> SessionEvent {
    SessionEvent::TurnTrace {
        turn: 1,
        harness_version: version.into(),
        provider: "mock".into(),
        model: "mock-model".into(),
        prompt_hash: None,
        latency_ms: None,
        cost_usd: None,
        usage: None,
        verifier: None,
        failure_label: None,
        tool_timings: Vec::new(),
    }
}

/// Stopped while the first call of a session waits for an answer: no start is
/// noted yet, and the version in the log says that one would have been.
#[tokio::test]
async fn a_call_cut_off_at_its_question_changed_nothing() {
    for (version, says) in [("0.1.20", MAY_HAVE_RUN), ("0.1.22", CHANGED_NOTHING)] {
        let told = after_a_cut(&[("c1", "write")], vec![trace(version)]).await;
        assert!(told[0].1.contains(says), "{version}: {told:?}");
    }
}

/// A session goes from one version to another: the version that made the calls
/// says what a missing start means, not one from earlier in the log.
#[tokio::test]
async fn a_cut_off_call_goes_by_the_version_that_made_it() {
    let cases = [
        ("0.1.22", "0.1.21", MAY_HAVE_RUN),
        ("0.1.21", "0.1.22", CHANGED_NOTHING),
    ];
    for (earlier, newest, says) in cases {
        let before = vec![trace(earlier), started("c0")];
        let told = after_a_cut_later_on(before, &[("c1", "bash")], vec![trace(newest)]).await;
        assert!(told[0].1.contains(says), "{earlier}, {newest}: {told:?}");
    }
}

/// Results are logged as the calls end, and a `!` command can follow a stop:
/// the model gets every result behind its call, in call order.
#[tokio::test]
async fn results_go_behind_their_calls_however_the_log_has_them() {
    let shell = SessionEvent::UserShell {
        command: "ls".into(),
        output: "a.txt".into(),
        is_error: false,
        private: false,
    };
    let calls = [("c1", "bash"), ("c2", "bash"), ("c3", "bash")];
    let after = vec![
        started("c1"),
        started("c2"),
        started("c3"),
        result("c3", "third"),
        result("c1", "first"),
        shell,
        result("c1", "again"),
    ];
    let told = after_a_cut(&calls, after).await;
    let ids: Vec<&str> = told.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["c1", "c2", "c3"]);
    assert_eq!((&*told[0].1, &*told[2].1), ("first", "third"));
    assert!(told[1].1.contains(MAY_HAVE_RUN), "{told:?}");
}

/// Once the conversation went on after a cut-off call (a log that an older
/// version continued), the call is left out, as ever.
#[tokio::test]
async fn a_call_cut_off_long_ago_is_left_out() {
    let later = SessionEvent::Task {
        text: "something else".into(),
        attachments: Vec::new(),
    };
    let calls = [("c1", "bash"), ("c2", "bash")];
    let told = after_a_cut(&calls, vec![result("c1", "first"), later]).await;
    assert_eq!(told, [("c1".to_string(), "first".to_string())]);
}

/// Stopped (Esc drops the run) while its second call works: the first one's
/// result is in the log by then, and so is the second one's start.
#[tokio::test]
async fn a_finished_call_is_saved_before_the_next_one_ends() {
    struct Hangs;
    #[async_trait]
    impl Tool for Hangs {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "hangs".into(),
                description: String::new(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolCtx,
        ) -> teumi_core::Result<ToolOutcome> {
            std::future::pending().await
        }
    }
    let call = |id: &str, name: &str| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: json!({}),
    };
    let mut turn = tool_call_response("c1", "echo_tool", Usage::default());
    turn.tool_calls.push(call("c2", "hangs"));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EchoTool));
    tools.register(Arc::new(Hangs));
    let store = Arc::new(InMemoryStore::new());
    let provider = Arc::new(MockProvider::new().then_response(turn).then_text("on it"));
    let mut engine = resume_engine(provider.clone(), Arc::clone(&store));
    engine.tools = Arc::new(tools);
    let run = engine.run_task("go");
    let stopped = tokio::time::timeout(std::time::Duration::from_millis(300), run).await;
    assert!(stopped.is_err(), "the second call hangs");

    let id = store.list().await.unwrap()[0].id;
    let log = store.load(id).await.unwrap();
    let saved =
        |e: &SessionEvent| matches!(e, SessionEvent::ToolResult { call_id, .. } if call_id == "c1");
    assert!(log.iter().any(saved), "{log:?}");
    let begun =
        |e: &SessionEvent| matches!(e, SessionEvent::ToolStarted { call_id } if call_id == "c2");
    assert!(log.iter().any(begun), "{log:?}");
    engine.run_task_resuming(id, "keep going").await.unwrap();
    let messages = &provider.requests()[1].messages;
    assert_tool_pairs_balanced(messages);
    assert!(messages.iter().any(|m| m.content.contains(MAY_HAVE_RUN)));
}

/// The spend cap stops a run before the calls of its last answer begin.
#[tokio::test]
async fn a_call_that_the_spend_cap_stopped_changed_nothing() {
    let much = Usage {
        input_tokens: 1_000_000,
        ..Usage::default()
    };
    let turn = tool_call_response("c1", "echo_tool", much);
    let provider = Arc::new(MockProvider::new().then_response(turn).then_text("on it"));
    let store = Arc::new(InMemoryStore::new());
    let mut engine = resume_engine(provider.clone(), Arc::clone(&store));
    engine.config.max_cost_usd = Some(0.5);
    engine.config.price_lookup = Some(Arc::new(|_: &str| Some((1.0, 1.0))));
    let stopped = engine.run_task("go").await.unwrap();
    assert!(stopped.answer.contains("spend cap"), "{}", stopped.answer);

    engine.config.max_cost_usd = None;
    let id = store.list().await.unwrap()[0].id;
    engine.run_task_resuming(id, "keep going").await.unwrap();
    let messages = &provider.requests()[1].messages;
    assert_tool_pairs_balanced(messages);
    let told = messages.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(told.content.contains(CHANGED_NOTHING), "{}", told.content);
}

/// A rewind takes calls back: the model hears nothing of them. What was cut
/// off in the work after it is told as ever.
#[tokio::test]
async fn calls_of_a_rewound_part_are_gone_and_later_ones_are_told() {
    let store = Arc::new(InMemoryStore::new());
    let id = store.create_session("rewound").await.unwrap().id;
    let asks = |call: &str| {
        let mut message = teumi_core::Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: call.into(),
            name: "bash".into(),
            arguments: json!({}),
        }];
        SessionEvent::Message {
            parent_id: None,
            message,
        }
    };
    let task = |text: &str| SessionEvent::Task {
        text: text.into(),
        attachments: Vec::new(),
    };
    // The cut is inside the turn: its call stays, without a result.
    for event in [task("go"), asks("c1"), started("c1"), result("c1", "ran")] {
        store.append(id, &event).await.unwrap();
    }
    let provider = Arc::new(MockProvider::new().then_text("one").then_text("two"));
    let mut engine = resume_engine(provider.clone(), Arc::clone(&store));
    engine.config.resume_from_event = Some(3);
    engine.config.resume_skip_end = Some(4);
    engine.run_task_resuming(id, "after it").await.unwrap();
    for event in [asks("c2"), started("c2")] {
        store.append(id, &event).await.unwrap();
    }
    engine.run_task_resuming(id, "and again").await.unwrap();

    let requests = provider.requests();
    let results = |n: usize| -> Vec<&teumi_core::Message> {
        let messages = requests[n].messages.iter();
        messages.filter(|m| m.role == Role::Tool).collect()
    };
    assert!(results(0).is_empty(), "{:?}", requests[0].messages);
    let told = results(1);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].tool_call_id.as_deref(), Some("c2"));
    assert!(told[0].content.contains(MAY_HAVE_RUN), "{told:?}");
}

#[tokio::test]
async fn rewound_range_stays_out_but_later_work_survives_every_resume() {
    // F1: after a rewind at cut C made when the log had E events, a resume
    // sees [0, C) plus everything appended at >= E, on every later resume.
    let store = Arc::new(InMemoryStore::new());
    let meta = store.create_session("rewound").await.unwrap();
    for text in ["kept task", "abandoned task"] {
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: text.into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: teumi_core::Message::assistant(format!("answer to {text}")),
                },
            )
            .await
            .unwrap();
    }
    // Rewind abandons events [2, 4): the second task and its answer.
    let rewound = |provider: Arc<MockProvider>| {
        let mut engine = resume_engine(provider, Arc::clone(&store));
        engine.config.resume_from_event = Some(2);
        engine.config.resume_skip_end = Some(4);
        engine
    };
    let contents = |provider: &MockProvider| -> Vec<String> {
        provider.requests()[0]
            .messages
            .iter()
            .map(|m| m.content.clone())
            .collect()
    };

    let first = Arc::new(MockProvider::new().then_text("first resumed answer"));
    rewound(first.clone())
        .run_task_resuming(meta.id, "after rewind")
        .await
        .unwrap();
    let seen = contents(&first);
    assert!(seen.iter().any(|c| c == "kept task"), "{seen:?}");
    assert!(!seen.iter().any(|c| c.contains("abandoned")), "{seen:?}");

    // The second resume must still see the first resumed run's work.
    let second = Arc::new(MockProvider::new().then_text("second resumed answer"));
    rewound(second.clone())
        .run_task_resuming(meta.id, "and again")
        .await
        .unwrap();
    let seen = contents(&second);
    assert!(seen.iter().any(|c| c == "kept task"), "{seen:?}");
    assert!(seen.iter().any(|c| c == "after rewind"), "{seen:?}");
    assert!(
        seen.iter().any(|c| c == "first resumed answer"),
        "work done after the rewind must survive: {seen:?}"
    );
    assert!(!seen.iter().any(|c| c.contains("abandoned")), "{seen:?}");
}

/// V1: a project's rule files reach the system prompt under a named heading,
/// and a `/<name>` task naming `.claude/commands/<name>.md` is expanded before
/// the model sees it.
#[tokio::test]
async fn project_rules_and_commands_reach_the_model() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".cursor/rules")).unwrap();
    std::fs::create_dir_all(dir.path().join(".claude/commands")).unwrap();
    std::fs::write(
        dir.path().join(".cursor/rules/style.mdc"),
        "---\nalwaysApply: true\n---\nPrefer small functions.\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".claude/commands/triage.md"),
        "Triage issue $ARGUMENTS and report the cause.",
    )
    .unwrap();
    let provider = Arc::new(MockProvider::new().then_response(TurnResponse {
        text: "ok".into(),
        tool_calls: vec![],
        usage: Usage::default(),
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }));
    let config = EngineConfig {
        working_dir: dir.path().to_path_buf(),
        ..EngineConfig::default()
    };
    let engine = engine(provider.clone(), config, registry(false));
    engine.run_task("/triage 42").await.unwrap();

    let requests = provider.requests();
    let system = &requests[0].system;
    assert!(
        system.contains("# Project rules (other agents' files)"),
        "{system}"
    );
    assert!(system.contains("## .cursor/rules/style.mdc"), "{system}");
    assert!(system.contains("Prefer small functions."), "{system}");
    assert!(!system.contains("alwaysApply"), "front matter leaked");
    assert_eq!(
        requests[0].messages[0].content,
        "Triage issue 42 and report the cause."
    );
}
