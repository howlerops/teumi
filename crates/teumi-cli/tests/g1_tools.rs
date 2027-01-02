//! G1/G7 engine-level acceptance: the `replace` tool's gates (approval,
//! checkpoints, finish gate) and parallel dispatch of independent edits.

use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use teumi_core::testing::{MockProvider, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, SessionEvent, SessionStore,
    StopReason, ToolCall, TurnResponse, Usage,
};
use teumi_store::JsonlSessionStore;
use teumi_tools::default_registry;

fn calls_response(calls: Vec<(&str, &str, serde_json::Value)>) -> TurnResponse {
    TurnResponse {
        text: String::new(),
        tool_calls: calls
            .into_iter()
            .map(|(id, name, arguments)| ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            })
            .collect(),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 10,
            cached_input_tokens: 0,
        },
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
}

fn text_response(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.to_string(),
        tool_calls: Vec::new(),
        usage: Usage {
            input_tokens: 120,
            output_tokens: 8,
            cached_input_tokens: 0,
        },
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }
}

fn engine(
    provider: MockProvider,
    store: Arc<dyn SessionStore>,
    dir: &std::path::Path,
    mode: ApprovalMode,
) -> Engine {
    let mut providers = HashMap::new();
    providers.insert(
        "mock".to_string(),
        Arc::new(provider) as Arc<dyn ModelProvider>,
    );
    Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools: Arc::new(default_registry()),
        store,
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            approvals: ApprovalPolicy {
                mode,
                non_interactive: true,
                allow: Vec::new(),
                deny: Vec::new(),
                ..Default::default()
            },
            ..EngineConfig::default()
        },
    }
}

fn tool_results(events: &[SessionEvent]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { outcome, .. } => {
                Some((outcome.content.clone(), outcome.is_error))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn replace_is_approval_gated_and_checkpoints_every_changed_file() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old one\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "old two\nold three\n").unwrap();
    std::fs::write(dir.path().join("c.txt"), "untouched\n").unwrap();
    let args = json!({"pattern": "old", "replacement": "new", "expected": 3});

    // Ask mode with no approver: blocked, nothing written, no checkpoint.
    let store: Arc<dyn SessionStore> =
        Arc::new(JsonlSessionStore::new(sessions.path().join("one")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![("c1", "replace", args.clone())]))
        .then_response(text_response("blocked"));
    let blocked = engine(provider, Arc::clone(&store), dir.path(), ApprovalMode::Ask)
        .run_task("sweep")
        .await
        .unwrap();
    let events = store.load(blocked.session_id).await.unwrap();
    assert!(tool_results(&events)[0]
        .0
        .contains("blocked by approval mode"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "old one\n"
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, SessionEvent::Checkpoint { .. })));

    // Approve-all: runs, one checkpoint per changed file, with prior bytes.
    let store: Arc<dyn SessionStore> =
        Arc::new(JsonlSessionStore::new(sessions.path().join("two")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![("c1", "replace", args)]))
        .then_response(text_response("done"));
    let summary = engine(
        provider,
        Arc::clone(&store),
        dir.path(),
        ApprovalMode::ApproveAll,
    )
    .run_task("sweep")
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "new one\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "new two\nnew three\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("c.txt")).unwrap(),
        "untouched\n"
    );
    let events = store.load(summary.session_id).await.unwrap();
    let mut checkpoints: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Checkpoint {
                path,
                prior_content_b64,
                ..
            } => {
                assert!(
                    prior_content_b64.is_some(),
                    "prior bytes captured for {path}"
                );
                Some(path.clone())
            }
            _ => None,
        })
        .collect();
    checkpoints.sort();
    assert_eq!(checkpoints, vec!["a.txt", "b.txt"]);
    let (content, is_error) = &tool_results(&events)[0];
    assert!(!is_error, "{content}");
    assert!(
        content.starts_with("replaced 3 occurrence(s) in 2 file(s)"),
        "{content}"
    );
}

