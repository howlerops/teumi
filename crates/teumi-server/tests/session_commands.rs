//! `/rename`, `/pin`, `/export`, `/compact <focus>` and `/retry` over the wire.

mod common;

use common::{spawn_server, text_turn, WsClient};
use teumi_protocol::{Payload, SessionMetaWire};

async fn list(client: &mut WsClient) -> Vec<SessionMetaWire> {
    client.send(Payload::ListSessions {}).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Sessions { .. }))
        .await;
    match frame.payload {
        Payload::Sessions { sessions } => sessions,
        other => panic!("expected sessions, got {other:?}"),
    }
}

async fn note(client: &mut WsClient) -> (Option<uuid::Uuid>, String) {
    let frame = client
        .recv_until(|p| matches!(p, Payload::Note { .. } | Payload::Error { .. }))
        .await;
    match frame.payload {
        Payload::Note { text } => (frame.session, text),
        Payload::Error { message, .. } => (None, message),
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_is_named_renamed_pinned_and_exported() {
    let server = spawn_server(vec![text_turn("It was the cache.")], 0).await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = note(&mut client).await.0.expect("the new session");
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: "why is the build slow?\nsee the log".into(),
            attachments: vec![],
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    // An empty session takes its first task as its title.
    let row = list(&mut client).await.remove(0);
    assert_eq!(row.title, "why is the build slow?");
    assert!(!row.pinned);

    let update = |title: Option<&str>, pinned| Payload::UpdateSession {
        session_id: session,
        title: title.map(str::to_string),
        pinned,
    };
    client.send(update(Some("  Slow \n build "), None)).await;
    assert_eq!(note(&mut client).await.1, "session renamed: Slow build");
    client.send(update(None, Some(true))).await;
    assert_eq!(note(&mut client).await.1, "session pinned: Slow build");
    client.send(update(Some("  "), None)).await;
    assert_eq!(note(&mut client).await.1, "a session needs a name");
    let row = list(&mut client).await.remove(0);
    assert_eq!((row.title.as_str(), row.pinned), ("Slow build", true));

    client
        .send(Payload::ExportSession {
            session_id: session,
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::SessionExport { .. }))
        .await;
    let Payload::SessionExport { name, markdown } = frame.payload else {
        unreachable!()
    };
    let short = &session.to_string()[..8];
    assert_eq!(name, format!("teumi-slow-build-{short}.md"));
    assert_eq!(
        markdown,
        format!(
            "# Slow build\n\n_Teumi session {session}_\n\n## You\n\nwhy is the build slow?\n\
             see the log\n\n## Teumi\n\nIt was the cache.\n"
        )
    );
}
