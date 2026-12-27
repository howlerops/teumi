//! What a running command prints, over the wire, with the real `bash` tool.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_protocol::{Payload, WireToolActivity};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_sees_what_a_command_prints_while_it_runs() {
    let command = "echo one; echo two hunter2-hunter2 >&2; sleep 2; echo three; sleep 1";
    let mut turn = common::bash_call("c1");
    turn.tool_calls[0].arguments = serde_json::json!({ "command": command });
    let mut quick = common::bash_call("c2");
    quick.tool_calls[0].arguments = serde_json::json!({ "command": "echo quick" });
    let server = spawn_server(vec![turn, quick, text_turn("both ran")], 0).await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let created = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let session = created.session.expect("the new session");
    let attach = Payload::Attach {
        session_id: session,
        last_seq: 0,
    };
    client.send(attach.clone()).await;
    client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    {
        // The harness registers a stand-in `bash`; this test wants the real one.
        let handle = server.server.state.hub.handle(&session).unwrap();
        handle.secrets().set("TOKEN", "hunter2-hunter2").unwrap();
        let mut engine = handle.engine_cell();
        engine.tools = Arc::new(teumi_tools::default_registry());
        engine.config.approvals.mode = teumi_core::ApprovalMode::ApproveAll;
    }
    let submit = Payload::Submit {
        session_id: Some(session),
        task: "run it".into(),
        attachments: vec![],
    };
    client.send(submit).await;

    let first = client
        .recv_until(|p| matches!(p, Payload::ToolOutput { .. }))
        .await;
    let Payload::ToolOutput { call_id, text } = first.payload else {
        unreachable!()
    };
    assert_eq!(call_id, "c1");
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["one", "two [secret TOKEN]"]);

    // Who comes while it runs has it from the snapshot.
    let mut late = WsClient::connect(server.addr).await;
    late.send(attach).await;
    let snapshot = late
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    let Payload::Snapshot { live, .. } = snapshot.payload else {
        unreachable!()
    };
    assert_eq!(live.turn_tools[0].output.len(), 2, "{:?}", live.turn_tools);

    // It grows, a quick command tells nothing, and the end comes last.
    let mut told = Vec::new();
    let mut done = Vec::new();
    loop {
        match client.recv().await.payload {
            Payload::ToolOutput { call_id, text } => {
                assert!(done.is_empty(), "nothing after its end: {text:?}");
                told.push((call_id, text));
            }
            Payload::Tool {
                activity: WireToolActivity::Done { call_id, .. },
            } => done.push(call_id),
            Payload::TurnDone { .. } => break,
            _ => {}
        }
    }
    assert_eq!(done.len(), 2);
    assert_eq!(told.len(), 1, "only what changed: {told:?}");
    assert!(told[0].0 == "c1" && told[0].1.ends_with("\nthree"));
    server.server.shutdown();
}
