//! The browser sign-in to an HTTP MCP server, against a local stand-in that
//! plays the MCP server, its authorization server and the browser.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use teumi_mcp::oauth::{SignIn, TokenStore};
use teumi_mcp::{McpServerHandle, NeedsSignIn};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the stand-in saw, and the token it takes now.
#[derive(Default)]
struct Seen {
    good: String,
    challenge: String,
    forms: Vec<HashMap<String, String>>,
}

fn pairs(query: &str) -> HashMap<String, String> {
    let url = reqwest::Url::parse(&format!("http://x/?{query}")).unwrap();
    url.query_pairs().into_owned().collect()
}

async fn request(socket: &mut TcpStream) -> Option<(String, String)> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&data).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head.lines().find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.parse::<usize>().ok())?
            });
            if body.len() >= length.unwrap_or(0) {
                return Some((head.to_string(), body.to_string()));
            }
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..n]);
    }
}

async fn serve(mut socket: TcpStream, base: String, seen: Arc<Mutex<Seen>>) {
    let Some((head, body)) = request(&mut socket).await else {
        return;
    };
    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut extra = String::new();
    let (status, answer): (&str, Value) = match path.as_str() {
        "/mcp" => {
            let good = format!("bearer {}", seen.lock().unwrap().good);
            let ask: Value = serde_json::from_str(&body).unwrap();
            if head
                .to_lowercase()
                .contains(&format!("authorization: {good}\r\n"))
                || head
                    .to_lowercase()
                    .ends_with(&format!("authorization: {good}"))
            {
                let result = match ask["method"].as_str() {
                    Some("initialize") => json!({"protocolVersion": "2025-06-18"}),
                    Some("tools/list") => json!({"tools": [
                        {"name": "find", "description": "d", "inputSchema": {"type": "object"}}
                    ]}),
                    _ => json!({"content": [{"type": "text", "text": "found"}]}),
                };
                (
                    "200 OK",
                    json!({"jsonrpc": "2.0", "id": ask["id"], "result": result}),
                )
            } else {
                extra = format!("WWW-Authenticate: Bearer resource_metadata=\"{base}/meta\"\r\n");
                ("401 Unauthorized", json!({}))
            }
        }
        "/meta" => (
            "200 OK",
            json!({"authorization_servers": [format!("{base}/tenant")], "scopes_supported": ["read", "write"]}),
        ),
        "/.well-known/oauth-authorization-server/tenant" => (
            "200 OK",
            json!({
                "authorization_endpoint": format!("{base}/ask"),
                "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register"),
                "code_challenge_methods_supported": ["S256"],
            }),
        ),
        "/register" => {
            let ask: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(ask["token_endpoint_auth_method"], "none");
            ("201 Created", json!({"client_id": "teumi-1"}))
        }
        "/token" => {
            let form = pairs(&body);
            let mut seen = seen.lock().unwrap();
            let answer = match form["grant_type"].as_str() {
                "authorization_code" => {
                    assert_eq!(form["code"], "the-code");
                    let verifier = Some(form["code_verifier"].as_str());
                    let (_, challenge) = teumi_core::auth::oauth::pkce_pair(verifier).unwrap();
                    assert_eq!(
                        challenge, seen.challenge,
                        "the code belongs to this sign-in"
                    );
                    seen.good = "first".into();
                    json!({"access_token": "first", "refresh_token": "r1", "expires_in": 3600})
                }
                _ if form["refresh_token"] == "r1" => {
                    seen.good = "second".into();
                    json!({"access_token": "second", "expires_in": 3600})
                }
                _ => json!({}),
            };
            seen.forms.push(form);
            ("200 OK", answer)
        }
        _ => ("404 Not Found", json!({})),
    };
    let answer = answer.to_string();
    let _ = socket
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .as_bytes(),
        )
        .await;
}

#[tokio::test]
async fn a_browser_sign_in_opens_the_server_and_renews_itself() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    seen.lock().unwrap().good = "nobody has this".into();
    tokio::spawn({
        let (base, seen) = (base.clone(), Arc::clone(&seen));
        async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, base.clone(), Arc::clone(&seen)));
            }
        }
    });
    let url = format!("{base}/mcp");
    let dir = std::env::temp_dir().join(format!("teumi-sign-in-{}", std::process::id()));
    let store = TokenStore::new(&dir);
    let connect =
        || McpServerHandle::connect_http_signed_in("tracker", &url, &[], Some(store.clone()));

    let error = connect().await.err().expect("no sign-in yet");
    assert!(error.is::<NeedsSignIn>(), "{error}");
    assert!(error.to_string().contains("/mcp login tracker"));

    let sign_in = SignIn::start("tracker", &url, None).await.unwrap();
    let asked = pairs(sign_in.open.split_once('?').unwrap().1);
    assert!(sign_in.open.starts_with(&format!("{base}/ask?")));
    assert_eq!(asked["client_id"], "teumi-1");
    assert_eq!(asked["scope"], "read write");
    assert_eq!(asked["resource"], url);
    assert_eq!(asked["code_challenge_method"], "S256");
    seen.lock().unwrap().challenge = asked["code_challenge"].clone();
    // The browser comes back; first somebody else's answer, which is ignored.
    let finish = tokio::spawn({
        let store = store.clone();
        async move { sign_in.finish(&store, false).await }
    });
    let browser = reqwest::Client::builder().no_proxy().build().unwrap();
    for (state, code) in [
        ("stranger", "stolen"),
        (asked["state"].as_str(), "the-code"),
    ] {
        let back = format!("{}?code={code}&state={state}", asked["redirect_uri"]);
        while browser.get(&back).send().await.is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    finish.await.unwrap().unwrap();

    let (handle, tools) = connect().await.unwrap();
    assert_eq!(tools[0].name, "find");
    // The server ends the token early: it is renewed on the way.
    seen.lock().unwrap().good = "not first any more".into();
    let found = handle.lock().await.call_tool("find", json!({})).await;
    assert_eq!(found.unwrap().content, "found");
    assert_eq!(store.load("tracker", &url).unwrap().access_token, "second");
    let forms = seen.lock().unwrap().forms.clone();
    assert_eq!(forms.len(), 2);
    assert_eq!(forms[1]["client_id"], "teumi-1");

    // Nothing renews it a second time: the user has to sign in again.
    seen.lock().unwrap().good = "gone".into();
    store
        .save(
            "tracker",
            &teumi_mcp::oauth::Tokens {
                refresh_token: Some("old".into()),
                ..store.load("tracker", &url).unwrap()
            },
        )
        .unwrap();
    assert!(connect().await.err().unwrap().is::<NeedsSignIn>());
    std::fs::remove_dir_all(dir).unwrap();
}
