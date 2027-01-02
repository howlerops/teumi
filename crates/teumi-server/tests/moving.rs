//! `/move` over the wire: what goes along to another folder of the same
//! project, and what stays behind when it is another project.

mod common;

use common::{spawn_server, spawn_server_with, text_turn, TestServer, WsClient};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use teumi_core::mcp_set::McpSet;
use teumi_core::{ApprovalMode, PersonaSpec, SessionEvent};
use teumi_protocol::{ApprovalModeWire, ConfigPatch, LiveState, Payload};
use teumi_server::moving::FolderOpener;
use uuid::Uuid;

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// A repository in the server's folder and a second work tree of it.
fn work_tree(server: &TestServer) -> (tempfile::TempDir, PathBuf) {
    let repo = server.dir.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
    let beside = tempfile::tempdir().unwrap();
    let tree = beside.path().canonicalize().unwrap().join("tree");
    let path = tree.display().to_string();
    git(repo, &["worktree", "add", "-q", "-b", "fix", &path]);
    (beside, tree)
}

async fn open(server: &TestServer) -> (WsClient, Uuid) {
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    attach(&mut client, session).await;
    (client, session)
}

async fn attach(client: &mut WsClient, session: Uuid) -> LiveState {
    let attach = Payload::Attach {
        session_id: session,
        last_seq: 0,
    };
    client.send(attach).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    match frame.payload {
        Payload::Snapshot { live, .. } => live,
        _ => unreachable!(),
    }
}

async fn say(client: &mut WsClient, session: Uuid, task: &str) {
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: task.into(),
            attachments: vec![],
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
}

async fn to(client: &mut WsClient, session: Uuid, folder: &str) -> Result<String, String> {
    client
        .send(Payload::MoveSession {
            session_id: session,
            folder: folder.into(),
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::SessionMoved { .. } | Payload::Error { .. }))
        .await;
    match frame.payload {
        Payload::SessionMoved { text, .. } => Ok(text),
        Payload::Error { message, .. } => Err(message),
        _ => unreachable!(),
    }
}

fn same(a: &Path, b: &Path) -> bool {
    a.canonicalize().unwrap() == b.canonicalize().unwrap()
}

