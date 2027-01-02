//! `/skill-name`, `/skills`, `/style` and `/reload` over the wire.

mod common;

use common::{spawn_server, spawn_server_with, text_turn, WsClient};
use std::sync::{Arc, Mutex};
use teumi_core::mcp_set::McpSet;
use teumi_core::{Engine, McpServerStatus, McpState, PersonaSpec, SessionEvent, ToolRegistry};
use teumi_protocol::{ConfigPatch, Payload, SkillWire};
use teumi_server::WorkspaceReloader;
use uuid::Uuid;

/// Settings are saved to a config directory of this test binary's own.
fn config_file() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEUMI_CONFIG", dir.path());
        dir
    });
    dir.path().join("config.toml")
}

fn write(dir: &std::path::Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

async fn new_session(client: &mut WsClient) -> Uuid {
    client.send(Payload::NewSession { title: None }).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let session = frame.session.expect("the new session");
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    session
}

async fn skills(client: &mut WsClient, request: Payload) -> (Vec<SkillWire>, Vec<String>) {
    client.send(request).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Skills { .. } | Payload::Error { .. }))
        .await;
    match frame.payload {
        Payload::Skills {
            skills,
            command_rows,
        } => (skills, command_rows.into_iter().map(|c| c.name).collect()),
        other => panic!("expected skills, got {other:?}"),
    }
}

