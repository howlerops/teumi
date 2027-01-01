//! `/btw`, `/recap`, `/handoff`, `/subtask` and `/pause` over the wire.

mod common;

use common::{bash_call, spawn_server, text_turn, TestServer, WsClient};
use std::sync::Arc;
use teumi_core::testing::MockProvider;
use teumi_core::{SessionEvent, SessionId, TurnResponse};
use teumi_protocol::{Decision, Payload};
use teumi_types::{Phase, PlanItem, PlanState, SideTurn};

/// A client attached to a fresh session whose model says `turns`, with the
/// first message ("start") answered by the first of them.
async fn started(turns: Vec<TurnResponse>) -> (TestServer, WsClient, SessionId, Arc<MockProvider>) {
    let server = spawn_server(vec![], 0).await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    let model = Arc::new(MockProvider::with_script(turns));
    let hub = &server.server.state.hub;
    let handle = hub.handle(&session).unwrap();
    let mut fresh = handle.engine_cell().clone();
    fresh.providers.insert("mock".into(), model.clone());
    assert!(hub.apply_reload(&fresh));
    client
        .send(Payload::Attach {
            session_id: session,
            last_seq: 0,
        })
        .await;
    client.send(submit(session, "start")).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    (server, client, session, model)
}

fn submit(session: SessionId, task: &str) -> Payload {
    Payload::Submit {
        session_id: Some(session),
        task: task.into(),
        attachments: vec![],
    }
}

fn error_text(payload: &Payload) -> &str {
    match payload {
        Payload::Error { message, .. } => message,
        other => panic!("not an error: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn side_questions_a_recap_and_a_handoff_leave_the_session_alone() {
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        text_turn("about a minute"),
        text_turn("You started it."),
        text_turn("GOAL: start"),
        text_turn("going on"),
    ])
    .await;
    client
        .send(Payload::Btw {
            session_id: session,
            question: "how long?".into(),
            earlier: vec![SideTurn {
                question: "hm?".into(),
                answer: "yes".into(),
            }],
        })
        .await;
    let answer = client
        .recv_until(|p| matches!(p, Payload::BtwAnswer { .. }))
        .await;
    assert_eq!(answer.session, Some(session));
    match answer.payload {
        Payload::BtwAnswer {
            question,
            answer,
            error,
        } => assert_eq!(
            (question.as_str(), answer.as_str(), error),
            ("how long?", "about a minute", None)
        ),
        _ => unreachable!(),
    }
    client
        .send(Payload::Recap {
            session_id: session,
        })
        .await;
    let note = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    assert!(matches!(note.payload, Payload::Note { text } if text == "You started it."));

    client
        .send(Payload::Handoff {
            session_id: session,
            focus: Some("the second half".into()),
        })
        .await;
    let ready = client
        .recv_until(|p| matches!(p, Payload::HandoffReady { .. }))
        .await;
    let Payload::HandoffReady {
        session_id: fresh, ..
    } = ready.payload
    else {
        unreachable!()
    };
    let store = &server.server.state.store;
    let log = store.load(fresh).await.unwrap();
    assert!(
        matches!(&log[..], [SessionEvent::Compaction { summary, .. }] if summary == "GOAL: start"),
        "{log:?}"
    );
    assert!(store
        .list()
        .await
        .unwrap()
        .iter()
        .any(|m| m.id == fresh && m.title == "the second half"));
    // The conversation goes on without any of it.
    client.send(submit(session, "go on")).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    let last = &model.requests()[4];
    let said: Vec<&str> = last.messages.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(said, ["start", "started", "go on"]);
}

