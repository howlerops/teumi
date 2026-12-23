//! The older HTTP transport of MCP (2024-11-05, "HTTP+SSE"), client side:
//! what other tools' settings call `"type": "sse"`.
//!
//! One `GET` opens an event stream that stays open. Its first event names the
//! address that messages are posted to, and every reply comes back on the
//! stream. A server ends a stream that was idle: the next request then opens a
//! new one, and shakes hands again.

use crate::http::{find_reply, into_result, transport_error, HttpLink, SseParser};
use crate::MAX_LINE_BYTES;
use anyhow::anyhow;
use reqwest::header::{HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

pub(crate) struct SseLink {
    /// The client, the address of the stream, the headers and the sign-in.
    http: HttpLink,
    stream: Option<Stream>,
    /// The handshake is done: a new stream needs one of its own.
    met: bool,
    next_id: u64,
}

struct Stream {
    response: reqwest::Response,
    parser: SseParser,
    events: VecDeque<String>,
    /// Where messages go.
    post: reqwest::Url,
}

impl Stream {
    /// The next event's data; `None` when the server ended the stream.
    async fn next(&mut self, method: &str) -> anyhow::Result<Option<String>> {
        let mut read = 0;
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            let chunk = self.response.chunk().await;
            let Some(chunk) = chunk.map_err(|e| transport_error(method, e))? else {
                return Ok(None);
            };
            read += chunk.len();
            if read > MAX_LINE_BYTES {
                return Err(anyhow!(
                    "MCP event stream exceeds {MAX_LINE_BYTES} bytes - refusing to buffer more"
                ));
            }
            self.events.extend(self.parser.feed(&chunk));
        }
    }
}

/// How one exchange ended without a reply.
enum Lost {
    /// The server did not take the message: it can be sent again.
    Unsent(anyhow::Error),
    Failed(anyhow::Error),
}

impl SseLink {
    pub(crate) fn new(http: HttpLink) -> Self {
        Self {
            http,
            stream: None,
            met: false,
            next_id: 0,
        }
    }

