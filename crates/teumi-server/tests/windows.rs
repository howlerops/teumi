//! Several servers on one machine, one per terminal window: they share the
//! sessions directory and run at the same time.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{bash_call, DelayedProvider, TestBashTool, WsClient};
use teumi_core::{
    ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, SessionId, ToolRegistry,
};
use teumi_protocol::{ErrorKind, Payload};
use teumi_server::{BoundServer, ServeOptions};

/// A window's server in `folder`, over the sessions and data under `home`.
/// Its model takes 300 ms a turn: one `bash` call, then the answer `name`.
async fn window(home: &Path, folder: &Path, name: &str) -> BoundServer {
    std::fs::create_dir_all(folder).unwrap();
    let sessions = home.join("sessions");
    let mut answer = bash_call("c1");
    answer.text = name.into();
    answer.tool_calls.clear();
    answer.stop_reason = teumi_core::StopReason::EndTurn;
    let provider: Arc<dyn ModelProvider> = Arc::new(DelayedProvider {
        inner: teumi_core::testing::MockProvider::with_script(vec![bash_call("c1"), answer]),
        delay: Duration::from_millis(300),
    });
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(TestBashTool));
    let engine = Engine {
        selector: Arc::new(teumi_core::testing::StaticSelector::new(
            "mock-model",
            "mock",
        )),
        providers: [("mock".to_string(), provider)].into(),
        tools: Arc::new(tools),
        store: Arc::new(teumi_store::JsonlSessionStore::new(&sessions)),
        config: EngineConfig {
            working_dir: folder.to_path_buf(),
            default_model: "mock-model".into(),
            default_provider: "mock".into(),
            max_turns: 8,
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..Default::default()
            },
            self_check_on_finish: false,
            ..EngineConfig::default()
        },
    };
    let options = ServeOptions {
        listen: Some("127.0.0.1:0".into()),
        socket: Some(home.join("run").join(format!("{name}.sock"))),
        clients_dir: Some(home.join("clients")),
        sessions_dir: Some(sessions),
        for_app: true,
        ..ServeOptions::default()
    };
    teumi_server::bind_server(engine, &options).await.unwrap()
}

/// Submits a task in a new session and waits for the end of the run.
async fn run_task(client: &mut WsClient, task: &str) -> SessionId {
    client
        .send(Payload::Submit {
            session_id: None,
            task: task.into(),
            attachments: Vec::new(),
        })
        .await;
    let done = client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. } | Payload::Error { .. }))
        .await;
    assert!(
        matches!(done.payload, Payload::TurnDone { .. }),
        "{:?}",
        done.payload
    );
    done.session.expect("a session frame")
}

#[tokio::test]
async fn windows_run_at_once_each_in_its_folder_with_its_own_transcript() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let shared = root.path().join("shared");
    let other = root.path().join("other");
    // Two windows in one folder, a third in another.
    let servers = [
        window(&home, &shared, "one").await,
        window(&home, &shared, "two").await,
        window(&home, &other, "three").await,
    ];
    let runs = servers.iter().enumerate().map(|(n, server)| {
        let addr = server.ws_addr.unwrap();
        async move {
            let mut client = WsClient::connect(addr).await;
            let id = run_task(&mut client, &format!("task {n}")).await;
            (id, std::time::Instant::now())
        }
    });
    let (ids, ends): (Vec<_>, Vec<_>) = futures::future::join_all(runs).await.into_iter().unzip();
    // 600 ms each: one after the other, the last would end at least 1.2 s
    // after the first. How long they take on a busy machine says nothing.
    let apart = *ends.iter().max().unwrap() - *ends.iter().min().unwrap();
    assert!(
        apart < Duration::from_millis(1200),
        "the runs overlap: {apart:?}"
    );

    for (n, id) in ids.iter().enumerate() {
        let log = std::fs::read_to_string(home.join("sessions").join(format!("{id}.jsonl")))
            .expect("transcript");
        for other in 0..ids.len() {
            assert_eq!(
                log.contains(&format!("task {other}")),
                other == n,
                "window {n}'s transcript holds its own task only: {log}"
            );
        }
    }

    // Any window's session list names the folder each session runs in.
    let mut client = WsClient::connect(servers[0].ws_addr.unwrap()).await;
    client.send(Payload::ListSessions {}).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Sessions { .. }))
        .await;
    let Payload::Sessions { sessions } = frame.payload else {
        unreachable!()
    };
    for (id, folder) in ids.iter().zip([&shared, &shared, &other]) {
        let row = sessions.iter().find(|row| row.id == *id).expect("a row");
        assert_eq!(
            row.working_dir.as_deref(),
            Some(folder.display().to_string().as_str())
        );
    }
}

#[tokio::test]
async fn a_session_open_in_one_window_is_refused_in_another_until_it_closes() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let first = window(&home, root.path(), "first").await;
    let second = window(&home, root.path(), "second").await;
    let mut a = WsClient::connect(first.ws_addr.unwrap()).await;
    let mut b = WsClient::connect(second.ws_addr.unwrap()).await;
    let theirs = run_task(&mut a, "in the first window").await;
    let mine = run_task(&mut b, "in the second window").await;

    let attach = Payload::Attach {
        session_id: theirs,
        last_seq: 0,
    };
    for frame in [
        attach.clone(),
        Payload::Submit {
            session_id: Some(theirs),
            task: "from outside".into(),
            attachments: Vec::new(),
        },
        Payload::DeleteSession { session_id: theirs },
    ] {
        b.send(frame).await;
        let reply = b
            .recv_until(|p| matches!(p, Payload::Error { .. } | Payload::Snapshot { .. }))
            .await;
        let Payload::Error { message, .. } = reply.payload else {
            panic!("expected a refusal");
        };
        assert!(
            message.contains(&format!("teumi --resume={theirs}")),
            "{message}"
        );
    }
    // The refused attach left the second window on its own session.
    b.send(Payload::Submit {
        session_id: Some(mine),
        task: "still here".into(),
        attachments: Vec::new(),
    })
    .await;
    b.recv_until(|p| matches!(p, Payload::Event { .. })).await;

    // The first window closes: its sessions are free.
    first.state.hub.release_sessions();
    b.send(attach).await;
    let reply = b
        .recv_until(|p| match p {
            Payload::Snapshot { session_id, .. } => *session_id == theirs,
            Payload::Error { kind, .. } => *kind == Some(ErrorKind::Conflict),
            _ => false,
        })
        .await;
    assert!(
        matches!(reply.payload, Payload::Snapshot { .. }),
        "{:?}",
        reply.payload
    );
}

#[tokio::test]
async fn a_server_says_where_it_is_and_keeps_its_socket() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let server = window(&home, root.path(), "one").await;
    let socket = server.unix_path.clone().unwrap();
    let record = teumi_core::instances::ServerRecord::read(&socket).expect("a record");
    assert!(record.for_app && record.serves(root.path()));
    assert_eq!(record.address, format!("unix:{}", socket.display()));

    // A second server on the same socket is refused; the first still answers.
    assert!(teumi_server::unix::bind_private_socket(&socket).is_err());
    assert!(teumi_server::unix::answers(&socket));
}