/// What the user loosened in the chat.
async fn loosen(server: &TestServer, client: &mut WsClient, session: Uuid) {
    client
        .send(Payload::SetConfig {
            patch: ConfigPatch {
                approval_mode: Some(ApprovalModeWire::ApproveAll),
                allow: Some(vec!["bash".into()]),
                deny: Some(vec!["web_fetch".into()]),
                ..ConfigPatch::default()
            },
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::ConfigChanged { .. }))
        .await;
    let handle = server.server.state.hub.handle(&session).unwrap();
    handle
        .secrets()
        .set("DEPLOY_TOKEN", "tok-4f9c2b71")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn into_a_work_tree_everything_goes_along_and_back() {
    let server = spawn_server(vec![text_turn("one"), text_turn("two")], 0).await;
    let (_beside, tree) = work_tree(&server);
    let (mut client, session) = open(&server).await;
    say(&mut client, session, "first").await;
    loosen(&server, &mut client, session).await;

    let bare = to(&mut client, session, "").await.unwrap();
    assert!(bare.contains("on branch main"), "{bare}");
    assert!(bare.contains(&tree.display().to_string()), "{bare}");

    let text = to(&mut client, session, &tree.display().to_string())
        .await
        .unwrap();
    assert!(text.contains("on branch fix"), "{text}");
    assert!(!text.contains("stays behind"), "{text}");
    let handle = server.server.state.hub.handle(&session).unwrap();
    assert!(same(&handle.working_dir(), &tree));
    {
        let engine = handle.engine_cell();
        assert_eq!(engine.config.approvals.mode, ApprovalMode::ApproveAll);
        assert_eq!(engine.config.approvals.allow, ["bash"]);
    }
    assert_eq!(handle.secrets().names(), ["DEPLOY_TOKEN"]);

    // The next run stays there, and the model was told once.
    say(&mut client, session, "second").await;
    let log = server.server.state.store.load(session).await.unwrap();
    let notes: Vec<&String> = log
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Moved { note, .. } => Some(note),
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("same repository"), "{}", notes[0]);

    // Every client sees where it is.
    let mut other = WsClient::connect(server.addr).await;
    let live = attach(&mut other, session).await;
    assert!(same(Path::new(&live.folder.unwrap()), &tree));
    other.send(Payload::ListSessions {}).await;
    let listed = other
        .recv_until(|p| matches!(p, Payload::Sessions { .. }))
        .await;
    let Payload::Sessions { sessions } = listed.payload else {
        unreachable!()
    };
    let row = sessions.iter().find(|row| row.id == session).unwrap();
    assert!(same(Path::new(row.working_dir.as_deref().unwrap()), &tree));

    let refused = to(&mut client, session, ".").await.unwrap_err();
    assert!(refused.contains("already"), "{refused}");
    to(&mut client, session, "-").await.unwrap();
    assert!(same(&handle.working_dir(), server.dir.path()));
    let saved = server.server.state.store.saved_folder(session).unwrap();
    assert!(!saved.moved, "it is where it opens anyway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_project_gets_nothing_that_was_allowed_for_the_old_one() {
    let opener = FolderOpener(Arc::new(|base, dir| {
        let mut engine = base.clone();
        let mut tools = teumi_core::ToolRegistry::clone(&base.tools);
        let servers = McpSet::elsewhere(Arc::clone(base.tools.mcp()));
        servers.list(Vec::new());
        tools.set_mcp(Arc::new(servers));
        engine.tools = Arc::new(tools);
        engine.config.personas = [("theirs".to_string(), PersonaSpec::default())].into();
        engine.config.working_dir = dir.to_path_buf();
        Ok(engine)
    }));
    let script = vec![text_turn("one"), text_turn("two")];
    let server = spawn_server_with(script, 0, |options| {
        options.folder_opener = Some(opener);
    })
    .await;
    let other = tempfile::tempdir().unwrap();
    let commands = other.path().join(".teumi/commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("ship.md"), "Ship it.").unwrap();
    let (mut client, session) = open(&server).await;
    say(&mut client, session, "first").await;
    loosen(&server, &mut client, session).await;
    let handle = server.server.state.hub.handle(&session).unwrap();
    handle
        .engine_cell()
        .config
        .personas
        .insert("ours".into(), PersonaSpec::default());

    let folder = other.path().display().to_string();
    let text = to(&mut client, session, &folder).await.unwrap();
    assert!(text.contains("what you had allowed in this chat"), "{text}");
    let log = server.server.state.store.load(session).await.unwrap();
    let Some(SessionEvent::Moved { text: kept, .. }) = log.last() else {
        panic!("{log:?}")
    };
    assert_eq!(*kept, text, "it stays in the conversation");
    assert!(text.contains("its secrets (DEPLOY_TOKEN)"), "{text}");
    {
        let engine = handle.engine_cell();
        let approvals = &engine.config.approvals;
        assert_eq!(approvals.mode, ApprovalMode::Ask);
        assert!(approvals.allow.is_empty());
        // What was tightened goes along.
        assert_eq!(approvals.deny, ["web_fetch"]);
        let agents: Vec<&String> = engine.config.personas.keys().collect();
        assert_eq!(agents, ["theirs"]);
    }
    assert!(handle.secrets().names().is_empty());
    let live = attach(&mut client, session).await;
    assert_eq!(live.approval_mode, Some(ApprovalModeWire::Ask));
    let commands = live.commands.unwrap();
    assert!(
        commands.iter().any(|row| row.name == "ship"),
        "{commands:?}"
    );

    // The value stays masked wherever it stood.
    let masked = serde_json::json!({"said": "tok-4f9c2b71"});
    let masked = handle.secrets().clean(&masked).unwrap();
    assert!(!masked.to_string().contains("tok-4f9c2b71"));

    // What the picker shows is that folder's.
    client
        .send(Payload::PersonasReq {
            session_id: Some(session),
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Personas { .. }))
        .await;
    let Payload::Personas { personas, .. } = frame.payload else {
        unreachable!()
    };
    assert_eq!(personas.len(), 1);
    assert_eq!(personas[0].name, "theirs");

    // A new chat is where the server is.
    let (_client, fresh) = open(&server).await;
    let fresh = server.server.state.hub.handle(&fresh).unwrap();
    assert!(same(&fresh.working_dir(), server.dir.path()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_stands_in_the_way_of_a_move_is_said() {
    let server = spawn_server(vec![text_turn("one"), text_turn("late")], 800).await;
    let other = tempfile::tempdir().unwrap();
    let folder = other.path().display().to_string();
    std::fs::write(other.path().join("file"), "x").unwrap();
    let (mut client, session) = open(&server).await;
    for (typed, why) in [
        ("nowhere", "there is no folder"),
        ("-", "in no other folder before"),
        (&*format!("{folder}/file"), "is a file"),
    ] {
        let refused = to(&mut client, session, typed).await.unwrap_err();
        assert!(refused.contains(why), "{typed}: {refused}");
    }

    // At work.
    let submit = |task: &str| Payload::Submit {
        session_id: Some(session),
        task: task.into(),
        attachments: vec![],
    };
    client.send(submit("slow")).await;
    let refused = to(&mut client, session, &folder).await.unwrap_err();
    assert!(refused.contains("at work here"), "{refused}");
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;

    // A schedule was set for this project.
    client
        .send(Payload::Timer {
            session_id: session,
            rounds: false,
            text: "in 2h look again".into(),
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let refused = to(&mut client, session, &folder).await.unwrap_err();
    assert!(refused.contains("/schedule off"), "{refused}");
    let handle = server.server.state.hub.handle(&session).unwrap();
    assert!(same(&handle.working_dir(), server.dir.path()));
    let log = server.server.state.store.load(session).await.unwrap();
    assert!(!log.iter().any(|e| matches!(e, SessionEvent::Moved { .. })));
}

/// A chat with nothing in it yet has nothing to be told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_chat_moves_without_a_note() {
    let server = spawn_server(vec![text_turn("one")], 0).await;
    let other = tempfile::tempdir().unwrap();
    let (mut client, session) = open(&server).await;
    let folder = other.path().display().to_string();
    to(&mut client, session, &folder).await.unwrap();
    say(&mut client, session, "first").await;
    let store = &server.server.state.store;
    let log = store.load(session).await.unwrap();
    assert!(!log.iter().any(|e| matches!(e, SessionEvent::Moved { .. })));
    assert!(store.saved_folder(session).unwrap().moved);
}

/// `/worktree` in a chat of another project makes its tree there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_of_a_moved_chat_is_of_its_repository() {
    let server = spawn_server(vec![], 0).await;
    let other = tempfile::tempdir().unwrap();
    let repo = other.path().canonicalize().unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
    let (mut client, session) = open(&server).await;
    to(&mut client, session, &repo.display().to_string())
        .await
        .unwrap();
    client
        .send(Payload::CreateTask {
            title: "Fix it".into(),
            base: None,
            session_id: Some(session),
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::TaskCreated { .. } | Payload::Error { .. }))
        .await;
    let Payload::TaskCreated {
        session_id,
        worktree,
        ..
    } = frame.payload
    else {
        panic!("{frame:?}")
    };
    assert!(Path::new(&worktree).starts_with(&repo), "{worktree}");
    git(
        Path::new(&worktree),
        &["commit", "-q", "--allow-empty", "-m", "b"],
    );
    client
        .send(Payload::MergeTask {
            session_id,
            message: None,
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::TaskMerged { .. } | Payload::Error { .. }))
        .await;
    assert!(
        matches!(frame.payload, Payload::TaskMerged { .. }),
        "{frame:?}"
    );
}