    pub(crate) async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let deadline = Instant::now() + timeout;
        let mut again = true;
        loop {
            if self.stream.is_none() {
                self.open(method, deadline).await?;
                if self.met && method != "initialize" {
                    self.greet(deadline).await?;
                }
            }
            match self.exchange(method, &params, deadline).await {
                Ok(result) => {
                    self.met |= method == "initialize";
                    return Ok(result);
                }
                Err(Lost::Unsent(error)) if again && self.met => {
                    tracing::info!(method, %error, "MCP event stream is gone; opening a new one");
                    self.stream = None;
                    again = false;
                }
                Err(Lost::Unsent(error) | Lost::Failed(error)) => {
                    // What is left on it belongs to no request.
                    self.stream = None;
                    return Err(error);
                }
            }
        }
    }

    /// Fire-and-forget notification; failures are logged, as on stdio.
    pub(crate) async fn notify(&mut self, method: &str, params: Value, timeout: Duration) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let deadline = Instant::now() + timeout;
        if let Err(Lost::Unsent(e) | Lost::Failed(e)) = self.post(method, &message, deadline).await
        {
            tracing::warn!(error = %e, "failed to send MCP notification");
        }
    }

    async fn greet(&mut self, deadline: Instant) -> anyhow::Result<()> {
        let params = self.http.init_params.clone();
        match self.exchange("initialize", &params, deadline).await {
            Ok(_) => {}
            Err(Lost::Unsent(error) | Lost::Failed(error)) => {
                self.stream = None;
                return Err(error);
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        self.notify("notifications/initialized", json!({}), left)
            .await;
        Ok(())
    }

    /// Opens the stream and reads where messages go.
    async fn open(&mut self, method: &str, deadline: Instant) -> anyhow::Result<()> {
        let mut headers = self.http.headers.clone();
        headers.remove(CONTENT_TYPE);
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        let url = self.http.url.clone();
        let get = || self.http.client.get(url.clone()).headers(headers.clone());
        let late = |_| anyhow!("timed out waiting for the MCP server's event stream");
        let response = tokio::time::timeout_at(deadline, self.http.authorized(method, get));
        let response = response.await.map_err(late)??;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!(
                "MCP server returned HTTP {status} for its event stream"
            ));
        }
        let mut stream = Stream {
            response,
            parser: SseParser::default(),
            events: VecDeque::new(),
            post: url.clone(),
        };
        let first = tokio::time::timeout_at(deadline, stream.next(method));
        let first = first.await.map_err(late)??;
        let first = first.ok_or_else(|| anyhow!("MCP server closed its event stream at once"))?;
        let post = url
            .join(first.trim())
            .map_err(|_| anyhow!("MCP server named no address for messages"))?;
        // The sign-in goes along: to this server and to no other.
        if post.origin() != url.origin() {
            return Err(anyhow!(
                "MCP server wants its messages sent to another server"
            ));
        }
        stream.post = post;
        self.stream = Some(stream);
        Ok(())
    }

    async fn post(&self, method: &str, message: &Value, deadline: Instant) -> Result<(), Lost> {
        let Some(stream) = &self.stream else {
            return Err(Lost::Unsent(anyhow!("the MCP event stream is closed")));
        };
        let body = message.to_string();
        let send = || {
            let post = self.http.client.post(stream.post.clone());
            post.headers(self.http.headers.clone()).body(body.clone())
        };
        let sent = tokio::time::timeout_at(deadline, self.http.authorized(method, send)).await;
        let response = match sent {
            Err(_) => {
                return Err(Lost::Failed(anyhow!(
                    "timed out waiting for `{method}` response"
                )))
            }
            Ok(sent) => sent.map_err(Lost::Failed)?,
        };
        let status = response.status();
        match status.is_success() {
            true => Ok(()),
            // An address of a stream that ended is refused.
            false => Err(Lost::Unsent(anyhow!(
                "MCP server returned HTTP {status} for `{method}`"
            ))),
        }
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: &Value,
        deadline: Instant,
    ) -> Result<Value, Lost> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.post(method, &message, deadline).await?;
        let Some(stream) = &mut self.stream else {
            return Err(Lost::Unsent(anyhow!("the MCP event stream is closed")));
        };
        loop {
            let event = tokio::time::timeout_at(deadline, stream.next(method)).await;
            let event = event
                .map_err(|_| anyhow!("timed out waiting for `{method}` response"))
                .and_then(|event| event)
                .map_err(Lost::Failed)?;
            let Some(event) = event else {
                // It may have done the work: not sent again.
                return Err(Lost::Failed(anyhow!(
                    "MCP server closed the event stream before answering `{method}`"
                )));
            };
            let reply = serde_json::from_str::<Value>(&event).ok();
            if let Some(reply) = reply.and_then(|value| find_reply(&value, id)) {
                return into_result(&reply).map_err(Lost::Failed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{McpServerHandle, NeedsSignIn};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Default)]
    struct Fake {
        /// The open stream, and how many there have been.
        stream: Option<TcpStream>,
        opened: usize,
        methods: Vec<String>,
    }

    type Shared = Arc<Mutex<Fake>>;

    async fn serve(end_after: &'static str, endpoint: &'static str) -> (String, Shared) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sse", listener.local_addr().unwrap());
        let fake = Shared::default();
        let shared = Arc::clone(&fake);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(answer(socket, Arc::clone(&shared), end_after, endpoint));
            }
        });
        (url, fake)
    }

    async fn answer(socket: TcpStream, fake: Shared, end_after: &str, endpoint: &str) {
        let mut socket = BufReader::new(socket);
        let (mut head, mut length) = (String::new(), 0);
        loop {
            let mut line = String::new();
            if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        if head.starts_with("GET") {
            let n = {
                let mut fake = fake.lock().unwrap();
                fake.opened += 1;
                fake.opened
            };
            let text = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: endpoint\r\n\
                 data: {endpoint}?s={n}\r\n\r\n"
            );
            socket.write_all(text.as_bytes()).await.unwrap();
            fake.lock().unwrap().stream = Some(socket.into_inner());
            return;
        }
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.unwrap();
        let message: Value = serde_json::from_slice(&body).unwrap();
        let method = message["method"].as_str().unwrap().to_string();
        let stream = {
            let mut fake = fake.lock().unwrap();
            let now = head.contains(&format!("?s={} ", fake.opened));
            fake.methods.push(method.clone());
            now.then(|| fake.stream.take()).flatten()
        };
        let status = if stream.is_some() {
            "202 Accepted"
        } else {
            "404 Not Found"
        };
        let text = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        socket.write_all(text.as_bytes()).await.unwrap();
        let Some(mut stream) = stream else { return };
        let result = match method.as_str() {
            "tools/list" => json!({"tools": [{"name": "add"}]}),
            "tools/call" => json!({"content": [{"type": "text", "text": "added"}]}),
            _ => json!({"protocolVersion": "2024-11-05"}),
        };
        if let Some(id) = message.get("id") {
            let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
            let text = format!(": ping\n\nevent: message\ndata: {reply}\n\n");
            stream.write_all(text.as_bytes()).await.unwrap();
        }
        // Dropping it ends the stream, as a server does with an idle one.
        if method != end_after {
            fake.lock().unwrap().stream = Some(stream);
        }
    }

    #[tokio::test]
    async fn an_older_server_is_used_and_a_stream_that_ended_opened_again() {
        let (url, fake) = serve("tools/list", "/messages").await;
        let connected = McpServerHandle::connect_sse_signed_in("old", &url, &[], None).await;
        let (handle, tools) = connected.unwrap();
        assert_eq!(tools[0].name, "add");
        let mut handle = handle.lock().await;
        for _ in 0..2 {
            let done = handle.call_tool("add", json!({})).await.unwrap();
            assert_eq!(done.content, "added");
        }
        let fake = fake.lock().unwrap();
        assert_eq!(fake.opened, 2);
        let calls = fake.methods.iter().filter(|m| *m == "tools/call").count();
        assert_eq!(calls, 3, "refused once: {:?}", fake.methods);
    }

    #[tokio::test]
    async fn messages_go_to_the_same_server_only() {
        let (url, fake) = serve("", "https://elsewhere.test/messages").await;
        let connected = McpServerHandle::connect_sse_signed_in("old", &url, &[], None).await;
        let error = connected.err().unwrap();
        assert!(error.to_string().contains("another server"), "{error}");
        assert!(!error.is::<NeedsSignIn>());
        assert!(fake.lock().unwrap().methods.is_empty());
    }
}
