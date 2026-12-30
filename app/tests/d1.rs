//! Headless tests for parity packet D1: the tool detail panel (Ctrl+T), the
//! `!command` shell passthrough, `@file` completion, and the startup config
//! that the driver forwards to a scripted server after attach.

use std::{
    sync::{mpsc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use nsh_platform_tui::{AppOptions, AppView, CacheOptions, Input, Modifiers, Root};
use ratatui::{backend::TestBackend, Terminal};
use teumi_app::{
    chat::{link, Host, UiAction},
    session::{self, LiveOptions},
    App, CLIENT,
};
use teumi_mobile_core::{ConfigPatch, ConnectionState, Effort, ViewModelSnapshot};
use teumi_protocol::{Frame, LiveState, Payload, PROTOCOL_VERSION};
use teumi_view::TranscriptEntry;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{accept_async, WebSocketStream};
use uuid::Uuid;

const COLS: u16 = 120;
const ROWS: u16 = 40;
const TIMEOUT: Duration = Duration::from_secs(3);

/// The view reads a process-wide slot, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

struct Harness {
    view: AppView,
    term: Terminal<TestBackend>,
    host: Host,
    wake: mpsc::Receiver<()>,
    // Last on purpose: fields drop in order, and the view (its engine
    // thread) must be gone before the next test may take the lock.
    _serial: MutexGuard<'static, ()>,
}

impl Harness {
    fn new() -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (host, client) = link();
        *CLIENT.lock().expect("client slot") = Some(client);
        let (tx, wake) = mpsc::channel();
        let mut options = AppOptions::default();
        options.wake = Some(std::sync::Arc::new(move || {
            let _ = tx.send(());
        }));
        options.cache = CacheOptions::off();
        let mut view = AppView::new(options);
        teumi_app::term::register(&mut view);
        view.load(Root::of::<App>()).expect("load root");
        view.set_focused(true);
        let term = Terminal::new(TestBackend::new(COLS, ROWS)).expect("terminal");
        Self { _serial: serial, view, term, host, wake }
    }

    fn draw(&mut self) {
        self.term.draw(|f| self.view.render(f, f.area())).expect("draw");
    }

    fn screen(&self) -> String {
        let buf = self.term.backend().buffer();
        buf.content
            .chunks(COLS as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Draws for a short while, so the engine applies what the host sent.
    /// Draws until the engine commits nothing for 50 ms, bounded at 5 s: a
    /// pushed snapshot is applied before the next key. The wake channel
    /// reports engine commits, so this waits on the engine, not on time.
    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            self.draw();
            if self.wake.recv_timeout(Duration::from_millis(50)).is_err() || Instant::now() >= end {
                return;
            }
        }
    }

    /// Waits until the screen shows `what`, waking on engine commits.
    fn settle_on(&mut self, what: &str) {
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            self.draw();
            if self.screen().contains(what) {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}\n{}", self.screen());
            let _ = self.wake.recv_timeout(Duration::from_millis(20));
        }
    }

    /// Routes a key the way the real terminal host does.
    /// Returns true when the view got the key (the host did not consume it).
    fn send(&mut self, input: Input) -> bool {
        if let Some(input) = self.host.filter(input) {
            self.view.handle(input);
            true
        } else {
            false
        }
    }

    /// Waits until the engine has applied `want` as the composer text. The
    /// host routes Enter from that text, so the next key must not race it.
    fn wait_draft(&mut self, want: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            self.draw();
            if teumi_app::chat::composer_text() == want {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for composer text {want:?}\n{}",
                self.screen()
            );
            let _ = self.wake.recv_timeout(std::time::Duration::from_millis(20));
        }
    }

    /// Types one key at a time; a key the composer gets waits until the
    /// engine has applied it (Enter after the text reads the whole text).
    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            let want = format!("{}{c}", teumi_app::chat::composer_text());
            if self.send(key(&c.to_string())) {
                self.wait_draft(&want);
            }
        }
    }

    fn action(&mut self) -> Option<UiAction> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(action) = self.host.try_action() {
                return Some(action);
            }
            if Instant::now() >= deadline {
                return None;
            }
            self.draw();
            let _ = self.wake.recv_timeout(Duration::from_millis(20));
        }
    }
}

