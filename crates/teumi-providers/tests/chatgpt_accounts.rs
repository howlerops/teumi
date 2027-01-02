//! Several ChatGPT sign-ins against a stand-in for OpenAI's two hosts: real
//! requests over HTTP, made-up tokens in a home of its own. One test, since
//! the home and the address are variables of the process.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use teumi_core::accounts::{self, Store, Why, CHATGPT};
use teumi_core::auth::oauth::{base64url_nopad, chatgpt::ChatGptAuth};
use teumi_core::{Message, ModelProvider, Role, RunPlace, TurnRequest};

/// What the stand-in does with a token.
#[derive(Clone, Copy, PartialEq)]
enum State {
    Good,
    UsedUp,
    Expired,
}

#[derive(Default)]
struct OpenAi {
    tokens: HashMap<String, State>,
    /// Refresh token to the access token it gives.
    grants: HashMap<String, String>,
    /// The account header and the body of each request for an answer.
    asked: Vec<(String, Value)>,
    refreshed: Vec<String>,
    /// No token is renewed: a fault of the server.
    down: bool,
}

type Shared = Arc<Mutex<OpenAi>>;

fn serve(shared: Shared) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || answer(socket.unwrap(), &shared));
        }
    });
    address
}

fn answer(mut socket: std::net::TcpStream, shared: &Shared) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        let n = socket.read(&mut chunk).unwrap();
        raw.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = header(head, "content-length").map_or(0, |v| v.parse().unwrap());
        if body.len() >= length {
            break (head.to_string(), body.to_string());
        }
    };
    let mut openai = shared.lock().unwrap();
    let (status, kind, body) = if head.starts_with("POST /oauth/token") {
        let spent = body
            .split('&')
            .find_map(|p| p.strip_prefix("refresh_token="));
        let spent = spent.unwrap().to_string();
        // A refresh token works once.
        let grant = openai.grants.remove(&spent);
        openai.refreshed.push(spent.clone());
        match grant {
            _ if openai.down => (503, "text/plain", "try later".into()),
            Some(access) => {
                openai.tokens.insert(access.clone(), State::Good);
                let body = json!({"access_token": access, "refresh_token": format!("{spent}x")});
                (200, "application/json", body.to_string())
            }
            None => (
                400,
                "application/json",
                r#"{"error":"invalid_grant"}"#.into(),
            ),
        }
    } else {
        assert!(
            head.starts_with("POST /backend-api/codex/responses"),
            "{head}"
        );
        let token = header(&head, "authorization")
            .unwrap()
            .replace("Bearer ", "");
        let account = header(&head, "chatgpt-account-id").unwrap();
        openai
            .asked
            .push((account.clone(), serde_json::from_str(&body).unwrap()));
        match openai.tokens.get(&token) {
            Some(State::Good) => (200, "text/event-stream", stream(&account)),
            Some(State::UsedUp) => (
                429,
                "application/json",
                r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":5400}}"#.into(),
            ),
            _ => (401, "application/json", r#"{"error":{"message":"expired"}}"#.into()),
        }
    };
    let _ = write!(
        socket,
        "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// An answer with reasoning that only `account` can read.
fn stream(account: &str) -> String {
    let events = [
        json!({"type": "response.output_item.done", "output_index": 0, "item":
            {"type": "reasoning", "id": "r", "encrypted_content": format!("of {account}")}}),
        json!({"type": "response.output_text.delta", "delta": format!("from {account}")}),
        json!({"type": "response.completed", "response":
            {"usage": {"input_tokens": 5, "output_tokens": 1}}}),
    ];
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

fn token(user: &str, round: u32) -> String {
    let claims = json!({
        "https://api.openai.com/auth": {"chatgpt_user_id": user},
        "https://api.openai.com/profile": {"email": format!("{user}@example.com")},
        "round": round,
    });
    format!("h.{}.s", base64url_nopad(claims.to_string().as_bytes()))
}

fn sign_in(user: &str) -> ChatGptAuth {
    ChatGptAuth {
        access_token: token(user, 1),
        refresh_token: Some(format!("rt-{user}")),
        account_id: format!("acc-{user}"),
    }
}

/// A chat that goes on: the answers so far are in it.
struct Chat {
    provider: Arc<dyn ModelProvider>,
    messages: Vec<Message>,
}

impl Chat {
    async fn says(&mut self, text: &str) -> Result<String, String> {
        self.messages.push(Message::user(text));
        self.goes_on(0).await
    }

    async fn goes_on(&mut self, turns: u32) -> Result<String, String> {
        let req = TurnRequest {
            model: "gpt-6.2-sol".into(),
            system: "s".into(),
            messages: self.messages.clone(),
            tools: vec![],
            max_tokens: 0,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: Some(RunPlace {
                prompt: "p".into(),
                turns,
                sent_on: None,
            }),
        };
        let answer = self.provider.turn(Arc::new(req)).await;
        let answer = answer.map_err(|e| e.to_string())?;
        let mut message = Message::user(answer.text.clone());
        message.role = Role::Assistant;
        message.provider_blocks = answer.provider_blocks;
        self.messages.push(message);
        Ok(answer.text)
    }
}

/// The reasoning in the newest request.
fn reasoning(shared: &Shared) -> Vec<String> {
    let openai = shared.lock().unwrap();
    let input = openai.asked.last().unwrap().1["input"].clone();
    let items = input.as_array().unwrap().iter();
    items
        .filter_map(|item| item["encrypted_content"].as_str())
        .map(String::from)
        .collect()
}

fn no_env(_: &str) -> Option<String> {
    None
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_ins_take_turns_in_their_order() {
    let home = tempfile::tempdir().unwrap();
    let shared: Shared = Arc::default();
    std::env::set_var("HOME", home.path());
    std::env::set_var("TEUMI_TEST_CHATGPT", serve(Arc::clone(&shared)));
    let set = |user: &str, round, state| {
        let mut openai = shared.lock().unwrap();
        openai.tokens.insert(token(user, round), state);
    };
    let accounts_asked = || -> Vec<String> {
        let asked = std::mem::take(&mut shared.lock().unwrap().asked);
        asked.into_iter().map(|(account, _)| account).collect()
    };
    let store = Store::open().unwrap();
    store.sign_in(&sign_in("ann"), None).unwrap();
    set("ann", 1, State::Good);
    let build =
        || accounts::Store::open().map(|_| teumi_providers::accounts::build(CHATGPT, no_env));
    let mut chat = Chat {
        provider: build().unwrap().unwrap(),
        messages: Vec::new(),
    };
    assert_eq!(chat.says("one").await.unwrap(), "from acc-ann");

    // A second one is taken up by a provider that is there already.
    store.add(&sign_in("ben"), None).unwrap();
    set("ben", 1, State::Good);
    set("ann", 1, State::UsedUp);
    assert_eq!(chat.says("two").await.unwrap(), "from acc-ben");
    assert!(reasoning(&shared).is_empty(), "ben cannot read ann's");
    assert_eq!(accounts_asked(), ["acc-ann", "acc-ann", "acc-ben"]);
    let rows = accounts::rows(CHATGPT);
    assert!(rows[0].state.starts_with("used up until "), "{rows:?}");
    assert_eq!((rows[1].state.as_str(), rows[1].in_use), ("in use", true));

    // Its own reasoning goes back to it.
    assert_eq!(chat.goes_on(1).await.unwrap(), "from acc-ben");
    assert_eq!(reasoning(&shared), ["of acc-ben"]);

    // The first one's limit has ended (the user put it first again): it gets
    // its own reasoning, and none of the other's.
    set("ann", 1, State::Good);
    store.make_first(1).unwrap();
    assert_eq!(chat.goes_on(2).await.unwrap(), "from acc-ben", "in a run");
    assert_eq!(chat.says("three").await.unwrap(), "from acc-ann");
    assert_eq!(reasoning(&shared), ["of acc-ann"]);

    // An expired token is renewed in its own file, in two windows at once with
    // one refresh.
    store.make_first(2).unwrap();
    set("ben", 1, State::Expired);
    let grants = HashMap::from([("rt-ben".to_string(), token("ben", 2))]);
    shared.lock().unwrap().grants = grants;
    accounts_asked();
    let mut other = Chat {
        provider: build().unwrap().unwrap(),
        messages: Vec::new(),
    };
    let (one, two) = tokio::join!(chat.says("four"), other.says("hello"));
    assert_eq!(
        (one.unwrap(), two.unwrap()),
        ("from acc-ben".into(), "from acc-ben".into())
    );
    assert_eq!(shared.lock().unwrap().refreshed, ["rt-ben"]);
    let saved = store.sign_ins();
    assert_eq!(saved[0].auth.access_token, token("ben", 2));
    assert_eq!(saved[0].auth.refresh_token.as_deref(), Some("rt-benx"));
    assert_eq!(saved[1].auth, sign_in("ann"), "the other file is as it was");

    // A sign-in that is dead for good: the other one goes on, and after a new
    // sign-in it is back.
    set("ben", 2, State::Expired);
    accounts_asked();
    assert_eq!(chat.says("five").await.unwrap(), "from acc-ann");
    assert_eq!(accounts_asked(), ["acc-ben", "acc-ann"]);
    assert_eq!(accounts::rows(CHATGPT)[0].out, Some(Why::SignIn));
    assert_eq!(chat.says("six").await.unwrap(), "from acc-ann");
    assert_eq!(accounts_asked(), ["acc-ann"]);
    set("ben", 3, State::Good);
    let mut again = sign_in("ben");
    again.access_token = token("ben", 3);
    assert!(store.sign_in(&again, None).unwrap().renewed);
    assert_eq!(chat.says("seven").await.unwrap(), "from acc-ben");

    // Signed out of the one in use: the rest goes on, and with one left all is
    // as with one.
    store.remove(1).unwrap();
    accounts_asked();
    assert_eq!(chat.says("eight").await.unwrap(), "from acc-ann");
    assert_eq!(accounts_asked(), ["acc-ann"]);

    // A window that knew one sign-in alone, which was replaced elsewhere.
    let mut idle = Chat {
        provider: build().unwrap().unwrap(),
        messages: Vec::new(),
    };
    store.add(&sign_in("cat"), None).unwrap();
    set("cat", 1, State::Good);
    store.remove(1).unwrap();
    assert_eq!(idle.says("hello").await.unwrap(), "from acc-cat");

    // OpenAI cannot renew a token just now: the other one goes on, and the
    // sign-in counts as good.
    store.add(&sign_in("dan"), None).unwrap();
    set("dan", 1, State::Good);
    set("cat", 1, State::Expired);
    shared.lock().unwrap().down = true;
    assert_eq!(idle.says("again").await.unwrap(), "from acc-dan");
    let row = accounts::rows(CHATGPT).remove(0);
    assert_eq!(row.out, Some(Why::NotRenewed), "{row:?}");
}
