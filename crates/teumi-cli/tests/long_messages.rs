//! `/compact` cuts the long messages of the user, which mostly hold something
//! pasted, and keeps each whole in a file that the model can read.

use std::collections::HashMap;
use std::sync::Arc;
use teumi_core::testing::{MockProvider, StaticSelector};
use teumi_core::{
    Engine, EngineConfig, ModelProvider, StopReason, ToolRegistry, TurnResponse, Usage,
};
use teumi_store::JsonlSessionStore;

fn says(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.into(),
        tool_calls: Vec::new(),
        usage: Usage::default(),
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }
}

struct Chat {
    engine: Engine,
    model: Arc<MockProvider>,
    dir: tempfile::TempDir,
}

fn chat(replies: usize) -> Chat {
    let dir = tempfile::tempdir().unwrap();
    let script = (0..replies).map(|n| says(&format!("reply {n}"))).collect();
    let model = Arc::new(MockProvider::with_script(script));
    let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
    providers.insert("mock".into(), Arc::clone(&model) as _);
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers,
        tools: Arc::new(ToolRegistry::new()),
        store: Arc::new(JsonlSessionStore::new(dir.path().join("sessions"))),
        config: EngineConfig {
            working_dir: dir.path().to_path_buf(),
            ..EngineConfig::default()
        },
    };
    Chat { engine, model, dir }
}

impl Chat {
    /// All the messages of the last request, as one text.
    fn sent(&self) -> String {
        let requests = self.model.requests();
        let messages = &requests.last().unwrap().messages;
        messages.iter().map(|m| m.content.as_str()).collect()
    }
}

fn paste() -> String {
    let lines: String = (0..900)
        .map(|n| format!("é line {n} of the log\n"))
        .collect();
    format!("Why does this fail?\n{lines}Only the last test, please.")
}

#[tokio::test]
async fn a_paste_is_cut_and_can_be_read_whole() {
    for more in [0, 4] {
        let chat = chat(12);
        let pasted = paste();
        let id = chat.engine.run_task(&pasted).await.unwrap().session_id;
        for n in 0..more {
            chat.engine
                .run_task_resuming(id, &format!("more {n}"))
                .await
                .unwrap();
        }
        assert!(chat.sent().contains(&pasted), "whole until then");

        let done = chat.engine.compact_session(id, None).await.unwrap();
        assert!(
            done.compacted && done.tokens_after * 3 < done.tokens_before,
            "{done:?}"
        );
        chat.engine.run_task_resuming(id, "and now?").await.unwrap();
        let sent = chat.sent();
        assert_eq!(sent.matches("Why does this fail?").count(), 1);
        assert!(sent.contains("Only the last test, please.") && sent.contains("and now?"));
        assert!(!sent.contains("line 450 of"), "{sent}");

        // The file it is told of holds every byte.
        let from = sent.split("the whole message is in ").nth(1).unwrap();
        let file = from.split(": read what").next().unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), pasted);

        // The log keeps it, and what is pasted after that is whole.
        let log = chat.engine.store.load(id).await.unwrap();
        assert!(format!("{log:?}").contains("line 450 of"));
        chat.engine.run_task_resuming(id, &pasted).await.unwrap();
        assert!(chat.sent().contains(&pasted));

        assert!(chat.engine.store.delete(id).await.unwrap());
        assert!(
            !std::path::Path::new(file).exists(),
            "gone with the session"
        );
        drop(chat.dir);
    }
}

/// What somebody may have typed stays word for word.
#[tokio::test]
async fn a_shorter_message_is_left_alone() {
    let chat = chat(12);
    let typed = "Please look at the parser again. ".repeat(100);
    let id = chat.engine.run_task(&typed).await.unwrap().session_id;
    let done = chat.engine.compact_session(id, None).await.unwrap();
    assert!(!done.compacted, "{done:?}");
    chat.engine.run_task_resuming(id, "go on").await.unwrap();
    assert!(chat.sent().contains(&typed));
}
