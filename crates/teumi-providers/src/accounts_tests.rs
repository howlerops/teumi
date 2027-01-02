use super::*;
use std::collections::VecDeque;
use teumi_core::{AccountSeen, Message, RunPlace, StopReason, Usage};

/// A provider that answers, or fails, as it was told to, and then answers.
#[derive(Default)]
struct Scripted {
    script: Mutex<VecDeque<Result<&'static str>>>,
    asked: Mutex<u32>,
}

impl Scripted {
    fn then(&self, step: Result<&'static str>) -> &Self {
        self.script.lock().unwrap().push_back(step);
        self
    }

    fn fails(&self, message: &str) -> &Self {
        self.then(Err(failure(message)))
    }

    fn asked(&self) -> u32 {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

fn failure(message: &str) -> Error {
    Error::Provider {
        provider: "openai-compat".into(),
        message: message.into(),
    }
}

#[async_trait]
impl ModelProvider for Scripted {
    fn id(&self) -> &str {
        "scripted"
    }

    async fn turn(&self, _req: Arc<TurnRequest>) -> Result<TurnResponse> {
        *self.asked.lock().unwrap() += 1;
        let step = self.script.lock().unwrap().pop_front();
        step.unwrap_or(Ok("fine")).map(|text| TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        })
    }

    async fn turn_streaming(
        &self,
        req: Arc<TurnRequest>,
        tx: UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        // A failure that comes late has shown half an answer.
        let late = self.script.lock().unwrap().front().is_some_and(|step| {
            matches!(step, Err(Error::Provider { message, .. }) if !message.starts_with("HTTP"))
        });
        if late {
            let _ = tx.send(StreamDelta::Text("half".into()));
        }
        let answer = self.turn(req).await?;
        let _ = tx.send(StreamDelta::Text(answer.text.clone()));
        Ok(answer)
    }
}

struct Lab {
    _dir: tempfile::TempDir,
    accounts: Vec<Arc<Scripted>>,
    provider: AccountsProvider,
    waits: Arc<Mutex<Vec<u64>>>,
}

/// `OpenAI` keys `a`, `b`, ...; waits are noted, and take no time.
fn lab(ids: &[&str]) -> Lab {
    let dir = tempfile::tempdir().unwrap();
    let accounts: Vec<Arc<Scripted>> = ids.iter().map(|_| Arc::default()).collect();
    let (provider, waits) = over(dir.path(), ids, &accounts);
    Lab {
        _dir: dir,
        accounts,
        provider,
        waits,
    }
}

fn over(
    dir: &std::path::Path,
    ids: &[&str],
    accounts: &[Arc<Scripted>],
) -> (AccountsProvider, Arc<Mutex<Vec<u64>>>) {
    let slot = |(id, provider): (&&str, &Arc<Scripted>)| Slot {
        id: id.to_string(),
        provider: Arc::clone(provider) as Arc<dyn ModelProvider>,
    };
    let slots: Vec<Slot> = ids.iter().zip(accounts).map(slot).collect();
    let waits: Arc<Mutex<Vec<u64>>> = Arc::default();
    let noted = Arc::clone(&waits);
    let first = slots[0].clone();
    let source = Source::Keys(slots);
    let mut provider =
        AccountsProvider::new("openai-compat", Kind::Key, Store::at(dir), first, source);
    provider.delay = Arc::new(move |wait| {
        noted.lock().unwrap().push(wait.as_secs());
        Box::pin(async {})
    });
    (provider, waits)
}

fn request(talk: &str, turns: u32) -> Arc<TurnRequest> {
    asks("m", talk, turns)
}

fn asks(model: &str, talk: &str, turns: u32) -> Arc<TurnRequest> {
    Arc::new(TurnRequest {
        model: model.into(),
        system: String::new(),
        messages: vec![Message::user(talk)],
        tools: vec![],
        max_tokens: 16,
        effort: None,
        reasoning_summary: false,
        uncached_tail: 0,
        place: Some(RunPlace {
            prompt: talk.into(),
            turns,
            sent_on: None,
        }),
    })
}

impl Lab {
    /// Asks, and says what came of it and which accounts were asked how often.
    async fn ask(&self, req: Arc<TurnRequest>) -> (Result<String>, Vec<u32>) {
        let answer = self.provider.turn(req).await.map(|answer| answer.text);
        (answer, self.accounts.iter().map(|a| a.asked()).collect())
    }

    async fn asked(&self, req: Arc<TurnRequest>) -> Vec<u32> {
        let (answer, asked) = self.ask(req).await;
        answer.unwrap();
        asked
    }

