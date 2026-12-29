//! `/loop` and `/schedule` over the wire.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_core::testing::MockProvider;
use teumi_core::{SessionEvent, SessionId};
use teumi_protocol::{NotifyKind, Payload};

/// The one notice of a loop's end, which the transcript shows as well.
async fn loop_end(client: &mut WsClient) -> (NotifyKind, String) {
    let end = client
        .recv_until(|p| matches!(p, Payload::Notify { .. }))
        .await;
    let Payload::Notify { kind, text } = end.payload else {
        unreachable!()
    };
    client
        .recv_until(|p| matches!(p, Payload::Note { text: note } if *note == text))
        .await;
    (kind, text)
}

async fn timer(client: &mut WsClient, session: SessionId, rounds: bool, text: &str) -> String {
    client
        .send(Payload::Timer {
            session_id: session,
            rounds,
            text: text.into(),
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Note { .. } | Payload::Error { .. }))
        .await;
    match frame.payload {
        Payload::Note { text } => text,
        Payload::Error { message, .. } => format!("error: {message}"),
        other => panic!("{other:?}"),
    }
}

/// How often the session was given `task`.
async fn asked(state: &teumi_server::ServerState, session: SessionId, task: &str) -> usize {
    let events = state.store.load(session).await.unwrap();
    let given = |e: &&SessionEvent| matches!(e, SessionEvent::Task { text, .. } if text == task);
    events.iter().filter(given).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loop_goes_on_until_its_command_succeeds() {
    let server = spawn_server(vec![], 0).await;
    let state = &server.server.state;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    let answer = timer(&mut client, session, true, "x2 go").await;
    assert!(answer.contains("send a message first"), "{answer}");

    let model = Arc::new(MockProvider::with_script(vec![text_turn("ok")]).then_repeat_last());
    let mut fresh = state.hub.handle(&session).unwrap().engine_cell().clone();
    fresh.providers.insert("mock".into(), model.clone());
    let mut tools = teumi_core::ToolRegistry::new();
    tools.register(Arc::new(teumi_tools::BashTool));
    assert!(state.hub.apply_reload(&fresh));
    // The test server's own shell tool runs nothing.
    let handle = state.hub.handle(&session).unwrap();
    handle.engine_cell().tools = Arc::new(tools);
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("rounds").display().to_string();
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: "begin".into(),
            attachments: vec![],
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;

    // The command succeeds the third time it runs: after two rounds.
    let command = format!("echo x >> {log}; test $(wc -l < {log}) -ge 3");
    let said = timer(
        &mut client,
        session,
        true,
        &format!("make it so until `{command}`"),
    )
    .await;
    assert!(said.starts_with("loop, 0 of 25 rounds, until `"), "{said}");
    let (kind, text) = loop_end(&mut client).await;
    assert_eq!(kind, NotifyKind::Done, "one notice, for the loop: {text}");
    assert!(text.starts_with("loop done after 2 rounds"), "{text}");
    assert!(state
        .hub
        .handle(&session)
        .unwrap()
        .live_state()
        .wake
        .is_none());
    assert_eq!(asked(state, session, "make it so").await, 2);
    // The agent saw what the command said.
    assert!(model
        .requests()
        .last()
        .unwrap()
        .messages
        .iter()
        .any(|m| m.content.contains("wc -l")));

    // Two rounds without a command, then it ends by itself.
    timer(&mut client, session, true, "x2 again").await;
    assert_eq!(loop_end(&mut client).await.1, "loop done: 2 rounds");
    assert_eq!(asked(state, session, "again").await, 2);

    let said = timer(
        &mut client,
        session,
        false,
        "every day 9:00 look at the build",
    )
    .await;
    assert!(said.starts_with("scheduled for "), "{said}");
    assert!(said.contains(", every 1 d: look at the build"), "{said}");
    assert!(timer(&mut client, session, false, "")
        .await
        .contains("every 1 d"));
    assert_eq!(
        timer(&mut client, session, false, "off").await,
        "the schedule is off"
    );
    assert_eq!(
        timer(&mut client, session, false, "off").await,
        "nothing is scheduled here"
    );
    let none = timer(&mut client, session, false, "reset").await;
    assert!(none.contains("no rate limit with a known end"), "{none}");
}

/// Nobody answers the agent's question between two rounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loop_ends_when_its_agent_is_stuck() {
    let server = spawn_server(vec![text_turn("ok")], 0).await;
    let state = &server.server.state;
    let mut client = WsClient::connect(server.addr).await;
    let submit = |session_id, task: &str| Payload::Submit {
        session_id,
        task: task.into(),
        attachments: vec![],
    };
    client.send(submit(None, "begin")).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Notify { .. }))
        .await
        .session
        .unwrap();

    let mut same = text_turn("Which one?");
    same.stop_reason = teumi_core::StopReason::ToolUse;
    same.tool_calls = vec![teumi_core::ToolCall {
        id: "c".into(),
        name: "missing".into(),
        arguments: serde_json::json!({}),
    }];
    let model = Arc::new(MockProvider::with_script(vec![same]).then_repeat_last());
    let handle = state.hub.handle(&session).unwrap();
    {
        let mut engine = handle.engine_cell();
        engine.providers.insert("mock".into(), model);
        engine.config.stuck_check = true;
    }
    client.send(submit(Some(session), "alone")).await;
    let end = client
        .recv_until(|p| matches!(p, Payload::Notify { .. }))
        .await;
    let Payload::Notify { text, .. } = end.payload else {
        unreachable!()
    };
    assert!(text.starts_with("stuck, needs you: "), "{text}");

    timer(&mut client, session, true, "x5 again").await;
    let (kind, text) = loop_end(&mut client).await;
    assert_eq!(kind, NotifyKind::Failed);
    assert_eq!(
        text,
        "loop ended: the agent went round in circles and needs you"
    );
    assert_eq!(asked(state, session, "again").await, 1);
}