#[tokio::test]
async fn a_dry_run_or_refused_replace_records_no_checkpoint_effect_on_files() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
    let store: Arc<dyn SessionStore> =
        Arc::new(JsonlSessionStore::new(sessions.path().join("one")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![(
            "c1",
            "replace",
            json!({"pattern": "old", "replacement": "new", "dry_run": true}),
        )]))
        .then_response(calls_response(vec![(
            "c2",
            "replace",
            json!({"pattern": "old", "replacement": "new", "expected": 9}),
        )]))
        .then_response(text_response("done"));
    let summary = engine(
        provider,
        Arc::clone(&store),
        dir.path(),
        ApprovalMode::ApproveAll,
    )
    .run_task("sweep")
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "old\n"
    );
    let events = store.load(summary.session_id).await.unwrap();
    let results = tool_results(&events);
    assert!(
        results[0].0.starts_with("dry run: would replace"),
        "{}",
        results[0].0
    );
    assert!(
        results[1].1 && results[1].0.contains("nothing was changed"),
        "{}",
        results[1].0
    );
}

// ---- parallel dispatch ----------------------------------------------------

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use teumi_core::{Role, Tool, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec};

/// A tool that sleeps and records how many calls overlapped.
struct Probe {
    name: &'static str,
    /// How many calls have to overlap. Each waits for that, since the files
    /// that are saved before a call starts can take long on a slow disk.
    together: usize,
    active: Arc<AtomicUsize>,
    max: Arc<AtomicUsize>,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "probe".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        _ctx: &ToolCtx,
    ) -> teumi_core::Result<ToolOutcome> {
        let path = args["path"].as_str().unwrap_or("?").to_string();
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(now, Ordering::SeqCst);
        self.log
            .lock()
            .unwrap()
            .push(format!("start {} {path}", self.name));
        for _ in 0..80 {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            if self.max.load(Ordering::SeqCst) >= self.together {
                break;
            }
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("end {} {path}", self.name));
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolOutcome::ok(format!("{} {path}", self.name)))
    }
}

struct ProbeRun {
    max: usize,
    log: Vec<String>,
    /// As the model got them.
    results: Vec<String>,
}