/// A handed-over chat goes on planning, with the plan that waits and the
/// steps that are left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handoff_takes_the_phase_and_the_plan_along() {
    let (server, mut client, session, _model) =
        started(vec![text_turn("started"), text_turn("GOAL: start")]).await;
    let state = &server.server.state;
    let step = |text: &str, status: &str| PlanItem {
        text: text.into(),
        done_criteria: "it runs".into(),
        status: status.into(),
    };
    let items = vec![step("look", "done"), step("change it", "pending")];
    let plan = SessionEvent::Plan { items };
    state.store.append(session, &plan).await.unwrap();
    let set = PlanState {
        planning: true,
        waits: true,
    };
    state.store.save_plan_state(session, set).unwrap();
    client
        .send(Payload::Handoff {
            session_id: session,
            focus: None,
        })
        .await;
    let ready = client
        .recv_until(|p| matches!(p, Payload::HandoffReady { .. }))
        .await;
    let Payload::HandoffReady {
        session_id: fresh, ..
    } = ready.payload
    else {
        unreachable!()
    };
    let log = state.store.load(fresh).await.unwrap();
    assert!(
        matches!(&log[..], [SessionEvent::Compaction { .. }, SessionEvent::Plan { items }] if items.len() == 2),
        "{log:?}"
    );
    let live = state.hub.handle(&fresh).unwrap().live_state();
    assert_eq!((live.phase, live.plan_pending), (Some(Phase::Plan), true));
}

