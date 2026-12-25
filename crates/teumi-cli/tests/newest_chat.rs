//! What works on the last session when no id is given passes over the
//! sessions of sub-agents, through the real binary. One of theirs is the
//! newest there is when the turn that started it was cut off.

use std::path::Path;
use std::process::Command;
use teumi_core::{SessionId, SessionStore};
use teumi_store::JsonlSessionStore;
use teumi_types::{Message, SessionEvent};

/// What `program args` said in `home`, both streams.
fn said(home: &Path, program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("TEUMI_CONFIG")
        .env_remove("MODRON_CONFIG")
        .current_dir(home)
        .args(args)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert!(out.status.success(), "{program} {args:?}: {text}");
    text
}

async fn session(store: &JsonlSessionStore, title: &str) -> SessionId {
    let id = store.create_session(title).await.unwrap().id;
    let task = SessionEvent::Task {
        text: title.into(),
        attachments: Vec::new(),
    };
    let asked = SessionEvent::Message {
        parent_id: None,
        message: Message::user(title),
    };
    store.append_batch(id, &[task, asked]).await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(15));
    id
}

#[tokio::test]
async fn the_last_session_is_the_users_own_not_a_subagents() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let store = JsonlSessionStore::new(home.join(".teumi/sessions"));
    session(&store, "an older chat").await;
    let chat = session(&store, "the chat").await;
    let agent = session(&store, "a sub-agent of it").await;
    let nested = session(&store, "a sub-agent of that one").await;
    store.set_agent_of(agent, chat).await.unwrap();
    store.set_agent_of(nested, agent).await.unwrap();
    assert_eq!(store.list().await.unwrap()[0].id, nested, "the newest");

    let teumi = |args: &[&str]| said(home, env!("CARGO_BIN_EXE_teumi"), args);
    let text = teumi(&["rewind", "--list"]);
    assert!(text.contains(&format!("session {chat}")), "{text}");

    let text = teumi(&["demo", "--resume", "--provider", "mock"]);
    assert!(text.contains(&format!("resuming: {chat} ")), "{text}");

    // That made the chat the newest one; the sub-agent works on.
    let more = SessionEvent::Message {
        parent_id: None,
        message: Message::assistant("done"),
    };
    store.append(nested, &more).await.unwrap();
    assert_eq!(store.list().await.unwrap()[0].id, nested, "the newest");
    said(home, "git", &["init", "-q"]);
    let text = teumi(&["handoff", "export", "--no-push"]);
    assert!(text.contains(&chat.to_string()), "{text}");
    assert!(!text.contains(&nested.to_string()), "{text}");

    // Somebody goes on in the sub-agent's session: now it is a chat.
    let by_id = format!("--resume={agent}");
    teumi(&["demo", &by_id, "--provider", "mock"]);
    let text = teumi(&["demo", "--resume", "--provider", "mock"]);
    assert!(text.contains(&format!("resuming: {agent} ")), "{text}");
}
