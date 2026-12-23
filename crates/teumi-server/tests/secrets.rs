//! `/secret` end to end: a real `bash` gets the value, and from then on
//! neither the model, the log on disk nor a client ever does.

mod common;

use common::{spawn_server, text_turn, WsClient};
use std::sync::Arc;
use teumi_core::testing::MockProvider;
use teumi_protocol::Payload;

const VALUE: &str = "tok-4f9c2b71&x";

fn call(tool: &str, arguments: serde_json::Value) -> teumi_core::TurnResponse {
    let mut turn = common::bash_call("c1");
    turn.tool_calls[0].name = tool.into();
    turn.tool_calls[0].arguments = arguments;
    turn
}

/// Everything up to and including the first frame `last` accepts, as text.
async fn hear(client: &mut WsClient, last: impl Fn(&Payload) -> bool) -> String {
    let mut heard = String::new();
    loop {
        let frame = client.recv().await;
        heard.push_str(&serde_json::to_string(&frame).unwrap());
        heard.push('\n');
        if last(&frame.payload) {
            return heard;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_gets_the_value_and_nobody_else_sees_it() {
    let server = spawn_server(vec![], 0).await;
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
    client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    let model = Arc::new(MockProvider::with_script(vec![
        text_turn("noted"),
        call(
            "bash",
            serde_json::json!({"command": "printf %s \"$DEPLOY_TOKEN\" > out.txt; env | grep DEPLOY"}),
        ),
        call(
            "write",
            serde_json::json!({"path": "copy.txt", "content": "t=[secret DEPLOY_TOKEN]"}),
        ),
        text_turn("done"),
    ]));
    let hub = &server.server.state.hub;
    let handle = hub.handle(&session).unwrap();
    {
        let mut engine = handle.engine_cell();
        engine.tools = Arc::new(teumi_tools::default_registry());
        engine.config.approvals.mode = teumi_core::ApprovalMode::ApproveAll;
    }
    // Providers rebuilt after a sign-in go behind the secrets as well.
    let mut fresh = handle.engine_cell().clone();
    fresh.providers.insert("mock".into(), model.clone());
    assert!(hub.apply_reload(&fresh));
    let submit = |task: String| Payload::Submit {
        session_id: Some(session),
        task,
        attachments: vec![],
    };
    let done = |p: &Payload| matches!(p, Payload::TurnDone { .. });

    // The user pastes it into the chat first.
    client.send(submit(format!("my token is {VALUE}"))).await;
    assert!(hear(&mut client, done).await.contains("tok-4f9c2b71"));

    let set = |value: Option<&str>| Payload::SetSecret {
        session_id: session,
        name: "DEPLOY_TOKEN".into(),
        value: value.map(String::from),
    };
    client.send(set(Some("short"))).await;
    let refused = hear(&mut client, |p| matches!(p, Payload::Error { .. })).await;
    assert!(refused.contains("at least 8 characters"), "{refused}");
    client.send(set(Some(VALUE))).await;
    // The answer and the conversation without the value, in either order.
    let mut heard = String::new();
    while !(heard.contains("\"type\":\"note\"") && heard.contains("\"type\":\"snapshot\"")) {
        heard += &hear(&mut client, |_| true).await;
    }
    assert!(heard.contains("my token is [secret DEPLOY_TOKEN]"));
    assert!(heard.contains("already in this conversation"), "{heard}");
    assert_eq!(handle.live_state().secrets, ["DEPLOY_TOKEN"]);

    let log = server.dir.path().join("sessions");
    let on_disk = || {
        let mut text = String::new();
        for entry in std::fs::read_dir(&log).unwrap() {
            text += &std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        }
        text
    };
    let before = on_disk().matches("tok-4f9c2b71").count();
    client.send(submit(format!("deploy with {VALUE}"))).await;
    heard += &hear(&mut client, done).await;
    assert!(!heard.contains("tok-4f9c2b71"), "{heard}");
    assert!(heard.contains("DEPLOY_TOKEN=[secret DEPLOY_TOKEN]"));
    assert_eq!(on_disk().matches("tok-4f9c2b71").count(), before);

    let dir = server.dir.path();
    assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap(), VALUE);
    assert!(!dir.join("copy.txt").exists(), "a marker was written");

    // The first request came before; the later ones carry no value, name
    // the variable, and say why the write was refused.
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    let later = format!("{:?}", &requests[1..]);
    assert!(!later.contains("tok-4f9c2b71"), "{later}");
    assert!(requests[1].system.contains("$DEPLOY_TOKEN"));
    assert!(later.contains("use the variable $DEPLOY_TOKEN"));

    client.send(set(None)).await;
    hear(&mut client, |p| matches!(p, Payload::Note { .. })).await;
    assert!(handle.live_state().secrets.is_empty());
}