/// A goal typed as a message shows in every client, goes along with a handoff
/// and is gone once a reviewer agrees.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_goal_is_the_sessions_until_it_is_met() {
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        text_turn("Which port?\n\nGOAL BLOCKED: the port"),
        text_turn("TASK: it runs"),
        text_turn("It runs on 80.\n\nGOAL COMPLETE"),
        text_turn("VERDICT: PASS"),
    ])
    .await;
    let is_goal = |payload: &Payload, goal: &str| matches!(payload, Payload::ConfigChanged { patch } if patch.goal.as_deref() == Some(goal));
    client.send(submit(session, "/goal it runs")).await;
    client.recv_until(|p| is_goal(p, "it runs")).await;
    client
        .recv_until(|p| {
            matches!(p, Payload::Event { event: SessionEvent::Progress { text } }
                if text.contains("waits for you. The goal stays set"))
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    let hub = &server.server.state.hub;
    assert_eq!(hub.handle(&session).unwrap().live_state().goal, "it runs");

    let handoff = Payload::Handoff {
        session_id: session,
        focus: None,
    };
    client.send(handoff).await;
    let ready = client
        .recv_until(|p| matches!(p, Payload::HandoffReady { .. }))
        .await;
    let Payload::HandoffReady {
        session_id: fresh, ..
    } = ready.payload
    else {
        unreachable!()
    };
    assert_eq!(hub.handle(&fresh).unwrap().live_state().goal, "it runs");

    client.send(submit(session, "80")).await;
    client.recv_until(|p| is_goal(p, "")).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    assert_eq!(server.server.state.store.saved_goal(session), None);
    assert_eq!(model.requests().len(), 5);

    // `/goal off` in one that still has it.
    let store = &server.server.state.store;
    assert_eq!(store.saved_goal(fresh).as_deref(), Some("it runs"));
    let off = teumi_protocol::ConfigPatch {
        goal: Some(String::new()),
        ..Default::default()
    };
    hub.handle(&fresh).unwrap().apply_config(&off).unwrap();
    assert_eq!(store.saved_goal(fresh), None);
}

/// A subtask works while the session is idle, may ask the user, and its
/// result is in the conversation for the next message.
/// What was scheduled runs in the chat one goes on in, and nowhere else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handoff_takes_the_schedule_along() {
    let (server, mut client, session, _model) =
        started(vec![text_turn("started"), text_turn("GOAL: start")]).await;
    client
        .send(Payload::Timer {
            session_id: session,
            rounds: false,
            text: "daily 9:00 look at the build".into(),
        })
        .await;
    let hub = &server.server.state.hub;
    let wake = |id| hub.handle(&id).unwrap().live_state().wake;
    client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    let before = wake(session).expect("scheduled");
    client
        .send(Payload::Handoff {
            session_id: session,
            focus: None,
        })
        .await;
    let ready = client
        .recv_until(|p| matches!(p, Payload::HandoffReady { .. } | Payload::Error { .. }))
        .await;
    let Payload::HandoffReady { session_id, text } = ready.payload else {
        panic!("{:?}", ready.payload)
    };
    assert!(text.ends_with("; what was scheduled runs here"), "{text}");
    assert_eq!(wake(session), None);
    assert_eq!(wake(session_id), Some(before));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subtask_asks_on_its_own_and_reports_into_the_conversation() {
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        bash_call("c1"),
        text_turn("the side job is done"),
        text_turn("good"),
    ])
    .await;
    client
        .send(Payload::Subtask {
            session_id: session,
            task: "do the side job".into(),
        })
        .await;
    let asked = client
        .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
        .await;
    let Payload::ApprovalRequested {
        request_id, agent, ..
    } = asked.payload
    else {
        unreachable!()
    };
    assert_eq!(agent.as_deref(), Some("subtask \u{b7} do the side job"));
    // Esc with no run active leaves its question plan_state.
    let handle = server.server.state.hub.handle(&session).unwrap();
    assert!(!handle.interrupt());
    assert!(handle.live_state().pending_approval.is_some());
    // Its files and its place in the log stay put meanwhile.
    client
        .send(Payload::Rewind {
            session_id: session,
            at: 0,
            conversation: true,
            files: true,
        })
        .await;
    let refused = client
        .recv_until(|p| matches!(p, Payload::Error { .. }))
        .await;
    assert!(error_text(&refused.payload).contains("do the side job is at work"));
    client
        .send(Payload::Approve {
            request_id,
            decision: Decision::AllowOnce,
        })
        .await;
    let settled = client
        .recv_until(|p| matches!(p, Payload::AgentFinished { .. }))
        .await;
    assert!(matches!(
        settled.payload,
        Payload::AgentFinished { ok: true, brief, .. } if brief == "the side job is done"
    ));
    client
        .recv_until(|p| {
            matches!(p, Payload::Event { event: SessionEvent::Message { message, .. } }
                if message.content.starts_with("[subtask finished] do the side job"))
        })
        .await;
    client.send(submit(session, "thanks")).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    let last = &model.requests()[3];
    assert!(last.messages[2].content.ends_with("the side job is done"));
    // The copy is a session of its own, named after its task.
    let metas = server.server.state.store.list().await.unwrap();
    assert!(metas
        .iter()
        .any(|m| m.title == "subtask \u{b7} do the side job"));

    // Its work can be read: from what it was told on, and only by its own.
    let copy = metas
        .iter()
        .find(|m| m.agent_of == Some(session))
        .unwrap()
        .id;
    let read = |session_id, agent, after| Payload::AgentLogReq {
        session_id,
        agent,
        after,
    };
    client.send(read(session, copy, 0)).await;
    let log = client
        .recv_until(|p| matches!(p, Payload::AgentLog { .. }))
        .await;
    let Payload::AgentLog { count, events, .. } = log.payload else {
        unreachable!()
    };
    let SessionEvent::Task { text, .. } = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(teumi_types::agent_task(text), "do the side job");
    assert!(events
        .iter()
        .any(|e| matches!(e, SessionEvent::ToolResult { .. })));
    client.send(read(session, copy, count)).await;
    let news = client
        .recv_until(|p| matches!(p, Payload::AgentLog { .. }))
        .await;
    assert!(matches!(news.payload, Payload::AgentLog { events, .. } if events.is_empty()));
    let stranger = server
        .server
        .state
        .store
        .create_session("other")
        .await
        .unwrap()
        .id;
    client.send(read(session, stranger, 0)).await;
    let refused = client
        .recv_until(|p| matches!(p, Payload::Error { .. }))
        .await;
    assert!(error_text(&refused.payload).contains("no helper of this session"));
}

