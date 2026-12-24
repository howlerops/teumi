//! The model a user picked, the model the app names and the model a request
//! goes to, compared through the real `teumi serve`, the real client core and
//! a stand-in model server that writes down every request. No provider is
//! contacted: each one's base URL points at the stand-in, with a made-up key.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use teumi_mobile_core::view::{StatusKind, MODEL_AUTO_LABEL};
use teumi_mobile_core::{ConfigPatch, ConnectionState, RemoteClient, ViewModelSnapshot};
use teumi_types::Phase;

const WAIT: Duration = Duration::from_secs(30);

/// One request as the stand-in saw it: the provider (the base URL's path)
/// and the model in the body.
type Sent = (String, String);

/// A model server that answers `ok` to everything, and does what a task says:
/// see [`answer`].
struct StandIn {
    url: String,
    sent: Arc<Mutex<Vec<Sent>>>,
    /// Providers that refuse the key.
    refuse: Arc<Mutex<BTreeSet<String>>>,
}

impl StandIn {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let sent: Arc<Mutex<Vec<Sent>>> = Arc::default();
        let refuse: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let (log, refused) = (Arc::clone(&sent), Arc::clone(&refuse));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, refused) = (Arc::clone(&log), Arc::clone(&refused));
                std::thread::spawn(move || {
                    let _ = serve_one(stream, &log, &refused);
                });
            }
        });
        Self { url, sent, refuse }
    }

    fn take(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }
}

fn serve_one(
    mut stream: TcpStream,
    log: &Mutex<Vec<Sent>>,
    refused: &Mutex<BTreeSet<String>>,
) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let (head, mut body) = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break (
                String::from_utf8_lossy(&raw[..at]).into_owned(),
                raw[at + 4..].to_vec(),
            );
        }
    };
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    while body.len() < length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let path = head.split_whitespace().nth(1).unwrap_or_default();
    let provider = path.split('/').nth(1).unwrap_or_default().to_string();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let model = body["model"].as_str().unwrap_or_default().to_string();
    log.lock().unwrap().push((provider.clone(), model));
    // Long enough for the client to be seen while the model answers.
    let slow = body["messages"].to_string().contains("SLOW");
    std::thread::sleep(Duration::from_millis(if slow { 1500 } else { 200 }));
    let (status, reply) = if refused.lock().unwrap().contains(&provider) {
        (
            "401 Unauthorized",
            serde_json::json!({"error": {"message": "invalid api key", "code": "invalid_api_key"}}),
        )
    } else {
        ("200 OK", answer(&body))
    };
    let reply = reply.to_string();
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

/// `ok`, unless the newest message is a task that says `CALL <tool> <json>`:
/// then that tool call.
fn answer(body: &serde_json::Value) -> serde_json::Value {
    let last = body["messages"].as_array().and_then(|m| m.last());
    let text = last
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].to_string())
        .unwrap_or_default();
    let message = match text.split_once("CALL ") {
        Some((_, call)) => {
            let call: String = serde_json::from_str(&format!("\"{call}")).unwrap_or_default();
            let (tool, args) = call.split_once(' ').unwrap_or((&call, "{}"));
            serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call-1",
                    "type": "function",
                    "function": {"name": tool, "arguments": args.trim()},
                }],
            })
        }
        None => serde_json::json!({"role": "assistant", "content": "ok"}),
    };
    let finish = if message["tool_calls"].is_array() {
        "tool_calls"
    } else {
        "stop"
    };
    serde_json::json!({
        "id": "x",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11},
    })
}

/// A Teumi of its own: home, work folder, config and a model server.
struct Rig {
    dir: tempfile::TempDir,
    models: StandIn,
    keys: Vec<&'static str>,
}

/// Which variables make a provider usable, and send it to the stand-in.
const PROVIDERS: [(&str, &str, &str); 3] = [
    ("google", "GEMINI_API_KEY", "GOOGLE_BASE_URL"),
    ("zai", "ZAI_API_KEY", "ZAI_BASE_URL"),
    ("openai-compat", "OPENAI_API_KEY", "OPENAI_BASE_URL"),
];

