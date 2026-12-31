//! The approval mode before the first message, driver only (no view): what
//! the status line says comes from the server's welcome, and a mode chosen by
//! a flag or by shift+tab is in force before the first message runs. The
//! server is scripted: it records what it is asked and acknowledges sessions.

use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use teumi_app::{
    chat::UiAction,
    session::{self, Live, LiveOptions, Resume},
};
use teumi_mobile_core::ViewModelSnapshot;
use teumi_protocol::{ApprovalModeWire, ConfigPatch, Frame, LiveState, Payload, PROTOCOL_VERSION};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(0x5e55);

/// Serves one connection whose sessions start in yolo. Reports every request
/// that is not plumbing.
fn start_server() -> (String, mpsc::Receiver<Payload>) {
    let (url_tx, url_rx) = mpsc::channel();
    let (seen_tx, seen_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            url_tx.send(format!("ws://{}", listener.local_addr().expect("addr"))).expect("url");
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = accept_async(stream).await.expect("upgrade");
            while let Some(Ok(message)) = ws.next().await {
                let Message::Text(text) = message else { continue };
                let frame: Frame = serde_json::from_str(&text).expect("client frame");
                let answer = match &frame.payload {
                    Payload::Hello { .. } => Some(Frame::event(
                        None,
                        0,
                        Payload::Welcome {
                            server_version: "test".into(),
                            protocol: PROTOCOL_VERSION,
                            commands: Vec::new(),
                            approval_mode: Some(ApprovalModeWire::ApproveAll),
                            command_rows: Vec::new(),
                        },
                    )),
                    Payload::NewSession { .. } => Some(Frame::event(
                        Some(SESSION),
                        0,
                        Payload::Note { text: "session created".into() },
                    )),
                    Payload::Attach { .. } => Some(Frame::event(
                        Some(SESSION),
                        0,
                        Payload::Snapshot {
                            session_id: SESSION,
                            last_seq: 0,
                            events: vec![],
                            live: LiveState {
                                approval_mode: Some(ApprovalModeWire::ApproveAll),
                                ..LiveState::default()
                            },
                        },
                    )),
                    _ => None,
                };
                if let Some(answer) = answer {
                    let json = serde_json::to_string(&answer).expect("json");
                    ws.send(Message::Text(json.into())).await.expect("send");
                }
                if !matches!(
                    frame.payload,
                    Payload::Hello { .. } | Payload::ListSessions {} | Payload::AuthProvidersReq {}
                ) {
                    let _ = seen_tx.send(frame.payload);
                }
            }
        });
    });
    (url_rx.recv().expect("server url"), seen_rx)
}

fn connect(
    startup: Vec<ConfigPatch>,
    yolo_note: Option<PathBuf>,
) -> (Live, mpsc::Receiver<Payload>) {
    let (url, seen) = start_server();
    let options =
        LiveOptions { url, resume: Resume::New, startup, yolo_note, ..LiveOptions::default() };
    (session::spawn(options).expect("driver"), seen)
}

fn wait_snapshot(live: &mut Live, done: impl Fn(&ViewModelSnapshot) -> bool) -> ViewModelSnapshot {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(snapshot) = live.try_snapshot() {
            if done(&snapshot) {
                return snapshot;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for a snapshot");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The next requests as short words, in order.
fn requests(seen: &mpsc::Receiver<Payload>, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| match seen.recv_timeout(Duration::from_secs(10)).expect("a request") {
            Payload::NewSession { .. } => "new session".into(),
            Payload::Attach { session_id, .. } if session_id == SESSION => "attach".into(),
            Payload::SetConfig { patch } => match patch.phase {
                Some(phase) => format!("phase {phase:?}"),
                None => format!("mode {}", patch.approval_mode.expect("a mode").label()),
            },
            Payload::Btw { question, .. } => format!("on the side {question}"),
            Payload::Submit { session_id, task, .. } => {
                format!("submit {task} to {}", if session_id == Some(SESSION) { "it" } else { "?" })
            }
            other => panic!("unexpected request {other:?}"),
        })
        .collect()
}

#[test]
fn the_status_line_names_the_mode_before_the_first_message() {
    let (mut live, _seen) = connect(vec![], None);
    let snapshot = wait_snapshot(&mut live, |s| s.approval_mode.is_some());
    assert_eq!(snapshot.session_id, None);
    assert_eq!(snapshot.approval_mode_label, "yolo");
}

#[test]
fn a_message_typed_at_once_still_runs_under_the_flags_mode() {
    let ask = ConfigPatch { approval_mode: Some(ApprovalModeWire::Ask), ..ConfigPatch::default() };
    let (live, seen) = connect(vec![ask], None);
    live.act(UiAction::Send("hi".into()));
    assert_eq!(requests(&seen, 4), ["new session", "attach", "mode ask", "submit hi to it"]);
}

#[test]
fn shift_tab_before_the_first_message_counts_for_it() {
    let (mut live, seen) = connect(vec![], None);
    wait_snapshot(&mut live, |s| s.approval_mode.is_some());
    live.act(UiAction::CycleMode);
    live.act(UiAction::Send("hi".into()));
    assert_eq!(requests(&seen, 4), ["new session", "attach", "mode ask", "submit hi to it"]);
}

/// `/plan <task>` as the first thing in a window: the task must not run before
/// the session only plans, or it runs with every tool.
#[test]
fn a_first_plan_only_plans() {
    let (mut live, seen) = connect(vec![], None);
    wait_snapshot(&mut live, |s| s.approval_mode.is_some());
    live.act(teumi_app::chat::submit_action("/plan"));
    live.act(UiAction::Plan("fix it".into()));
    assert_eq!(
        requests(&seen, 5),
        ["new session", "attach", "phase Plan", "phase Plan", "submit fix it to it"]
    );
}

#[test]
fn what_you_ask_on_the_side_first_is_asked() {
    let (mut live, seen) = connect(vec![], None);
    wait_snapshot(&mut live, |s| s.approval_mode.is_some());
    live.act(UiAction::AskSide("why?".into()));
    assert_eq!(requests(&seen, 3), ["new session", "attach", "on the side why?"]);
}

/// With nothing to configure, the first message starts its own session.
#[test]
fn a_plain_first_message_is_not_held() {
    let (mut live, seen) = connect(vec![], None);
    wait_snapshot(&mut live, |s| s.approval_mode.is_some());
    live.act(UiAction::Send("hi".into()));
    assert_eq!(requests(&seen, 1), ["submit hi to ?"]);
}

#[test]
fn the_yolo_note_shows_once_and_not_when_a_flag_chose() {
    let dir = std::env::temp_dir().join(format!("teumi-note-{}", Uuid::new_v4()));
    let marker = dir.join("yolo-note-shown");
    let note = |startup: Vec<ConfigPatch>| {
        let (mut live, _seen) = connect(startup, Some(marker.clone()));
        let snapshot = wait_snapshot(&mut live, |s| s.approval_mode.is_some());
        // The note is set in the step that first sees the mode; the state it
        // publishes with is that step's.
        snapshot.last_error.is_some_and(|e| e == teumi_view::YOLO_FIRST_RUN_NOTE)
    };
    let yolo =
        ConfigPatch { approval_mode: Some(ApprovalModeWire::ApproveAll), ..ConfigPatch::default() };
    assert!(!note(vec![yolo]));
    assert!(note(vec![]));
    assert!(!note(vec![]));
    let _ = std::fs::remove_dir_all(dir);
}
