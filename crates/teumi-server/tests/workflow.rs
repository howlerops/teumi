//! `/workflow` over the wire: a script's agents run beside the session, may
//! ask, and end with the script. A stand-in for `teumi` plays the script.
#![cfg(unix)]

mod common;

use common::{bash_call, spawn_server, text_turn, TestServer, WsClient};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use teumi_core::{SessionEvent, SessionId, TurnResponse};
use teumi_protocol::{Decision, PageKind, Payload};

/// `teumi workflow --folder F -- <name> <words>`: asks for one agent with the
/// words as its task, prints the answer.
const ONE_AGENT: &str = r#"#!/bin/sh
folder=$3; shift 5
printf '{"task":"%s","name":"count"}' "$*" > "$folder/part"
mv "$folder/part" "$folder/a.ask"
while [ ! -e "$folder/a.answer" ]; do sleep 0.05; done
cat "$folder/a.answer"
"#;

/// The same, but it gives up at once.
const GIVES_UP: &str = r#"#!/bin/sh
folder=$3
printf '{"task":"never mind"}' > "$folder/part"
mv "$folder/part" "$folder/a.ask"
while [ -e "$folder/a.ask" ]; do sleep 0.05; done
sleep 0.5
"#;

async fn idle(turns: Vec<TurnResponse>) -> (TestServer, WsClient, SessionId) {
    let server = spawn_server(turns, 0).await;
    let hub = &server.server.state.hub;
    let mut engine = hub.template().unwrap();
    let mut tools = (*engine.tools).clone();
    tools.register(Arc::new(teumi_tools::BashTool));
    tools.register(Arc::new(teumi_tools::DelegateTool::default()));
    engine.tools = Arc::new(tools);
    engine.config.jobs_outlive_run = true;
    hub.set_engine(engine);
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    (server, client, session)
}

fn stand_in(name: &str, script: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("teumi-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("teumi");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scripts_agent_asks_on_its_own_and_the_agent_hears_the_end() {
    let (server, mut client, session) = idle(vec![
        bash_call("c1"),
        text_turn("three files"),
        text_turn("There are three."),
    ])
    .await;
    let state = &server.server.state;
    let program = stand_in("one", ONE_AGENT);
    let note =
        teumi_server::workflow::start_with(state, session, "research what's here", &program).await;
    assert_eq!(note.unwrap(), "workflow started: research");
    let asked = client
        .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
        .await;
    let Payload::ApprovalRequested {
        request_id, agent, ..
    } = asked.payload
    else {
        unreachable!()
    };
    assert_eq!(agent.as_deref(), Some("workflow \u{b7} count"));
    client
        .send(Payload::Approve {
            request_id,
            decision: Decision::AllowOnce,
        })
        .await;
    // Its end wakes the idle session, which hears what the script printed.
    client
        .recv_until(|p| {
            matches!(p, Payload::Event { event: SessionEvent::Message { message, .. } }
                if message.content.contains("three files"))
        })
        .await;
    client
        .recv_until(|p| {
            matches!(p, Payload::Event { event: SessionEvent::Message { message, .. } }
                if message.content == "There are three.")
        })
        .await;
    let log = state.store.load(session).await.unwrap();
    // The agent worked in a session of its own, though this one was empty.
    let theirs = |e: &SessionEvent| matches!(e, SessionEvent::Message { message, .. } if message.content == "research what's here");
    assert!(!log.iter().any(theirs), "{log:?}");
    assert!(log.iter().any(
        |e| matches!(e, SessionEvent::Usage { model, .. } if model.starts_with("workflow ("))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_end_with_their_script() {
    // The agent waits for an answer nobody gives.
    let (server, mut client, session) = idle(vec![bash_call("c1"), text_turn("noted")]).await;
    let state = &server.server.state;
    let program = stand_in("quits", GIVES_UP);
    teumi_server::workflow::start_with(state, session, "research x", &program)
        .await
        .unwrap();
    client
        .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
        .await;
    for _ in 0..100 {
        if teumi_core::subagent::live_agents(session).is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the agent outlived its workflow");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_workflow_is_refused_and_the_page_lists_them() {
    let (_server, mut client, session) = idle(vec![]).await;
    client
        .send(Payload::Workflow {
            session_id: Some(session),
            text: "nope".into(),
        })
        .await;
    let refused = client
        .recv_until(|p| matches!(p, Payload::Error { .. }))
        .await;
    assert!(
        matches!(&refused.payload, Payload::Error { message, .. } if message.starts_with("no workflow `nope`")),
        "{refused:?}"
    );
    client
        .send(Payload::PageReq {
            session_id: Some(session),
            page: PageKind::Workflows,
        })
        .await;
    let page = client
        .recv_until(|p| matches!(p, Payload::Page { .. }))
        .await;
    assert!(
        matches!(&page.payload, Payload::Page { text, .. } if text.contains("\n/workflow research\n"))
    );
}

/// A later message goes on in the session; an agent it delegates to does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegate_of_a_later_message_works_in_its_own_session() {
    let mut call = bash_call("c1");
    call.tool_calls[0].name = "delegate".into();
    call.tool_calls[0].arguments = serde_json::json!({"task": "look around"});
    let (server, mut client, session) = idle(vec![
        text_turn("hello"),
        call,
        text_turn("looked"),
        text_turn("done"),
    ])
    .await;
    for task in ["hi", "have it looked at"] {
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
    let log = server.server.state.store.load(session).await.unwrap();
    let said: Vec<&str> = log
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Message { message, .. } => Some(message.content.as_str()),
            _ => None,
        })
        .collect();
    assert!(!said.contains(&"look around"), "{said:?}");
    let all = server.server.state.store.list().await.unwrap();
    assert_eq!(all.len(), 2, "{said:?}");
}

/// Esc while a sub-agent works leaves the sub-agent's session newer than the
/// chat's. The list says whose it is, so no client goes on with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_off_turn_leaves_a_subagent_that_the_list_names_as_one() {
    let mut call = bash_call("c1");
    call.tool_calls[0].name = "delegate".into();
    call.tool_calls[0].arguments = serde_json::json!({"task": "look around"});
    let (_server, mut client, session) = idle(vec![call, bash_call("c2")]).await;
    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: "have it looked at".into(),
            attachments: vec![],
        })
        .await;
    // The sub-agent asks before its command; the user stops the turn.
    client
        .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
        .await;
    client
        .send(Payload::Interrupt {
            session_id: session,
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnAborted { .. }))
        .await;
    client.send(Payload::ListSessions {}).await;
    let listed = client
        .recv_until(|p| matches!(p, Payload::Sessions { .. }))
        .await;
    let Payload::Sessions { sessions } = listed.payload else {
        unreachable!()
    };
    let rows: Vec<_> = sessions.iter().map(|row| (row.id, row.agent_of)).collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].1, Some(session), "the newest: {rows:?}");
    assert_eq!(rows[1], (session, None));
}
