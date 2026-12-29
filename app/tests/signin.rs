//! The credentials actions on a fresh launch: with no session attached (the
//! default, until the first message), Enter on a sign-in row and a saved key
//! still reach the server. The driver starts a session, attaches to it (so a
//! sign-in's progress reaches this connection) and then sends the held
//! actions in order. With a session attached they go out at once. Startup
//! flags take the same path: the new session is attached before its config.
//! So does a shell command or a setting that is the first thing typed.

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use teumi_app::{
    chat::{SecretKey, UiAction},
    session::{self, Live, LiveOptions},
};
use teumi_protocol::{Frame, LiveState, Payload, PROTOCOL_VERSION};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{accept_async, WebSocketStream};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(10);

type Ws = WebSocketStream<TcpStream>;

async fn read_frame(ws: &mut Ws) -> Frame {
    loop {
        match ws.next().await.expect("server: socket closed").expect("server: read") {
            WsMessage::Text(json) => {
                return serde_json::from_str(&json).expect("server: frame json")
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            other => panic!("server: unexpected frame {other:?}"),
        }
    }
}

async fn send_frame(ws: &mut Ws, frame: &Frame) {
    let json = serde_json::to_string(frame).expect("server: encode");
    ws.send(WsMessage::Text(json.into())).await.expect("server: send");
}

/// A server that answers like teumi serve for the frames under test: a
/// new session is answered with a correlated note naming it (no
/// subscription), an attach with a snapshot. Every request other than the
/// connect's own (auth_providers_req, list_sessions) is reported.
fn start_server(session: Uuid) -> (String, mpsc::Receiver<Payload>) {
    let (url_tx, url_rx) = mpsc::channel();
    let (report_tx, report_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            url_tx.send(format!("ws://{addr}")).expect("send url");
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = accept_async(stream).await.expect("ws accept");
            let hello = read_frame(&mut ws).await;
            assert!(matches!(hello.payload, Payload::Hello { .. }), "expected hello");
            let welcome = Payload::Welcome {
                server_version: "0.1.5".into(),
                protocol: PROTOCOL_VERSION,
                commands: Vec::new(),
                approval_mode: None,
                command_rows: Vec::new(),
            };
            send_frame(&mut ws, &Frame::event(None, 0, welcome)).await;
            loop {
                let Some(Ok(message)) = ws.next().await else { return };
                let WsMessage::Text(json) = message else { continue };
                let frame: Frame = serde_json::from_str(&json).expect("server: frame json");
                match &frame.payload {
                    Payload::AuthProvidersReq {} | Payload::ListSessions {} => continue,
                    Payload::NewSession { .. } => {
                        let note = Payload::Note { text: format!("session created: {session}") };
                        let reply = Frame {
                            id: frame.id,
                            session: Some(session),
                            seq: 0,
                            role: None,
                            payload: note,
                        };
                        send_frame(&mut ws, &reply).await;
                    }
                    Payload::Attach { session_id, .. } => {
                        let snapshot = Payload::Snapshot {
                            session_id: *session_id,
                            last_seq: 0,
                            events: vec![],
                            live: LiveState::default(),
                        };
                        send_frame(&mut ws, &Frame::event(Some(*session_id), 0, snapshot)).await;
                    }
                    _ => {}
                }
                if report_tx.send(frame.payload).is_err() {
                    return;
                }
            }
        });
    });
    let url = url_rx.recv_timeout(TIMEOUT).expect("server url");
    (url, report_rx)
}

/// Drains the driver's snapshots (the channel is unbounded) and returns the
/// next request the server reported.
fn next_request(live: &mut Live, reports: &mpsc::Receiver<Payload>) -> Payload {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        while live.try_snapshot().is_some() {}
        if let Ok(payload) = reports.recv_timeout(Duration::from_millis(20)) {
            return payload;
        }
        assert!(Instant::now() < deadline, "the server got no request");
    }
}

/// Waits until the driver reports a connected link.
fn wait_connected(live: &mut Live) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(snapshot) = live.try_snapshot() {
            if snapshot.connection == teumi_mobile_core::ConnectionState::Connected {
                return;
            }
        }
        assert!(Instant::now() < deadline, "the driver never connected");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn secret() -> SecretKey {
    SecretKey { provider: "groq".into(), key: "gsk-test".into() }
}

