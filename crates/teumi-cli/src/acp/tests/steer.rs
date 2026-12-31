//! A word for a prompt that is running, and a question beside it.

use super::settings::{engine_of, WAITS};
use super::*;
use std::path::Path;

const STEER_METHOD: &str = "_com.howlerops.teumi/steer";
const SIDE_METHOD: &str = "_com.howlerops.teumi/sideQuestion";

pub(super) fn steer(id: u64, session: &str, text: &str) -> Value {
    let mut word = prompt(id, session, text);
    word["method"] = json!(STEER_METHOD);
    word
}

/// What the test sees of the server's run: its requests and its log.
pub(super) struct Seen {
    pub(super) provider: Arc<MockProvider>,
    store: Arc<InMemoryStore>,
}

impl Seen {
    /// The words of the user that are saved in `session`, in order.
    pub(super) async fn said(&self, session: &str) -> Vec<String> {
        use teumi_core::SessionStore as _;
        let events = self.store.load(session.parse().unwrap()).await.unwrap();
        let text = |event: &SessionEvent| match event {
            SessionEvent::Task { text, .. } => Some(text.clone()),
            _ => None,
        };
        events.iter().filter_map(text).collect()
    }

    /// Those that request `n` to the model has.
    fn told(&self, n: usize) -> Vec<String> {
        let request = &self.provider.requests()[n];
        let users = request.messages.iter().filter(|m| m.role == Role::User);
        users.map(|m| m.content.clone()).collect()
    }
}

pub(super) fn serve_steered(
    provider: MockProvider,
    dir: &Path,
    max_turns: Option<u32>,
) -> (Harness, Seen) {
    let seen = Seen {
        provider: Arc::new(provider),
        store: Arc::default(),
    };
    let engine = |sinks| {
        let mut engine = engine_of(&seen.provider, sinks, ApprovalMode::ApproveAll);
        engine.store = Arc::clone(&seen.store) as Arc<dyn teumi_core::SessionStore>;
        engine.config.max_turns = max_turns.unwrap_or(engine.config.max_turns);
        engine
    };
    (spawn_engine(engine, dir, true), seen)
}

fn waits() -> TurnResponse {
    calls(&[("c1", "bash", json!({"command": WAITS}))])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_reaches_the_next_request_of_the_running_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new().then_response(waits()).then_text("done");
    let (mut server, seen) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    server.step().await;
    server.send(steer(3, &session, "in blue")).await;
    server.send(steer(4, &session, "and small")).await;
    std::fs::write(dir.path().join("go"), "").unwrap();
    let mut answers = Vec::new();
    for id in [3, 4, 2] {
        answers.push(server.until_response(id).await.0["result"].clone());
    }
    let delivered = json!({"outcome": "delivered"});
    assert_eq!(answers[..2], [delivered.clone(), delivered]);
    assert_eq!(answers[2]["stopReason"], "end_turn");
    assert_eq!(seen.provider.requests().len(), 2);
    assert_eq!(seen.told(1)[1..], ["in blue", "and small"]);
    assert_eq!(seen.said(&session).await, ["go", "in blue", "and small"]);
}

/// The run stops at its limit without another look at what came: the closest
/// that a test gets to a word in its very last moment.
#[tokio::test(flavor = "multi_thread")]
async fn a_word_that_the_run_ended_without_goes_on_in_the_same_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new()
        .then_response(waits())
        .then_text("in blue now");
    let (mut server, seen) = serve_steered(script, dir.path(), Some(1));
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    server.step().await;
    server.send(steer(3, &session, "in blue")).await;
    server.send(steer(4, &session, "and small")).await;
    // Both are with the server before the command may end.
    let load = json!({"sessionId": session});
    server.ask(5, "session/load", load).await;
    std::fs::write(dir.path().join("go"), "").unwrap();
    for id in [3, 4] {
        let (answer, _) = server.until_response(id).await;
        assert_eq!(answer["result"], json!({"outcome": "delivered"}));
    }
    let (answer, updates) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let said = |m: &Value| m["params"]["update"]["content"]["text"] == "in blue now";
    assert!(updates.iter().any(said), "{updates:?}");
    assert_eq!(seen.said(&session).await, ["go", "in blue", "and small"]);
    let told = seen.told(1);
    assert_eq!(told[told.len() - 2..], ["in blue", "and small"]);
}

/// Whenever a word comes, its answer says the truth about it.
#[tokio::test(flavor = "multi_thread")]
async fn no_word_is_lost_at_any_moment() {
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new().then_text("ok").then_repeat_last();
    let (mut server, seen) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    let (mut delivered, mut idle) = (Vec::new(), 0);
    for n in 0..150u64 {
        server.send(prompt(1000 + n, &session, "go")).await;
        tokio::time::sleep(Duration::from_micros(n * 20)).await;
        let word = format!("word {n}");
        server.send(steer(5000 + n, &session, &word)).await;
        let mut open = 2;
        while open > 0 {
            let message = server.next().await;
            if message.get("method").is_some() {
                continue;
            }
            open -= 1;
            if message["id"] == json!(5000 + n) {
                match message["result"]["outcome"].as_str() {
                    Some("delivered") => delivered.push(word.clone()),
                    Some("idle") => idle += 1,
                    _ => panic!("{message}"),
                }
            } else {
                assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            }
        }
    }
    let mut said = seen.said(&session).await;
    said.retain(|text| text != "go");
    assert_eq!(said, delivered);
    assert_eq!(delivered.len() + idle, 150);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_goes_back_when_the_prompt_ends_without_it() {
    // Stopped by the client.
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new().then_response(waits()).then_text("done");
    let (mut server, seen) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    server.step().await;
    server.send(steer(3, &session, "in blue")).await;
    server
        .send(json!({
            "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}
        }))
        .await;
    let (answer, _) = server.until_response(3).await;
    assert_eq!(answer["result"], json!({"outcome": "dropped"}));
    let (answer, _) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "cancelled");
    assert_eq!(seen.said(&session).await, ["go"]);

    // The next prompt has nothing of it.
    server.send(prompt(4, &session, "again")).await;
    server.until_response(4).await;
    assert_eq!(seen.said(&session).await, ["go", "again"]);
}

