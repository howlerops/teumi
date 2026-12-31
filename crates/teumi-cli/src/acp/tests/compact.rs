//! `/compact` as a prompt.

use super::settings::engine_of;
use super::steer::{serve_steered, steer};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// What the agent said in `updates`.
fn told(updates: &[Value]) -> String {
    let chunks = updates
        .iter()
        .filter(|m| update_kind(m) == Some("agent_message_chunk"));
    chunks
        .filter_map(|m| m["params"]["update"]["content"]["text"].as_str())
        .collect()
}

/// A conversation that is long enough to sum up.
fn long() -> MockProvider {
    let mut script = MockProvider::new();
    for n in 0..12 {
        script = script.then_text(format!("answer {n} {}", "chatty words ".repeat(400)));
    }
    script
}

async fn talk(server: &mut Harness, session: &str) {
    for n in 0..12u64 {
        server
            .send(prompt(100 + n, session, &format!("question {n}")))
            .await;
        server.until_response(100 + n).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_request_has_the_summary_and_the_words_of_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let script = long().then_text("THE SUMMARY").then_text("on it");
    let (mut server, seen) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    talk(&mut server, &session).await;
    server
        .send(prompt(2, &session, "/compact the table names"))
        .await;
    let (answer, updates) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert!(told(&updates).starts_with("compacted:"), "{updates:?}");
    let summing = format!("{:?}", seen.provider.requests()[12]);
    assert!(summing.contains("the table names"));

    server.send(prompt(3, &session, "go on")).await;
    let (_, updates) = server.until_response(3).await;
    assert_eq!(told(&updates), "on it");
    let next = format!("{:?}", seen.provider.requests()[13].messages);
    assert!(next.contains("THE SUMMARY"), "{next}");
    assert!(next.contains("question 0"), "{next}");
    assert!(!next.contains("answer 0"), "{next}");
    assert!(!next.contains("/compact"), "{next}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_said_is_nothing_to_sum_up_and_other_words_go_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let script = MockProvider::new().then_text("a word like any other");
    let (mut server, seen) = serve_steered(script, dir.path(), None);
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, " /compact ")).await;
    let (answer, updates) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert!(
        told(&updates).starts_with("nothing to compact"),
        "{updates:?}"
    );
    assert!(seen.provider.requests().is_empty());

    server
        .send(prompt(3, &session, "/compactor is broken"))
        .await;
    let (_, updates) = server.until_response(3).await;
    assert_eq!(told(&updates), "a word like any other");
    assert_eq!(seen.said(&session).await, ["/compactor is broken"]);
}

/// Holds its request number `held` for good: only a cancel gets past it.
struct Holds {
    script: Arc<MockProvider>,
    asked: AtomicUsize,
    held: usize,
}

impl ModelProvider for Holds {
    fn id(&self) -> &str {
        "mock"
    }

    fn turn<'life0, 'async_trait>(
        &'life0 self,
        request: Arc<TurnRequest>,
    ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if self.asked.fetch_add(1, Ordering::Relaxed) == self.held {
                std::future::pending::<()>().await;
            }
            self.script.turn(request).await
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_prompt_gets_between_and_a_cancel_leaves_all_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let script = Arc::new(long().then_text("on it"));
    let provider = Arc::new(Holds {
        script: Arc::clone(&script),
        asked: AtomicUsize::new(0),
        held: 12,
    });
    let engine = |sinks| {
        let mut engine = engine_of(&script, sinks, ApprovalMode::ApproveAll);
        let provider = Arc::clone(&provider) as Arc<dyn ModelProvider>;
        engine.providers.insert("mock".into(), provider);
        engine
    };
    let mut server = spawn_engine(engine, dir.path(), true);
    let session = server.new_session(dir.path()).await;
    talk(&mut server, &session).await;
    server.send(prompt(2, &session, "/compact")).await;
    server.send(prompt(3, &session, "go on")).await;
    let (answer, _) = server.until_response(3).await;
    assert_eq!(answer["error"]["message"], "a prompt is already running");
    server.send(steer(5, &session, "in blue")).await;
    while provider.asked.load(Ordering::Relaxed) <= provider.held {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let cancel = json!({"sessionId": session});
    server
        .send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": cancel}))
        .await;
    let (word, _) = server.until_response(5).await;
    assert_eq!(word["result"], json!({"outcome": "dropped"}));
    let (answer, _) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "cancelled");

    server.send(prompt(4, &session, "go on")).await;
    let (_, updates) = server.until_response(4).await;
    assert_eq!(told(&updates), "on it");
    let next = format!("{:?}", script.requests()[12].messages);
    assert!(next.contains("answer 0"), "{next}");
}
