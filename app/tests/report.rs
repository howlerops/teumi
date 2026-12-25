//! What the terminal is told about the work (`teumi_app::report`), from the
//! snapshots and the keys a window gets to the report it ends in. Nothing is
//! drawn and no server runs. The bytes on a real terminal are checked by the
//! end-to-end suite (`e2e/tui_pty.py`, modes t1, t3 and t7b).

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use nsh_platform_tui::{Input, Modifiers};
use teumi_app::{
    chat::{link, Client, Host, UiAction},
    clock::Instant,
    report::Report,
};
use teumi_mobile_core::{
    view::AgentRowView, ConnectionState, DecisionOption, PendingApprovalView, PendingPlanView,
    ViewModelSnapshot, DECISION_LABELS,
};
use uuid::Uuid;

/// The composer is process-wide, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// A window. Every step is a second after the one before it.
struct Window {
    host: Host,
    now: Instant,
    _client: Client,
    _serial: MutexGuard<'static, ()>,
}

impl Window {
    fn new() -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (host, client) = link();
        Self { host, now: Instant::now(), _client: client, _serial: serial }
    }

    fn push(&mut self, snapshot: &ViewModelSnapshot) -> Report {
        self.host.push_at(snapshot, self.now);
        self.now = self.now + Duration::from_secs(1);
        self.host.report_at(self.now)
    }

    fn key(&mut self, name: &str) -> Report {
        let input =
            Input::Key { key: name.into(), modifiers: Modifiers::default(), release: false };
        // As the terminal's loop does it.
        self.host.seen();
        self.host.filter_at(input, self.now);
        self.host.report_at(self.now)
    }
}

fn rest() -> ViewModelSnapshot {
    ViewModelSnapshot {
        connection: ConnectionState::Connected,
        session_id: Some(Uuid::from_u128(1)),
        ..Default::default()
    }
}

fn runs() -> ViewModelSnapshot {
    ViewModelSnapshot { running: true, ..rest() }
}

fn finished() -> ViewModelSnapshot {
    ViewModelSnapshot { turn_finished: Some(true), ..rest() }
}

/// A turn that did not finish, with the error it ended in, if it did.
fn unfinished(error: Option<&str>) -> ViewModelSnapshot {
    ViewModelSnapshot { turn_finished: Some(false), last_error: error.map(String::from), ..rest() }
}

fn asks() -> ViewModelSnapshot {
    let approval = PendingApprovalView {
        request_id: "req-1".into(),
        tool: "bash".into(),
        args_summary: "ls".into(),
        arguments: serde_json::json!({ "command": "ls" }),
        arguments_text: "{}".into(),
        options: DECISION_LABELS
            .iter()
            .map(|(decision, label)| DecisionOption { decision: *decision, label: (*label).into() })
            .collect(),
        deadline_ms: None,
    };
    ViewModelSnapshot { pending_approval: Some(approval), ..runs() }
}

#[test]
fn a_turn_from_the_message_to_your_return() {
    let mut w = Window::new();
    assert_eq!(w.host.report(), Report::Idle, "before the server answers");
    assert_eq!(w.push(&ViewModelSnapshot::default()), Report::Idle);
    assert_eq!(w.push(&rest()), Report::Idle);
    assert_eq!(w.push(&runs()), Report::Working);
    assert_eq!(w.push(&finished()), Report::Done);
    assert_eq!(w.key("h"), Report::Idle);
}

#[test]
fn an_answered_approval_is_working_before_the_server_says_so() {
    let mut w = Window::new();
    w.push(&runs());
    assert_eq!(w.push(&asks()), Report::Permission);
    w.key("y");
    assert!(matches!(w.host.try_action(), Some(UiAction::Decide { .. })));
    assert_eq!(w.host.report_at(w.now), Report::Working);
    // The server refused the answer: it still waits.
    let refused = ViewModelSnapshot { last_error: Some("not sent".into()), ..asks() };
    assert_eq!(w.push(&refused), Report::Permission);
    assert_eq!(w.push(&runs()), Report::Working);
}

#[test]
fn a_plan_waits_for_you() {
    let mut w = Window::new();
    w.push(&runs());
    let plan = ViewModelSnapshot { plan_pending: Some(PendingPlanView::new(&[])), ..finished() };
    assert_eq!(w.push(&plan), Report::Question);
    assert_eq!(w.push(&runs()), Report::Working);
}

#[test]
fn a_failed_turn_is_an_error_each_time() {
    let mut w = Window::new();
    let failed = unfinished(Some("anthropic: overloaded (529)"));
    for _ in 0..2 {
        assert_eq!(w.push(&runs()), Report::Working);
        assert_eq!(w.push(&failed), Report::Error);
        assert_eq!(w.push(&failed), Report::Error);
        assert_eq!(w.key("ArrowDown"), Report::Idle);
        assert_eq!(w.push(&failed), Report::Idle, "seen is seen");
    }
}

#[test]
fn a_stopped_turn_is_idle() {
    let mut w = Window::new();
    // Here.
    w.push(&runs());
    w.host.interrupt();
    assert_eq!(w.push(&unfinished(None)), Report::Idle);
    // In another window on the same chat.
    let mut w = {
        drop(w);
        Window::new()
    };
    w.push(&runs());
    assert_eq!(w.push(&unfinished(None)), Report::Idle);
}

#[test]
fn a_resumed_chat_is_idle_and_a_joined_one_shows_its_turn() {
    let mut w = Window::new();
    let before = ViewModelSnapshot { session_id: None, ..rest() };
    w.push(&before);
    assert_eq!(w.push(&finished()), Report::Idle, "resumed");
    let other = |s| ViewModelSnapshot { session_id: Some(Uuid::from_u128(2)), ..s };
    assert_eq!(w.push(&other(runs())), Report::Working, "another window drives it");
    assert_eq!(w.push(&finished()), Report::Idle, "and back");
}

#[test]
fn your_own_helpers_work_on_after_the_turn() {
    let helper = |label: &str, running| AgentRowView {
        id: "a".into(),
        label: label.into(),
        text: String::new(),
        state: teumi_types::AgentState::Running,
        state_word: String::new(),
        running,
        session_id: None,
        turns: 0,
        tokens: 0,
        last_tool: None,
        last_title: None,
        parent_id: None,
        started_ms: None,
        ms: None,
    };
    let with = |s, row| ViewModelSnapshot { past_agents: vec![row], ..s };
    let mut w = Window::new();
    let subtask = "subtask \u{b7} add tests";
    w.push(&with(runs(), helper(subtask, true)));
    assert_eq!(w.push(&with(finished(), helper(subtask, true))), Report::Done);
    assert_eq!(w.key("h"), Report::Working);
    assert_eq!(w.push(&with(finished(), helper(subtask, false))), Report::Done);
    // A helper of the run itself ends with it, whatever its row still says.
    w.key("h");
    assert_eq!(w.push(&with(finished(), helper("explore", true))), Report::Idle);
}