    /// The marks are old: as if their time had passed.
    fn time_passes(&self) {
        std::fs::remove_file(self._dir.path().join("limits.json")).unwrap();
    }
}

const USED_UP: &str =
    "HTTP 429 Too Many Requests: The usage limit has been reached [retry-after=5400s]";

#[test]
fn what_is_about_the_account_is_told_from_the_rest() {
    let of = |message: &str| refusal(&failure(message)).map(|r| (r.why, r.secs, r.at_once));
    let used_up = |secs, at_once| Some((Why::UsedUp, secs, at_once));
    for (message, expected) in [
        (USED_UP, used_up(Some(5400), true)),
        ("HTTP 429 Too Many Requests: The usage limit has been reached", used_up(None, true)),
        // OpenAI with no money left, and its limit per minute.
        ("HTTP 429 Too Many Requests: You exceeded your current quota", used_up(None, true)),
        ("HTTP 429 Too Many Requests: Rate limit reached for m. Please try again in 6.2s.", used_up(Some(7), false)),
        ("HTTP 429 Too Many Requests: Rate limit reached. Please try again in 1h2m3s", used_up(Some(3723), true)),
        // Google calls a limit per minute a quota too, but says how long.
        ("HTTP 429 Too Many Requests: You exceeded your current quota. Please retry in 37.5s.", used_up(Some(38), false)),
        ("HTTP 429 Too Many Requests: slow down", used_up(None, false)),
        ("HTTP 429 Too Many Requests: Insufficient balance or no resource package", used_up(None, true)),
        ("HTTP 402 Payment Required: Insufficient credits", used_up(None, true)),
        ("HTTP 400 Bad Request: Your credit balance is too low", used_up(None, true)),
        // The end of a stream that had begun.
        ("You've hit your usage limit", used_up(None, true)),
        ("HTTP 401 Unauthorized: token expired", Some((Why::SignIn, None, true))),
        ("not signed in: the stored ChatGPT sign-in was removed", Some((Why::SignIn, None, true))),
        ("HTTP 403 Forbidden: no", Some((Why::NotAllowed, None, true))),
        ("HTTP 404 Not Found: The model `m` does not exist or you do not have access to it", Some((Why::NotAllowed, None, true))),
        ("HTTP 400 Bad Request: The 'm' model is not supported when using Codex with a ChatGPT account.", Some((Why::NotAllowed, None, true))),
        // The same for every account.
        ("HTTP 400 Bad Request: prompt is too long", None),
        ("HTTP 500 Internal Server Error: oops", None),
        ("HTTP 503 Service Unavailable: busy", None),
        ("HTTP 529 : overloaded", None),
        ("timeout: no response headers", None),
        ("connection error: refused", None),
        ("incomplete stream: ended before completion", None),
    ] {
        assert_eq!(of(message), expected, "{message}");
    }
    // About the request, and not about what the account may use.
    for request in [
        "HTTP 400 Bad Request: 'temperature' is not supported with this model.",
        "HTTP 400 Bad Request: Unsupported value: 'xhigh' is not supported with the 'm' model",
    ] {
        assert!(of(request).is_none(), "{request}");
    }
    let plan = "HTTP 400 Bad Request: The 'm' model is not supported when using Codex";
    assert_eq!(of(plan), Some((Why::NotAllowed, None, true)));
    let renewal = format!("{NOT_RENEWED}: HTTP 503");
    assert_eq!(of(&renewal), Some((Why::NotRenewed, None, true)));
    assert!(refusal(&Error::Config("a".into(), "b".into())).is_none());
}

#[tokio::test]
async fn a_used_up_account_is_left_for_the_next_one_until_its_limit_ends() {
    let lab = lab(&["a", "b"]);
    lab.accounts[0].fails(USED_UP);
    assert_eq!(lab.asked(request("t", 0)).await, [1, 1]);
    assert!(lab.waits.lock().unwrap().is_empty(), "nobody waited");
    // The next turns do not ask the first one again, nor do other chats.
    assert_eq!(lab.asked(request("t", 1)).await, [0, 1]);
    assert_eq!(lab.asked(request("other", 0)).await, [0, 1]);

    // Its limit has ended: the run goes on where it is, the next message of
    // the user goes to the first one.
    lab.time_passes();
    assert_eq!(lab.asked(request("t", 2)).await, [0, 1]);
    assert_eq!(lab.asked(request("t", 0)).await, [1, 0]);
    assert_eq!(lab.asked(request("t", 1)).await, [1, 0]);
}

#[tokio::test]
async fn a_short_limit_is_waited_out_first() {
    let lab = lab(&["a", "b"]);
    lab.accounts[0].fails("HTTP 429 Too Many Requests: slow down [retry-after=5s]");
    assert_eq!(lab.asked(request("t", 0)).await, [2, 0]);
    assert_eq!(lab.waits.lock().unwrap().len(), 1);
    // One that does not end is left all the same, but not for long.
    for _ in 0..20 {
        lab.accounts[0].fails("HTTP 429 Too Many Requests: slow down");
    }
    assert_eq!(lab.asked(request("t", 1)).await, [5, 1]);
}

#[tokio::test]
async fn a_server_that_fails_is_asked_again_and_nobody_else() {
    let lab = lab(&["a", "b"]);
    for _ in 0..5 {
        lab.accounts[0].fails("HTTP 503 Service Unavailable: busy");
    }
    let (answer, asked) = lab.ask(request("t", 0)).await;
    assert!(answer.is_err());
    assert_eq!(asked, [5, 0]);
    lab.accounts[0].fails("HTTP 400 Bad Request: prompt is too long");
    assert_eq!(lab.ask(request("t", 0)).await.1, [1, 0]);
}

#[tokio::test]
async fn a_refused_key_goes_to_the_next_and_all_refused_say_why() {
    let lab = lab(&["a", "b", "c"]);
    lab.accounts[0].fails("HTTP 401 Unauthorized: bad key");
    lab.accounts[1].fails(USED_UP);
    assert_eq!(lab.asked(request("t", 0)).await, [1, 1, 1]);

    // With all of them out, the limit is what is told, with its end.
    lab.accounts[2].fails("HTTP 401 Unauthorized: bad key too");
    let (answer, asked) = lab.ask(request("t", 1)).await;
    assert_eq!(asked, [0, 0, 1]);
    let text = answer.unwrap_err().to_string();
    assert!(text.contains("key 2 is used up until"), "{text}");
    assert!(text.contains("key 3 was not accepted"), "{text}");
    assert!(teumi_core::retry_after_seconds(&text).is_some(), "{text}");
    lab.accounts[1].fails(USED_UP);
    let (answer, asked) = lab.ask(request("t", 1)).await;
    assert_eq!(asked, [0, 1, 0], "the one that ends first");
    let text = match answer.unwrap_err() {
        Error::Provider { message, .. } => message,
        other => panic!("{other}"),
    };
    let left = teumi_core::retry_after_seconds(&text).unwrap();
    assert!((5390..=5400).contains(&left), "{text}");
    assert!(lab.waits.lock().unwrap().is_empty(), "no wait for hours");
}

#[tokio::test]
async fn the_soonest_end_of_all_is_told() {
    let lab = lab(&["a", "b"]);
    lab.accounts[0].fails("HTTP 429 : usage limit [retry-after=9000s]");
    lab.accounts[1].fails("HTTP 429 : usage limit [retry-after=1200s]");
    let (answer, _) = lab.ask(request("t", 0)).await;
    let text = answer.unwrap_err().to_string();
    let left = teumi_core::retry_after_seconds(&text).unwrap();
    assert!((1190..=1200).contains(&left), "{text}");
}

#[tokio::test]
async fn a_limit_is_for_its_model_alone() {
    let lab = lab(&["a", "b"]);
    lab.accounts[0].fails(USED_UP);
    assert_eq!(lab.asked(asks("big", "t", 0)).await, [1, 1]);
    assert_eq!(lab.asked(asks("small", "helper", 0)).await, [1, 0]);
}

#[tokio::test]
async fn every_window_knows_what_one_was_told() {
    let dir = tempfile::tempdir().unwrap();
    let accounts: Vec<Arc<Scripted>> = vec![Arc::default(), Arc::default()];
    let one = over(dir.path(), &["a", "b"], &accounts).0;
    let other = over(dir.path(), &["a", "b"], &accounts).0;
    accounts[0].fails(USED_UP);
    one.turn(request("t", 0)).await.unwrap();
    assert_eq!(accounts[0].asked(), 1);
    other.turn(request("u", 0)).await.unwrap();
    assert_eq!(accounts[0].asked(), 0);
}

#[tokio::test]
async fn a_move_is_told_once_and_half_an_answer_is_taken_back() {
    let lab = lab(&["a", "b"]);
    lab.accounts[0].fails("You've hit your usage limit");
    let mut seen = AccountSeen::default();
    let mut shown = Vec::new();
    for turns in 0..3 {
        let (tx, mut rx) = unbounded_channel();
        let answer = lab.provider.turn_streaming(request("t", turns), tx).await;
        assert_eq!(answer.unwrap().text, "fine");
        while let Ok(delta) = rx.try_recv() {
            match &delta {
                StreamDelta::Text(text) => shown.push(text.clone()),
                StreamDelta::Retrying { .. } => shown.push("taken back".into()),
                _ => shown.extend(seen.line(&delta)),
            }
        }
    }
    assert_eq!(
        shown,
        [
            "half",
            "taken back",
            "OpenAI / ChatGPT: key 1 is used up, going on with key 2",
            "fine",
            "fine",
            "fine"
        ]
    );
}

#[tokio::test]
async fn one_account_is_asked_as_it_always_was() {
    let lab = lab(&["a"]);
    for _ in 0..2 {
        lab.accounts[0].fails(USED_UP);
    }
    let (tx, mut rx) = unbounded_channel();
    lab.provider
        .turn_streaming(request("t", 0), tx)
        .await
        .unwrap();
    assert_eq!(lab.accounts[0].asked(), 3);
    assert_eq!(lab.waits.lock().unwrap().len(), 2);
    let mut kinds = Vec::new();
    while let Ok(delta) = rx.try_recv() {
        kinds.push(matches!(delta, StreamDelta::Retrying { .. }));
        assert!(!matches!(delta, StreamDelta::Account { .. }));
    }
    assert_eq!(kinds, [true, true, false]);
    let files = std::fs::read_dir(lab._dir.path()).unwrap().count();
    assert_eq!(files, 0, "nothing is written");
}
