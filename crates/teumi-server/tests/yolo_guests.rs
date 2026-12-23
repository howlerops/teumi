//! Yolo by default is for the person at the machine. A client that connects
//! from elsewhere (here: one that had to present a device token) gets `ask`
//! in the sessions it starts or acts in, unless somebody chose yolo.
//!
//! The local client uses the Unix socket, the remote one the WebSocket
//! listener with `--require-token`, against one real server.

mod common;

use common::{bash_call, text_turn, TestServer, WsClient};
use std::time::Duration;
use teumi_core::{ApprovalMode, ApprovalPolicy, SessionId, TurnResponse};
use teumi_protocol::{ApprovalModeWire, ConfigPatch, Decision, Frame, Payload, PROTOCOL_VERSION};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// NDJSON client of the Unix socket: the user at this machine.
struct Local {
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
    starts_in: Option<ApprovalModeWire>,
}

impl Local {
    async fn connect(server: &TestServer) -> Self {
        let path = server.socket_dir.path().join("serve.sock");
        let (read, write) = tokio::net::UnixStream::connect(path)
            .await
            .unwrap()
            .into_split();
        let mut client = Self {
            read: BufReader::new(read),
            write,
            starts_in: None,
        };
        client.send(hello(None)).await;
        match client.recv().await.payload {
            Payload::Welcome { approval_mode, .. } => client.starts_in = approval_mode,
            other => panic!("expected welcome, got {other:?}"),
        }
        client
    }

    async fn send(&mut self, payload: Payload) {
        let mut line = serde_json::to_string(&Frame::request(1, payload)).unwrap();
        line.push('\n');
        self.write.write_all(line.as_bytes()).await.unwrap();
    }

    async fn recv(&mut self) -> Frame {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(15), self.read.read_line(&mut line))
            .await
            .expect("frame within 15s")
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn recv_until(&mut self, pred: impl Fn(&Payload) -> bool) -> Frame {
        for _ in 0..200 {
            let frame = self.recv().await;
            if pred(&frame.payload) {
                return frame;
            }
        }
        panic!("predicate never matched");
    }
}

fn hello(token: Option<String>) -> Payload {
    Payload::Hello {
        client: "test".into(),
        protocol: PROTOCOL_VERSION,
        token,
    }
}

fn submit(session_id: Option<SessionId>) -> Payload {
    Payload::Submit {
        session_id,
        task: "go".into(),
        attachments: vec![],
    }
}

fn asks_or_ends(p: &Payload) -> bool {
    matches!(
        p,
        Payload::ApprovalRequested { .. } | Payload::TurnDone { .. }
    )
}

fn asked(frame: &Frame) -> bool {
    matches!(frame.payload, Payload::ApprovalRequested { .. })
}

fn mode_of(frame: &Frame) -> Option<ApprovalModeWire> {
    match &frame.payload {
        Payload::Snapshot { live, .. } => live.approval_mode,
        Payload::ConfigChanged { patch } => patch.approval_mode,
        other => panic!("no mode in {other:?}"),
    }
}

/// A server whose template is yolo: only the default, or `chosen`.
async fn yolo_server(runs: usize, chosen: bool) -> TestServer {
    let script = (0..runs)
        .flat_map(|n| [bash_call(&format!("c{n}")), text_turn("done")])
        .collect();
    yolo_server_saying(script, chosen).await
}

async fn yolo_server_saying(script: Vec<TurnResponse>, chosen: bool) -> TestServer {
    let policy = ApprovalPolicy {
        mode: ApprovalMode::ApproveAll,
        mode_defaulted: !chosen,
        ..Default::default()
    };
    common::spawn_server_policy(script, 0, policy, |options| options.require_token = true).await
}

/// The remote client, and the mode its welcome names.
async fn remote(server: &TestServer) -> (WsClient, Option<ApprovalModeWire>) {
    let token = teumi_server::grant(&server.clients_dir_path(), "phone")
        .unwrap()
        .token;
    let mut client = WsClient::open_ws(server.addr, None).await.unwrap();
    client.send(hello(Some(token))).await;
    match client.recv().await.payload {
        Payload::Welcome { approval_mode, .. } => (client, approval_mode),
        other => panic!("expected welcome, got {other:?}"),
    }
}

const SNAPSHOT: fn(&Payload) -> bool = |p| matches!(p, Payload::Snapshot { .. });

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_user_gets_yolo_and_a_remote_client_gets_ask() {
    let server = yolo_server(2, false).await;
    let mut local = Local::connect(&server).await;
    assert_eq!(local.starts_in, Some(ApprovalModeWire::ApproveAll));
    local.send(submit(None)).await;
    let snapshot = local.recv_until(SNAPSHOT).await;
    assert_eq!(mode_of(&snapshot), Some(ApprovalModeWire::ApproveAll));
    assert!(!asked(&local.recv_until(asks_or_ends).await));

    let (mut phone, starts_in) = remote(&server).await;
    assert_eq!(starts_in, Some(ApprovalModeWire::Ask));
    phone.send(submit(None)).await;
    let snapshot = phone.recv_until(SNAPSHOT).await;
    assert_eq!(mode_of(&snapshot), Some(ApprovalModeWire::Ask));
    let ask = phone.recv_until(asks_or_ends).await;
    // Answered, so no run is left parked when the test ends.
    let Payload::ApprovalRequested { request_id, .. } = ask.payload else {
        panic!("the remote client's run did not ask");
    };
    phone
        .send(Payload::Approve {
            request_id,
            decision: Decision::Deny,
        })
        .await;
    phone
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    server.server.shutdown();
}