/// The server was started again since: the sub-agents of the chat are read
/// from their own logs, and only the chat's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reopened_chat_lists_the_subagents_it_had() {
    let server = spawn_server(vec![], 0).await;
    let store = server.server.state.store.clone();
    let session = |title: &'static str| {
        let store = store.clone();
        async move { store.create_session(title).await.unwrap().id }
    };
    let task = |text: &str| SessionEvent::Task {
        text: text.into(),
        attachments: vec![],
    };
    let said = |text: &str| SessionEvent::Message {
        message: teumi_core::Message::assistant(text),
        parent_id: None,
    };
    let chat = session("the chat").await;
    store.append(chat, &task("start")).await.unwrap();
    let done = session("explore").await;
    let cut = session("explore").await;
    let other = session("explore").await;
    for (id, lead) in [(done, chat), (cut, done), (other, other)] {
        store.set_agent_of(id, lead).await.unwrap();
    }
    for event in [task("Find the callers\nof f"), said("There are two.")] {
        store.append(done, &event).await.unwrap();
    }
    store.append(cut, &task("Read a.rs")).await.unwrap();

    let mut client = WsClient::connect(server.addr).await;
    client
        .send(Payload::Attach {
            session_id: chat,
            last_seq: 0,
        })
        .await;
    let snapshot = client
        .recv_until(|p| matches!(p, Payload::Snapshot { .. }))
        .await;
    let Payload::Snapshot { live, .. } = snapshot.payload else {
        unreachable!()
    };
    assert!(live.subagents.is_empty());
    let rows: Vec<(&str, Option<bool>, Option<String>)> = live
        .past_subagents
        .iter()
        .map(|row| (row.label.as_str(), row.done, row.parent_id.clone()))
        .collect();
    assert_eq!(
        rows,
        [
            ("Find the callers", Some(true), None),
            ("Read a.rs", Some(false), Some(done.to_string())),
        ]
    );
    let row = &live.past_subagents[0];
    assert_eq!(row.session_id, Some(done.to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_holds_the_run_until_it_is_lifted_or_stopped() {
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        bash_call("c1"),
        text_turn("done"),
        bash_call("c2"),
    ])
    .await;
    let pause = |paused| Payload::Pause {
        session_id: session,
        paused,
    };
    // Nothing to hold and nothing to stop: a note, not an error.
    let stop = Payload::Interrupt {
        session_id: session,
    };
    for nothing_to_do in [pause(true), stop] {
        client.send(nothing_to_do).await;
        let said = client
            .recv_until(|p| matches!(p, Payload::Note { .. } | Payload::Error { .. }))
            .await;
        assert!(
            matches!(&said.payload, Payload::Note { text } if text == "nothing is running"),
            "{said:?}"
        );
    }

    let handle = server.server.state.hub.handle(&session).unwrap();
    let allow = |frame: teumi_protocol::Frame| match frame.payload {
        Payload::ApprovalRequested { request_id, .. } => Payload::Approve {
            request_id,
            decision: Decision::AllowOnce,
        },
        _ => unreachable!(),
    };
    client.send(submit(session, "work")).await;
    let ask = client
        .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
        .await;
    client.send(pause(true)).await;
    client
        .recv_until(|p| matches!(p, Payload::PauseChanged { paused: true }))
        .await;
    assert!(handle.live_state().paused);
    client.send(allow(ask)).await;
    // The command it was at ends; the next request waits.
    client
        .recv_until(|p| {
            matches!(
                p,
                Payload::Event {
                    event: SessionEvent::ToolResult { .. }
                }
            )
        })
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(model.requests().len(), 2);
    client.send(pause(false)).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    assert_eq!(model.requests().len(), 3);

    // A stop lifts it as well.
    client.send(submit(session, "more")).await;
    client
        .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
        .await;
    client.send(pause(true)).await;
    client
        .recv_until(|p| matches!(p, Payload::PauseChanged { paused: true }))
        .await;
    client
        .send(Payload::Interrupt {
            session_id: session,
        })
        .await;
    client
        .recv_until(|p| matches!(p, Payload::PauseChanged { paused: false }))
        .await;
    assert!(!handle.live_state().paused);
}