#[test]
fn sign_in_and_a_saved_key_start_a_session_when_none_is_attached() {
    let session = Uuid::new_v4();
    let (url, reports) = start_server(session);
    let mut live = session::spawn(LiveOptions { url, token: None, ..Default::default() })
        .expect("spawn driver");
    wait_connected(&mut live);

    // Enter on the Claude row, then k and a saved key on another row: both
    // before any session exists.
    live.act(UiAction::AuthStart("anthropic".into()));
    live.act(UiAction::SetKey(secret()));

    assert!(
        matches!(next_request(&mut live, &reports), Payload::NewSession { .. }),
        "a session is started for the held actions"
    );
    match next_request(&mut live, &reports) {
        Payload::Attach { session_id, .. } => assert_eq!(session_id, session),
        other => panic!("expected attach to the new session, got {other:?}"),
    }
    match next_request(&mut live, &reports) {
        Payload::AuthStart { session_id, provider } => {
            assert_eq!(session_id, session);
            assert_eq!(provider, "anthropic");
        }
        other => panic!("expected auth_start, got {other:?}"),
    }
    match next_request(&mut live, &reports) {
        Payload::AuthSetKey { session_id, provider, key } => {
            assert_eq!(session_id, session);
            assert_eq!(provider, "groq");
            assert_eq!(key, "gsk-test");
        }
        other => panic!("expected auth_set_key, got {other:?}"),
    }

    // The session is attached now: a later removal goes out at once, with
    // no second session.
    live.act(UiAction::AuthRemove("groq".into()));
    match next_request(&mut live, &reports) {
        Payload::AuthRemove { session_id, provider } => {
            assert_eq!(session_id, session);
            assert_eq!(provider, "groq");
        }
        other => panic!("expected auth_remove, got {other:?}"),
    }
}

#[test]
fn a_first_shell_command_or_setting_starts_a_session() {
    let private = UiAction::Shell { command: "make".into(), private: true };
    for (first, sent) in [
        (UiAction::Shell { command: "ls".into(), private: false }, "shell"),
        (private, "shell"),
        (UiAction::SelectModel("glm-5.4".into()), "set_config"),
        (UiAction::SetGoal("ship it".into()), "set_config"),
    ] {
        let session = Uuid::new_v4();
        let (url, reports) = start_server(session);
        let mut live = session::spawn(LiveOptions { url, token: None, ..Default::default() })
            .expect("spawn driver");
        wait_connected(&mut live);

        // There is nothing to run: no session for it.
        live.act(UiAction::Shell { command: " ".into(), private: false });
        live.act(first.clone());
        let request = next_request(&mut live, &reports);
        assert!(matches!(request, Payload::NewSession { .. }), "{first:?}: {request:?}");
        let request = next_request(&mut live, &reports);
        assert!(matches!(request, Payload::Attach { .. }), "{first:?}: {request:?}");
        let request = next_request(&mut live, &reports);
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(&format!("\"{sent}\"")), "{first:?}: {json}");
        if let Payload::Shell { session_id, command, private } = request {
            assert_eq!(session_id, session);
            assert_eq!(first, UiAction::Shell { command, private });
        }
    }
}

#[test]
fn sign_in_goes_out_at_once_when_a_session_is_attached() {
    let session = Uuid::new_v4();
    let (url, reports) = start_server(session);
    let mut live = session::spawn(LiveOptions {
        url,
        token: None,
        session: Some(session),
        ..Default::default()
    })
    .expect("spawn driver");
    match next_request(&mut live, &reports) {
        Payload::Attach { session_id, .. } => assert_eq!(session_id, session),
        other => panic!("expected the launch attach, got {other:?}"),
    }
    // The snapshot has to land before the action, so the driver sees the
    // session; the attach answer is the server's next frame.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if live.try_snapshot().is_some_and(|s| s.session_id == Some(session)) {
            break;
        }
        assert!(Instant::now() < deadline, "the session never attached");
        std::thread::sleep(Duration::from_millis(10));
    }
    live.act(UiAction::AuthStart("openai".into()));
    match next_request(&mut live, &reports) {
        Payload::AuthStart { session_id, provider } => {
            assert_eq!(session_id, session);
            assert_eq!(provider, "openai");
        }
        other => panic!("expected auth_start with no new session, got {other:?}"),
    }
}

#[test]
fn startup_flags_attach_the_new_session_before_setting_config() {
    let session = Uuid::new_v4();
    let (url, reports) = start_server(session);
    let goal = teumi_protocol::ConfigPatch { goal: Some("ship it".into()), ..Default::default() };
    let mut live = session::spawn(LiveOptions {
        url,
        token: None,
        startup: vec![goal.clone()],
        ..Default::default()
    })
    .expect("spawn driver");

    assert!(
        matches!(next_request(&mut live, &reports), Payload::NewSession { .. }),
        "startup flags start a session"
    );
    // The server answers a new session without subscribing the connection,
    // and refuses config from an unattached one: attach comes first.
    match next_request(&mut live, &reports) {
        Payload::Attach { session_id, .. } => assert_eq!(session_id, session),
        other => panic!("expected attach before the startup config, got {other:?}"),
    }
    match next_request(&mut live, &reports) {
        Payload::SetConfig { patch } => assert_eq!(patch.goal, goal.goal),
        other => panic!("expected the startup config, got {other:?}"),
    }

    // A later /model goes to the same attached session, with no second attach.
    live.act(UiAction::SelectModel("glm-5.4".into()));
    match next_request(&mut live, &reports) {
        Payload::SetConfig { patch } => assert_eq!(patch.model.as_deref(), Some("glm-5.4")),
        other => panic!("expected the model change, got {other:?}"),
    }
}