fn key(name: &str) -> Input {
    Input::Key { key: name.to_string(), modifiers: Modifiers::default(), release: false }
}

fn ctrl(name: &str) -> Input {
    Input::Key {
        key: name.to_string(),
        modifiers: Modifiers { ctrl: true, alt: false, shift: false, cmd: false },
        release: false,
    }
}

/// `n` messages, each with one step that read a file.
fn snapshot_with_turns(n: usize) -> ViewModelSnapshot {
    let row = |entry| teumi_mobile_core::RenderedRow { entry, lines: Vec::new() };
    let turn = |n: usize| {
        let read = teumi_view::ToolEvent {
            name: "read".into(),
            title: Some(format!("file{n:02}.rs")),
            call_id: Some(format!("call {n}")),
            done: true,
            ..Default::default()
        };
        [
            TranscriptEntry::Task { text: format!("ask {n:02}") },
            TranscriptEntry::Assistant { text: format!("Step {n:02}. It has to be read.") },
            TranscriptEntry::ToolSummary { line: String::new(), events: vec![read] },
        ]
    };
    let history: Vec<_> = (0..n).flat_map(turn).map(row).collect();
    let turns = teumi_view::worksteps::Turns::of(history.iter().map(|row| &row.entry)).list;
    let mut out = ViewModelSnapshot {
        connection: ConnectionState::Connected,
        connection_label: "connected".into(),
        history,
        ..Default::default()
    };
    out.work.turns = turns;
    out
}

#[test]
fn ctrl_t_opens_the_page_of_the_steps_and_esc_closes_it() {
    let mut h = Harness::new();
    h.host.push(&snapshot_with_turns(1));
    h.settle_on("ask 00");
    assert!(!h.screen().contains("What it did"), "the page starts closed");
    h.send(ctrl("t"));
    h.settle_on("What it did");
    assert!(h.screen().contains("\u{276f} \u{2713} Step 00"), "{}", h.screen());
    // Enter opens the step the cursor is on, and what is in it.
    h.send(key("Enter"));
    h.settle_on("It has to be read.");
    h.send(key("ArrowDown"));
    h.send(key("Enter"));
    h.settle_on("Read file00.rs");
    // Left closes the row, then the step it is in.
    h.send(key("ArrowLeft"));
    h.send(key("ArrowLeft"));
    h.settle();
    assert!(!h.screen().contains("It has to be read."), "{}", h.screen());
    h.send(key("Escape"));
    h.settle();
    assert!(!h.screen().contains("What it did"), "esc closes the page");
}

#[test]
fn the_page_pages_and_jumps_with_the_transcript_keys() {
    let mut h = Harness::new();
    h.host.push(&snapshot_with_turns(60));
    h.settle();
    h.send(ctrl("t"));
    h.settle();
    let open = h.screen();
    assert!(open.contains("Step 59") && !open.contains("ask 00"), "opens at the newest\n{open}");
    h.send(key("Home"));
    h.settle();
    let top = h.screen();
    assert!(top.contains("ask 00") && !top.contains("Step 59"), "home jumps to the top\n{top}");
    h.send(key("PageDown"));
    h.send(key("PageDown"));
    h.settle();
    assert!(!h.screen().contains("ask 00"), "pgdn moves a page\n{}", h.screen());
    h.send(ctrl("t"));
    h.settle();
    assert!(!h.screen().contains("What it did"), "ctrl+t closes it again");
}

#[test]
fn ctrl_t_with_no_tool_activity_shows_a_note_and_opens_nothing() {
    let mut h = Harness::new();
    h.host
        .push(&ViewModelSnapshot { connection: ConnectionState::Connected, ..Default::default() });
    h.settle();
    h.send(ctrl("t"));
    h.settle_on("No tool activity yet");
    assert!(!h.screen().contains('\u{2717}'), "it is no error");
}

/// A connected, idle screen: the composer takes text once a snapshot shows.
fn connected(h: &mut Harness) {
    h.host.push(&ViewModelSnapshot {
        connection: ConnectionState::Connected,
        connection_label: "connected".into(),
        ..Default::default()
    });
    h.settle_on("enter sends");
}

