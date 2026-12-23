//! Rewinding what real tools did: `write` and `bash` edits in a git tree,
//! and what the model sees afterwards.

use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use teumi_core::rewind::{rewind_points, rewind_to, RewindScope};
use teumi_core::testing::{MockProvider, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, StopReason, ToolCall,
    TurnResponse,
};
use teumi_store::JsonlSessionStore;

fn call(name: &str, args: serde_json::Value) -> TurnResponse {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TurnResponse {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: format!("c{n}"),
            name: name.into(),
            arguments: args,
        }],
        usage: Default::default(),
        stop_reason: StopReason::ToolUse,
        provider_blocks: Vec::new(),
    }
}

fn text(text: &str) -> TurnResponse {
    TurnResponse {
        text: text.into(),
        tool_calls: Vec::new(),
        usage: Default::default(),
        stop_reason: StopReason::EndTurn,
        provider_blocks: Vec::new(),
    }
}

fn engine(script: Vec<TurnResponse>, dir: &Path, store: &Path) -> (Engine, Arc<MockProvider>) {
    let mock = Arc::new(MockProvider::with_script(script));
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: std::collections::HashMap::from([(
            "mock".to_string(),
            mock.clone() as Arc<dyn ModelProvider>,
        )]),
        tools: Arc::new(teumi_tools::default_registry()),
        store: Arc::new(JsonlSessionStore::new(store)),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..Default::default()
            },
            ..EngineConfig::default()
        },
    };
    (engine, mock)
}

fn sh(dir: &Path, command: &str) {
    let out = std::process::Command::new("sh")
        .args(["-c", command])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{command}: {out:?}");
}

/// Every file of the tree with its content, `.git` aside.
fn tree(dir: &Path) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn shell_edits_go_back_with_the_conversation_and_come_forward_again() {
    let (dir, sessions) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let dir = dir.path();
    sh(
        dir,
        "git init -q && git config user.email t@t && git config user.name t && \
         printf 'one\\n' > clean.txt && printf 'gone\\n' > gone.txt && git add . && \
         git commit -qm init && printf 'mine\\n' > dirty.txt",
    );
    let (engine, mock) = engine(
        vec![
            call("write", json!({"path": "a.txt", "content": "first\n"})),
            text("wrote a"),
            // Nothing in the command names the files it changes.
            call(
                "bash",
                json!({"command": "for f in *.txt; do echo more >> $f; done; rm gone.txt; \
                                    echo new > made.txt; git add -A; git commit -qm work"}),
            ),
            text("changed everything"),
            text("fresh start"),
        ],
        dir,
        sessions.path(),
    );
    let id = engine.run_task("first turn").await.unwrap().session_id;
    let before = tree(dir);
    engine.run_task_resuming(id, "second turn").await.unwrap();
    let after = tree(dir);
    assert_ne!(before, after);

    let store = engine.store.as_ref();
    let points = rewind_points(&store.load(id).await.unwrap(), dir);
    assert_eq!(points[0].text, "second turn");
    assert_eq!(points[0].files, 5, "{points:?}");
    let both = RewindScope {
        conversation: true,
        files: true,
    };
    let done = rewind_to(store, id, dir, points[0].at, both).await.unwrap();
    assert_eq!(done.kept, Vec::<String>::new());
    assert_eq!(tree(dir), before);

    // The next run does not know the turn that was left.
    engine.run_task_resuming(id, "another way").await.unwrap();
    let requests = mock.requests();
    let seen: Vec<&str> = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert!(seen.contains(&"first turn") && seen.contains(&"another way"));
    assert!(!seen.iter().any(|m| m.contains("second turn")), "{seen:?}");

    // Back to the end of the branch: its files and its conversation.
    let points = rewind_points(&store.load(id).await.unwrap(), dir);
    let left = points.iter().find(|p| p.branch.is_some()).unwrap();
    assert_eq!(left.text, "second turn");
    rewind_to(store, id, dir, left.at, both).await.unwrap();
    assert_eq!(tree(dir), after);
}

/// A command that checks out another commit moved more than files: what a
/// clean path held is read from the commit it was at.
#[tokio::test]
async fn an_edit_after_a_checkout_goes_back_to_the_commit_before_it() {
    let (dir, sessions) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let dir = dir.path();
    sh(
        dir,
        "git init -q && git config user.email t@t && git config user.name t && \
         echo old > f.txt && git add . && git commit -qm one && git branch other && \
         echo new > f.txt && git commit -qam two",
    );
    let (engine, _) = engine(
        vec![
            call(
                "bash",
                json!({"command": "git checkout -q other && ls f* | xargs -I{} sh -c 'echo edit >> {}'"}),
            ),
            text("ok"),
        ],
        dir,
        sessions.path(),
    );
    let id = engine.run_task("go").await.unwrap().session_id;
    assert_eq!(tree(dir)[0].1, "old\nedit\n");
    let files = RewindScope {
        conversation: false,
        files: true,
    };
    rewind_to(engine.store.as_ref(), id, dir, 0, files)
        .await
        .unwrap();
    assert_eq!(tree(dir)[0].1, "new\n");
}
