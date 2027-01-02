//! A portal that answers as the bridge does (cloud/bridge/src/portal.ts), for
//! the tests of the phone app: `tests/phone.rs` on a computer, and
//! `ios/PhoneTests.swift` on a simulated iPhone. It has two chats. One is open
//! on a computer and asks whether it may run a command; the other one's
//! computer is off. The feature `phone` of `teumi-app` is for these tests alone,
//! and must not reach the builds of the terminal app.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use teumi_protocol::{
    Decision, Frame, LiveState, Payload, PendingApproval, WireDelta, PROTOCOL_VERSION,
};
use teumi_types::ToolCall;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::broadcast,
};
use tokio_tungstenite::tungstenite::{
    handshake::server::{Request, Response},
    Message,
};
use uuid::Uuid;

pub const TOKEN: &str = "owner-token";
pub const COOKIE: &str = "s3ss10n";
/// What the tool was called with: it must never be in an alert.
pub const COMMAND: &str = "rm -rf build";

pub const CHAT: Uuid = Uuid::from_u128(0xa1);
pub const SLEEPER: Uuid = Uuid::from_u128(0xb2);

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the portal saw.
#[derive(Default)]
pub struct Seen {
    /// `METHOD path body`, in order.
    pub requests: Vec<String>,
    /// The request ids that were decided, and how.
    pub decided: Vec<(String, Decision)>,
    /// What was sent to the chat.
    pub said: Vec<String>,
    /// How many times the chat was attached.
    pub attached: usize,
    /// Sign-ins and sockets without what the portal wants to see.
    pub refused: Vec<String>,
}

pub struct Portal {
    pub address: String,
    pub seen: Arc<Mutex<Seen>>,
    /// A question waits in the chat.
    pub asks: Arc<Mutex<bool>>,
    /// Ends every socket (a phone that lost its network).
    pub cut: broadcast::Sender<()>,
    _runtime: tokio::runtime::Runtime,
}

impl Portal {
    /// `apple`: it has the key for iPhones.
    pub fn open(apple: bool) -> Self {
        Self::open_at(0, apple)
    }

    pub fn open_at(port: u16, apple: bool) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let listener = runtime.block_on(TcpListener::bind(("127.0.0.1", port))).expect("bind");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        let (seen, asks) = (Arc::<Mutex<Seen>>::default(), Arc::new(Mutex::new(true)));
        let (cut, _) = broadcast::channel(4);
        runtime.spawn({
            let (seen, asks, cut) = (seen.clone(), asks.clone(), cut.clone());
            let address = address.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let of = (seen.clone(), asks.clone(), address.clone(), cut.subscribe());
                    tokio::spawn(async move {
                        let mut first = [0u8; 8];
                        let _ = stream.peek(&mut first).await;
                        match first.starts_with(b"GET /ws/") {
                            true => chat(stream, of.0, of.1, of.2, of.3).await,
                            false => http(stream, of.0, of.1, of.2, apple).await,
                        }
                    });
                }
            }
        });
        Self { address, seen, asks, cut, _runtime: runtime }
    }

    /// How many requests began with `what`.
    pub fn count(&self, what: &str) -> usize {
        lock(&self.seen).requests.iter().filter(|r| r.starts_with(what)).count()
    }

    pub fn saw(&self, what: &str) -> bool {
        self.count(what) > 0
    }
}

fn rows(address: &str) -> Value {
    let socket = address.replace("http://", "ws%3A%2F%2F").replace(':', "%3A");
    let row = |id: Uuid, title: &str, online: bool| {
        json!({ "id": id.to_string(), "title": title, "host_label": "laptop", "online": online,
                "updated_at": "2027-01-02T18:00:00Z",
                "open_url": format!("/app/?url={socket}%2Fws%2F{}", id.simple()) })
    };
    json!([row(CHAT, "fix the router", true), row(SLEEPER, "old work", false)])
}

