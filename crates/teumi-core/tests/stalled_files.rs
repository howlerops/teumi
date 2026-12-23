//! A file tool that blocks for good, as on a network drive that stopped
//! answering: the runtime stays free, and the run ends when it is aborted.

use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{
    Engine, EngineConfig, ModelProvider, Result, StopReason, Tool, ToolCall, ToolCtx, ToolOutcome,
    ToolRegistry, ToolSpec, TurnResponse, Usage,
};

/// Blocks its thread, like a `read(2)` the kernel does not return from, until
/// the test lets go.
struct StuckRead {
    entered: Arc<AtomicUsize>,
    release: Mutex<mpsc::Receiver<()>>,
}

#[async_trait]
impl Tool for StuckRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Never answers.".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let _ = self.release.lock().unwrap().recv();
        Ok(ToolOutcome::ok("too late"))
    }
}

fn reads(n: usize) -> TurnResponse {
    TurnResponse {
        text: String::new(),
        tool_calls: (0..n)
            .map(|i| ToolCall {
                id: format!("c{i}"),
                name: "read".into(),
                arguments: json!({ "path": format!("f{i}") }),
            })
            .collect(),
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
}

// One worker: a tool that blocked it would block everything below.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_stuck_read_leaves_the_runtime_free_and_the_run_can_be_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let entered = Arc::new(AtomicUsize::new(0));
    let (release, wait) = mpsc::channel();
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(StuckRead {
        entered: Arc::clone(&entered),
        release: Mutex::new(wait),
    }));
    let provider: Arc<dyn ModelProvider> = Arc::new(MockProvider::with_script(vec![reads(1)]));
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers: HashMap::from([("mock".to_string(), provider)]),
        tools: Arc::new(registry),
        store: Arc::new(InMemoryStore::new()),
        config: EngineConfig {
            working_dir: dir.path().to_path_buf(),
            ..EngineConfig::default()
        },
    };

    let run = tokio::spawn(async move { engine.run_task("read it").await.map(|_| ()) });
    let soon = Duration::from_secs(5);
    tokio::time::timeout(soon, async {
        while entered.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the read starts");

    // The only worker still runs other tasks.
    tokio::time::timeout(soon, tokio::spawn(async {}))
        .await
        .expect("a stuck read must not hold the worker")
        .unwrap();

    // An interrupt is an abort of the run's task: it ends at once.
    run.abort();
    let ended = tokio::time::timeout(soon, run).await.expect("it ends");
    assert!(ended.unwrap_err().is_cancelled());
    drop(release);
}
