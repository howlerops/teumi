//! A run that ends on a shortcut is sent back to it once (`[verify] corners`).

use async_trait::async_trait;
use std::sync::Arc;
use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, Result, StopReason, Tool,
    ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec, TurnResponse, Usage,
};

struct Write;

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "write a file".into(),
            parameters: serde_json::json!({ "type": "object" }),
        }
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        let text = |key: &str| args[key].as_str().unwrap().to_string();
        std::fs::write(ctx.working_dir.join(text("path")), text("content")).unwrap();
        Ok(ToolOutcome::ok("wrote"))
    }
}

fn turn(text: &str, write: Option<(&str, &str)>) -> TurnResponse {
    let calls = write.map(|(path, content)| ToolCall {
        id: format!("w-{}", content.len()),
        name: "write".into(),
        arguments: serde_json::json!({ "path": path, "content": content }),
    });
    TurnResponse {
        text: text.into(),
        stop_reason: if calls.is_some() {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        },
        tool_calls: calls.into_iter().collect(),
        usage: Usage::default(),
        provider_blocks: Vec::new(),
    }
}

/// The run's answer and the last message of each request.
async fn run(dir: &std::path::Path, script: Vec<TurnResponse>) -> (String, Vec<String>) {
    let mock = Arc::new(MockProvider::with_script(script));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Write));
    let provider = Arc::clone(&mock) as Arc<dyn ModelProvider>;
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("m", "mock")),
        providers: [("mock".to_string(), provider)].into(),
        tools: Arc::new(tools),
        store: Arc::new(InMemoryStore::default()),
        config: EngineConfig {
            working_dir: dir.to_path_buf(),
            catch_corners: true,
            self_check_on_finish: true,
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        },
    };
    let answer = engine.run_task("write a.rs").await.unwrap().answer;
    let asked = mock.requests();
    let last = |r: &teumi_core::TurnRequest| r.messages.last().unwrap().content.clone();
    (answer, asked.iter().map(|r| last(r)).collect())
}

#[tokio::test]
async fn a_shortcut_goes_back_once_and_the_answer_keeps_both_parts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("old.rs"), "fn old() { todo!() }\n").unwrap();
    let script = vec![
        turn("", Some(("a.rs", "fn a() {\n    todo!()\n}\n"))),
        turn("I wrote a.rs.", None),
        turn(
            "",
            Some(("a.rs", "fn a() {\n    todo!() // the task asks for it\n}\n")),
        ),
        turn("`todo!()` stays: the task asks for it.", None),
    ];
    let (answer, asked) = run(dir.path(), script).await;
    assert_eq!(
        asked.len(),
        4,
        "once, and no self-check after it: {asked:#?}"
    );
    assert!(
        asked[2].contains("- a.rs:2: not finished: `todo!()`"),
        "{}",
        asked[2]
    );
    assert!(!asked[2].contains("old.rs"));
    assert_eq!(
        answer,
        "I wrote a.rs.\n\n`todo!()` stays: the task asks for it."
    );
}

#[tokio::test]
async fn a_clean_change_costs_no_turn_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let script = vec![
        turn("", Some(("a.rs", "fn a() {}\n"))),
        turn("I wrote a.rs.", None),
    ];
    let (answer, asked) = run(dir.path(), script).await;
    assert_eq!((answer.as_str(), asked.len()), ("I wrote a.rs.", 2));
}

#[tokio::test]
async fn a_rule_file_speaks_when_it_is_broken() {
    let dir = tempfile::tempdir().unwrap();
    let rules = dir.path().join(".teumi/rules");
    std::fs::create_dir_all(&rules).unwrap();
    let rule = |file: &str, text: &str| std::fs::write(rules.join(file), text).unwrap();
    rule("unwrap.md", "---\nmatch: unwrap\n---\nReturn the error.\n");
    rule(
        "words.md",
        "---\nmatch: (?i)blazing\non: answer\n---\nPlain words.\n",
    );
    let script = vec![
        turn("", Some(("a.rs", "fn a() { b().unwrap() }\n"))),
        turn("", Some(("a.rs", "fn a() { b()? }\n"))),
        turn("A blazing fast a.rs.", None),
        turn("I wrote a.rs.", None),
        turn("All good.", None),
    ];
    let (answer, asked) = run(dir.path(), script).await;
    assert!(
        !asked[0].contains("Return the error"),
        "nothing until it is broken"
    );
    assert!(asked[1].contains(".teumi/rules/unwrap.md:\nReturn the error."));
    assert!(asked[2].contains("wrote"));
    assert!(asked[3].contains("Plain words."));
    assert_eq!(answer, "I wrote a.rs.");
    let file = std::fs::read_to_string(dir.path().join("a.rs")).unwrap();
    assert_eq!(file, "fn a() { b()? }\n");
}
