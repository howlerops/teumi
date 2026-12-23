//! `/cloud` against a stand-in for the bridge.

mod common;

use common::{spawn_server, spawn_server_with, text_turn, WsClient};
use serde_json::{json, Value};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};
use teumi_core::SessionId;
use teumi_protocol::Payload;
use teumi_server::cloud::{HandoffControl, HandoffStep};
use teumi_server::serve::wait_until_idle;

const REPO: &str = "teumi-test-nobody/app";

/// Notes `METHOD path` and the body of every request, and answers with what
/// `answers` gives for it.
struct Bridge {
    base: String,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

fn bridge(answers: impl Fn(&str) -> (u16, Value) + Send + 'static) -> Bridge {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("ws://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut head, mut line) = (Vec::new(), String::new());
            while stream.read_line(&mut line).unwrap() > 2 {
                head.push(std::mem::take(&mut line).to_ascii_lowercase());
            }
            assert!(head
                .iter()
                .any(|h| h.trim() == "authorization: bearer host"));
            let length = head
                .iter()
                .find_map(|h| h.strip_prefix("content-length: ")?.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let request = head[0].trim_end_matches(" http/1.1\r\n").to_string();
            let (status, answer) = answers(&request);
            let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
            log.lock().unwrap().push((request, body));
            let answer = answer.to_string();
            write!(
                stream.get_mut(),
                "HTTP/1.1 {status} x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .unwrap();
        }
    });
    Bridge { base, seen }
}

impl Bridge {
    fn requests(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

fn run(state: &str, session: Option<SessionId>) -> Value {
    json!({
        "id": "0a1b2c3d-0000-4000-8000-000000000000", "repo": REPO, "branch": "main",
        "state": state, "reason": (state == "failed").then_some("no room"),
        "created_at": "2026-12-23T01:02:03Z", "session_url": "https://bridge.test/s/k",
        "session_id": session, "title": "Fix the login",
    })
}

fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "{args:?}: {done:?}");
}

/// Makes `dir` a clone of a GitHub repository, which is `hub` in truth; anyone
/// can read it when `public`.
fn clone_of_github(dir: &Path, hub: &Path, public: bool) {
    let path = hub.display().to_string();
    git(hub, &["init", "-q", "--bare"]);
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let ssh = format!("git@github.com:{REPO}.git");
    git(dir, &["remote", "add", "origin", &ssh]);
    git(dir, &["config", &format!("url.{path}.insteadOf"), &ssh]);
    let nowhere = format!("{path}-not-there");
    let open = if public { &path } else { &nowhere };
    let key = format!("url.{open}/.insteadOf");
    git(
        dir,
        &["config", &key, &format!("https://github.com/{REPO}.git")],
    );
    git(dir, &["push", "-q", "origin", "main"]);
}

struct Cloud {
    server: common::TestServer,
    client: WsClient,
    session: SessionId,
    _hub: tempfile::TempDir,
}

impl Cloud {
    async fn new(bridge: &Bridge, public: bool, steps: &Arc<Mutex<Vec<HandoffStep>>>) -> Self {
        std::env::set_var("TEUMI_HOST_TOKEN", "host");
        let (base, steps) = (bridge.base.clone(), Arc::clone(steps));
        let control = HandoffControl(Arc::new(move |step, id, _| {
            steps.lock().unwrap().push(step.clone());
            Ok(match step {
                HandoffStep::Export => format!("refs/heads/modron/handoff/{id}"),
                _ => "2 files changed".into(),
            })
        }));
        let server = spawn_server_with(vec![], 0, |options| {
            options.bridge_base = Some(base);
            options.handoff_control = Some(control);
        })
        .await;
        let hub = tempfile::tempdir().unwrap();
        clone_of_github(server.dir.path(), hub.path(), public);
        // The server keeps its sessions in the same folder.
        let ignored = server.dir.path().join(".git/info/exclude");
        std::fs::write(ignored, "*\n!new.txt\n").unwrap();
        let mut client = WsClient::connect(server.addr).await;
        client.send(Payload::NewSession { title: None }).await;
        let made = client
            .recv_until(|p| matches!(p, Payload::Note { .. }))
            .await;
        Self {
            server,
            client,
            session: made.session.unwrap(),
            _hub: hub,
        }
    }