/// The run went well, and the one for the word that came late fails at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_word_that_gets_nowhere_goes_back_and_the_prompt_ends_well() {
    let dir = tempfile::tempdir().unwrap();
    // The script is over after the first request.
    let script = MockProvider::new().then_response(waits());
    let (mut server, _) = serve_steered(script, dir.path(), Some(1));
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    server.step().await;
    server.send(steer(3, &session, "in blue")).await;
    let load = json!({"sessionId": session});
    server.ask(5, "session/load", load).await;
    std::fs::write(dir.path().join("go"), "").unwrap();
    let (answer, _) = server.until_response(3).await;
    assert_eq!(answer["result"], json!({"outcome": "dropped"}));
    let (answer, _) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_side_question_ends_with_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let held = HeldProvider {
        text: None,
        gate: Arc::default(),
    };
    let store: Arc<InMemoryStore> = Arc::default();
    let script = Arc::new(MockProvider::new().then_text("ok"));
    let engine = |sinks| {
        let mut engine = engine_of(&script, sinks, ApprovalMode::ApproveAll);
        engine.store = Arc::clone(&store) as Arc<dyn teumi_core::SessionStore>;
        engine
    };
    let mut server = spawn_engine(engine, dir.path(), true);
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    server.until_response(2).await;

    // The same session with a model that does not answer.
    let engine = |sinks| {
        let mut engine = engine_of(&script, sinks, ApprovalMode::ApproveAll);
        engine.store = Arc::clone(&store) as Arc<dyn teumi_core::SessionStore>;
        engine.providers.insert("mock".into(), Arc::new(held));
        engine
    };
    let mut server = spawn_engine(engine, dir.path(), true);
    let known = json!({"sessionId": session});
    server.ask(3, "session/load", known.clone()).await;
    let question = |id: u64| {
        let params = json!({"sessionId": session, "question": "why?"});
        json!({"jsonrpc": "2.0", "id": id, "method": SIDE_METHOD, "params": params})
    };
    server.send(question(4)).await;
    server.ask(5, "session/close", known.clone()).await;
    let (answer, _) = server.until_response(4).await;
    assert_eq!(answer["error"]["code"], -32000, "{answer}");

    server.ask(6, "session/load", known).await;
    server.send(question(7)).await;
    server.to_server.shutdown().await.unwrap();
    let rest = tokio::time::timeout(Duration::from_secs(5), server.from_server.next_line());
    assert!(rest.await.expect("the server ends").unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_needs_a_running_prompt_and_has_no_pictures() {
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new().then_text("ok");
    let (mut server, _) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    server.send(steer(2, &session, "in blue")).await;
    let (answer, _) = server.until_response(2).await;
    assert_eq!(answer["result"], json!({"outcome": "idle"}));

    let picture =
        json!([{"type": "image", "mimeType": "image/gif", "data": "R0lGODlhAQABAAAAACw="}]);
    for params in [
        json!({"sessionId": "other", "prompt": [{"type": "text", "text": "hi"}]}),
        json!({"sessionId": session, "prompt": []}),
        json!({"sessionId": session, "prompt": picture}),
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "/team fix it"}]}),
    ] {
        let (answer, _) = server.ask(3, STEER_METHOD, params).await;
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_side_question_leaves_the_running_prompt_alone() {
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new()
        .then_response(waits())
        .then_text("it waits for a file")
        .then_text("done");
    let (mut server, seen) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    let ask = |question: &str| {
        let earlier = json!([{"question": "who?", "answer": "me"}]);
        json!({"sessionId": session, "question": question, "earlier": earlier})
    };
    let (answer, _) = server.ask(2, SIDE_METHOD, ask("why?")).await;
    assert_eq!(
        answer["error"]["code"], -32000,
        "nothing to ask about: {answer}"
    );

    server.send(prompt(3, &session, "go")).await;
    server.step().await;
    let (answer, _) = server.ask(4, SIDE_METHOD, ask("why so long?")).await;
    assert_eq!(answer["result"], json!({"answer": "it waits for a file"}));
    let asked = seen.told(1).join("\n");
    assert!(
        asked.contains("who?") && asked.contains("why so long?"),
        "{asked}"
    );
    let (answer, _) = server.ask(5, SIDE_METHOD, ask(" ")).await;
    assert_eq!(answer["error"]["code"], -32602);

    std::fs::write(dir.path().join("go"), "").unwrap();
    let (answer, _) = server.until_response(3).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert!(!seen.told(2).join("\n").contains("why so long?"));
    assert_eq!(seen.said(&session).await, ["go"]);
}
