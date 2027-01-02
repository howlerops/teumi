//! Native transports: tokio-tungstenite over TCP for `ws://` and `wss://`,
//! and a Unix domain socket for `unix` targets (the terminal's local fast
//! path, same framing as crates/modron-tui/src/remote.rs: one JSON frame per
//! line). The WebSocket side answers protocol pings inline (tungstenite
//! surfaces them as messages; the server expects pongs) so the shared run
//! loop only ever sees text and close events.

use crate::client::{handshake_timeout, hello_frame, In, PortalSession};
use crate::error::ClientError;
use futures_util::{SinkExt, StreamExt};
use teumi_protocol::client::WelcomeInfo;
use teumi_protocol::{Frame, Payload, PROTOCOL_VERSION};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::header::{HeaderValue, COOKIE, ORIGIN};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};

/// Largest whole message accepted: the server sends a full snapshot in one
/// frame. Same limits as the desktop client (the retired desktop wire.rs), so a
/// session that opens on desktop opens here.
const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// One side of an established connection: what the shared run loop
/// drives.
pub(crate) enum Conn {
    Ws {
        sink: futures_util::stream::SplitSink<WsStream, WsMessage>,
        stream: futures_util::stream::SplitStream<WsStream>,
    },
    #[cfg(unix)]
    Unix {
        write: tokio::net::unix::OwnedWriteHalf,
        lines: tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    },
}

impl Conn {
    pub(crate) async fn send_text(&mut self, json: &str) -> Result<(), ClientError> {
        match self {
            Self::Ws { sink, .. } => sink
                .send(WsMessage::Text(json.into()))
                .await
                .map_err(|e| ClientError::Handshake(e.to_string())),
            #[cfg(unix)]
            Self::Unix { write, .. } => {
                use tokio::io::AsyncWriteExt;
                let framed = format!("{json}\n");
                write
                    .write_all(framed.as_bytes())
                    .await
                    .map_err(|e| ClientError::Handshake(e.to_string()))
            }
        }
    }

    pub(crate) async fn close(&mut self) {
        match self {
            Self::Ws { sink, .. } => {
                let _ = sink.send(WsMessage::Close(None)).await;
            }
            #[cfg(unix)]
            Self::Unix { write, .. } => {
                use tokio::io::AsyncWriteExt;
                let _ = write.shutdown().await;
            }
        }
    }

    /// Next inbound event, answering pings inline. `None` = the socket
    /// closed cleanly.
    pub(crate) async fn next_in(&mut self) -> Option<Result<In, ClientError>> {
        match self {
            Self::Ws { sink, stream } => loop {
                match stream.next().await? {
                    Ok(WsMessage::Text(json)) => return Some(Ok(In::Text(json.to_string()))),
                    Ok(WsMessage::Ping(data)) => {
                        let _ = sink.send(WsMessage::Pong(data)).await;
                    }
                    Ok(WsMessage::Close(_)) => return Some(Ok(In::Closed)),
                    Ok(_) => {}
                    Err(e) => return Some(Err(ClientError::Handshake(e.to_string()))),
                }
            },
            #[cfg(unix)]
            Self::Unix { lines, .. } => loop {
                match lines.next_line().await {
                    Ok(Some(line)) if line.trim().is_empty() => continue,
                    Ok(Some(line)) => return Some(Ok(In::Text(line))),
                    Ok(None) => return None,
                    Err(e) => return Some(Err(ClientError::Handshake(e.to_string()))),
                }
            },
        }
    }
}

/// Connect (WebSocket or Unix socket, by target) and run the hello/welcome
/// handshake. The caller wraps this in the connect deadline. Returns the
/// connection ready for the run loop plus the server's reported version.
pub(crate) async fn handshake(
    url: &str,
    token: Option<&str>,
    portal: Option<&PortalSession>,
) -> Result<(Conn, WelcomeInfo), ClientError> {
    match crate::client::unix_socket_path(url)? {
        Some(path) => unix_handshake(&path, token).await,
        None => ws_handshake(url, token, portal).await,
    }
}

/// Map the server's first frame to its welcome (version and project
/// commands), or the mismatch/refusal.
fn welcome_info(frame: Frame) -> Result<WelcomeInfo, ClientError> {
    match frame.payload {
        Payload::Welcome {
            server_version,
            protocol,
            commands,
            approval_mode,
            command_rows,
        } if protocol == PROTOCOL_VERSION => Ok(WelcomeInfo {
            server_version,
            commands: teumi_protocol::client::command_list(commands, command_rows),
            approval_mode,
        }),
        Payload::Welcome { protocol, .. } => Err(ClientError::ProtocolMismatch {
            server: protocol,
            client: PROTOCOL_VERSION,
        }),
        other => Err(ClientError::Handshake(format!(
            "expected welcome, got {other:?}"
        ))),
    }
}

