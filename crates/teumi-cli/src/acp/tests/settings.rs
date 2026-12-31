//! What a client changes in a session holds from the next step on, also in a
//! prompt that is running.

use super::*;
use std::path::Path;
use teumi_core::permissions::{Rule, RuleEffect, RuleSet};
use teumi_core::{Effort, Engine};

/// An engine whose requests the test reads, on two providers: its own model and
/// those of the catalog that Anthropic serves.
pub(super) fn engine_of(
    provider: &Arc<MockProvider>,
    sinks: AgentSinks,
    mode: ApprovalMode,
) -> Engine {
    let mut engine = test_engine(MockProvider::new(), sinks, file_tools(), mode);
    for id in ["mock", "anthropic"] {
        let provider = Arc::clone(provider) as Arc<dyn ModelProvider>;
        engine.providers.insert(id.to_string(), provider);
    }
    engine
}

fn serve_in(provider: &Arc<MockProvider>, dir: &Path, mode: ApprovalMode) -> Harness {
    spawn_engine(|sinks| engine_of(provider, sinks, mode), dir, false)
}

fn known_model() -> String {
    let model = teumi_router::default_model("anthropic").unwrap();
    model.name.clone()
}

fn bash(id: &str, command: &str) -> TurnResponse {
    calls(&[(id, "bash", json!({"command": command}))])
}

/// A command that ends when the test puts the file `go` there.
pub(super) const WAITS: &str = "until [ -e go ]; do sleep 0.02; done";

impl Harness {
    pub(super) async fn ask(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
    ) -> (Value, Vec<Value>) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.until_response(id).await
    }

    async fn set_mode(&mut self, session: &str, mode: &str) -> Vec<Value> {
        let params = json!({"sessionId": session, "modeId": mode});
        let (answer, told) = self.ask(90, "session/set_mode", params).await;
        assert_eq!(answer["result"], json!({}), "{answer}");
        told
    }

    async fn set(&mut self, session: &str, option: &str, value: &str) -> Value {
        let params = json!({"sessionId": session, "configId": option, "value": value});
        let (answer, _) = self.ask(91, "session/set_config_option", params).await;
        now(&answer["result"])
    }

    /// Reads on until a step starts.
    pub(super) async fn step(&mut self) {
        while update_kind(&self.next().await) != Some("tool_call") {}
    }

    /// Reads on until a question comes, and says what it is about.
    async fn question(&mut self) -> (Value, String) {
        loop {
            let message = self.next().await;
            assert!(message.get("method").is_some(), "no question: {message}");
            if message["method"] == "session/request_permission" {
                let title = message["params"]["toolCall"]["title"].as_str().unwrap();
                return (message["id"].clone(), title.to_string());
            }
        }
    }

    async fn allow(&mut self, question: Value) {
        let outcome = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
        self.send(json!({"jsonrpc": "2.0", "id": question, "result": outcome}))
            .await;
    }
}

/// The current value of each option.
fn now(result: &Value) -> Value {
    let options = result["configOptions"].as_array().expect("options");
    let value = |o: &Value| {
        (
            o["id"].as_str().unwrap().to_string(),
            o["currentValue"].clone(),
        )
    };
    Value::Object(options.iter().map(value).collect())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_tells_its_mode_model_and_effort() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(MockProvider::new());
    let mut server = serve_in(&provider, dir.path(), ApprovalMode::Ask);
    let (answer, _) = server
        .ask(1, "session/new", json!({"cwd": dir.path()}))
        .await;
    let result = &answer["result"];

    // The ids of Claude Code, which a client may carry from agent to agent.
    let ids = |list: &Value, id: &str| -> Vec<Value> {
        let list = list.as_array().unwrap();
        list.iter().map(|entry| entry[id].clone()).collect()
    };
    let modes = [
        "default",
        "acceptEdits",
        "plan",
        "dontAsk",
        "bypassPermissions",
    ];
    assert_eq!(ids(&result["modes"]["availableModes"], "id"), modes);
    assert_eq!(result["modes"]["currentModeId"], "default");
    let options = &result["configOptions"];
    assert_eq!(ids(options, "id"), ["mode", "model", "effort"]);
    assert_eq!(ids(options, "category"), ["mode", "model", "thought_level"]);
    assert_eq!(ids(&options[0]["options"], "value"), modes);
    assert_eq!(
        now(result),
        json!({"mode": "default", "model": "mock-model", "effort": "default"})
    );
    let models = ids(&options[1]["options"], "value");
    assert!(models.contains(&json!(known_model())), "{models:?}");
    let once: std::collections::HashSet<String> = models.iter().map(Value::to_string).collect();
    assert_eq!(once.len(), models.len(), "a model is there once");
    let gemini = teumi_router::default_model("google").unwrap();
    assert!(!models.contains(&json!(gemini.name)), "nobody serves it");
}

