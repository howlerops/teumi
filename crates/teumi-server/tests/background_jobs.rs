//! Background commands over the wire, with the real `bash` tool: listed,
//! read and stopped by a client, and an idle session woken by the end of one.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_protocol::{Frame, Payload};
use teumi_types::{BackgroundJob, JobState};

fn background(command: &str) -> teumi_core::TurnResponse {
    let mut turn = common::bash_call("c1");
    turn.tool_calls[0].arguments = serde_json::json!({"command": command, "background": true});
    turn
}

fn jobs(frame: Frame) -> Vec<BackgroundJob> {
    match frame.payload {
        Payload::JobsChanged { jobs } => jobs,
        other => panic!("expected jobs_changed, got {other:?}"),
    }
}

async fn answer(client: &mut WsClient) -> String {
    let done = client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    match done.payload {
        Payload::TurnDone { summary } => summary.answer,
        other => panic!("expected turn_done, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_lists_reads_and_stops_and_the_end_of_one_wakes_the_session() {
    let server = spawn_server(
        vec![
            background("echo up; sleep 60"),
            text_turn("server started"),
            background("sleep 1; echo built"),
            text_turn("build started"),
            text_turn("the build is done"),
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
        // The harness registers a stand-in `bash`; this test wants the real one.
        let handle = server.server.state.hub.handle(&session).unwrap();
        let mut engine = handle.engine_cell();
        engine.tools = Arc::new(teumi_tools::default_registry());
        engine.config.approvals.mode = teumi_core::ApprovalMode::ApproveAll;
    }
    let submit = |task: &str| Payload::Submit {
        session_id: Some(session),
        task: task.into(),
        attachments: vec![],
    };

    client.send(submit("start the server")).await;
    let listed = jobs(
        client
            .recv_until(|p| matches!(p, Payload::JobsChanged { .. }))
            .await,
    );
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].command, "echo up; sleep 60");
    assert_eq!(listed[0].state, JobState::Running);
    assert_eq!(answer(&mut client).await, "server started");

    // Its output so far.
    let mut text = String::new();
    for _ in 0..50 {
        client
            .send(Payload::GetJobOutput {
                session_id: session,
                job: "bg1".into(),
            })
            .await;
        let reply = client
            .recv_until(|p| matches!(p, Payload::JobOutput { .. }))
            .await;
        if let Payload::JobOutput { text: t, .. } = reply.payload {
            text = t;
        }
        if !text.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(text.trim(), "up");

    // Stop it; a second stop and an unknown id are refused.
    let stop = |job: &str| Payload::StopJob {
        session_id: session,
        job: job.into(),
    };
    client.send(stop("bg1")).await;
    let listed = jobs(
        client
            .recv_until(|p| matches!(p, Payload::JobsChanged { .. }))
            .await,
    );
    assert_eq!(listed[0].state, JobState::Stopped);
    for id in ["bg1", "bg9"] {
        client.send(stop(id)).await;
        client
            .recv_until(|p| matches!(p, Payload::Error { .. }))
            .await;
    }

    // The user stopped that one, so it did not wake the agent. This one ends
    // by itself after the run did, and the session goes on without a prompt.
    client.send(submit("build it")).await;
    assert_eq!(answer(&mut client).await, "build started");
    assert_eq!(answer(&mut client).await, "the build is done");
    teumi_core::jobs::forget(session);
    server.server.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_opens_a_session_reads_of_a_command_that_a_dead_teumi_left() {
    use teumi_types::SessionEvent;
    let server = spawn_server(vec![], 0).await;
    let store = &server.server.state.store;
    let session = store.create_session("t").await.unwrap().id;
    let mut left = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let event = SessionEvent::CommandStarted {
        pid: left.id(),
        started: teumi_core::leftover::started(left.id()).unwrap(),
        command: "npm run dev".into(),
    };
    store.append(session, &event).await.unwrap();

    let mut client = WsClient::connect(server.addr).await;
    let attach = Payload::Attach {
        session_id: session,
        last_seq: 0,
    };
    client.send(attach).await;
    let snapshot = client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    let Payload::Snapshot { events, .. } = snapshot.payload else {
        unreachable!()
    };
    assert!(events.is_empty(), "the line itself is not for clients");
    let note = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let Payload::Note { text } = note.payload else {
        unreachable!()
    };
    assert!(text.contains("`npm run dev`"), "{text}");
    assert!(
        text.contains(&format!("`!kill -- -{}`", left.id())),
        "{text}"
    );
    left.kill().unwrap();
    left.wait().unwrap();
    server.server.shutdown();
}
