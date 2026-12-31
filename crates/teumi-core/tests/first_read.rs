//! What a chat read at its start stays the same for the whole chat: the
//! provider keeps its cache though a memory is saved or `AGENTS.md` changes.

use std::collections::HashMap;
use std::sync::Arc;
use teumi_core::memory::MemoryStore;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{
    Engine, EngineConfig, ModelProvider, StopReason, ToolRegistry, TurnResponse, Usage,
};

fn says(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.into(),
        tool_calls: Vec::new(),
        usage: Usage::default(),
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }
}

/// One test, for what is kept is kept for the whole process.
#[tokio::test]
async fn a_change_counts_from_the_next_chat_and_after_a_summary() {
    let (dir, memories) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let rules = dir.path().join("AGENTS.md");
    std::fs::write(&rules, "Use tabs.\n").unwrap();
    let script = (0..12).map(|_| says("fine")).collect();
    let model = Arc::new(MockProvider::with_script(script));
    let mut config = EngineConfig {
        working_dir: dir.path().to_path_buf(),
        memory_root: Some(memories.path().to_path_buf()),
        ..EngineConfig::default()
    };
    config.compaction.tail_messages = 1;
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    providers.insert("mock".into(), Arc::clone(&model) as _);
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers,
        tools: Arc::new(ToolRegistry::new()),
        store: Arc::new(InMemoryStore::new()),
        config,
    };
    let last_system = || model.requests().last().unwrap().system.clone();

    let chat = engine.run_task("hello").await.unwrap().session_id;
    let start = last_system();
    assert!(start.contains("Use tabs."), "{start}");

    let store = MemoryStore::for_workspace(memories.path(), dir.path()).unwrap();
    store.append("editor", "The user likes vim.").unwrap();
    std::fs::write(&rules, "Use tabs.\nBe brief.\n").unwrap();
    engine.run_task_resuming(chat, "go on").await.unwrap();
    assert_eq!(last_system(), start, "the same to the byte");

    // The next chat hears of both.
    let next = engine.run_task("hello again").await.unwrap().session_id;
    let system = last_system();
    assert!(system.contains("Be brief.") && system.contains("likes vim"));

    // So does this one once it is summed up: what it saw may be gone.
    assert!(engine.compact_session(chat, None).await.unwrap().compacted);
    engine.run_task_resuming(chat, "and now?").await.unwrap();
    assert_eq!(last_system(), system);

    // What the user has forgotten is gone from every chat.
    assert!(store.forget("editor").unwrap());
    engine
        .run_task_resuming(next, "still there?")
        .await
        .unwrap();
    assert!(last_system().contains("likes vim"), "not told of it yet");
    teumi_core::first_read::read_again_everywhere();
    engine.run_task_resuming(next, "and now?").await.unwrap();
    assert!(!last_system().contains("likes vim"));
}