impl Rig {
    fn new(keys: &[&'static str], config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        std::fs::create_dir_all(dir.path().join("home/.config/teumi")).unwrap();
        std::fs::write(dir.path().join("home/.config/teumi/config.toml"), config).unwrap();
        Self {
            dir,
            models: StandIn::start(),
            keys: keys.to_vec(),
        }
    }

    fn serve(&self, args: &[&str]) -> Served<'_> {
        // Its socket only, never a port that was free a moment ago: while
        // another test starts a program, that port still takes connections,
        // or somebody else has it by the time the server wants it.
        let socket = self.dir.path().join("s.sock");
        let _ = std::fs::remove_file(&socket);
        let home = self.dir.path().join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
        // Nothing of the machine's own: no real key can be read or used.
        command.env_clear();
        for name in ["PATH", "TMPDIR", "SystemRoot"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        for (provider, key, base) in PROVIDERS {
            if self.keys.contains(&provider) {
                command
                    .env(key, "made-up")
                    .env(base, format!("{}/{provider}", self.models.url));
            }
        }
        let log = std::fs::File::create(self.log()).unwrap();
        let child = command
            .current_dir(self.dir.path().join("work"))
            .env("HOME", &home)
            // Not where config.toml is read from: whatever the app saves
            // must land in the file the next start reads (on a Mac the
            // system's own config folder is another one too).
            .env("XDG_CONFIG_HOME", home.join("elsewhere"))
            .args(args)
            .args(["serve", "--listen", "disabled", "--socket"])
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let end = Instant::now() + WAIT;
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < end, "no server: {}", self.read_log());
            std::thread::sleep(Duration::from_millis(30));
        }
        Served {
            rig: self,
            child,
            url: format!("unix:{}", socket.display()),
            app: None,
        }
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("serve.log")
    }

    fn read_log(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }
}

struct Served<'a> {
    rig: &'a Rig,
    child: Child,
    url: String,
    app: Option<RemoteClient>,
}

impl Drop for Served<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What the bar said while the task ran and after it, and what was sent.
#[derive(Debug)]
struct Asked {
    /// The bar before the task: the model it promises.
    before: String,
    running: Vec<String>,
    after: String,
    sent: Vec<String>,
}

fn bar(s: &ViewModelSnapshot) -> String {
    let model = s
        .status_parts
        .iter()
        .find(|p| p.kind == StatusKind::Model)
        .map(|p| p.text.clone())
        .unwrap_or_default();
    format!("{}/{model}", s.shown_provider)
}