/// Reading a yolo session from elsewhere changes nothing. Acting in it makes
/// it ask, for everyone attached, until somebody chooses a mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_message_stops_defaulted_yolo_until_someone_chooses() {
    let server = yolo_server(4, false).await;
    let mut local = Local::connect(&server).await;
    local.send(submit(None)).await;
    let snapshot = local.recv_until(SNAPSHOT).await;
    let id = match snapshot.payload {
        Payload::Snapshot { session_id, .. } => session_id,
        _ => unreachable!(),
    };
    assert!(!asked(&local.recv_until(asks_or_ends).await));

    let (mut phone, _) = remote(&server).await;
    phone
        .send(Payload::Attach {
            session_id: id,
            last_seq: 0,
        })
        .await;
    let snapshot = phone.recv_until(SNAPSHOT).await;
    assert_eq!(mode_of(&snapshot), Some(ApprovalModeWire::ApproveAll));
    local.send(submit(Some(id))).await;
    assert!(
        !asked(&local.recv_until(asks_or_ends).await),
        "only reading"
    );

    phone.send(submit(Some(id))).await;
    let changed = local
        .recv_until(|p| matches!(p, Payload::ConfigChanged { .. }))
        .await;
    assert_eq!(mode_of(&changed), Some(ApprovalModeWire::Ask));
    local
        .recv_until(|p| matches!(p, Payload::Note { text } if text == teumi_view::GUEST_ASK_NOTE))
        .await;
    let ask = local.recv_until(asks_or_ends).await;
    let Payload::ApprovalRequested { request_id, .. } = ask.payload else {
        panic!("the remote message ran without asking");
    };
    local
        .send(Payload::Approve {
            request_id,
            decision: Decision::AllowOnce,
        })
        .await;
    local
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;

    // The person at the machine chooses yolo: it now covers remote messages.
    local
        .send(Payload::SetConfig {
            patch: ConfigPatch {
                approval_mode: Some(ApprovalModeWire::ApproveAll),
                ..ConfigPatch::default()
            },
        })
        .await;
    local
        .recv_until(|p| matches!(p, Payload::ConfigChanged { .. }))
        .await;
    phone.send(submit(Some(id))).await;
    assert!(!asked(&local.recv_until(asks_or_ends).await));
    server.server.shutdown();
}

/// `teumi serve --yolo`, or yolo in the config, is a choice: it applies to
/// remote clients, as it did before yolo was the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chosen_yolo_covers_remote_clients() {
    let server = yolo_server(1, true).await;
    let (mut phone, starts_in) = remote(&server).await;
    assert_eq!(starts_in, Some(ApprovalModeWire::ApproveAll));
    phone.send(submit(None)).await;
    assert!(!asked(&phone.recv_until(asks_or_ends).await));
    server.server.shutdown();
}

/// A handoff keeps a session's `ask`, one made from elsewhere asks, and a
/// subtask sent from elsewhere stops defaulted yolo like any other message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoffs_and_subtasks_follow_the_same_rule() {
    let server = yolo_server_saying((0..5).map(|_| text_turn("ok")).collect(), false).await;
    let state = &server.server.state;
    let mode = |id| state.hub.handle(&id).unwrap().live_state().approval_mode;
    let mut local = Local::connect(&server).await;
    let (mut phone, _) = remote(&server).await;
    local.send(submit(None)).await;
    let id = local.recv_until(SNAPSHOT).await.session.unwrap();
    local
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;

    let handoff = || Payload::Handoff {
        session_id: id,
        focus: None,
    };
    let fresh = |frame: Frame| match frame.payload {
        Payload::HandoffReady { session_id, .. } => session_id,
        other => panic!("no handoff: {other:?}"),
    };
    let ready = |p: &Payload| matches!(p, Payload::HandoffReady { .. } | Payload::Error { .. });
    let (yolo, ask) = (ApprovalModeWire::ApproveAll, ApprovalModeWire::Ask);
    local.send(handoff()).await;
    assert_eq!(mode(fresh(local.recv_until(ready).await)), Some(yolo));
    phone.send(handoff()).await;
    assert_eq!(mode(fresh(phone.recv_until(ready).await)), Some(ask));
    assert_eq!(mode(id), Some(yolo), "the old session is only read");

    phone
        .send(Payload::Subtask {
            session_id: id,
            task: "look".into(),
        })
        .await;
    phone
        .recv_until(|p| matches!(p, Payload::Note { .. } | Payload::Error { .. }))
        .await;
    assert_eq!(mode(id), Some(ask), "a remote subtask");
    local.send(handoff()).await;
    assert_eq!(mode(fresh(local.recv_until(ready).await)), Some(ask));
    server.server.shutdown();
}
