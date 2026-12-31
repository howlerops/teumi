//! Terminal host startup and lifetime. Two tests run the real `teumi serve`
//! and are ignored without `--include-ignored`: build it first, with `cargo
//! build --bin teumi` in the folder above, or name one in `TEUMI_TEST_BIN`.
//! The reconnect test uses an in-process scripted server.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use teumi_app::{
    chat::UiAction,
    session::ServerNews,
    session::{self, LiveOptions, Resume},
    startup::{self, Args, Keeper, Plan, ServerChild, ServerSpec, Source},
};
use teumi_mobile_core::{ConfigPatch, ConnectionState};
use teumi_protocol::{Frame, LiveState, Payload, PROTOCOL_VERSION};
use teumi_types::{Message, SessionEvent, ToolCall};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{accept_async, WebSocketStream};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);

/// The server that the tests run: `TEUMI_TEST_BIN`, or the one that `cargo
/// build` made in the folder above.
fn server_bin() -> PathBuf {
    let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/debug/teumi");
    let bin = std::env::var_os("TEUMI_TEST_BIN").map_or(built, PathBuf::from);
    assert!(bin.is_file(), "{} is not there: build teumi first", bin.display());
    bin
}

/// A home and a git repo for one server. The path is short, because that of
/// the server's Unix socket must be.
struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Self {
        let place = Self(PathBuf::from(format!("/tmp/teumi-{name}-{}", std::process::id())));
        fs::create_dir_all(place.home()).expect("home dir");
        let init = Command::new("git").args(["init", "-q"]).arg(place.repo()).status();
        assert!(init.expect("git").success(), "git init failed");
        place
    }
    fn home(&self) -> PathBuf {
        self.0.join("h")
    }
    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Pumps snapshots until the driver reports `connected`.
fn wait_connected(live: &mut session::Live) {
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "driver never connected");
        if live.try_snapshot().is_some_and(|s| s.connection == ConnectionState::Connected) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A port that nothing listens on, and that stays so: the system hands out
/// ports from 32768 up, so one it gave and got back can go to another test's
/// server before this one looks.
fn free_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let first = std::process::id() % 100 * 100;
    (0..100)
        .map(|_| NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        .map(|n| (20_000 + (first + n) % 10_000) as u16)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("a free port")
}

/// True while the process exists (zombies were reaped by the test's drop).
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The process leads a session of its own, so it has no terminal another
/// process (or the kernel) could write to on its behalf.
fn assert_no_terminal(pid: u32) {
    let pid = pid as libc::pid_t;
    // SAFETY: getsid only reads the process table.
    assert_eq!(unsafe { libc::getsid(pid) }, pid, "the server is in the app's session");
}

/// Makes `file` a shell script. Another program writes it: Linux refuses to
/// start a file ("Text file busy") that this one has open for writing, and a
/// program that another test starts just then has it open a moment longer.
fn script(file: &std::path::Path, body: &str) {
    let write = r#"printf '%s\n' '#!/bin/sh' "$1" > "$0" && chmod 755 "$0""#;
    let written = Command::new("sh").args(["-c", write]).arg(file).arg(body).status();
    assert!(written.expect("sh").success());
}