    /// The last answer to `/cloud <text>`: what it says, and whether it did it.
    async fn ask(&mut self, text: &str) -> (bool, String) {
        self.client
            .send(Payload::Cloud {
                session_id: Some(self.session),
                text: text.into(),
            })
            .await;
        loop {
            let frame = self
                .client
                .recv_until(|p| matches!(p, Payload::Note { .. } | Payload::Error { .. }))
                .await;
            match frame.payload {
                // Said on the way.
                Payload::Note { text } if text.contains("then starting") => {}
                Payload::Note { text } if text.starts_with("stopping") => {}
                Payload::Note { text } => return (true, text),
                Payload::Error { message, .. } => return (false, message),
                _ => unreachable!(),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_a_schedule_and_the_page() {
    let bridge = bridge(|request| match request {
        "get /api/host/runs" => (
            200,
            json!({ "runs": [run("running", None)], "schedules": [{
                "id": "ff00aa11", "repo": REPO, "task": "check the build",
                "next_at": "2026-12-24T16:00:00Z", "every_minutes": 1440, "problem": "no account",
            }] }),
        ),
        "post /api/host/runs" => (201, run("starting", None)),
        "post /api/host/schedules" => (201, json!({})),
        "delete /api/host/schedules/ff00aa11" => (204, Value::Null),
        _ => (404, Value::Null),
    });
    let steps = Arc::default();
    let mut cloud = Cloud::new(&bridge, false, &steps).await;

    let (ok, said) = cloud.ask("fix the login").await;
    assert!(ok && said.contains("0a1b2c3d is starting"), "{said}");
    assert!(!said.contains("does not see"), "{said}");
    let sent = json!({ "repo": REPO, "branch": "main", "task": "fix the login" });
    assert_eq!(bridge.requests(), [("post /api/host/runs".into(), sent)]);

    std::fs::write(cloud.server.dir.path().join("new.txt"), "x").unwrap();
    let (ok, said) = cloud.ask("schedule every 2h check the build").await;
    assert!(ok && said.contains("every 120 min"), "{said}");
    assert!(
        said.contains("does not see your uncommitted changes"),
        "{said}"
    );
    let (_, sent) = bridge.requests().remove(0);
    assert_eq!(sent["every_minutes"], 120);
    assert_eq!(sent["task"], "check the build");
    let (ok, said) = cloud.ask("schedule off ff").await;
    assert!(ok && said == "off: check the build", "{said}");
    bridge.requests();

    cloud
        .client
        .send(Payload::PageReq {
            session_id: None,
            page: teumi_protocol::PageKind::Cloud,
        })
        .await;
    let page = cloud
        .client
        .recv_until(|p| matches!(p, Payload::Page { .. }))
        .await;
    let Payload::Page { text, .. } = page.payload else {
        unreachable!()
    };
    for part in [
        "0a1b2c3d  running",
        "Fix the login",
        "https://bridge.test/s/k",
        "ff00aa11",
        "every day",
        "no account",
    ] {
        assert!(text.contains(part), "{part} is not in {text}");
    }

    let (ok, said) = cloud.ask("move the button").await;
    assert!(!ok && said.contains("/cloud task <task>"), "{said}");
    assert!(steps.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_goes_out_and_comes_back_and_stays_when_refused() {
    let session = Arc::new(Mutex::new(None));
    let known = Arc::clone(&session);
    let room = Arc::new(Mutex::new(false));
    let has_room = Arc::clone(&room);
    let bridge = bridge(move |request| {
        let (id, room) = (*known.lock().unwrap(), *has_room.lock().unwrap());
        match request {
            "get /api/host/runs" => (200, json!({ "runs": [run("running", id)] })),
            "post /api/host/runs" if room => (201, run("starting", None)),
            "post /api/host/runs" => (201, run("failed", None)),
            r if r.ends_with("/stop") => (200, run("stopped", id)),
            _ => (404, Value::Null),
        }
    });
    let steps = Arc::default();
    let mut cloud = Cloud::new(&bridge, false, &steps).await;
    let took = || std::mem::take(&mut *steps.lock().unwrap());

    let (ok, said) = cloud.ask("move: go on").await;
    assert!(
        !ok && said.contains("no room") && said.contains("stays here"),
        "{said}"
    );
    assert_eq!(took(), [HandoffStep::Export, HandoffStep::Reclaim]);
    let (ok, said) = cloud.ask("back").await;
    assert!(!ok && said.contains("not in the cloud"), "{said}");
    assert!(took().is_empty());

    *room.lock().unwrap() = true;
    bridge.requests();
    let (ok, said) = cloud.ask("move: go on").await;
    assert!(ok && said.contains("in the cloud now"), "{said}");
    assert_eq!(took(), [HandoffStep::Export]);
    let sent = bridge.requests().pop().unwrap().1;
    assert_eq!(
        sent["handoff_ref"],
        format!("modron/handoff/{}", cloud.session)
    );
    assert_eq!(sent["task"], "go on");

    *session.lock().unwrap() = Some(cloud.session);
    let (ok, said) = cloud.ask("back").await;
    assert!(
        ok && said == "the session is back; 2 files changed",
        "{said}"
    );
    assert_eq!(took(), [HandoffStep::Import]);
    let asked: Vec<String> = bridge.requests().into_iter().map(|(r, _)| r).collect();
    assert!(
        asked.last().unwrap().ends_with("/stop"),
        "stopped first: {asked:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_public_repository_is_asked_about_first() {
    let bridge = bridge(|_| (201, run("starting", None)));
    let steps = Arc::default();
    let mut cloud = Cloud::new(&bridge, true, &steps).await;
    for text in ["fix it", "schedule daily 9:00 x", "move"] {
        let (ok, said) = cloud.ask(text).await;
        assert!(!ok && said.contains("is public"), "{text}: {said}");
    }
    assert!(bridge.requests().is_empty() && steps.lock().unwrap().is_empty());
    assert!(cloud.ask("--public fix it").await.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_ends_when_it_is_done_and_not_before() {
    let server = spawn_server(vec![text_turn("done")], 1200).await;
    let mut client = WsClient::connect(server.addr).await;
    client
        .send(Payload::Submit {
            session_id: None,
            task: "work".into(),
            attachments: Vec::new(),
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::Event { .. }))
        .await;
    // The model answers after 1.2 s.
    let limit = std::time::Duration::from_millis(300);
    let since = std::time::Instant::now();
    wait_until_idle(&server.server.state, Some(limit)).await;
    assert!(since.elapsed().as_millis() > 1200, "{:?}", since.elapsed());
    let never = wait_until_idle(&server.server.state, None);
    assert!(tokio::time::timeout(limit, never).await.is_err());
}