async fn error(client: &mut WsClient) -> String {
    match client
        .recv_until(|p| matches!(p, Payload::Error { .. }))
        .await
        .payload
    {
        Payload::Error { message, .. } => message,
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skill_runs_by_name_and_can_be_kept_from_the_model() {
    let config = config_file();
    let server = spawn_server(vec![text_turn("Shipped.")], 0).await;
    let dir = server.dir.path();
    write(
        dir,
        ".claude/skills/ship/SKILL.md",
        "---\nname: ship\ndescription: Ships it.\n---\nTag $ARGUMENTS, then push.\n",
    );
    write(dir, ".claude/commands/triage.md", "triage $ARGUMENTS");
    let mut client = WsClient::connect(server.addr).await;
    let session = new_session(&mut client).await;

    let request = Payload::SkillsReq {
        session_id: Some(session),
    };
    let (rows, commands) = skills(&mut client, request).await;
    assert_eq!(rows[0].name, "ship");
    assert_eq!(rows[0].source, ".claude/skills");
    assert!(rows[0].prompt_tokens > 0 && rows[0].body_tokens > 0 && rows[0].command);
    assert_eq!(commands[..2], ["triage", "ship"]);

    // Hidden: free, saved, and still a command.
    let hide = |hidden| Payload::SetSkillHidden {
        session_id: Some(session),
        name: "ship".into(),
        hidden,
    };
    let (rows, commands) = skills(&mut client, hide(true)).await;
    assert!(rows[0].hidden && rows[0].prompt_tokens == 0);
    assert!(commands.contains(&"ship".to_string()));
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("hidden = [\"ship\"]"), "{saved}");

    client
        .send(Payload::Submit {
            session_id: Some(session),
            task: "/ship v2".into(),
            attachments: vec![],
        })
        .await;
    let task = client
        .recv_until(|p| {
            matches!(
                p,
                Payload::Event {
                    event: SessionEvent::Task { .. }
                }
            )
        })
        .await;
    let Payload::Event {
        event: SessionEvent::Task { text, .. },
    } = task.payload
    else {
        unreachable!()
    };
    assert!(text.contains("Tag v2, then push."), "{text}");
    assert_eq!(teumi_types::typed_task(&text), "/ship v2");
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;

    let (rows, _) = skills(&mut client, hide(false)).await;
    assert!(!rows[0].hidden);
    client
        .send(Payload::SetSkillHidden {
            session_id: None,
            name: "nope".into(),
            hidden: true,
        })
        .await;
    assert!(error(&mut client).await.contains("no skill named `nope`"));
    client.close().await;
    server.server.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_style_is_picked_cleared_and_checked() {
    let server = spawn_server(vec![], 0).await;
    write(
        server.dir.path(),
        ".claude/output-styles/terse.md",
        "---\nname: Terse\ndescription: Few words.\n---\nUse few words.\n",
    );
    let mut client = WsClient::connect(server.addr).await;
    let session = new_session(&mut client).await;
    client.send(Payload::PersonasReq { session_id: None }).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Personas { .. }))
        .await;
    let Payload::Personas { styles, .. } = frame.payload else {
        unreachable!()
    };
    let names: Vec<&str> = styles.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["concise", "explanatory", "learning", "terse"]);

    let handle = server.server.state.hub.handle(&session).unwrap();
    let style = || handle.engine_cell().config.style.clone();
    let set = |name: &str| Payload::SetConfig {
        patch: ConfigPatch {
            style: Some(name.into()),
            ..ConfigPatch::default()
        },
    };
    client.send(set("Terse")).await;
    client
        .recv_until(|p| matches!(p, Payload::ConfigChanged { .. }))
        .await;
    assert_eq!(style().unwrap().instructions, "Use few words.");
    assert_eq!(handle.live_state().style.as_deref(), Some("terse"));

    client.send(set("nope")).await;
    let message = error(&mut client).await;
    assert!(message.contains("terse"), "{message}");
    assert!(style().is_some(), "a refused style changes nothing");

    client.send(set("default")).await;
    client
        .recv_until(|p| matches!(p, Payload::ConfigChanged { .. }))
        .await;
    assert!(style().is_none());
    client.close().await;
    server.server.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reload_hands_new_agents_and_tools_to_open_sessions() {
    // What the reloader builds: the running engine with one more agent and
    // no tools; an error while `broken` is set.
    let base: Arc<Mutex<Option<Engine>>> = Arc::default();
    let broken = Arc::new(Mutex::new(true));
    let (from, fails) = (Arc::clone(&base), Arc::clone(&broken));
    let reloader = WorkspaceReloader(Arc::new(move || {
        let (from, fails) = (Arc::clone(&from), Arc::clone(&fails));
        Box::pin(async move {
            if *fails.lock().unwrap() {
                anyhow::bail!("config.toml: expected `=`");
            }
            let mut engine = from.lock().unwrap().clone().unwrap();
            let row = |name: &str, state| McpServerStatus {
                name: name.into(),
                remote: false,
                from_project: false,
                signed_in: false,
                note: String::new(),
                state,
            };
            let ready = McpState::Ready {
                tools: ["a", "b", "c"].map(String::from).to_vec(),
                tokens: 9,
            };
            let mcp = McpSet::looking();
            mcp.list(vec![row("quick", ready), row("slow", McpState::Starting)]);
            let mut tools = ToolRegistry::new();
            tools.set_mcp(Arc::new(mcp));
            engine.tools = Arc::new(tools);
            engine
                .config
                .personas
                .insert("scout".into(), PersonaSpec::default());
            Ok(engine)
        })
    }));
    let server = spawn_server_with(vec![], 0, |options| {
        options.workspace_reloader = Some(reloader);
    })
    .await;
    let mut client = WsClient::connect(server.addr).await;
    let session = new_session(&mut client).await;
    let handle = server.server.state.hub.handle(&session).unwrap();
    *base.lock().unwrap() = Some(handle.engine_cell().clone());
    // The session's own choice of model stays.
    handle.engine_cell().config.default_model = "picked".into();

    client.send(Payload::Reload {}).await;
    let message = error(&mut client).await;
    assert!(
        message.contains("nothing reloaded: config.toml"),
        "{message}"
    );
    assert!(handle.engine_cell().config.personas.is_empty());

    *broken.lock().unwrap() = false;
    client.send(Payload::Reload {}).await;
    let frame = client
        .recv_until(|p| matches!(p, Payload::Reloaded { .. }))
        .await;
    let Payload::Reloaded { text, .. } = frame.payload else {
        unreachable!()
    };
    assert!(
        text.contains("1 agent, 1 MCP server (3 tools). Still starting: slow."),
        "{text}"
    );
    let engine = handle.engine_cell().clone();
    assert!(engine.config.personas.contains_key("scout"));
    assert!(engine.tools.specs().is_empty());
    assert_eq!(engine.config.default_model, "picked");
    assert!(server.server.state.hub.personas().contains_key("scout"));
    client.close().await;
    server.server.shutdown();
}