#[cfg(unix)]
async fn unix_handshake(
    path: &std::path::Path,
    token: Option<&str>,
) -> Result<(Conn, WelcomeInfo), ClientError> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let stream = tokio::net::UnixStream::connect(path).await.map_err(|e| {
        ClientError::Connect(format!(
            "no server at {} ({e}); start one with: teumi serve",
            path.display()
        ))
    })?;
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let json =
        serde_json::to_string(&hello_frame(token)).map_err(|e| ClientError::Json(e.to_string()))?;
    write
        .write_all(format!("{json}\n").as_bytes())
        .await
        .map_err(|e| ClientError::Handshake(e.to_string()))?;
    // Undecodable lines before the welcome are skipped, as the TUI does.
    loop {
        match lines.next_line().await {
            Ok(Some(line)) if line.trim().is_empty() => continue,
            Ok(Some(line)) => match serde_json::from_str::<Frame>(&line) {
                Ok(frame) => {
                    let info = welcome_info(frame)?;
                    return Ok((Conn::Unix { write, lines }, info));
                }
                Err(_) => continue,
            },
            Ok(None) => {
                return Err(ClientError::Handshake("closed during handshake".into()));
            }
            Err(e) => return Err(ClientError::Handshake(e.to_string())),
        }
    }
}

#[cfg(not(unix))]
async fn unix_handshake(
    _path: &std::path::Path,
    _token: Option<&str>,
) -> Result<(Conn, WelcomeInfo), ClientError> {
    Err(ClientError::Connect(
        "unix sockets are not available on this platform".into(),
    ))
}

/// The upgrade request: for a portal's own socket, with the owner's sign-in
/// and the `Origin` the portal asks of whoever presents it.
fn upgrade(url: &str, portal: Option<&PortalSession>) -> Result<Request, ClientError> {
    let refused = |e: String| ClientError::Connect(e);
    let mut request = url
        .into_client_request()
        .map_err(|e| refused(e.to_string()))?;
    if let Some(portal) = portal.filter(|portal| portal.covers(url)) {
        let value = |text: &str| {
            HeaderValue::from_str(text).map_err(|_| refused("the sign-in is not valid".into()))
        };
        let mut cookie = value(&portal.cookie)?;
        cookie.set_sensitive(true);
        request.headers_mut().insert(COOKIE, cookie);
        request.headers_mut().insert(ORIGIN, value(&portal.origin)?);
    }
    Ok(request)
}

async fn ws_handshake(
    url: &str,
    token: Option<&str>,
    portal: Option<&PortalSession>,
) -> Result<(Conn, WelcomeInfo), ClientError> {
    // Limits are set explicitly (the tungstenite defaults are 64 MiB per
    // message); `connect` itself is bounded by the caller's connect deadline.
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_MESSAGE_BYTES);
    config.max_frame_size = Some(MAX_FRAME_BYTES);
    let (ws, _) = connect_async_with_config(upgrade(url, portal)?, Some(config), false)
        .await
        .map_err(|e| ClientError::Connect(e.to_string()))?;
    let (mut sink, mut stream) = ws.split();
    let json =
        serde_json::to_string(&hello_frame(token)).map_err(|e| ClientError::Json(e.to_string()))?;
    sink.send(WsMessage::Text(json.into()))
        .await
        .map_err(|e| ClientError::Handshake(e.to_string()))?;
    let msg = crate::client::with_timeout(handshake_timeout(), stream.next())
        .await
        .ok_or(ClientError::Timeout)?;
    let frame = match msg {
        Some(Ok(WsMessage::Text(json))) => {
            serde_json::from_str::<Frame>(&json).map_err(|e| ClientError::Json(e.to_string()))?
        }
        Some(Ok(_)) => return Err(ClientError::Handshake("expected a welcome frame".into())),
        Some(Err(e)) => return Err(ClientError::Handshake(e.to_string())),
        None => return Err(ClientError::Handshake("closed during handshake".into())),
    };
    let info = welcome_info(frame)?;
    Ok((Conn::Ws { sink, stream }, info))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn portal() -> PortalSession {
        PortalSession {
            origin: "https://bridge.example".into(),
            cookie: "modron_owner=c0ffee".into(),
        }
    }

    #[test]
    fn the_sign_in_goes_to_the_portal_it_is_from_and_nowhere_else() {
        let header = |url: &str| {
            let request = upgrade(url, Some(&portal())).unwrap();
            let text = |name| {
                let value = request.headers().get(name)?;
                Some(value.to_str().unwrap().to_string())
            };
            (text(COOKIE), text(ORIGIN))
        };
        assert_eq!(
            header("wss://bridge.example/ws/key"),
            (
                Some("modron_owner=c0ffee".into()),
                Some("https://bridge.example".into())
            )
        );
        for elsewhere in [
            "wss://evil.example/ws/key",
            "wss://bridge.example.evil.example/ws/key",
            "wss://bridge.example:8443/ws/key",
            "ws://bridge.example/ws/key",
            "wss://evil.example/?https://bridge.example",
        ] {
            assert_eq!(header(elsewhere), (None, None), "{elsewhere}");
        }
    }

    #[test]
    fn the_sign_in_is_not_printed() {
        assert!(!format!("{:?}", portal()).contains("c0ffee"));
        let options = crate::client::ConnectOptions {
            portal: Some(portal()),
            ..Default::default()
        };
        assert!(!format!("{options:?}").contains("c0ffee"));
    }
}
