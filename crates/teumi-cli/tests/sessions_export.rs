//! `teumi sessions export`, and `vacuum` leaving a pinned session alone,
//! through the real binary.

use std::path::Path;
use std::process::{Command, Output};
use teumi_core::SessionStore;
use teumi_store::JsonlSessionStore;
use teumi_types::{Message, SessionEvent};

fn teumi(home: &Path, sessions: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_teumi"))
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .current_dir(home)
        .arg("--sessions-dir")
        .arg(sessions)
        .arg("sessions")
        .args(args)
        .output()
        .expect("run teumi")
}

#[tokio::test]
async fn export_writes_markdown_and_vacuum_keeps_a_pinned_session() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("sessions");
    let store = JsonlSessionStore::new(&dir);
    let kept = store.create_session("Release plan").await.unwrap().id;
    let gone = store.create_session("scratch").await.unwrap().id;
    let task = SessionEvent::Task {
        text: "plan it".into(),
        attachments: Vec::new(),
    };
    let answer = SessionEvent::Message {
        parent_id: None,
        message: Message::assistant("Ship on Friday."),
    };
    store.append_batch(kept, &[task, answer]).await.unwrap();
    store.update_meta(kept, None, Some(true)).await.unwrap();

    let id = kept.to_string();
    let out = teumi(home.path(), &dir, &["export", &id]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{out:?}");
    assert!(
        text.starts_with("# Release plan\n") && text.ends_with("## Teumi\n\nShip on Friday.\n"),
        "{text}"
    );
    let write = ["export", &id, "--out", "plan.md"];
    assert!(teumi(home.path(), &dir, &write).status.success());
    let file = home.path().join("plan.md");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    // A second one does not replace it.
    assert!(!teumi(home.path(), &dir, &write).status.success());

    // Both sessions are far past a zero-day limit; only one is pinned.
    let out = teumi(home.path(), &dir, &["vacuum", "--older-than-days", "0"]);
    assert!(out.status.success(), "{out:?}");
    let left: Vec<_> = store.list().await.unwrap().iter().map(|m| m.id).collect();
    let log = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(left, vec![kept], "vacuum said: {log} (gone: {gone})");
}
