//! What the client sees while the model writes a long call, and while its
//! provider lets the run wait.

use super::*;

/// A stream whose first turn is told by hand: each delta after a pause.
struct Slow {
    script: Vec<(u64, StreamDelta)>,
    turns: AtomicU64,
}

fn turn_of(text: &str, tool_calls: Vec<ToolCall>) -> TurnResponse {
    let stop_reason = match tool_calls.is_empty() {
        true => StopReason::EndTurn,
        false => StopReason::ToolUse,
    };
    TurnResponse {
        text: text.into(),
        tool_calls,
        usage: Usage::default(),
        stop_reason,
        provider_blocks: Vec::new(),
    }
}

impl ModelProvider for Slow {
    fn id(&self) -> &str {
        "mock"
    }

    fn turn<'life0, 'async_trait>(
        &'life0 self,
        _request: Arc<TurnRequest>,
    ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(turn_of("done", Vec::new())) })
    }

    fn turn_streaming<'life0, 'async_trait>(
        &'life0 self,
        _request: Arc<TurnRequest>,
        tx: mpsc::UnboundedSender<StreamDelta>,
    ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if self.turns.fetch_add(1, Ordering::Relaxed) > 0 {
                let _ = tx.send(StreamDelta::Text("done".into()));
                let _ = tx.send(StreamDelta::Done);
                return Ok(turn_of("done", Vec::new()));
            }
            for (pause, delta) in &self.script {
                let _ = tx.send(delta.clone());
                tokio::time::sleep(Duration::from_millis(*pause)).await;
            }
            let _ = tx.send(StreamDelta::Done);
            // The second one was cut off: it never comes.
            let call = ToolCall {
                id: "long".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo written"}),
            };
            Ok(turn_of("", vec![call]))
        })
    }
}

fn begun(id: &str, name: &str) -> StreamDelta {
    StreamDelta::ToolCallBegun {
        id: id.into(),
        name: name.into(),
    }
}

/// The steps told, each as its id, its title if it has one, and its status.
fn steps(seen: &[Value]) -> Vec<String> {
    let updates = seen.iter().map(|message| &message["params"]["update"]);
    let step = |update: &Value| {
        let id = update["toolCallId"].as_str()?;
        let title = update["title"].as_str().unwrap_or("-");
        Some(format!("{id} {title}: {}", update["status"].as_str()?))
    };
    updates.filter_map(step).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_call_and_a_long_pause_are_steps() {
    let dir = tempfile::tempdir().unwrap();
    let retrying = |wait_ms| StreamDelta::Retrying {
        retry: 1,
        wait_ms,
        reason: "anthropic rate limited (429)".into(),
    };
    let provider = Slow {
        script: vec![
            (0, retrying(500)),
            (0, retrying(60_000)),
            (0, begun("quick", "read")),
            (3_300, begun("long", "bash")),
            (3_300, begun("cut", "mcp__fleet__idea_save_sketch")),
        ],
        turns: AtomicU64::new(0),
    };
    let mut tools = teumi_core::ToolRegistry::new();
    tools.register(Arc::new(teumi_tools::BashTool));
    let mut server = spawn_server(provider, tools, dir.path());
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    let (answer, seen) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert_eq!(
        steps(&seen),
        [
            "call-1 Waiting: anthropic rate limited (429). Next try after 60 seconds: in_progress",
            "call-1 -: completed",
            "call-2 Write a command: pending",
            "call-3 fleet idea_save_sketch: pending",
            "call-2 echo written: in_progress",
            "call-2 -: completed",
            "call-3 -: failed",
        ]
    );
}