async fn run_probe(calls: Vec<(&'static str, serde_json::Value)>) -> ProbeRun {
    run_probe_together(1, calls).await
}

async fn run_probe_together(
    together: usize,
    calls: Vec<(&'static str, serde_json::Value)>,
) -> ProbeRun {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(dir.path().join(name), "x").unwrap();
    }
    let (active, max, log) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(Mutex::new(Vec::new())),
    );
    let mut registry = ToolRegistry::new();
    for name in ["read", "edit", "write", "bash"] {
        registry.register(Arc::new(Probe {
            name,
            together,
            active: Arc::clone(&active),
            max: Arc::clone(&max),
            log: Arc::clone(&log),
        }));
    }
    let store: Arc<dyn SessionStore> = Arc::new(JsonlSessionStore::new(sessions.path().join("s")));
    let numbered: Vec<(String, &'static str, serde_json::Value)> = calls
        .into_iter()
        .enumerate()
        .map(|(i, (name, args))| (format!("c{i}"), name, args))
        .collect();
    let response = TurnResponse {
        text: String::new(),
        tool_calls: numbered
            .iter()
            .map(|(id, name, arguments)| ToolCall {
                id: id.clone(),
                name: (*name).into(),
                arguments: arguments.clone(),
            })
            .collect(),
        usage: Usage {
            input_tokens: 10,
            output_tokens: 1,
            cached_input_tokens: 0,
        },
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    };
    let model = Arc::new(
        MockProvider::new()
            .then_response(response)
            .then_response(text_response("done")),
    );
    let yolo = ApprovalMode::ApproveAll;
    let mut engine = engine(MockProvider::new(), store, dir.path(), yolo);
    engine.providers.insert("mock".into(), model.clone());
    engine.tools = Arc::new(registry);
    engine.run_task("go").await.unwrap();
    let requests = model.requests();
    let told = requests[1].messages.iter();
    let results = told.filter(|m| m.role == Role::Tool);
    let results = results.map(|m| m.content.clone()).collect();
    let log = log.lock().unwrap().clone();
    ProbeRun {
        max: max.load(Ordering::SeqCst),
        log,
        results,
    }
}

#[tokio::test]
async fn edits_to_different_files_run_in_parallel_and_report_in_call_order() {
    let calls = vec![
        ("edit", json!({"path": "a"})),
        ("edit", json!({"path": "b"})),
        ("write", json!({"path": "c"})),
    ];
    let run = run_probe_together(3, calls).await;
    assert_eq!(run.max, 3, "three independent files overlap: {:?}", run.log);
    assert_eq!(run.results, vec!["edit a", "edit b", "write c"]);
}

#[tokio::test]
async fn edits_to_the_same_file_stay_ordered() {
    let run = run_probe(vec![
        ("edit", json!({"path": "a"})),
        ("edit", json!({"path": "a"})),
        ("edit", json!({"path": "b"})),
    ])
    .await;
    // a#1 and (nothing else conflicting with it) run first; a#2 waits for a#1.
    let end_first_a = run.log.iter().position(|l| l == "end edit a").unwrap();
    let starts_a: Vec<usize> = run
        .log
        .iter()
        .enumerate()
        .filter(|(_, l)| *l == "start edit a")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(starts_a.len(), 2);
    assert!(
        starts_a[1] > end_first_a,
        "second edit of a starts after the first ends: {:?}",
        run.log
    );
    assert!(run.max <= 2, "{:?}", run.log);
}

#[tokio::test]
async fn independent_reads_overlap_and_a_read_waits_for_an_edit_of_its_file() {
    let calls = vec![
        ("read", json!({"path": "a"})),
        ("read", json!({"path": "b"})),
        ("read", json!({"path": "c"})),
    ];
    let run = run_probe_together(3, calls).await;
    assert_eq!(run.max, 3, "{:?}", run.log);

    let run = run_probe(vec![
        ("edit", json!({"path": "a"})),
        ("read", json!({"path": "a"})),
    ])
    .await;
    assert_eq!(
        run.max, 1,
        "read of an edited file is ordered after it: {:?}",
        run.log
    );
    assert_eq!(
        run.log,
        vec!["start edit a", "end edit a", "start read a", "end read a"]
    );
}

#[tokio::test]
async fn bash_is_a_barrier() {
    let run = run_probe(vec![
        ("edit", json!({"path": "a"})),
        ("bash", json!({"path": "x"})),
        ("edit", json!({"path": "b"})),
    ])
    .await;
    assert_eq!(run.max, 1, "{:?}", run.log);
    assert_eq!(run.results, vec!["edit a", "bash x", "edit b"]);
}

#[tokio::test]
async fn the_terminal_trace_records_tool_overhead_without_the_child_wait() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(JsonlSessionStore::new(sessions.path().join("s")));
    let provider = MockProvider::new()
        .then_response(calls_response(vec![
            ("c1", "bash", json!({"command": "sleep 0.3"})),
            ("c2", "read", json!({"path": "a.txt"})),
        ]))
        .then_response(text_response("done"));
    let summary = engine(
        provider,
        Arc::clone(&store),
        dir.path(),
        ApprovalMode::ApproveAll,
    )
    .run_task("go")
    .await
    .unwrap();
    let events = store.load(summary.session_id).await.unwrap();
    let timings: Vec<teumi_core::ToolTiming> = events
        .iter()
        .flat_map(|e| match e {
            SessionEvent::TurnTrace { tool_timings, .. } => tool_timings.clone(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(timings.len(), 2, "{timings:?}");
    let bash = timings.iter().find(|t| t.tool == "bash").unwrap();
    assert_eq!(bash.turn, 1);
    assert!(bash.wait_us >= 250_000, "child wait recorded: {bash:?}");
    assert!(bash.wall_us >= bash.wait_us);
    // With the child's time in it, it would be 300 ms and more. A computer that
    // has other work (a shared one in CI took 162 ms) stays below that.
    assert!(
        bash.overhead_us < 250_000,
        "overhead excludes the 300ms the child ran: {bash:?}"
    );
    let read = timings.iter().find(|t| t.tool == "read").unwrap();
    assert_eq!(read.wait_us, 0);
    assert_eq!(read.overhead_us, read.wall_us);
}
