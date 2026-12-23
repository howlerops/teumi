//! The remote WebSocket listener (Phase 2): one JSON [`Frame`] per WS text
//! message on a TCP listener (default `127.0.0.1:7699`). A listener bound
//! to a loopback address trusts its peers; anything else requires a paired
//! device token in the `hello` frame (TLS terminates at the tailscale /
//! cloudflared sidecar in front of it). An upgrade that carries an `Origin`
//! header is a browser request: it is refused unless the origin is in the
//! explicit allowlist, so a web page cannot drive a loopback listener (D3).
//!
//! Pre-auth bounds (security plan B4): until `hello` is accepted, a message
//! larger than [`WsLimits::pre_auth_max_bytes`] closes the connection, and
//! the whole connection must reach `hello` within
//! [`WsLimits::hello_deadline`] of the TCP accept. The size bound holds
//! before anything is buffered: the socket itself hands over at most
//! `pre_auth_max_bytes` + [`PRE_AUTH_HANDSHAKE_BYTES`] bytes in total (the
//! upgrade request included) until `hello` is accepted (see
//! [`PreAuthBudget`]). A client that stops
//! reading is cut off when one outbound frame cannot be written within
//! [`WsLimits::slow_consumer_timeout`].

use crate::dispatch::Outbound;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::stream::SplitStream;
use futures::{SinkExt, StreamExt};
use teumi_protocol::Frame;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{Response as HttpResponse, StatusCode};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::dispatch::{handle_frame, send, Backlog, ConnCtx, Flow, ServerState};

/// Pre-auth and back-pressure bounds for one WebSocket connection.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WsLimits {
    /// Time from TCP accept until `hello` must have been accepted.
    pub hello_deadline: Duration,
    /// Largest message accepted before the connection is authenticated.
    pub pre_auth_max_bytes: usize,
    /// Longest a single outbound frame may take to be written.
    pub slow_consumer_timeout: Duration,
    /// Most frames queued for one client and not yet written; past this the
    /// connection is closed, whatever the write timeout says (LG-f).
    pub max_backlog: usize,
}

impl WsLimits {
    pub(crate) const DEFAULT: Self = Self {
        hello_deadline: Duration::from_secs(10),
        pre_auth_max_bytes: 64 * 1024,
        slow_consumer_timeout: Duration::from_secs(30),
        max_backlog: 4096,
    };
}

/// Room for the HTTP upgrade request on top of
/// [`WsLimits::pre_auth_max_bytes`] in the pre-auth byte budget.
pub(crate) const PRE_AUTH_HANDSHAKE_BYTES: usize = 16 * 1024;

/// A stream that hands over at most `budget` bytes until it is lifted (S8).
///
/// tungstenite's message cap is fixed when the stream is accepted and
/// tokio-tungstenite offers no way to change it afterwards, so the large
/// post-auth cap (one snapshot rides one message) would also apply before
/// `hello`: an unauthenticated peer could make the server buffer a message
/// of that size before the read loop saw it. This wrapper sits under
/// tungstenite and counts the bytes read from the socket. Until
/// [`PreAuthLift::lift`] is called, each read is cut to what is left of the
/// budget and a read past it fails, so nothing above can buffer more than
/// the budget. Bytes a client sends right behind its `hello` are not lost:
/// they stay in the socket until the lift. Writes pass through.
struct PreAuthBudget<S> {
    inner: S,
    used: usize,
    budget: usize,
    lifted: Arc<AtomicBool>,
}

/// Lifts the budget of its [`PreAuthBudget`] (the connection authenticated).
#[derive(Clone)]
struct PreAuthLift(Arc<AtomicBool>);

