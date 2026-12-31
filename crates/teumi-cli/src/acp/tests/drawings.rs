//! The charts, tables and forms of an answer.

use super::steer::serve_steered;
use super::*;

const ANSWER: &str = "Sizes:\n```teumi-ui\n{\"type\":\"chart\",\"kind\":\"bar\",\
                      \"points\":[{\"label\":\"core\",\"value\":48210}]}\n```\nDone.";
const TOLD: &str = "Sizes:\n| | |\n|---|---:|\n| core | 48,210 |\nDone.";

fn told(updates: &[Value]) -> String {
    let chunks = updates
        .iter()
        .filter(|m| update_kind(m) == Some("agent_message_chunk"));
    chunks
        .filter_map(|m| m["params"]["update"]["content"]["text"].as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_gets_a_chart_as_markdown_unless_it_draws_it() {
    for (draws, first) in [(false, TOLD), (true, ANSWER)] {
        let dir = tempfile::tempdir().unwrap();
        let script = MockProvider::new().then_text(ANSWER);
        let (mut server, seen) = serve_steered(script, dir.path(), None);
        if draws {
            let can = json!({"_meta": {UI_BLOCKS: true}});
            server
                .send(json!({
                    "jsonrpc": "2.0", "id": 90, "method": "initialize",
                    "params": {"protocolVersion": 1, "clientCapabilities": can}
                }))
                .await;
            server.until_response(90).await;
        }
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "how large?")).await;
        let (_, updates) = server.until_response(2).await;
        assert_eq!(told(&updates), first);
        // The model keeps its own words, and so does the log.
        server
            .send(json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/load",
                "params": {"sessionId": session, "cwd": dir.path(), "mcpServers": []}
            }))
            .await;
        let (_, updates) = server.until_response(3).await;
        let again = told(&updates);
        assert!(again.contains("48,210") != draws, "{again}");
        assert!(again.contains("teumi-ui") == draws, "{again}");
        drop(seen);
    }
}