/// Chooses turn by turn, as Teumi does with no model set.
struct Routes;

impl teumi_core::ModelSelector for Routes {
    fn select(&self, _: &teumi_core::SelectRequest) -> teumi_core::ModelChoice {
        teumi_core::ModelChoice {
            model: "routed".into(),
            provider: "mock".into(),
            reason: String::new(),
            confident: true,
            context_window: None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_can_be_left_to_teumi_again() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(MockProvider::new().then_text("ok").then_repeat_last());
    let engine = |sinks| {
        let mut engine = engine_of(&provider, sinks, ApprovalMode::Ask);
        engine.selector = Arc::new(Routes);
        engine
    };
    let mut server = spawn_engine(engine, dir.path(), false);
    let session = server.new_session(dir.path()).await;
    let model = known_model();
    let mut said = Vec::new();
    for (n, pick) in [None, Some(model.as_str()), Some("auto")]
        .into_iter()
        .enumerate()
    {
        if let Some(pick) = pick {
            said.push(server.set(&session, "model", pick).await["model"].clone());
        }
        server.send(prompt(n as u64, &session, "go")).await;
        server.until_response(n as u64).await;
    }
    assert_eq!(said, [json!(model), json!("auto")]);
    let requests = provider.requests();
    let sent: Vec<&str> = requests.iter().map(|r| r.model.as_str()).collect();
    assert_eq!(sent, ["routed", &model, "routed"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_in_the_middle_of_a_prompt_counts_for_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new()
        .then_response(bash("c1", "touch one"))
        .then_response(bash("c2", "touch two"))
        .then_response(bash("c3", "touch three"))
        .then_text("done");
    let provider = Arc::new(provider);
    let mut server = serve_in(&provider, dir.path(), ApprovalMode::Ask);
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;

    let (first, _) = server.question().await;
    let model = known_model();
    server.set(&session, "model", &model).await;
    let all = server.set(&session, "effort", "high").await;
    assert_eq!(
        all,
        json!({"mode": "default", "model": model, "effort": "high"})
    );
    server.allow(first).await;

    // Another change on the way, and back to what was there before.
    let (second, title) = server.question().await;
    assert_eq!(title, "touch two");
    server.set(&session, "model", "mock-model").await;
    server.set(&session, "effort", "default").await;
    let told = server.set_mode(&session, "bypassPermissions").await;
    let update = |told: &Value| told["params"]["update"].clone();
    assert_eq!(update(&told[0])["currentModeId"], "bypassPermissions");
    assert_eq!(now(&update(&told[1]))["mode"], "bypassPermissions");
    server.allow(second).await;
    let (answer, seen) = server.until_response(2).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let asked = |m: &Value| m["method"] == "session/request_permission";
    assert!(!seen.iter().any(asked), "yolo asks nothing: {seen:?}");
    assert!(dir.path().join("three").exists());

    let requests = provider.requests();
    let sent: Vec<_> = requests
        .iter()
        .map(|r| (r.model.as_str(), r.effort))
        .collect();
    let own = ("mock-model", None);
    assert_eq!(sent, [own, (model.as_str(), Some(Effort::High)), own, own]);
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_yolo_in_the_middle_brings_the_questions_back() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new()
        .then_response(bash("c1", WAITS))
        .then_response(bash("c2", "touch two"))
        .then_text("done");
    let mut server = serve_in(&Arc::new(provider), dir.path(), ApprovalMode::ApproveAll);
    let session = server.new_session(dir.path()).await;
    server.send(prompt(2, &session, "go")).await;
    server.step().await;
    server.set_mode(&session, "default").await;
    std::fs::write(dir.path().join("go"), "").unwrap();
    let (question, title) = server.question().await;
    assert_eq!(title, "touch two");
    assert!(!dir.path().join("two").exists());
    server.allow(question).await;
    server.until_response(2).await;
    assert!(dir.path().join("two").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn planning_and_denying_stop_changes_from_the_next_step_on() {
    for (mode, why) in [("plan", "plan phase"), ("dontAsk", "blocked")] {
        let dir = tempfile::tempdir().unwrap();
        let write = json!({"path": "new.txt", "content": "x"});
        let provider = MockProvider::new()
            .then_response(bash("c1", WAITS))
            .then_response(calls(&[("c2", "write", write)]))
            .then_text("done");
        let provider = Arc::new(provider);
        let mut server = serve_in(&provider, dir.path(), ApprovalMode::ApproveAll);
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "go")).await;
        server.step().await;
        server.set_mode(&session, mode).await;
        std::fs::write(dir.path().join("go"), "").unwrap();
        server.until_response(2).await;
        assert!(!dir.path().join("new.txt").exists(), "{mode}");
        let requests = provider.requests();
        let told = format!("{:?}", requests[2].messages);
        assert!(told.contains(why), "{mode}: {told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn accepted_edits_are_those_in_the_folder_that_no_rule_asks_about() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let elsewhere = outside.path().join("far.txt");
    let write = |path: &str| json!({"path": path, "content": "x"});
    let provider = MockProvider::new()
        .then_response(calls(&[
            ("c1", "write", write("near.txt")),
            ("c2", "write", write(elsewhere.to_str().unwrap())),
            ("c3", "write", write("ruled.txt")),
            ("c4", "bash", json!({"command": "touch two"})),
            ("c5", "replace", json!({"pattern": "x", "replacement": "y"})),
        ]))
        .then_text("done");
    let provider = Arc::new(provider);
    let engine = |sinks| {
        let mut engine = engine_of(&provider, sinks, ApprovalMode::Ask);
        let rule = Rule::parse(RuleEffect::Ask, "write(ruled.txt)").unwrap();
        engine.config.approvals.rules = RuleSet::new(vec![rule]);
        let mut tools = file_tools();
        tools.register(Arc::new(teumi_tools::ReplaceTool));
        engine.tools = Arc::new(tools);
        engine
    };
    let mut server = spawn_engine(engine, dir.path(), false);
    let session = server.new_session(dir.path()).await;
    server.set_mode(&session, "acceptEdits").await;
    server.send(prompt(2, &session, "go")).await;
    let (asked, _) = answer_all(&mut server, 2, |_| false).await;
    let titles: Vec<String> = asked.iter().map(|q| q["title"].to_string()).collect();
    assert_eq!(asked.len(), 4, "{titles:?}");
    assert!(dir.path().join("near.txt").exists());
    assert!(!elsewhere.exists() && !dir.path().join("ruled.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_session_does_not_offer_is_refused_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = serve_in(
        &Arc::new(MockProvider::new()),
        dir.path(),
        ApprovalMode::Ask,
    );
    let session = server.new_session(dir.path()).await;
    let set = |option: &str, value: Value| json!({"sessionId": session, "configId": option, "value": value});
    let change = "session/set_config_option";
    for (method, params) in [
        (
            "session/set_mode",
            json!({"sessionId": session, "modeId": "yolo"}),
        ),
        (
            "session/set_mode",
            json!({"sessionId": "other", "modeId": "plan"}),
        ),
        (change, set("colour", json!("red"))),
        (change, set("model", json!("no-such-model"))),
        (change, set("effort", json!(true))),
        (change, set("effort", json!("enormous"))),
    ] {
        let (answer, told) = server.ask(3, method, params).await;
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
        assert!(told.is_empty(), "{told:?}");
    }
    assert_eq!(
        server.set(&session, "effort", "low").await,
        json!({"mode": "default", "model": "mock-model", "effort": "low"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_session_never_asks_less_than_before() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<InMemoryStore> = Arc::default();
    let provider = Arc::new(MockProvider::new().then_text("one").then_repeat_last());
    let engine = |sinks| {
        let mut engine = engine_of(&provider, sinks, ApprovalMode::Ask);
        engine.store = Arc::clone(&store) as Arc<dyn teumi_core::SessionStore>;
        engine
    };
    let model = known_model();
    let load = |session: &str| json!({"sessionId": session, "cwd": dir.path()});

    let mut server = spawn_engine(engine, dir.path(), false);
    let session = server.new_session(dir.path()).await;
    // Before the first prompt there is nothing to save it with.
    server.set_mode(&session, "dontAsk").await;
    server.set(&session, "model", &model).await;
    server.set(&session, "effort", "max").await;
    server.send(prompt(2, &session, "go")).await;
    server.until_response(2).await;
    let (again, _) = server.ask(3, "session/load", load(&session)).await;
    assert_eq!(
        now(&again["result"]),
        json!({"mode": "dontAsk", "model": model, "effort": "max"})
    );

    // In another process, which knows only what was saved.
    let saved = json!({"mode": "dontAsk", "model": "mock-model", "effort": "default"});
    let mut other = spawn_engine(engine, dir.path(), false);
    let (loaded, _) = other.ask(3, "session/load", load(&session)).await;
    assert_eq!(now(&loaded["result"]), saved);
    // Planning goes on too, and the approval mode of before stays under it.
    other.set_mode(&session, "plan").await;
    let mut third = spawn_engine(engine, dir.path(), false);
    let (loaded, _) = third.ask(3, "session/load", load(&session)).await;
    assert_eq!(loaded["result"]["modes"]["currentModeId"], json!("plan"));
    // Also where a flag said how much to ask, as with `teumi --yolo acp`.
    let mut flagged = spawn_engine(engine, dir.path(), true);
    let (loaded, _) = flagged.ask(3, "session/load", load(&session)).await;
    assert_eq!(loaded["result"]["modes"]["currentModeId"], json!("plan"));
    let under = teumi_core::SessionStore::saved_approval_mode(&*store, session.parse().unwrap());
    assert_eq!(under, Some(ApprovalMode::Deny));
}
