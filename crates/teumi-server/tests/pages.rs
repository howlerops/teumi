//! The reader pages (`page_req`) and `/context drop` over the wire.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_core::testing::MockProvider;
use teumi_core::{Message, SessionEvent, SessionId, ToolCall, ToolOutcome};
use teumi_protocol::{PageKind, Payload};

async fn page(client: &mut WsClient, session: Option<SessionId>, page: PageKind) -> String {
    let session_id = session;
    client.send(Payload::PageReq { session_id, page }).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Page { .. } | Payload::Error { .. }))
        .await;
    match frame.payload {
        Payload::Page { text, .. } => text,
        other => panic!("{page:?}: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pages_show_the_session_and_old_output_can_go() {
    let server = spawn_server(vec![], 0).await;
    let mut client = WsClient::connect(server.addr).await;
    for kind in [
        PageKind::Context,
        PageKind::Usage,
        PageKind::Memory,
        PageKind::Todo,
        PageKind::Debug,
    ] {
        let text = page(&mut client, None, kind).await;
        assert!(!text.is_empty(), "{kind:?} works before the first message");
    }

    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    let state = &server.server.state;
    let model = Arc::new(MockProvider::with_script(vec![text_turn("done")]));
    let mut fresh = state.hub.handle(&session).unwrap().engine_cell().clone();
    fresh.providers.insert("mock".into(), model.clone());
    assert!(state.hub.apply_reload(&fresh));
    let task = SessionEvent::Task {
        text: "go".into(),
        attachments: Vec::new(),
    };
    state.store.append(session, &task).await.unwrap();
    for n in 0..8 {
        let mut message = Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: format!("c{n}"),
            name: "read".into(),
            arguments: serde_json::json!({}),
        }];
        let parent_id = None;
        let asked = SessionEvent::Message { parent_id, message };
        state.store.append(session, &asked).await.unwrap();
        let answered = SessionEvent::ToolResult {
            call_id: format!("c{n}"),
            outcome: ToolOutcome::ok(format!("file {n}\n").repeat(400)),
        };
        state.store.append(session, &answered).await.unwrap();
    }

    let text = page(&mut client, Some(session), PageKind::Context).await;
    assert!(text.contains("output of read"), "{text}");
    assert!(
        text.contains("takes the output of 3 old tool calls out"),
        "{text}"
    );
    client
        .send(Payload::DropOutput {
            session_id: session,
        })
        .await;
    let note = client
        .recv_until(|p| matches!(p, Payload::Note { .. } | Payload::Error { .. }))
        .await;
    assert!(
        matches!(&note.payload, Payload::Note { text } if text.starts_with("about 2k tokens")),
        "{note:?}"
    );
    let text = page(&mut client, Some(session), PageKind::Context).await;
    assert!(text.contains("nothing to take out"), "{text}");

    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: "go on".into(),
            attachments: vec![],
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    let requests = model.requests();
    let read: Vec<&str> = requests[0]
        .messages
        .iter()
        .filter(|m| m.tool_call_id.is_some())
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(read.len(), 8, "every call keeps an answer");
    assert!(read[..3]
        .iter()
        .all(|text| text.starts_with("[output dropped")));
    assert!(read[3..].iter().all(|text| text.starts_with("file ")));
}