/// `/review` reads the change itself, asks a fresh context about it, and puts
/// the findings, ranked, into the conversation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_review_puts_ranked_findings_into_the_conversation() {
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        text_turn("VERDICT: NEEDS_FIX\nP2 a:2 - late. Fix: sort.\nP1 a:1 - wrong. Fix: 2."),
        text_turn("fixed"),
    ])
    .await;
    let handle = server.server.state.hub.handle(&session).unwrap();
    let dir = handle.working_dir();
    let out = std::process::Command::new("sh")
        .args(["-ec", "git init -q; echo one > a"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    let review = |what: &str| Payload::Review {
        session_id: session,
        what: what.into(),
    };
    client.send(review("nope")).await;
    let refused = client
        .recv_until(|p| matches!(p, Payload::Error { .. }))
        .await;
    assert!(error_text(&refused.payload).contains("`nope`"));

    client
        .send(Payload::DiffReq {
            session_id: session,
            what: String::new(),
        })
        .await;
    let shown = client
        .recv_until(|p| matches!(p, Payload::Diff { .. }))
        .await;
    assert!(
        matches!(&shown.payload, Payload::Diff { title, diff, cut: false }
        if title == "uncommitted changes" && diff.contains("+one"))
    );

    client.send(review("security mind the ones")).await;
    let note = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    assert!(matches!(&note.payload, Payload::Note { text }
        if text == "security review started: uncommitted changes"));
    let said = client
        .recv_until(|p| {
            matches!(p, Payload::Event { event: SessionEvent::Message { message, .. } }
                if message.content.starts_with("[review finished] uncommitted changes"))
        })
        .await;
    let Payload::Event {
        event: SessionEvent::Message { message, .. },
    } = said.payload
    else {
        unreachable!()
    };
    assert!(message
        .content
        .contains("1. **P1** `a:1` wrong. Fix: 2.\n2. **P2** `a:2`"));
    let asked = &model.requests()[1];
    assert!(asked.system.contains("security problems it introduces"));
    assert_eq!(asked.messages.len(), 1, "it does not see the conversation");
    let text = &asked.messages[0].content;
    assert!(text.contains("+one") && text.contains("mind the ones"));

    client.send(submit(session, "fix 1")).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    let last = &model.requests()[2];
    assert!(last.messages[2].content.contains("1. **P1**"));
}

fn write_call(id: &str, path: &str) -> TurnResponse {
    let mut turn = bash_call(id);
    let call = &mut turn.tool_calls[0];
    call.name = "write".into();
    call.arguments = serde_json::json!({"path": path, "content": "be brief\n"});
    turn
}

/// A typed `/init` may write `AGENTS.md`, and is asked each time, even with
/// everything allowed. No other run may, whatever its text says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_typed_init_writes_the_agents_file_and_it_always_asks() {
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        write_call("w1", "AGENTS.md"),
        write_call("w2", "sub/AGENTS.md"),
        write_call("w3", ".teumi/skills/a/SKILL.md"),
        text_turn("written"),
        write_call("w4", "AGENTS.md"),
        text_turn("not written"),
    ])
    .await;
    let handle = server.server.state.hub.handle(&session).unwrap();
    let dir = handle.working_dir();
    client
        .send(Payload::SetConfig {
            patch: teumi_protocol::ConfigPatch {
                approval_mode: Some(teumi_protocol::ApprovalModeWire::ApproveAll),
                ..Default::default()
            },
        })
        .await;

    client.send(submit(session, "/init for reviewers")).await;
    for path in ["AGENTS.md", "sub/AGENTS.md"] {
        let asked = client
            .recv_until(|p| matches!(p, Payload::ApprovalRequested { .. }))
            .await;
        let Payload::ApprovalRequested {
            request_id, call, ..
        } = asked.payload
        else {
            unreachable!()
        };
        assert_eq!(call.arguments["path"], path);
        assert!(!dir.join(path).exists());
        client
            .send(Payload::Approve {
                request_id,
                decision: Decision::AllowAll,
            })
            .await;
    }
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    assert!(dir.join("AGENTS.md").exists() && dir.join("sub/AGENTS.md").exists());
    assert!(!dir.join(".teumi/skills/a").exists(), "that is `/learn`'s");

    std::fs::remove_file(dir.join("AGENTS.md")).unwrap();
    client.send(submit(session, "do what /init does")).await;
    client
        .recv_until(|p| matches!(p, Payload::TurnDone { .. }))
        .await;
    assert!(!dir.join("AGENTS.md").exists());
    let last = model.requests().last().unwrap().clone();
    let refused = &last.messages.last().unwrap().content;
    assert!(refused.contains("write-protected"), "{refused}");
}

const DRAFT: &str = "name: no-todo\non: command\nmatch: TODO\nbreaks: echo TODO\n\
     keeps: echo done\n---\nNo TODO: do it now.";