/// Needs no server binary: a script that listens on the port stands in.
#[test]
fn a_server_the_app_starts_has_no_terminal() {
    let dir = std::env::temp_dir().join(format!("teumi-tty-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("fake-serve");
    // ServerChild waits for the port, not the process, so the test listens.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let listen = listener.local_addr().expect("addr").to_string();
    script(&bin, "exec sleep 30");
    let spec = ServerSpec { bin, listen, log: dir.join("log"), ..ServerSpec::default() };
    let server = ServerChild::start(&spec, Duration::from_secs(5)).expect("starts");
    assert_no_terminal(server.pid());
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

/// `teumi --no-pair`, `teumi --pair` and `teumi --no-mcp` are flags of the server.
#[test]
fn a_server_the_app_starts_is_told_about_pair_mode_and_mcp() {
    let dir = std::env::temp_dir().join(format!("teumi-pair-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("fake-serve");
    script(&bin, "echo \"error: $*\" >&2\nexit 1");
    let told = |pair, no_mcp| {
        let listen = format!("127.0.0.1:{}", free_port());
        let (bin, log) = (bin.clone(), dir.join("log"));
        let spec = ServerSpec { bin, listen, pair, no_mcp, log, ..ServerSpec::default() };
        ServerChild::start(&spec, Duration::from_secs(5)).err().expect("it stopped").to_string()
    };
    assert!(told(Some(false), false).contains(" --no-pair"));
    assert!(told(None, true).contains(" --no-mcp"));
    assert!(told(Some(true), false).contains(" --pair"));
    assert!(!told(None, false).contains("pair"), "the settings decide");
    let _ = fs::remove_dir_all(&dir);
}

/// A server that never answers: the app names what that one was doing, not
/// what another window's server wrote to the same log.
#[test]
fn a_server_that_does_not_answer_says_what_it_waited_for() {
    let dir = std::env::temp_dir().join(format!("teumi-hang-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("fake-serve");
    let body = "echo \"teumi serve $$ is setting up the models\" >&2
echo 'teumi serve 1 is opening its address' >&2
exec sleep 30";
    script(&bin, body);
    let listen = format!("127.0.0.1:{}", free_port());
    let spec = ServerSpec { bin, listen, log: dir.join("log"), ..ServerSpec::default() };
    let error = ServerChild::start(&spec, Duration::from_secs(2)).err().expect("no answer");
    let error = error.to_string();
    assert!(error.ends_with("within 2s. It was still setting up the models."), "{error}");
    let _ = fs::remove_dir_all(&dir);
}

/// A server that stops at once: the app says why in the server's words, and
/// names an old `teumi` as what it is.
#[test]
fn a_server_that_stops_at_once_says_why() {
    let dir = std::env::temp_dir().join(format!("teumi-exit-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let start = |body: &str| {
        let bin = dir.join("fake-serve");
        script(&bin, body);
        let listen = format!("127.0.0.1:{}", free_port());
        let spec = ServerSpec {
            bin,
            listen,
            for_app: true,
            log: dir.join("log"),
            ..ServerSpec::default()
        };
        ServerChild::start(&spec, Duration::from_secs(5)).err().expect("it stopped").to_string()
    };
    // As teumi 0.1.8 answers a flag that came later.
    let old = start(
        "[ \"$1\" = --version ] && echo 'teumi 0.1.8' && exit
echo \"error: unexpected argument '--for-app' found\n\nUsage: teumi serve --listen <LISTEN>\" >&2
exit 2",
    );
    assert!(old.contains("too old for this app") && old.contains("0.1.8"), "{old}");
    // The log keeps the lines of earlier starts: only this one's count.
    let broken = start("echo 'Error: config.toml line 3: unknown key' >&2; echo bye >&2; exit 1");
    assert!(broken.contains("Error: config.toml line 3: unknown key"), "{broken}");
    let silent = start("exit 3");
    assert!(silent.contains("stopped at once") && !silent.contains("It said"), "{silent}");
    let _ = fs::remove_dir_all(&dir);
}

/// The app's own server is started again when it dies, and stays off when it
/// dies again and again. Quitting stops it as before.
#[test]
fn the_apps_server_is_kept_up() {
    let dir = std::env::temp_dir().join(format!("teumi-keep-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let (bin, socket) = (dir.join("fake-serve"), dir.join("s"));
    // Listens where it is told to, as `teumi serve` does.
    let listens = "import os, socket, sys, time
path = sys.argv[sys.argv.index(\"--socket\") + 1]
if os.path.exists(path): os.unlink(path)
s = socket.socket(socket.AF_UNIX); s.bind(path); s.listen()
time.sleep(60)";
    script(&bin, &format!("exec python3 -c '{listens}' \"$@\""));
    let spec = ServerSpec {
        bin,
        listen: "disabled".into(),
        socket: Some(socket.clone()),
        log: dir.join("log"),
        ..ServerSpec::default()
    };
    let start = || {
        let server = ServerChild::start(&spec, WAIT).expect("starts");
        let (tell, news) = mpsc::channel();
        let pid = server.pid();
        let keeper = Keeper::new(server, spec.clone(), move |said| {
            let _ = tell.send(said);
        });
        (pid, keeper, news)
    };
    let running = || {
        let list = Command::new("pgrep").arg("-f").arg(&socket).output().expect("pgrep").stdout;
        let list = String::from_utf8_lossy(&list).into_owned();
        list.lines().filter_map(|pid| pid.parse().ok()).collect::<Vec<u32>>()
    };
    let kill = |pid: u32| {
        assert!(Command::new("kill").arg("-9").arg(pid.to_string()).status().unwrap().success());
    };

    let (pid, keeper, news) = start();
    assert_eq!(running(), [pid]);
    for _ in 0..2 {
        kill(running()[0]);
        assert_eq!(news.recv_timeout(WAIT), Ok(ServerNews::Down { crashed: true }));
        assert_eq!(news.recv_timeout(WAIT), Ok(ServerNews::Up));
        assert_eq!(running().len(), 1);
    }
    kill(running()[0]);
    assert_eq!(news.recv_timeout(WAIT), Ok(ServerNews::Down { crashed: true }));
    let Ok(ServerNews::Gone(why)) = news.recv_timeout(WAIT) else { panic!("it goes on") };
    assert!(why.contains("3 times") && why.contains("/restart"), "{why}");
    drop(keeper);

    let (pid, keeper, news) = start();
    drop(keeper);
    assert!(!alive(pid) && running().is_empty(), "it stops with the app");
    assert!(news.recv().is_err(), "and that is no news");
    let _ = fs::remove_dir_all(&dir);
}

fn spec(place: &Place, listen: &str) -> ServerSpec {
    ServerSpec {
        bin: server_bin(),
        listen: listen.into(),
        socket: None,
        for_app: true,
        provider: Some("mock".into()),
        model: None,
        pair: None,
        no_mcp: false,
        approval_mode: None,
        log: place.home().join("serve.log"),
        dir: Some(place.repo()),
        home: Some(place.home()),
        working_dir: None,
        sessions_dir: None,
    }
}

#[test]
#[ignore = "runs the real teumi, which has to be built first"]
fn owned_server_is_started_connected_and_stopped_on_exit() {
    let place = Place::new("own");
    let listen = format!("127.0.0.1:{}", free_port());
    let url = format!("ws://{listen}");
    let server =
        ServerChild::start(&spec(&place, &listen), Duration::from_secs(10)).expect("server starts");
    let pid = server.pid();
    assert!(alive(pid), "the server child is running");
    assert_no_terminal(pid);

    let mut live =
        session::spawn(LiveOptions { url: url.clone(), ..Default::default() }).expect("driver");
    wait_connected(&mut live);
    live.act(UiAction::Send("hello from the terminal host".into()));
    let deadline = Instant::now() + WAIT;
    let mut seen = None;
    while seen.is_none() {
        assert!(Instant::now() < deadline, "no streamed reply from the server");
        if let Some(s) = live.try_snapshot() {
            let streamed = s.session_id.is_some()
                && s.connection == ConnectionState::Connected
                && (!s.streaming_text.is_empty() || s.history.len() >= 2);
            if streamed {
                seen = Some(s);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let snapshot = seen.expect("snapshot");
    assert!(snapshot.connection_label.contains(&url), "{}", snapshot.connection_label);

    drop(live);
    drop(server);
    assert!(!alive(pid), "the app's server must be gone after exit");
}

#[test]
#[ignore = "runs the real teumi, which has to be built first"]
fn a_running_server_is_reused_and_not_stopped() {
    let place = Place::new("run");
    let listen = format!("127.0.0.1:{}", free_port());
    let url = format!("ws://{listen}");
    // Started outside the app: the app must find it and take no ownership.
    let external = ServerChild::start(&spec(&place, &listen), Duration::from_secs(10))
        .expect("external server starts");
    let pid = external.pid();

    let env = startup::Env {
        url: Some(url.clone()),
        socket: place.home().join("no.sock"),
        ..Default::default()
    };
    let plan = startup::decide(
        &Args::default(),
        &env,
        startup::probe_ws,
        |_| false,
        || panic!("a running server must not be looked up as a binary"),
    );
    assert_eq!(plan, Plan::Connect { url: url.clone(), source: Source::Running });

    let mut live = session::spawn(LiveOptions { url, ..Default::default() }).expect("driver");
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "driver never connected");
        if live.try_snapshot().is_some_and(|s| s.connection == ConnectionState::Connected) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(live);
    std::thread::sleep(Duration::from_millis(200));
    assert!(alive(pid), "the running server must survive the app's exit");
    drop(external);
}

type Ws = WebSocketStream<TcpStream>;

async fn read_frame(ws: &mut Ws) -> Frame {
    loop {
        match ws.next().await.expect("server: socket closed").expect("server: read") {
            WsMessage::Text(json) => return serde_json::from_str(&json).expect("server: json"),
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            other => panic!("server: unexpected frame {other:?}"),
        }
    }
}

async fn send_frame(ws: &mut Ws, frame: &Frame) {
    let json = serde_json::to_string(frame).expect("server: encode");
    ws.send(WsMessage::Text(json.into())).await.expect("server: send");
}

/// What one connection of the scripted server shows, and what ends it.
struct Round {
    events: Vec<SessionEvent>,
    running: bool,
    /// Sent after the snapshot.
    then: Vec<Payload>,
    /// The socket drops when this says so (or its sender is gone).
    until: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl Round {
    fn idle(until: Option<tokio::sync::oneshot::Receiver<()>>) -> Self {
        Self { events: Vec::new(), running: false, then: Vec::new(), until }
    }
}

/// One connection after the other. Each frame of the client after its hello
/// is reported, with the number of the connection.
fn start_scripted_server(
    session: Uuid,
    rounds: Vec<Round>,
) -> (String, mpsc::Receiver<(usize, Payload)>) {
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
            for (number, round) in rounds.into_iter().enumerate() {
                let (stream, _) = listener.accept().await.expect("accept");
                let mut ws = accept_async(stream).await.expect("ws accept");
                let hello = read_frame(&mut ws).await;
                assert!(matches!(hello.payload, Payload::Hello { .. }), "expected hello");
                let welcome = Payload::Welcome {
                    server_version: "0.1.3".into(),
                    protocol: PROTOCOL_VERSION,
                    commands: Vec::new(),
                    approval_mode: None,
                    command_rows: Vec::new(),
                };
                send_frame(&mut ws, &Frame::event(None, 0, welcome)).await;
                let attach = read_frame(&mut ws).await;
                report_tx.send((number, attach.payload)).expect("report attach");
                let snapshot = Payload::Snapshot {
                    session_id: session,
                    last_seq: 0,
                    events: round.events,
                    live: LiveState { running: round.running, ..LiveState::default() },
                };
                for payload in std::iter::once(snapshot).chain(round.then) {
                    send_frame(&mut ws, &Frame::event(Some(session), 0, payload)).await;
                }
                let mut until = round.until;
                loop {
                    let dropped = async {
                        match until.as_mut() {
                            Some(until) => drop(until.await),
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        () = dropped => break,
                        message = ws.next() => match message {
                            Some(Ok(WsMessage::Text(json))) => {
                                let frame: Frame = serde_json::from_str(&json).expect("json");
                                let _ = report_tx.send((number, frame.payload));
                            }
                            Some(Ok(_)) => {}
                            _ => break,
                        },
                    }
                }
            }
        });
    });
    let url = url_rx.recv_timeout(WAIT).expect("server url");
    (url, report_rx)
}

#[test]
fn dropped_connection_reattaches_to_the_same_session() {
    let session = Uuid::new_v4();
    let (drop_it, dropped) = tokio::sync::oneshot::channel();
    drop(drop_it);
    let rounds = vec![Round::idle(Some(dropped)), Round::idle(None)];
    let (url, reports) = start_scripted_server(session, rounds);
    let mut live = session::spawn(LiveOptions {
        url,
        session: Some(session),
        resume: Resume::New,
        ..Default::default()
    })
    .expect("driver");

    let deadline = Instant::now() + WAIT;
    let mut saw_down = false;
    let mut attached = Vec::new();
    while attached.len() < 2 {
        assert!(Instant::now() < deadline, "no second attach; got {attached:?}");
        while let Some(s) = live.try_snapshot() {
            saw_down |= s.connection == ConnectionState::Disconnected;
        }
        if let Ok((_, payload @ Payload::Attach { .. })) = reports.try_recv() {
            attached.push(payload);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_down, "the drop must show the disconnected state");
    for payload in &attached {
        assert!(
            matches!(payload, Payload::Attach { session_id, .. } if *session_id == session),
            "expected attach to {session}, got {payload:?}"
        );
    }
}

/// The app's own server dies in a turn and is started again: the new one gets
/// the session's settings, then the turn goes on. Not when the user had
/// stopped it, when the server was asked to stop, when the turn had ended, or
/// when it went on twice without a step.
#[test]
fn a_turn_goes_on_when_the_apps_own_server_crashed() {
    let task = |text: &str| SessionEvent::Task { text: text.into(), attachments: Vec::new() };
    let asks = || {
        let mut message = Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "make"}),
        }];
        SessionEvent::Message { parent_id: None, message }
    };
    let says =
        |text: &str| SessionEvent::Message { parent_id: None, message: Message::assistant(text) };
    let cut_off = vec![task("build it"), asks()];
    let again = || task("[retry] The last turn stopped.");
    let twice = vec![task("build it"), asks(), again(), asks(), again(), asks()];
    let ended = vec![task("build it"), asks(), says("Built.")];
    let cases = [
        (true, false, cut_off.clone(), true),
        (true, true, cut_off.clone(), false),
        (false, false, cut_off, false),
        (true, false, ended, false),
        (true, false, twice, false),
    ];
    for (number, (crashed, esc, events, goes_on)) in cases.into_iter().enumerate() {
        let session = Uuid::new_v4();
        let (drop_it, dropped) = tokio::sync::oneshot::channel();
        let picked = ConfigPatch { model: Some("other-model".into()), ..Default::default() };
        let first = Round {
            events: vec![task("build it"), asks()],
            running: true,
            then: vec![Payload::ConfigChanged { patch: picked.clone() }],
            until: Some(dropped),
        };
        let second = Round { events, ..Round::idle(None) };
        let (url, reports) = start_scripted_server(session, vec![first, second]);
        let options = LiveOptions { url, session: Some(session), ..Default::default() };
        let mut live = session::spawn(options).expect("driver");
        let wait = |live: &mut session::Live, what: &str, done: &dyn Fn(&_) -> bool| {
            let deadline = Instant::now() + WAIT;
            while !live.try_snapshot().is_some_and(|s| done(&s)) {
                assert!(Instant::now() < deadline, "case {number}: never {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut live, "at work", &|s: &teumi_mobile_core::ViewModelSnapshot| {
            s.running && !s.config_changes.is_empty()
        });
        if esc {
            live.act(UiAction::Interrupt);
            while !matches!(reports.recv_timeout(WAIT), Ok((0, Payload::Interrupt { .. }))) {}
        }
        live.status.tell(ServerNews::Down { crashed });
        drop(drop_it);
        live.status.tell(ServerNews::Up);
        wait(&mut live, "back", &|s: &teumi_mobile_core::ViewModelSnapshot| {
            let said = s.last_note.iter().chain(&s.last_error);
            said.clone().any(|said| said.contains("started again") || said.contains("again in"))
        });
        std::thread::sleep(Duration::from_millis(100));
        let sent: Vec<Payload> = reports.try_iter().filter(|(n, _)| *n == 1).map(|r| r.1).collect();
        let at = |wanted: &dyn Fn(&Payload) -> bool| sent.iter().position(wanted);
        let config = at(&|p| matches!(p, Payload::SetConfig { patch } if *patch == picked));
        let retry =
            at(&|p| matches!(p, Payload::Submit { task, .. } if task.starts_with("[retry]")));
        assert!(config.is_some(), "case {number}: {sent:?}");
        assert_eq!(retry.is_some(), goes_on, "case {number}: {sent:?}");
        assert!(retry.is_none() || retry > config, "case {number}: {sent:?}");
    }
}