#[test]
fn a_bang_line_is_a_shell_action_and_never_a_submit() {
    let mut h = Harness::new();
    connected(&mut h);
    h.type_text("!ls");
    h.settle();
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Shell { command: "ls".into(), private: false }));
    h.settle();
    h.type_text("  !  pwd ");
    h.settle();
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Shell { command: "pwd".into(), private: false }));
}

#[test]
fn at_completion_lists_workspace_files_and_tab_splices_the_path() {
    let mut h = Harness::new();
    connected(&mut h);
    h.type_text("@");
    // The first @ starts the workspace walk; give it time, then type the
    // fragment so the list is drawn from the finished index.
    std::thread::sleep(Duration::from_millis(600));
    h.type_text("Cargo.t");
    h.settle();
    assert!(h.screen().contains("Cargo"), "typed: {}", h.screen());
    let shown = h.screen();
    assert!(shown.contains("\u{276f} Cargo.toml"), "{shown}");
    h.send(key("Tab"));
    h.settle();
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("@Cargo.toml".into())));
}

/// A scripted server: welcome, then the attach, then a snapshot naming the
/// session; it reports every client frame after that, in order.
fn start_server(session: Uuid, frames: usize) -> (String, mpsc::Receiver<Payload>) {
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
            let mut ws: WebSocketStream<TcpStream> = accept_async(stream).await.expect("ws");
            let _hello = read_frame(&mut ws).await;
            send_frame(
                &mut ws,
                &Frame::event(
                    None,
                    0,
                    Payload::Welcome {
                        server_version: "0.1.3".into(),
                        protocol: PROTOCOL_VERSION,
                        commands: Vec::new(),
                        approval_mode: None,
                        command_rows: Vec::new(),
                    },
                ),
            )
            .await;
            let attach = read_frame(&mut ws).await;
            assert!(matches!(attach.payload, Payload::Attach { .. }), "{:?}", attach.payload);
            let live = LiveState::default();
            send_frame(
                &mut ws,
                &Frame::event(
                    Some(session),
                    0,
                    Payload::Snapshot { session_id: session, last_seq: 0, events: vec![], live },
                ),
            )
            .await;
            for _ in 0..frames {
                let frame = read_frame(&mut ws).await;
                report_tx.send(frame.payload).expect("report");
            }
            while ws.next().await.is_some() {}
        });
    });
    let url = url_rx.recv_timeout(TIMEOUT).expect("server url");
    (url, report_rx)
}

async fn read_frame(ws: &mut WebSocketStream<TcpStream>) -> Frame {
    loop {
        match ws.next().await.expect("server: socket closed").expect("server: read") {
            WsMessage::Text(json) => return serde_json::from_str(&json).expect("frame json"),
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            other => panic!("server: unexpected frame {other:?}"),
        }
    }
}

async fn send_frame(ws: &mut WebSocketStream<TcpStream>, frame: &Frame) {
    let json = serde_json::to_string(frame).expect("encode");
    ws.send(WsMessage::Text(json.into())).await.expect("send");
}

#[test]
fn startup_config_is_forwarded_in_order_right_after_attach() {
    let session = Uuid::from_u128(0xd1);
    let (url, reports) = start_server(session, 4);
    let patches = vec![
        ConfigPatch { effort: Some(Effort::High), ..ConfigPatch::default() },
        ConfigPatch { goal: Some("ship".into()), ..ConfigPatch::default() },
    ];
    let driver = session::spawn(LiveOptions {
        url,
        session: Some(session),
        startup: patches.clone(),
        ..LiveOptions::default()
    })
    .expect("driver");
    let mut got = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    while got.len() < 2 {
        assert!(Instant::now() < deadline, "server saw {got:?}");
        // The connect also sends auth_providers (the first-run check); only
        // the config frames are counted here.
        if let Ok(payload) = reports.recv_timeout(Duration::from_millis(20)) {
            if matches!(payload, Payload::SetConfig { .. }) {
                got.push(payload);
            }
        }
    }
    let sent: Vec<ConfigPatch> = got
        .into_iter()
        .map(|payload| match payload {
            Payload::SetConfig { patch } => patch,
            other => panic!("expected set_config, got {other:?}"),
        })
        .collect();
    assert_eq!(sent, patches);
    drop(driver);
}
