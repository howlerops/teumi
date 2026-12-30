//! What each step of a turn changed, asked for over the wire, with the real
//! tools.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_protocol::Payload;
use teumi_types::SessionId;
use teumi_view::filekinds::{FileKind, FileList, Work};

fn call(id: &str, tool: &str, args: serde_json::Value, words: &str) -> teumi_core::TurnResponse {
    let mut turn = common::bash_call(id);
    turn.tool_calls[0].name = tool.into();
    turn.tool_calls[0].arguments = args;
    turn.text = words.into();
    turn
}

fn shell(id: &str, command: &str, words: &str) -> teumi_core::TurnResponse {
    call(id, "bash", serde_json::json!({ "command": command }), words)
}

async fn done(client: &mut WsClient, session: SessionId, task: &str) {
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

async fn ask(client: &mut WsClient, session: SessionId, turn: Option<&str>) -> Work {
    let turn = turn.map(str::to_string);
    client
        .send(Payload::WorkReq {
            session_id: session,
            turn: turn.clone(),
        })
        .await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Work { .. }))
        .await;
    match frame.payload {
        Payload::Work { turn: of, work, .. } if of == turn => *work,
        other => panic!("{other:?}"),
    }
}

fn told(list: &FileList) -> Vec<(&str, u32, u32)> {
    let files = list.files.iter();
    files
        .map(|f| (f.path.as_str(), f.added, f.removed))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_step_has_its_own_part_of_a_file_and_the_session_the_whole() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    write("a.txt", "one\ntwo\nthree\n");
    write("Cargo.toml", "a\n");
    write("logo.bin", "\0\0");
    let git = |args: &[&str]| {
        let ran = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "start"]);
    write("mine.txt", "the user's own\n");
    let new = serde_json::json!({"path": "new.txt", "content": "hello\n"});
    let server = spawn_server(
        vec![
            shell(
                "c1",
                "sed -i.bak 's/two/2/' a.txt && rm a.txt.bak",
                "First the text.",
            ),
            call("c2", "write", new, "Now a new file. It has to be there."),
            shell("c3", "sed -i.bak 's/2/TWO/' a.txt && rm a.txt.bak", ""),
            text_turn("changed"),
            shell(
                "c4",
                "echo b >> Cargo.toml; printf '\\0\\1' > logo.bin",
                "The rest.",
            ),
            text_turn("done"),
        ],
        0,
    )
    .await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let created = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let session = created.session.expect("the new session");
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    {
        let handle = server.server.state.hub.handle(&session).unwrap();
        let mut engine = handle.engine_cell();
        engine.tools = Arc::new(teumi_tools::default_registry());
        engine.config.approvals.mode = teumi_core::ApprovalMode::ApproveAll;
        engine.config.working_dir = dir.path().to_path_buf();
    }
    assert_eq!(ask(&mut client, session, None).await.steps, []);

    done(&mut client, session, "change it").await;
    let work = ask(&mut client, session, None).await;
    let steps: Vec<_> = work
        .steps
        .iter()
        .map(|step| (step.id.as_str(), told(&step.list)))
        .collect();
    assert_eq!(
        steps,
        [
            ("call:c1", vec![("a.txt", 1, 1)]),
            ("call:c2", vec![("a.txt", 1, 1), ("new.txt", 1, 0)]),
        ]
    );
    assert_eq!(told(&work.all), [("a.txt", 1, 1), ("new.txt", 1, 0)]);
    assert_eq!((work.turn.files, work.turn.read), (2, 2));
    assert_eq!(work.outside, 1, "what the user wrote");

    done(&mut client, session, "and the rest").await;
    let work = ask(&mut client, session, None).await;
    assert_eq!(work.turn.files, 2, "also the one that is no text: {work:?}");
    assert_eq!(work.steps.len(), 1);
    let rest = &work.steps[0].list.files;
    assert_eq!((rest[0].path.as_str(), rest[0].first), ("Cargo.toml", true));
    assert_eq!((rest[1].path.as_str(), rest[1].unknown), ("logo.bin", true));
    assert_eq!(work.all.files.len(), 4);
    assert!(work.all.files.iter().all(|f| f.kind == FileKind::Read));
    // An earlier turn is asked for by one of its calls.
    let earlier = ask(&mut client, session, Some("c3")).await;
    assert_eq!(earlier.steps.len(), 2);

    // One file: from how the session found it to now.
    let read = |path: &str| Payload::WorkFileReq {
        session_id: session,
        path: path.into(),
    };
    client.send(read("a.txt")).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::WorkFile { .. }))
        .await;
    let Payload::WorkFile { file, lines, .. } = frame.payload else {
        unreachable!()
    };
    assert_eq!((file.added, file.removed), (1, 1));
    let lines: Vec<_> = lines
        .iter()
        .map(|l| (l.add, l.n, l.text.as_str()))
        .collect();
    assert_eq!(lines, [(false, 2, "two"), (true, 2, "TWO")]);
    client.send(read("mine.txt")).await;
    client
        .recv_until(|p| matches!(p, Payload::Error { .. }))
        .await;
    server.server.shutdown();
}