async fn http(
    mut stream: TcpStream,
    seen: Arc<Mutex<Seen>>,
    asks: Arc<Mutex<bool>>,
    address: String,
    apple: bool,
) {
    let mut got = Vec::new();
    let mut part = [0u8; 4096];
    let (head, body) = loop {
        let n = stream.read(&mut part).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        got.extend_from_slice(&part[..n]);
        let text = String::from_utf8_lossy(&got).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let length = header(head, "content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
        if body.len() >= length {
            break (head.to_string(), body.to_string());
        }
    };
    let mut line = head.lines().next().unwrap_or("").split(' ');
    let (method, path) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
    lock(&seen).requests.push(format!("{method} {path} {body}"));
    let owner = header(&head, "cookie") == Some(&format!("modron_owner={COOKIE}"));
    let here = header(&head, "origin") == Some(address.as_str());
    let (status, extra, answer) = match (method, path) {
        ("POST", "/auth") if !here => (403, String::new(), String::new()),
        ("POST", "/auth") => match serde_json::from_str::<Value>(&body) {
            Ok(sent) if sent["token"] == TOKEN => (
                200,
                format!("set-cookie: modron_owner={COOKIE}; Path=/; HttpOnly; Max-Age=2592000\r\n"),
                "{}".into(),
            ),
            _ => (401, String::new(), String::new()),
        },
        // For a test that runs inside a simulated phone (ios/PhoneTests.swift): a
        // question waits again, and after a moment the alert of it arrives.
        ("POST", "/test/ask") => {
            *lock(&asks) = true;
            ring();
            (204, String::new(), String::new())
        }
        _ if !owner => (401, String::new(), String::new()),
        ("GET", "/api/me") => (200, String::new(), json!({ "role": "owner" }).to_string()),
        ("GET", "/api/sessions") => (200, String::new(), rows(&address).to_string()),
        ("GET", "/api/push/key") => {
            (200, String::new(), json!({ "key": null, "apns": apple }).to_string())
        }
        ("POST" | "DELETE", "/api/push/subscribe") if here => (204, String::new(), String::new()),
        ("POST", "/auth/logout") if here => {
            (204, "set-cookie: modron_owner=; Path=/; Max-Age=0\r\n".into(), String::new())
        }
        _ => (404, String::new(), String::new()),
    };
    let length = match status {
        204 => String::new(),
        _ => format!("content-length: {}\r\n", answer.len()),
    };
    let _ = stream
        .write_all(
            format!("HTTP/1.1 {status} x\r\n{extra}{length}connection: close\r\n\r\n{answer}")
                .as_bytes(),
        )
        .await;
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// Runs the command in `TEUMI_PHONE_RING`, which gives the simulated phone the
/// alert that Apple would.
fn ring() {
    if let Ok(command) = std::env::var("TEUMI_PHONE_RING") {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(4));
            let done = std::process::Command::new("sh").args(["-c", &command]).status();
            println!("the alert: {done:?}");
        });
    }
}

async fn chat(
    stream: TcpStream,
    seen: Arc<Mutex<Seen>>,
    asks: Arc<Mutex<bool>>,
    address: String,
    mut cut: broadcast::Receiver<()>,
) {
    let signed = {
        let seen = seen.clone();
        #[allow(clippy::result_large_err)] // the websocket library's own shape
        move |request: &Request, response: Response| {
            let has = |name: &str, want: &str| {
                request.headers().get(name).and_then(|v| v.to_str().ok()) == Some(want)
            };
            if has("cookie", &format!("modron_owner={COOKIE}")) && has("origin", &address) {
                return Ok(response);
            }
            lock(&seen).refused.push(request.uri().to_string());
            Err(Response::builder().status(401).body(None).expect("refusal"))
        }
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, signed).await else { return };
    let mut seq = 1;
    loop {
        let message = tokio::select! {
            _ = cut.recv() => return,
            message = ws.next() => message,
        };
        let frame: Frame = match message {
            Some(Ok(Message::Text(text))) => serde_json::from_str(&text).expect("frame"),
            Some(Ok(_)) => continue,
            _ => return,
        };
        let mut out = Vec::new();
        match frame.payload {
            Payload::Hello { .. } => out.push(Frame::event(
                None,
                0,
                Payload::Welcome {
                    server_version: "0.1.23".into(),
                    protocol: PROTOCOL_VERSION,
                    commands: Vec::new(),
                    approval_mode: None,
                    command_rows: Vec::new(),
                },
            )),
            Payload::ListSessions { .. } if lock(&seen).attached == 0 => {}
            Payload::Approve { request_id, decision } => {
                *lock(&asks) = false;
                lock(&seen).decided.push((request_id.clone(), decision));
                seq += 1;
                out.push(Frame::event(
                    Some(CHAT),
                    seq,
                    Payload::ApprovalResolved { request_id, decision },
                ));
            }
            Payload::Submit { task, .. } => lock(&seen).said.push(task),
            Payload::Steer { text, .. } => lock(&seen).said.push(text),
            _ => {}
        }
        if matches!(out.first().map(|f| &f.payload), Some(Payload::Welcome { .. })) {
            send(&mut ws, out.remove(0)).await;
            // A portal's socket is one chat's: its server opens that at once.
            lock(&seen).attached += 1;
            let pending_approval = lock(&asks).then(|| PendingApproval {
                request_id: "req-1".into(),
                call: ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: json!({ "command": COMMAND }),
                },
                agent: None,
                deadline_ms: None,
            });
            let running = pending_approval.is_some();
            let live = LiveState { running, pending_approval, ..LiveState::default() };
            out.push(Frame::event(
                Some(CHAT),
                0,
                Payload::Snapshot { session_id: CHAT, last_seq: 0, events: vec![], live },
            ));
            out.push(Frame::event(
                Some(CHAT),
                1,
                Payload::Delta { delta: WireDelta::Text { text: "Cleaning up first".into() } },
            ));
        }
        for frame in out {
            send(&mut ws, frame).await;
        }
    }
}

async fn send(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>, frame: Frame) {
    let json = serde_json::to_string(&frame).expect("encode");
    let _ = ws.send(Message::Text(json.into())).await;
}