impl Served<'_> {
    /// A fresh window: a client that is connected and has no session yet.
    fn window(&self) -> RemoteClient {
        let client = RemoteClient::connect(&self.url, None).unwrap();
        wait(&client, "connection", |s| {
            s.connection == ConnectionState::Connected
        });
        client
    }

    fn app(&self) -> &RemoteClient {
        self.app.as_ref().expect("a window")
    }

    /// Start a session as `/new` does and open it in a fresh window.
    fn new_session(&mut self) -> uuid::Uuid {
        let window = self.window();
        window.new_session(None).unwrap();
        let id = wait(&window, "new session", |s| s.session_id.is_some());
        let id = id.session_id.unwrap();
        self.open(id);
        id
    }

    /// Open a session in a fresh window; the snapshot brings its model.
    fn open(&mut self, id: uuid::Uuid) {
        let window = self.window();
        window.attach(id, 0).unwrap();
        wait(&window, "session", |s| !s.model.is_empty());
        self.app = Some(window);
    }

    /// Pick a model as the picker and `/model` do.
    fn pick(&self, model: &str) {
        self.app().select_model(model).unwrap();
        wait(self.app(), "the pick", |s| s.model == model);
    }

    fn agent(&self, name: &str) {
        self.app().set_persona(name).unwrap();
        wait(self.app(), "the agent", |s| {
            s.persona.as_deref().unwrap_or_default() == name
        });
    }

    fn ask(&self, task: &str) -> Asked {
        let client = self.app();
        client.clear_local_error();
        self.rig.models.take();
        let before = client.state();
        client.send_message(task).unwrap();
        let mut running: Vec<String> = Vec::new();
        let end = Instant::now() + WAIT;
        let mut started = false;
        loop {
            let now = client.state();
            if now.running {
                started = true;
                let shown = bar(&now);
                if running.last() != Some(&shown)
                    && !self.rig.models.sent.lock().unwrap().is_empty()
                {
                    running.push(shown);
                }
            } else if started || now.last_error.is_some() {
                break;
            }
            assert!(
                Instant::now() < end,
                "never finished: {}",
                self.rig.read_log()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        Asked {
            before: bar(&before),
            running,
            after: bar(&client.state()),
            sent: self
                .rig
                .models
                .take()
                .into_iter()
                .map(|(provider, model)| format!("{provider}/{model}"))
                .collect(),
        }
    }
}

fn wait(
    client: &RemoteClient,
    what: &str,
    done: impl Fn(&ViewModelSnapshot) -> bool,
) -> ViewModelSnapshot {
    let end = Instant::now() + WAIT;
    loop {
        let now = client.state();
        if done(&now) {
            return now;
        }
        assert!(
            Instant::now() < end,
            "no {what}: {:?} {:?}",
            now.connection,
            now.last_error
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The bar's model without its provider.
fn name(shown: &str) -> &str {
    shown.split_once('/').map_or(shown, |(_, model)| model)
}

impl Asked {
    /// The picked model was named before, while and after it answered, and
    /// every request went to it.
    #[track_caller]
    fn all(&self, want: &str) {
        assert_eq!(self.before, want, "before: {self:?}");
        assert!(!self.running.is_empty(), "never seen running: {self:?}");
        assert!(self.running.iter().all(|m| m == want), "running: {self:?}");
        assert_eq!(self.after, want, "after: {self:?}");
        assert!(!self.sent.is_empty(), "nothing sent: {self:?}");
        assert!(self.sent.iter().all(|m| m == want), "sent: {self:?}");
    }

    /// No model was promised, and the one that answered was named meanwhile.
    #[track_caller]
    fn routed(&self) {
        assert_eq!(name(&self.before), MODEL_AUTO_LABEL, "before: {self:?}");
        assert_eq!(name(&self.after), MODEL_AUTO_LABEL, "after: {self:?}");
        let sent = self.sent.last().expect("a request");
        let shown = self.running.last().expect("seen running");
        assert_eq!(name(shown), name(sent), "{self:?}");
    }
}

const BOTH: [&str; 2] = ["google", "zai"];
const SAVED_CHEAP: &str = "default_model = \"glm-5.3-flash\"\ndefault_provider = \"zai\"\n";

/// Nothing was chosen: pair mode's lead answers, and the bar names it (it
/// named the first provider's best model, whoever answered). With pair mode
/// off the router picks per turn, and the bar says so.
#[test]
fn with_nothing_chosen_the_bar_names_the_lead_or_says_the_router_picks() {
    let rig = Rig::new(&BOTH, "");
    let mut s = rig.serve(&[]);
    s.new_session();
    s.ask("say hi").all("google/gemini-4-carbon");
    drop(s);

    let mut s = rig.serve(&["--no-pair"]);
    s.new_session();
    s.ask("say hi").routed();
    s.ask("implement a parser").routed();
    assert_eq!(s.app().state().model, "auto", "the welcome and settings");
    s.pick("glm-5.3-flash");
    s.ask("implement a parser").all("zai/glm-5.3-flash");
}

/// `--model` and a saved default answer every turn, with or without a
/// partner beside them, cheap or not.
#[test]
fn a_chosen_model_answers_every_turn() {
    let rig = Rig::new(&BOTH, "");
    for args in [
        &["--model", "glm-5.4"][..],
        &["--model", "glm-5.4", "--no-pair"],
    ] {
        let mut s = rig.serve(args);
        s.new_session();
        s.ask("say hi").all("zai/glm-5.4");
    }
    let mut s = rig.serve(&["--model", "glm-5.3-flash"]);
    s.new_session();
    s.ask("implement a parser").all("zai/glm-5.3-flash");
    drop(s);

    let saved = Rig::new(&BOTH, SAVED_CHEAP);
    let mut s = saved.serve(&[]);
    s.new_session();
    s.ask("implement a parser").all("zai/glm-5.3-flash");
    drop(s);

    // The flag wins over the config's lead; the lead wins over a default.
    let lead = "default_model = \"glm-5.4\"\n[pair]\nlead = \"gemini-4-carbon\"\n";
    let lead = Rig::new(&BOTH, lead);
    let mut s = lead.serve(&[]);
    s.new_session();
    s.ask("say hi").all("google/gemini-4-carbon");
    drop(s);
    let mut s = lead.serve(&["--model", "glm-5.4"]);
    s.new_session();
    s.ask("say hi").all("zai/glm-5.4");
    drop(s);

    // Routing asked for beside a default stays routing, and says so.
    let routed = Rig::new(
        &BOTH,
        &format!("{SAVED_CHEAP}[router]\nmode = \"heuristic\"\n"),
    );
    let mut s = routed.serve(&[]);
    s.new_session();
    s.ask("implement a parser").routed();
}

/// A default saved in the app holds for new sessions now and after a restart.
#[test]
fn a_default_saved_in_the_app_holds_after_a_restart() {
    let rig = Rig::new(&BOTH, "[pair]\nenabled = false\n");
    let mut s = rig.serve(&[]);
    s.new_session();
    s.app()
        .persist_default_model("glm-5.3-flash", "zai")
        .unwrap();
    wait(s.app(), "saved default", |s| {
        s.last_note.as_deref() == Some("default model saved: glm-5.3-flash (zai) for new sessions")
    });
    s.new_session();
    s.ask("implement a parser").all("zai/glm-5.3-flash");
    drop(s);
    let mut s = rig.serve(&[]);
    s.new_session();
    s.ask("implement a parser").all("zai/glm-5.3-flash");
}

/// A saved model its provider took away runs on its successor, a family word
/// on the family's newest model, and the picker takes both.
#[test]
fn retired_and_short_names_run_on_todays_model() {
    let retired = "default_model = \"gemini-4-argon\"\ndefault_provider = \"google\"\n";
    let rig = Rig::new(&BOTH, retired);
    let mut s = rig.serve(&["--no-pair"]);
    s.new_session();
    s.ask("say hi").all("google/gemini-4-carbon");
    s.app()
        .set_config(ConfigPatch {
            model: Some("gemini-3.7-flash".into()),
            ..ConfigPatch::default()
        })
        .unwrap();
    wait(s.app(), "the successor", |s| s.model == "gemini-3.8-flash");
    s.ask("say hi").all("google/gemini-3.8-flash");
    drop(s);
    assert!(rig
        .read_log()
        .contains("gemini-4-argon is no longer offered by google; using gemini-4-carbon instead"));

    let mut s = rig.serve(&["--model", "carbon"]);
    s.new_session();
    s.ask("say hi").all("google/gemini-4-carbon");
}

/// One name, two providers: the request goes to the one that was chosen.
#[test]
fn a_name_two_providers_serve_goes_to_the_chosen_one() {
    let config = "default_model = \"glm-5.4\"\ndefault_provider = \"openai-compat\"\n";
    let rig = Rig::new(&["zai", "openai-compat"], config);
    let mut s = rig.serve(&[]);
    s.new_session();
    s.ask("say hi").all("openai-compat/glm-5.4");
    s.app()
        .set_config(ConfigPatch {
            provider: Some("zai".into()),
            ..ConfigPatch::default()
        })
        .unwrap();
    wait(s.app(), "the provider", |s| s.provider == "zai");
    s.ask("say hi").all("zai/glm-5.4");
}

/// The saved default's provider has no key: its name is not sent to another
/// provider, and not shown.
#[test]
fn a_default_nobody_can_serve_gives_way_and_is_not_shown() {
    let config = "default_model = \"glm-5.4\"\ndefault_provider = \"zai\"\n";
    let rig = Rig::new(&["google"], config);
    let mut s = rig.serve(&[]);
    s.new_session();
    s.ask("say hi").all("google/gemini-4-carbon");
}

/// An agent with a model of its own answers on it; leaving the agent brings
/// the earlier model back, and a pick made meanwhile stays.
#[test]
fn an_agents_model_answers_while_the_agent_is_on() {
    let config = "[agents.writer]\nmodel = \"glm-5.3-flash\"\n[agents.plain]\nsystem = \"plain\"\n";
    let rig = Rig::new(&BOTH, config);
    for args in [&[][..], &["--no-pair"]] {
        let mut s = rig.serve(args);
        s.new_session();
        let before = bar(&s.app().state());
        s.agent("writer");
        s.ask("implement x").all("zai/glm-5.3-flash");
        s.agent("plain");
        assert_eq!(bar(&s.app().state()), before, "an agent without a model");
        s.agent("writer");
        s.agent("");
        assert_eq!(bar(&s.app().state()), before, "no agent");
        let sent = s.ask("implement x").sent;
        assert_eq!(sent, ["google/gemini-4-carbon"]);
        s.agent("writer");
        s.pick("glm-5.4");
        s.agent("writer");
        s.agent("");
        s.ask("say hi").all("zai/glm-5.4");
    }
}

/// The plan role answers in the plan phase over a default; a pick wins.
#[test]
fn the_plan_role_is_shown_while_it_applies() {
    let config =
        format!("{SAVED_CHEAP}[pair]\nenabled = false\n[roles]\nplan = \"gemini-4-carbon\"\n");
    let rig = Rig::new(&BOTH, &config);
    let mut s = rig.serve(&[]);
    s.new_session();
    s.ask("say hi").all("zai/glm-5.3-flash");
    s.app().set_phase(Phase::Plan).unwrap();
    wait(s.app(), "the plan role", |s| s.model == "gemini-4-carbon");
    s.ask("say hi").all("google/gemini-4-carbon");
    s.pick("glm-5.4");
    s.ask("say hi").all("zai/glm-5.4");
}

/// A picked model stays with its session: other sessions keep the default,
/// a fork takes it along, and so does the next start of Teumi, unless that
/// start names a model itself.
#[test]
fn a_pick_stays_with_its_session() {
    let rig = Rig::new(&BOTH, "");
    let mut s = rig.serve(&[]);
    let picked = s.new_session();
    s.pick("glm-5.3-flash");
    s.ask("say hi").all("zai/glm-5.3-flash");
    s.new_session();
    s.ask("say hi").all("google/gemini-4-carbon");
    s.open(picked);
    s.ask("say hi").all("zai/glm-5.3-flash");
    drop(s);

    let mut s = rig.serve(&[]);
    s.open(picked);
    s.ask("say hi").all("zai/glm-5.3-flash");
    s.app().fork_session(picked).unwrap();
    let listed = wait(s.app(), "a fork", |now| {
        s.app().list_sessions().unwrap();
        now.sessions.iter().any(|m| m.forked_from.is_some())
    });
    let fork = listed.sessions.iter().find(|m| m.forked_from.is_some());
    s.open(fork.unwrap().id);
    s.ask("say hi").all("zai/glm-5.3-flash");
    drop(s);

    let mut s = rig.serve(&["--model", "glm-5.4"]);
    s.open(picked);
    s.ask("say hi").all("zai/glm-5.4");
}

/// A pick made while a run is going: the run ends on its model, which stays
/// in the bar, and the next message goes to the pick. Every window agrees.
#[test]
fn a_pick_during_a_run_starts_with_the_next_message() {
    let rig = Rig::new(&BOTH, "");
    let mut s = rig.serve(&[]);
    let id = s.new_session();
    let other = s.window();
    other.attach(id, 0).unwrap();
    wait(&other, "session", |s| !s.model.is_empty());

    s.app().send_message("SLOW say hi").unwrap();
    wait(s.app(), "the running model", |s| {
        s.running && name(&bar(s)) == "gemini-4-carbon"
    });
    s.app().select_model("glm-5.4").unwrap();
    let now = wait(s.app(), "the pick", |s| s.model == "glm-5.4");
    assert!(now.running, "still the first run");
    assert_eq!(name(&bar(&now)), "gemini-4-carbon");
    assert_eq!(
        now.last_note.as_deref(),
        Some("model: glm-5.4 from your next message (pinned)")
    );
    for window in [s.app(), &other] {
        let idle = wait(window, "the end", |s| !s.running && s.model == "glm-5.4");
        assert_eq!(bar(&idle), "zai/glm-5.4");
    }
    assert_eq!(
        rig.models.take(),
        [("google".into(), "gemini-4-carbon".into())]
    );
    s.ask("say hi").all("zai/glm-5.4");
}

/// The lead hands work to its partner: requests go to both, and the bar
/// names the lead, which writes the answer.
#[test]
fn the_bar_names_the_lead_while_a_partner_works() {
    let rig = Rig::new(&BOTH, "");
    let mut s = rig.serve(&[]);
    s.new_session();
    let asked = s.ask("CALL delegate {\"task\": \"look around\"}");
    let lead = "google/gemini-4-carbon";
    assert!(asked.running.iter().all(|m| m == lead), "{asked:?}");
    assert_eq!(asked.sent.first().map(String::as_str), Some(lead));
    assert_eq!(asked.sent.last().map(String::as_str), Some(lead));
    assert!(
        asked.sent.iter().any(|m| m != lead),
        "no partner: {asked:?}"
    );
}

/// A refused key: a model somebody picked is never swapped for another. The
/// lead nobody picked is, and the bar names the stand-in while it answers.
#[test]
fn a_refused_key_never_swaps_a_picked_model() {
    let rig = Rig::new(&BOTH, "");
    let mut s = rig.serve(&[]);
    s.new_session();
    rig.models.refuse.lock().unwrap().insert("google".into());
    let asked = s.ask("say hi");
    assert_eq!(asked.sent, ["google/gemini-4-carbon", "zai/glm-5.4"]);
    assert_eq!(asked.running.last().map(|m| name(m)), Some("glm-5.4"));

    s.pick("gemini-4-carbon");
    let asked = s.ask("say hi");
    asked.all("google/gemini-4-carbon");
    let error = s.app().state().last_error.expect("the refusal is shown");
    assert!(error.contains("401"), "{error}");

    // A model whose provider was never set up is an error too.
    s.app().clear_local_error();
    s.pick("claude-opus-5-5");
    let asked = s.ask("say hi");
    assert_eq!(asked.sent, [] as [&str; 0]);
    assert_eq!(asked.after, "anthropic/claude-opus-5-5");
    let error = s.app().state().last_error.expect("an error");
    assert!(error.contains("anthropic is not set up"), "{error}");
}
