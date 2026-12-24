//! Terminal host startup and lifetime. The server tests run the real
//! `teumi serve` binary when it is present at [`BIN`] and skip otherwise;
//! the reconnect test uses an in-process scripted server.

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
    session::{self, LiveOptions, Resume},
    startup::{self, Args, Plan, ServerChild, ServerSpec, Source},
};
use teumi_mobile_core::ConnectionState;
use teumi_protocol::{Frame, LiveState, Payload, PROTOCOL_VERSION};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{accept_async, WebSocketStream};
use uuid::Uuid;

const BIN: &str = "/tmp/claude-0/e2e/teumi";
const HOME: &str = "/tmp/claude-0/c7/h";
const REPO: &str = "/tmp/claude-0/c7/repo";
const WAIT: Duration = Duration::from_secs(20);

/// The prebuilt server, when this machine has it.
fn server_bin() -> Option<PathBuf> {
    let bin = PathBuf::from(BIN);
    if bin.is_file() {
        Some(bin)
    } else {
        eprintln!("skipped: {BIN} is absent");
        None
    }
}

/// The tests share one short HOME (the server's Unix socket path must
/// stay short), so servers must not overlap: each test holds this lock.
static SERVER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERVER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A short HOME and a scratch git repo for the server to run in.
fn scratch() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        fs::create_dir_all(HOME).expect("home dir");
        fs::create_dir_all(REPO).expect("repo dir");
        if !Path::new(REPO).join(".git").exists() {
            let status = Command::new("git").args(["init", "-q", REPO]).status().expect("git");
            assert!(status.success(), "git init failed");
        }
    });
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

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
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

/// Needs no server binary: a script that listens on the port stands in.
#[test]
fn a_server_the_app_starts_has_no_terminal() {
    let dir = std::env::temp_dir().join(format!("teumi-tty-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("fake-serve");
    // ServerChild waits for the port, not the process, so the test listens.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let listen = listener.local_addr().expect("addr").to_string();
    fs::write(&bin, "#!/bin/sh\nexec sleep 30\n").expect("script");
    let mut mode = fs::metadata(&bin).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    fs::set_permissions(&bin, mode).expect("chmod");
    let spec = ServerSpec { bin, listen, log: dir.join("log"), ..ServerSpec::default() };
    let server = ServerChild::start(&spec, Duration::from_secs(5)).expect("starts");
    assert_no_terminal(server.pid());
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}

/// `teumi --no-pair` and `teumi --pair` are flags of the server.
#[test]
fn a_server_the_app_starts_is_told_about_pair_mode() {
    let dir = std::env::temp_dir().join(format!("teumi-pair-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("fake-serve");
    fs::write(&bin, "#!/bin/sh\necho \"error: $*\" >&2\nexit 1\n").expect("script");
    let mut mode = fs::metadata(&bin).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    fs::set_permissions(&bin, mode).expect("chmod");
    let told = |pair| {
        let listen = format!("127.0.0.1:{}", free_port());
        let (bin, log) = (bin.clone(), dir.join("log"));
        let spec = ServerSpec { bin, listen, pair, log, ..ServerSpec::default() };
        ServerChild::start(&spec, Duration::from_secs(5)).err().expect("it stopped").to_string()
    };
    assert!(told(Some(false)).contains(" --no-pair"));
    assert!(told(Some(true)).contains(" --pair"));
    assert!(!told(None).contains("pair"), "the settings decide");
    let _ = fs::remove_dir_all(&dir);
}

/// A server that never answers: the app names what that one was doing, not
/// what another window's server wrote to the same log.
#[test]
fn a_server_that_does_not_answer_says_what_it_waited_for() {
    let dir = std::env::temp_dir().join(format!("teumi-hang-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("fake-serve");
    let script = "#!/bin/sh
echo \"teumi serve $$ is setting up the models\" >&2
echo 'teumi serve 1 is opening its address' >&2
exec sleep 30\n";
    fs::write(&bin, script).expect("script");
    let mut mode = fs::metadata(&bin).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    fs::set_permissions(&bin, mode).expect("chmod");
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
    let start = |script: &str| {
        let bin = dir.join("fake-serve");
        fs::write(&bin, format!("#!/bin/sh\n{script}\n")).expect("script");
        let mut mode = fs::metadata(&bin).expect("meta").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
        fs::set_permissions(&bin, mode).expect("chmod");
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

fn spec(bin: PathBuf, listen: &str) -> ServerSpec {
    ServerSpec {
        bin,
        listen: listen.into(),
        socket: None,
        for_app: true,
        provider: Some("mock".into()),
        model: None,
        pair: None,
        approval_mode: None,
        log: PathBuf::from(HOME).join("serve.log"),
        dir: Some(REPO.into()),
        home: Some(HOME.into()),
        working_dir: None,
        sessions_dir: None,
    }
}

#[test]
fn owned_server_is_started_connected_and_stopped_on_exit() {
    let Some(bin) = server_bin() else { return };
    let _serial = serial();
    scratch();
    let listen = format!("127.0.0.1:{}", free_port());
    let url = format!("ws://{listen}");
    let server =
        ServerChild::start(&spec(bin, &listen), Duration::from_secs(10)).expect("server starts");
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
fn a_running_server_is_reused_and_not_stopped() {
    let Some(bin) = server_bin() else { return };
    let _serial = serial();
    scratch();
    let listen = format!("127.0.0.1:{}", free_port());
    let url = format!("ws://{listen}");
    // Started outside the app: the app must find it and take no ownership.
    let external = ServerChild::start(&spec(bin.clone(), &listen), Duration::from_secs(10))
        .expect("external server starts");
    let pid = external.pid();

    let env = startup::Env {
        url: Some(url.clone()),
        socket: PathBuf::from(HOME).join("no.sock"),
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

/// Two connections. The first attaches, then the socket drops. The second
/// must start with an attach to the same session again. Each attach the
/// server receives is reported.
fn start_flaky_server(session: Uuid) -> (String, mpsc::Receiver<Payload>) {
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
            for round in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept");
                let mut ws = accept_async(stream).await.expect("ws accept");
                let hello = read_frame(&mut ws).await;
                assert!(matches!(hello.payload, Payload::Hello { .. }), "expected hello");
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
                report_tx.send(attach.payload).expect("report attach");
                let live = LiveState::default();
                send_frame(
                    &mut ws,
                    &Frame::event(
                        Some(session),
                        0,
                        Payload::Snapshot {
                            session_id: session,
                            last_seq: 0,
                            events: vec![],
                            live,
                        },
                    ),
                )
                .await;
                if round == 0 {
                    // Drop the socket: the client must come back on its own.
                    drop(ws);
                } else {
                    while ws.next().await.is_some() {}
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
    let (url, attaches) = start_flaky_server(session);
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
        if let Ok(payload) = attaches.try_recv() {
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