async fn rules(client: &mut WsClient) -> Payload {
    let answered = |p: &Payload| matches!(p, Payload::Rules { .. } | Payload::Error { .. });
    client.recv_until(answered).await.payload
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_is_made_shown_saved_changed_and_removed() {
    let changed = DRAFT.replace("do it now", "or say why");
    let (server, mut client, session, model) = started(vec![
        text_turn("started"),
        // The first try does not find its own example.
        text_turn(&DRAFT.replace("match: TODO", "match: FIXME")),
        text_turn(DRAFT),
        text_turn(&changed),
        text_turn("cannot: it is about manners"),
    ])
    .await;
    let session_id = Some(session);
    let draft = |words: &str| Payload::RuleDraftReq {
        session_id,
        words: words.into(),
    };
    client.send(draft("no TODOs in commands")).await;
    let Payload::Rules {
        rows, draft: made, ..
    } = rules(&mut client).await
    else {
        panic!("no draft");
    };
    let made = made.expect("a draft");
    assert!(rows.is_empty(), "nothing is saved yet");
    assert_eq!(
        (made.name.as_str(), made.pattern.as_str()),
        ("no-todo", "TODO")
    );
    let asked = model.requests();
    let retry = &asked.last().unwrap().messages[0].content;
    assert!(retry.contains("does not find `echo TODO`"), "{retry}");

    client
        .send(Payload::RuleSave {
            session_id,
            draft: made,
            personal: false,
        })
        .await;
    let Payload::Rules { rows, text, .. } = rules(&mut client).await else {
        panic!("not saved");
    };
    assert!(text.unwrap().starts_with("saved .teumi/rules/no-todo.md"));
    assert_eq!(rows[0].source, ".teumi/rules/no-todo.md");
    let file = server.dir.path().join(".teumi/rules/no-todo.md");
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .contains("do it now"));

    // Its name and a colon change it in its place.
    client.send(draft("no-todo: or say why")).await;
    let Payload::Rules {
        draft: Some(new), ..
    } = rules(&mut client).await
    else {
        panic!("no draft");
    };
    assert_eq!(new.source, ".teumi/rules/no-todo.md");
    client
        .send(Payload::RuleSave {
            session_id,
            draft: new,
            personal: true,
        })
        .await;
    let Payload::Rules { rows, .. } = rules(&mut client).await else {
        panic!("not saved");
    };
    assert_eq!(
        (rows.len(), rows[0].text.as_str()),
        (1, "No TODO: or say why.")
    );

    client.send(draft("be kind")).await;
    let refused = rules(&mut client).await;
    assert!(error_text(&refused).contains("no pattern can catch that (it is about manners)"));
    let source = rows[0].source.clone();
    client
        .send(Payload::RuleRemove { session_id, source })
        .await;
    assert!(matches!(rules(&mut client).await, Payload::Rules { rows, .. } if rows.is_empty()));
    assert!(!file.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_other_agents_have_is_listed_and_brought_in() {
    use teumi_server::{SyncControl, SyncDone, SyncRow, SyncState};
    let on = Arc::new(std::sync::Mutex::new(false));
    let (now, set) = (on.clone(), on.clone());
    let control = SyncControl {
        rows: Arc::new(move || {
            Ok(vec![SyncRow {
                id: "codex:skills".into(),
                from: "Codex".into(),
                text: "2 skills".into(),
                detail: String::new(),
                state: if *now.lock().unwrap() {
                    SyncState::On
                } else {
                    SyncState::New
                },
                main: true,
                sign_in: String::new(),
            }])
        }),
        set: Arc::new(move |ids, on| {
            anyhow::ensure!(ids == ["codex:skills"], "nothing new");
            *set.lock().unwrap() = on;
            Ok(SyncDone {
                text: "brought in 2 skills".into(),
                ..SyncDone::default()
            })
        }),
    };
    let (server, mut client, _, _) = started(vec![text_turn("started")]).await;
    let mut ask = async |payload: Payload| {
        client.send(payload).await;
        let answered = |p: &Payload| matches!(p, Payload::Sync { .. } | Payload::Error { .. });
        client.recv_until(answered).await.payload
    };
    let set = |id: &str| Payload::SyncSet {
        ids: vec![id.into()],
        on: true,
    };
    assert!(error_text(&ask(Payload::SyncReq {}).await).contains("teumi sync"));
    server.server.state.hub.set_sync_control(control);
    let state = |payload: Payload| match payload {
        Payload::Sync { rows, text, .. } => (rows[0].state, text),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        state(ask(Payload::SyncReq {}).await),
        (SyncState::New, None)
    );
    assert_eq!(error_text(&ask(set("x")).await), "nothing new");
    let done = state(ask(set("codex:skills")).await);
    assert_eq!(done, (SyncState::On, Some("brought in 2 skills".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_starts_from_the_sync_list() {
    use teumi_core::mcp_set::McpSet;
    use teumi_core::{McpServerStatus, McpState};
    use teumi_server::{McpAction, McpControl, McpDone, SyncControl, SyncRow, SyncState};
    let row = |name: &str| SyncRow {
        id: format!("mcp:sync:codex/{name}"),
        from: "Codex".into(),
        text: format!("MCP server {name}"),
        detail: "mcp.acme.dev".into(),
        state: SyncState::On,
        main: true,
        sign_in: String::new(),
    };
    let (server, mut client, _, _) = started(vec![text_turn("started")]).await;
    let hub = &server.server.state.hub;
    let servers = vec![
        ("jira", McpState::SignIn),
        (
            "old",
            McpState::Failed {
                reason: "gone".into(),
            },
        ),
    ];
    let status = |(name, state): (&str, McpState)| McpServerStatus {
        name: name.into(),
        remote: true,
        from_project: true,
        signed_in: false,
        note: String::new(),
        state,
    };
    let set = McpSet::looking();
    set.list(servers.into_iter().map(status).collect());
    let mut engine = hub.template().unwrap();
    let mut tools = (*engine.tools).clone();
    tools.set_mcp(Arc::new(set));
    engine.tools = Arc::new(tools);
    hub.apply_workspace(&engine);
    hub.set_sync_control(SyncControl {
        rows: Arc::new(move || Ok(vec![row("jira"), row("old"), row("new")])),
        set: Arc::new(|_, _| anyhow::bail!("a sign-in is no change to the list")),
    });
    hub.set_mcp_control(McpControl(Arc::new(|action, name, say| {
        assert_eq!(action, McpAction::Login);
        say(format!("sign in to {name} in the browser"));
        Box::pin(async move {
            let text = format!("signed in to {name}");
            Ok(McpDone {
                text,
                ..McpDone::default()
            })
        })
    })));
    let mut ask = async |payload: Payload| {
        client.send(payload).await;
        let answered = |p: &Payload| matches!(p, Payload::Sync { .. } | Payload::Error { .. });
        match client.recv_until(answered).await.payload {
            Payload::Sync { rows, text, .. } => (rows, text),
            other => panic!("{other:?}"),
        }
    };
    let (rows, _) = ask(Payload::SyncReq {}).await;
    let said: Vec<_> = rows
        .iter()
        .map(|row| (row.detail.as_str(), row.sign_in.as_str()))
        .collect();
    assert_eq!(
        said,
        [
            ("needs your sign-in", "jira"),
            ("not running: gone", ""),
            ("not started yet: /reload", ""),
        ]
    );
    let login = Payload::SyncSet {
        ids: vec!["login:jira".into()],
        on: true,
    };
    let (_, text) = ask(login).await;
    assert_eq!(text.as_deref(), Some("signed in to jira"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handoff_before_the_first_message_says_so_and_is_no_error() {
    let server = spawn_server(vec![], 0).await;
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let made = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await;
    client
        .send(Payload::Handoff {
            session_id: made.session.unwrap(),
            focus: None,
        })
        .await;
    let said = client
        .recv_until(|p| {
            matches!(
                p,
                Payload::Note { .. } | Payload::Error { .. } | Payload::HandoffReady { .. }
            )
        })
        .await;
    assert!(
        matches!(&said.payload, Payload::Note { text } if text == "nothing to hand over yet"),
        "{said:?}"
    );
}
