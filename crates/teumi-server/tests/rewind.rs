//! `/rewind` over the wire.

mod common;

use common::{spawn_server, text_turn, WsClient};
use teumi_core::SessionEvent;
use teumi_protocol::{Payload, RewindPointWire};
use uuid::Uuid;

async fn submit(client: &mut WsClient, session: Uuid, task: &str) {
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: task.into(),
            attachments: vec![],
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
}

async fn points(client: &mut WsClient, session: Uuid) -> Vec<RewindPointWire> {
    client
        .send(Payload::RewindPointsReq {
            session_id: session,
        })
        .await;
    match client
        .recv_until(|p| matches!(p, Payload::RewindPoints { .. }))
        .await
        .payload
    {
        Payload::RewindPoints { points, .. } => points,
        _ => unreachable!(),
    }
}

fn tasks(events: &[SessionEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Task { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewind_answers_and_shows_every_client_the_session_again() {
    let server = spawn_server(vec![text_turn("one"), text_turn("two")], 0).await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    let attach = Payload::Attach {
        session_id: session,
        last_seq: 0,
    };
    client.send(attach.clone()).await;
    submit(&mut client, session, "first").await;
    submit(&mut client, session, "second\nwith a line").await;
    let mut other = WsClient::connect(server.addr).await;
    other.send(attach.clone()).await;
    let first = other
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;

    let rows = points(&mut client, session).await;
    assert_eq!(rows[0].text, "second with a line");
    assert_eq!((rows[0].turn, rows[1].turn), (2, 1));

    client
        .send(Payload::Rewind {
            session_id: session,
            at: rows[0].at,
            conversation: true,
            files: true,
        })
        .await;
    let done = client
        .recv_until(|p| matches!(p, Payload::Rewound { .. } | Payload::Error { .. }))
        .await;
    let Payload::Rewound { text, prompt, .. } = done.payload else {
        panic!("{done:?}");
    };
    assert_eq!(text, "conversation rewound");
    assert_eq!(prompt.as_deref(), Some("second\nwith a line"));

    // The other client asked nothing and sees the same.
    let frame = other
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    assert!(frame.seq > first.seq);
    let Payload::Snapshot {
        events, last_seq, ..
    } = frame.payload
    else {
        unreachable!()
    };
    assert_eq!(last_seq, frame.seq);
    assert_eq!(tasks(&events), ["first"]);
    // So does a client that attaches later.
    let mut late = WsClient::connect(server.addr).await;
    late.send(attach).await;
    let Payload::Snapshot { events, .. } = late
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await
        .payload
    else {
        unreachable!()
    };
    assert_eq!(tasks(&events), ["first"]);
    // What was left is in the list.
    let rows = points(&mut client, session).await;
    assert_eq!(rows.last().unwrap().branch, Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewind_is_refused_while_a_run_is_active() {
    let server = spawn_server(vec![text_turn("late")], 1500).await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: "slow".into(),
            attachments: vec![],
        })
        .await;
    client
        .send(Payload::Rewind {
            session_id: session,
            at: 0,
            conversation: true,
            files: false,
        })
        .await;
    let refused = client
        .recv_until(|p| matches!(p, Payload::Rewound { .. } | Payload::Error { .. }))
        .await;
    let Payload::Error { message, .. } = refused.payload else {
        panic!("{refused:?}");
    };
    assert!(message.contains("a run is active"), "{message}");
}