impl PreAuthLift {
    fn lift(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl<S> PreAuthBudget<S> {
    fn new(inner: S, budget: usize) -> (Self, PreAuthLift) {
        let lifted = Arc::new(AtomicBool::new(false));
        let stream = Self {
            inner,
            used: 0,
            budget,
            lifted: Arc::clone(&lifted),
        };
        (stream, PreAuthLift(lifted))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PreAuthBudget<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.lifted.load(Ordering::Acquire) {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        let left = this.budget.saturating_sub(this.used);
        if left == 0 {
            return Poll::Ready(Err(std::io::Error::other(
                "pre-auth byte budget exhausted before hello",
            )));
        }
        // Read into a window no larger than what is left of the budget.
        let unfilled = buf.initialize_unfilled();
        let window = left.min(unfilled.len());
        let mut limited = ReadBuf::new(&mut unfilled[..window]);
        match Pin::new(&mut this.inner).poll_read(cx, &mut limited) {
            Poll::Ready(Ok(())) => {
                let read = limited.filled().len();
                this.used += read;
                buf.advance(read);
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PreAuthBudget<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Accept loop for one bound WebSocket listener. `trusted` reflects the
/// bind address (loopback = trusted, and not `--require-token`).
/// `allowed_origins` are the exact `Origin` values a browser upgrade may
/// present; an upgrade with any other `Origin` is refused with 403.
pub async fn run_ws_listener(
    listener: TcpListener,
    state: Arc<ServerState>,
    trusted: bool,
    allowed_origins: Arc<Vec<String>>,
) {
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            continue;
        };
        let state = Arc::clone(&state);
        let allowed_origins = Arc::clone(&allowed_origins);
        tokio::spawn(async move {
            let result =
                serve_ws_connection(stream, state, trusted, allowed_origins, WsLimits::DEFAULT)
                    .await;
            if let Err(e) = result {
                tracing::debug!(peer = %peer, error = %e, "websocket connection ended");
            }
        });
    }
}

/// Decide whether an upgrade request may proceed. No `Origin` header means a
/// non-browser client (TUI, CLI, mobile shell) and is allowed; a present
/// `Origin` must match the allowlist exactly.
// The Err type is fixed by tungstenite's handshake Callback, not chosen here.
#[allow(clippy::result_large_err)]
fn check_origin(request: &Request, allowed_origins: &[String]) -> Result<(), ErrorResponse> {
    let Some(origin) = request.headers().get("origin") else {
        return Ok(());
    };
    match origin.to_str() {
        Ok(value) if allowed_origins.iter().any(|allowed| allowed == value) => Ok(()),
        _ => {
            tracing::debug!("websocket upgrade refused: origin not allowed");
            Err(HttpResponse::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Some("origin not allowed".to_string()))
                .expect("static 403 response"))
        }
    }
}

async fn serve_ws_connection(
    stream: TcpStream,
    state: Arc<ServerState>,
    trusted: bool,
    allowed_origins: Arc<Vec<String>>,
    limits: WsLimits,
) -> anyhow::Result<()> {
    // The hello deadline runs from the TCP accept, so it also covers the
    // WebSocket upgrade itself.
    let hello_deadline = Instant::now() + limits.hello_deadline;

    // The default 64 MiB message cap is generous, but an explicit config
    // documents the dependency (a multi-MB snapshot rides one frame).
    // non_exhaustive: default-then-mutate (snapshot frames ride one WS
    // message; the default 64MiB cap rejects multi-MB sessions).
    // This config is fixed at accept time, so it cannot be the pre-auth
    // cap. Before `hello` the byte budget under the stream bounds what
    // tungstenite can buffer (see PreAuthBudget); the read loop's
    // per-message check stays as a second line.
    let (stream, pre_auth) = PreAuthBudget::new(
        stream,
        limits
            .pre_auth_max_bytes
            .saturating_add(PRE_AUTH_HANDSHAKE_BYTES),
    );
    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(256 * 1024 * 1024);
    config.max_frame_size = Some(16 * 1024 * 1024);
    #[allow(clippy::result_large_err)] // Err type fixed by tungstenite's Callback
    let origin_check = move |request: &Request, response: Response| {
        check_origin(request, &allowed_origins).map(|()| response)
    };
    let accept =
        tokio_tungstenite::accept_hdr_async_with_config(stream, origin_check, Some(config));
    let ws: WebSocketStream<PreAuthBudget<TcpStream>> =
        match tokio::time::timeout_at(hello_deadline, accept).await {
            Ok(ws) => ws?,
            Err(_) => anyhow::bail!("websocket upgrade exceeded the hello deadline"),
        };
    let (mut sink, mut source) = ws.split();

    // Single writer: dispatch replies and session fan-out frames queue
    // through this channel in order. A frame that cannot be written within
    // the slow-consumer timeout ends the writer, which ends the connection.
    let slow_consumer_timeout = limits.slow_consumer_timeout;
    // Queued-but-unwritten accounting: the enqueue side counts up, the
    // writer below counts down after each write attempt (LG-f).
    let backlog = Backlog::new(limits.max_backlog);
    let writer_backlog = Arc::clone(&backlog);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Outbound>();
    let mut writer = tokio::spawn(async move {
        while let Some(outbound) = out_rx.recv().await {
            // Broadcasts arrive pre-serialized (one JSON build shared by
            // every viewer); replies serialize here.
            let json = match outbound {
                Outbound::Reply(frame) => serde_json::to_string(&frame),
                Outbound::Live(live) => Ok(live.json.to_string()),
            };
            let sent = match json {
                Ok(json) => {
                    match tokio::time::timeout(
                        slow_consumer_timeout,
                        sink.send(Message::text(json)),
                    )
                    .await
                    {
                        Ok(Ok(())) => true,
                        Ok(Err(_)) => false,
                        Err(_) => {
                            tracing::debug!("websocket client too slow; closing connection");
                            false
                        }
                    }
                }
                Err(_) => false,
            };
            writer_backlog.written();
            if !sent {
                break;
            }
        }
    });
    // Aborting the writer drops the sink (and with it the socket) even when
    // the queue still holds frames: an overflowing client is not drained.
    let writer_abort = writer.abort_handle();

    let mut ctx = ConnCtx::with_backlog(out_tx.clone(), Arc::clone(&backlog));
    let mut flow = Flow::Continue;
    let mut writer_done = false;
    while flow == Flow::Continue {
        let next = tokio::select! {
            biased;
            _ = &mut writer => {
                writer_done = true;
                break;
            }
            _ = backlog.overflow().notified() => {
                writer_abort.abort();
                writer_done = true;
                break;
            }
            next = next_message(&mut source, ctx.authed, hello_deadline) => next,
        };
        let message = match next {
            Some(Ok(message)) => message,
            // Stream end, transport error, or no hello before the deadline.
            _ => break,
        };
        let text = match message {
            Message::Text(text) => {
                if !ctx.authed && text.len() > limits.pre_auth_max_bytes {
                    tracing::debug!(bytes = text.len(), "websocket: oversized pre-auth message");
                    break;
                }
                text.to_string()
            }
            Message::Binary(bytes) => {
                if !ctx.authed && bytes.len() > limits.pre_auth_max_bytes {
                    tracing::debug!(bytes = bytes.len(), "websocket: oversized pre-auth message");
                    break;
                }
                String::from_utf8_lossy(&bytes).into_owned()
            }
            Message::Close(_) => break,
            // Protocol-level pings/pongs are tungstenite's job.
            _ => continue,
        };
        match serde_json::from_str::<Frame>(&text) {
            Ok(frame) => {
                flow = handle_frame(&state, &mut ctx, trusted, frame).await;
                if ctx.authed {
                    // Authenticated: the next read may be a full-size message.
                    pre_auth.lift();
                }
            }
            Err(e) => {
                send(
                    &ctx,
                    Frame {
                        id: None,
                        session: None,
                        seq: 0,
                        role: None,
                        payload: teumi_protocol::Payload::Error {
                            message: format!("unparseable frame: {e}"),
                            kind: None,
                        },
                    },
                );
            }
        }
    }

    // Dropping ctx aborts the session fan-out pumps; the writer drains
    // what is already queued and exits when the channel closes. A writer
    // that already finished (slow consumer) is not awaited twice.
    drop(ctx);
    drop(out_tx);
    if !writer_done {
        let _ = writer.await;
    }
    Ok(())
}

/// Next inbound message. Before authentication the read is bounded by the
/// hello deadline; after it, reads wait as long as the client keeps the
/// connection open.
async fn next_message(
    source: &mut SplitStream<WebSocketStream<PreAuthBudget<TcpStream>>>,
    authed: bool,
    hello_deadline: Instant,
) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    if authed {
        return source.next().await;
    }
    match tokio::time::timeout_at(hello_deadline, source.next()).await {
        Ok(next) => next,
        Err(_) => {
            tracing::debug!("websocket: no hello before the deadline; closing");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teumi_protocol::Payload;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    fn test_state(dir: &std::path::Path) -> Arc<ServerState> {
        let store = teumi_store::JsonlSessionStore::new(dir.join("sessions"));
        Arc::new(ServerState {
            hub: crate::hub::SessionHub::empty(),
            store: Arc::new(store),
            devices_dir: dir.to_path_buf(),
            version: "test".into(),
            working_dir: dir.to_path_buf(),
            tasks: crate::tasks::TaskRegistry::new(),
            bridge_base: None,
            rc_keys: std::sync::Mutex::new(Default::default()),
            shared_pages: Default::default(),
            portal_exiting: Default::default(),
            rc_tunnels: std::sync::Mutex::new(Default::default()),
        })
    }

    /// Serve one accepted connection with `limits`; returns the listen
    /// address and the server task.
    async fn spawn_one(
        limits: WsLimits,
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve_ws_connection(stream, state, true, Arc::new(Vec::new()), limits).await
        });
        (addr, task, dir)
    }

    /// S8: before the lift the stream hands over the budget and not a byte
    /// more, however much the peer sent; after the lift the rest flows.
    #[tokio::test]
    async fn pre_auth_budget_caps_the_bytes_read_until_lifted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut peer, server) = tokio::io::duplex(1 << 20);
        peer.write_all(&vec![7u8; 300_000]).await.unwrap();
        let (mut stream, lift) = PreAuthBudget::new(server, 1000);
        let mut got = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        let error = loop {
            match stream.read(&mut chunk).await {
                Ok(read) => got.extend_from_slice(&chunk[..read]),
                Err(error) => break error,
            }
        };
        assert_eq!(got.len(), 1000, "exactly the budget is handed over");
        assert!(error.to_string().contains("pre-auth"), "{error}");

        lift.lift();
        drop(peer);
        stream.read_to_end(&mut got).await.unwrap();
        assert_eq!(got.len(), 300_000, "nothing is lost once lifted");
        assert!(got.iter().all(|byte| *byte == 7));
    }

    /// S8 end to end: an unauthenticated peer that starts a huge message is
    /// cut off once the byte budget is spent, long before the message ends
    /// (the post-auth cap would have let the server buffer all of it).
    #[tokio::test]
    async fn oversized_pre_auth_message_is_cut_off_before_it_is_buffered() {
        use tokio::io::AsyncWriteExt;
        let (addr, task, _dir) = spawn_one(WsLimits::DEFAULT).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        // One binary frame header announcing 64 MiB (masked, 64-bit length),
        // then payload bytes; the message never completes.
        let raw = client.get_mut();
        let tokio_tungstenite::MaybeTlsStream::Plain(raw) = raw else {
            panic!("plain tcp expected");
        };
        let mut header = vec![0x82u8, 0x80 | 127];
        header.extend_from_slice(&(64u64 << 20).to_be_bytes());
        header.extend_from_slice(&[0, 0, 0, 0]);
        raw.write_all(&header).await.unwrap();
        let block = vec![0u8; 64 * 1024];
        let mut sent = 0usize;
        // The server stops reading at the budget and closes; the writes
        // then fail (or the server task ends first).
        while sent < 8 << 20 && !task.is_finished() {
            if raw.write_all(&block).await.is_err() {
                break;
            }
            sent += block.len();
        }
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the server must close at the pre-auth budget")
            .unwrap();
        assert!(result.is_ok());
        assert!(
            sent < 8 << 20,
            "the server closed long before the 64 MiB message ended (sent {sent})"
        );
    }

    /// S8: a client that sends a large frame right behind its hello, without
    /// waiting for the reply, is still served (the budget only delays the
    /// bytes behind the hello until it is accepted).
    #[tokio::test]
    async fn a_large_frame_pipelined_behind_hello_is_served() {
        let (addr, _task, _dir) = spawn_one(WsLimits::DEFAULT).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let hello = Frame::request(
            1,
            Payload::Hello {
                client: "test".into(),
                protocol: teumi_protocol::PROTOCOL_VERSION,
                token: None,
            },
        );
        // An unparseable 1 MiB text message: answered with an Error frame.
        let big = "x".repeat(1 << 20);
        client
            .feed(WsMessage::text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        client.feed(WsMessage::text(big)).await.unwrap();
        client.flush().await.unwrap();
        let mut saw_error = false;
        for _ in 0..2 {
            let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("a reply")
                .expect("stream open")
                .unwrap();
            let frame: Frame = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if matches!(frame.payload, Payload::Error { .. }) {
                saw_error = true;
            }
        }
        assert!(saw_error, "the pipelined frame reached dispatch");
    }

    #[tokio::test]
    async fn silent_connection_is_dropped_at_hello_deadline() {
        let limits = WsLimits {
            hello_deadline: Duration::from_millis(300),
            ..WsLimits::DEFAULT
        };
        let (addr, task, _dir) = spawn_one(limits).await;
        // Complete the WebSocket upgrade, then send nothing.
        let (_client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("server must drop a silent connection within the deadline")
            .unwrap();
        assert!(result.is_ok(), "hello deadline ends the read loop cleanly");
    }

    #[tokio::test]
    async fn slow_consumer_is_cut_off() {
        let limits = WsLimits {
            slow_consumer_timeout: Duration::from_millis(200),
            ..WsLimits::DEFAULT
        };
        let (addr, task, _dir) = spawn_one(limits).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let hello = Frame::request(
            1,
            Payload::Hello {
                client: "test".into(),
                protocol: teumi_protocol::PROTOCOL_VERSION,
                token: None,
            },
        );
        client
            .send(WsMessage::text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        // Flood pings and never read the replies, so the server's writer
        // blocks on a full socket and must give up.
        let ping = serde_json::to_string(&Frame::request(2, Payload::Ping {})).unwrap();
        let flood = async {
            for _ in 0..200_000 {
                if client.send(WsMessage::text(ping.clone())).await.is_err() {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(15), flood)
            .await
            .ok();
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("server must cut off a client that stops reading")
            .unwrap();
        assert!(result.is_ok());
    }

    /// LG-f: a client that never reads is cut off by the backlog cap, long
    /// before the (here 60 s) write timeout would fire.
    #[tokio::test]
    async fn unread_client_is_cut_off_at_the_backlog_cap() {
        let limits = WsLimits {
            max_backlog: 64,
            slow_consumer_timeout: Duration::from_secs(60),
            ..WsLimits::DEFAULT
        };
        let (addr, task, _dir) = spawn_one(limits).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let hello = Frame::request(
            1,
            Payload::Hello {
                client: "test".into(),
                protocol: teumi_protocol::PROTOCOL_VERSION,
                token: None,
            },
        );
        client
            .send(WsMessage::text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        // Pings are answered with pongs that nobody reads: once the socket
        // buffers fill, replies queue on the server until the cap closes it.
        let ping = serde_json::to_string(&Frame::request(2, Payload::Ping {})).unwrap();
        let flood = async {
            loop {
                if client.send(WsMessage::text(ping.clone())).await.is_err() {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), flood)
            .await
            .ok();
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the backlog cap must close an unread connection")
            .unwrap();
        assert!(result.is_ok());
    }
}
