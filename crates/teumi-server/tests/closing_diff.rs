//! What a turn changed, told at its end, over the wire with the real tools.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_protocol::Payload;
use teumi_types::{ChangedFile, SessionEvent};

fn shell(id: &str, command: &str) -> teumi_core::TurnResponse {
    let mut turn = common::bash_call(id);
    turn.tool_calls[0].arguments = serde_json::json!({ "command": command });
    turn
}

/// The `Changes` of a turn, which come before it is done.
async fn changes(client: &mut WsClient) -> Vec<Vec<ChangedFile>> {
    let mut out = Vec::new();
    loop {
        match client.recv().await.payload {
            Payload::Event {
                event: SessionEvent::Changes { files },
                ..
            } => out.push(files),
            Payload::TurnDone { .. } => return out,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_ends_with_what_it_changed_taken_together() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let mut write = common::bash_call("c2");
    write.tool_calls[0].name = "write".into();
    write.tool_calls[0].arguments = serde_json::json!({"path": "new.txt", "content": "hello\n"});
    let server = spawn_server(
        vec![
            shell("c1", "sed -i.bak 's/two/2/' a.txt && rm a.txt.bak"),
            write,
            shell("c3", "sed -i.bak 's/2/TWO/' a.txt && rm a.txt.bak"),
            text_turn("changed"),
            shell("c4", "cat a.txt"),
            text_turn("looked"),
            shell("c5", "rm new.txt"),
            text_turn("removed"),
        ],
        0,
    )
    .await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let created = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let session = created.session.expect("the new session");
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    {
        let handle = server.server.state.hub.handle(&session).unwrap();
        let mut engine = handle.engine_cell();
        engine.tools = Arc::new(teumi_tools::default_registry());
        engine.config.approvals.mode = teumi_core::ApprovalMode::ApproveAll;
        engine.config.working_dir = dir.path().to_path_buf();
    }
    let submit = |task: &str| Payload::Submit {
        session_id: Some(session),
        task: task.into(),
        attachments: vec![],
    };

    client.send(submit("change it")).await;
    let told = changes(&mut client).await;
    assert_eq!(told.len(), 1, "{told:?}");
    let mut files = told[0].clone();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let names: Vec<_> = files
        .iter()
        .map(|f| (f.path.as_str(), f.added, f.removed))
        .collect();
    assert_eq!(names, [("a.txt", 1, 1), ("new.txt", 1, 0)]);
    assert_eq!(
        files[0].diff, "@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n",
        "the step in between is not shown"
    );

    // A turn that only looks says nothing, and the next one speaks for itself.
    client.send(submit("look")).await;
    assert!(changes(&mut client).await.is_empty());
    client.send(submit("take it away")).await;
    let told = changes(&mut client).await;
    assert_eq!(told[0].len(), 1, "{told:?}");
    assert_eq!(
        (told[0][0].path.as_str(), told[0][0].removed),
        ("new.txt", 1)
    );
    server.server.shutdown();
}
