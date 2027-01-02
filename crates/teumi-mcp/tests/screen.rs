//! A server that controls the screen, played by a script: it runs only while
//! it is used, is never killed before it let go, and is not started again
//! behind the user's back.

#![cfg(unix)]

use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use teumi_core::{screen::ScreenServer, Attachment, Tool, ToolCtx};
use teumi_mcp::{McpTool, ScreenLink};

struct Rig {
    dir: tempfile::TempDir,
    link: Arc<ScreenLink>,
    tools: Vec<McpTool>,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stand_in_screen.sh");
    let args = [script, dir.path().to_str().unwrap()].map(str::to_string);
    let (handle, tools) = ScreenLink::read_tools("deskdive", "sh", &args, &[], None)
        .await
        .unwrap();
    let link = ScreenLink::new(handle, "deskdive", &tools);
    let tools = tools
        .into_iter()
        .map(|info| McpTool::of_screen(&link, info));
    let tools = tools.collect();
    Rig { dir, link, tools }
}

impl Rig {
    fn log(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap();
        log.lines().map(str::to_string).collect()
    }

    fn put(&self, name: &str) {
        std::fs::write(self.dir.path().join(name), "").unwrap();
    }

    fn runs(&self) -> bool {
        Path::new(&self.dir.path().join("lease")).exists()
    }

    async fn call(
        &self,
        tool: &str,
        args: serde_json::Value,
    ) -> teumi_core::Result<teumi_core::ToolOutcome> {
        let name = format!("mcp__deskdive__{tool}");
        let tool = self.tools.iter().find(|t| t.spec().name == name).unwrap();
        assert!(tool.screen().is_some());
        tool.execute(args, &ToolCtx::new(".")).await
    }
}

#[tokio::test]
async fn it_runs_only_while_it_is_used_and_is_let_finish() {
    let rig = rig().await;
    assert_eq!(rig.tools.len(), 6);
    assert_eq!(rig.log(), ["start", "let go"], "read, and ended");
    assert!(!rig.runs());

    rig.link.start().await.unwrap();
    assert!(rig.runs());
    assert!(!rig.link.taken_over().await);
    let seen = rig.call("desktop_observe", json!({})).await.unwrap();
    assert!(
        matches!(&seen.pictures[..], [Attachment::Image { media_type, data }]
            if media_type == "image/jpeg" && data == "/9j/U1RBTkQtSU4="),
        "{seen:?}"
    );
    assert!(
        seen.content
            .starts_with("[a picture, shown with this result]\n{\"window\""),
        "{}",
        seen.content
    );
    assert!(!serde_json::to_string(&seen).unwrap().contains("U1RBTkQ"));
    rig.call("desktop_act", json!({})).await.unwrap();
    // What the model draws or wipes leaves the sign where it is.
    for shapes in [json!([{ "arrow": {} }]), json!([])] {
        let drawn = rig.call("overlay_annotate", json!({ "shapes": shapes }));
        drawn.await.unwrap();
    }
    rig.link.stop().await;
    assert!(!rig.runs(), "it let go by itself");
    let all = [
        "start", "let go", "start", "sign", "look", "act", "draw", "sign", "sign", "let go",
    ];
    assert_eq!(rig.log(), all);
}

/// An action is under way when the run is stopped: its answer is still being
/// waited for by nobody.
#[tokio::test]
async fn a_stop_in_the_middle_of_an_action_lets_it_finish() {
    let rig = rig().await;
    rig.link.start().await.unwrap();
    rig.put("slow");
    let act = rig.call("desktop_act", json!({}));
    let early = tokio::time::timeout(std::time::Duration::from_millis(300), act).await;
    assert!(early.is_err(), "it takes its time");
    let (_, ()) = tokio::join!(
        async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            std::fs::remove_file(rig.dir.path().join("slow")).unwrap();
        },
        rig.link.stop()
    );
    assert!(!rig.runs());
    assert_eq!(rig.log().last().unwrap(), "let go");
}

#[tokio::test]
async fn the_users_hand_and_an_end_are_noticed_and_nothing_starts_it_again() {
    let rig = rig().await;
    rig.link.start().await.unwrap();
    rig.put("takeover");
    let blocked = rig.call("desktop_act", json!({})).await.unwrap();
    assert!(blocked.is_error, "{blocked:?}");
    assert!(rig.link.taken_over().await);

    rig.put("crash");
    assert!(rig.call("desktop_act", json!({})).await.is_err());
    assert!(rig.link.taken_over().await);
    let starts = || rig.log().iter().filter(|l| *l == "start").count();
    assert_eq!(starts(), 2);
    assert!(rig.call("desktop_act", json!({})).await.is_err());
    assert_eq!(starts(), 2, "a call does not start it");
    std::fs::remove_file(rig.dir.path().join("crash")).unwrap();
    std::fs::remove_file(rig.dir.path().join("takeover")).unwrap();
    rig.link.start().await.unwrap();
    assert_eq!(starts(), 3);
    assert!(!rig.link.taken_over().await);
    // Dropped without a word: it still gets its moment.
    let dir = rig.dir.path().join("lease");
    let Rig {
        dir: kept,
        link,
        tools,
    } = rig;
    drop((link, tools));
    for _ in 0..200 {
        if !dir.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!dir.exists(), "it let go");
    drop(kept);
}

/// The user stops it and starts something else with it: the reason reaches
/// the model.
#[tokio::test]
async fn one_that_cannot_start_says_why() {
    let rig = rig().await;
    std::fs::create_dir(rig.dir.path().join("lease")).unwrap();
    let why = rig.link.start().await.unwrap_err();
    assert!(
        why.contains("failed to acquire desktop control lease"),
        "{why}"
    );
}
