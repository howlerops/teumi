//! Headless tests for Packet C3f: the composer's slash suggestions, the help
//! screen, the model picker, the session delete confirmation, and the
//! sub-agent screen (steer and kill). Same harness as tests/nav.rs: NSH's
//! AppView rendered into ratatui's TestBackend (120x40), keys through the
//! host's filter first, as the terminal host sends them.

use std::{
    sync::{mpsc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use teumi_mobile_core::view::AgentRowView;

use nsh_platform_tui::{AppOptions, AppView, CacheOptions, Input, Modifiers, Root};
use ratatui::{backend::TestBackend, Terminal};
use teumi_app::{
    chat::{link, Host, UiAction},
    App, CLIENT,
};
use teumi_mobile_core::{session_row, ApprovalModeWire, SessionMetaWire, ViewModelSnapshot};
use teumi_protocol::RouterDefaults;
use teumi_types::AgentState;
use teumi_view::SwarmRow;
use uuid::Uuid;

const COLS: u16 = 120;
const ROWS: u16 = 40;
const TIMEOUT: Duration = Duration::from_secs(3);

/// The host's next action, polled for up to [`TIMEOUT`]: the action is
/// produced on the driver's side, so one read can race under load.
fn poll_action(mut next: impl FnMut() -> Option<UiAction>) -> Option<UiAction> {
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        if let Some(action) = next() {
            return Some(action);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
/// The composer's placeholder: on screen only when the Chat body is.
const CHAT_MARK: &str = "What should we work on?";

/// The view reads a process-wide slot, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

struct Harness {
    view: AppView,
    term: Terminal<TestBackend>,
    host: Host,
    wake: mpsc::Receiver<()>,
    // Last on purpose: fields drop in order, and the view (its engine
    // thread) must be gone before the next test may take the lock.
    _serial: MutexGuard<'static, ()>,
}

impl Harness {
    fn new() -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (host, client) = link();
        *CLIENT.lock().expect("client slot") = Some(client);
        let (tx, wake) = mpsc::channel();
        let mut options = AppOptions::default();
        options.wake = Some(std::sync::Arc::new(move || {
            let _ = tx.send(());
        }));
        options.cache = CacheOptions::off();
        let mut view = AppView::new(options);
        teumi_app::term::register(&mut view);
        view.load(Root::of::<App>()).expect("load root");
        view.set_focused(true);
        let term = Terminal::new(TestBackend::new(COLS, ROWS)).expect("terminal");
        Self { _serial: serial, view, term, host, wake }
    }

    fn draw(&mut self) {
        self.term.draw(|f| self.view.render(f, f.area())).expect("draw");
    }

    fn screen(&self) -> String {
        let buf = self.term.backend().buffer();
        buf.content
            .chunks(buf.area.width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Draws until the screen satisfies `done`, waking on engine commits.
    fn wait_for(&mut self, what: &str, done: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.draw();
            if done(&self.screen()) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}\n{}", self.screen());
            let wait = Duration::from_millis(50);
            let _ = self.wake.recv_timeout(wait);
        }
    }

    /// Routes a key the way the terminal host does: the link's filter first,
    /// then the NSH view.
    fn key(&mut self, name: &str) {
        self.send(key(name));
    }

    fn ctrl_key(&mut self, name: &str) {
        self.send(ctrl(name));
    }

    /// Returns true when the view got the key (the host did not consume it).
    fn send(&mut self, input: Input) -> bool {
        if let Some(input) = self.host.filter(input) {
            self.view.handle(input);
            true
        } else {
            false
        }
    }

    /// Waits until the engine has applied `want` as the composer text. The
    /// host routes Enter from that text, so the next key must not race it.
    fn wait_draft(&mut self, want: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.draw();
            if teumi_app::chat::composer_text() == want {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for composer text {want:?}\n{}",
                self.screen()
            );
            let _ = self.wake.recv_timeout(Duration::from_millis(20));
        }
    }

    /// Types one key at a time. A key the composer gets waits until the
    /// engine has applied it, so Enter after the text reads the whole text.
    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            let want = format!("{}{c}", teumi_app::chat::composer_text());
            if self.send(key(&c.to_string())) {
                self.wait_draft(&want);
            }
        }
    }

    fn push(&mut self, snapshot: &ViewModelSnapshot) {
        self.host.push(snapshot);
    }

    /// The next action the host sent to the driver (waits briefly, as the
    /// engine may still be processing the key). Navigation steps are applied
    /// by the host and never returned.
    fn action(&mut self) -> Option<UiAction> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(action) = self.host.try_action() {
                return Some(action);
            }
            if Instant::now() >= deadline {
                return None;
            }
            self.draw();
            let _ = self.wake.recv_timeout(Duration::from_millis(20));
        }
    }
}

fn key(name: &str) -> Input {
    Input::Key { key: name.to_string(), modifiers: Modifiers::default(), release: false }
}

fn ctrl(name: &str) -> Input {
    let modifiers = Modifiers { ctrl: true, ..Modifiers::default() };
    Input::Key { key: name.to_string(), modifiers, release: false }
}

const IDS: [u128; 2] = [0xa1, 0xb2];
const AGENT: &str = "agent-review";

fn meta(n: u128, title: &str, running: bool) -> SessionMetaWire {
    SessionMetaWire {
        forked_from: None,
        id: Uuid::from_u128(n),
        title: title.into(),
        created_at: String::new(),
        updated_at: String::new(),
        message_count: 4,
        task_branch: None,
        task_state: running.then(|| "running".to_string()),
        working_dir: None,
        pinned: false,
        subagent: false,
    }
}

fn router() -> RouterDefaults {
    RouterDefaults {
        authed: vec!["anthropic".into()],
        recommended_cheap: Some("claude-haiku-5-5".into()),
        recommended_strong: Some("claude-opus-5".into()),
        cheap_fallback: vec![],
        strong_fallback: vec!["claude-sonnet-5".into()],
    }
}

fn agent(state: AgentState) -> AgentRowView {
    AgentRowView::from_row(&SwarmRow {
        id: AGENT.into(),
        label: "reviewer".into(),
        turns: 3,
        tokens: 1200,
        last_tool: Some("read".into()),
        done: None,
        started_ms: None,
        state,
        ..SwarmRow::default()
    })
}

/// Two sessions, a running agent, and router defaults, in core order.
fn fixture(agents: Vec<AgentRowView>) -> ViewModelSnapshot {
    let sessions = vec![meta(IDS[0], "router fix", true), meta(IDS[1], "Docs pass", false)];
    ViewModelSnapshot {
        connection_label: "connected".into(),
        model: "claude-opus-5".into(),
        provider: "anthropic".into(),
        status_line: "claude-opus-5 \u{b7} 0 tok \u{b7} ask".into(),
        approval_mode_label: "ask".into(),
        approval_mode: Some(ApprovalModeWire::Ask),
        phase_label: "build".into(),
        sandbox: "off".into(),
        session_rows: sessions.iter().map(|m| session_row(m, m.task_state.is_some())).collect(),
        sessions,
        subagent_rows: agents.iter().map(|a| a.text.clone()).collect(),
        agents,
        router_defaults: Some(router()),
        ..Default::default()
    }
}

fn chat_with(agents: Vec<AgentRowView>) -> Harness {
    let mut h = Harness::new();
    h.push(&fixture(agents));
    h.wait_for("chat", |s| s.contains(CHAT_MARK));
    h
}

/// Ctrl+A shows every helper; Enter opens the first.
fn open_agent(h: &mut Harness) {
    h.ctrl_key("a");
    h.wait_for("the overview", |s| s.contains("enter opens it"));
    h.key("Enter");
}

#[test]
fn ctrl_a_shows_what_every_helper_does_and_how_the_others_ended() {
    let now = teumi_view::now_epoch_ms().expect("a clock");
    let one = |id: &str, label: &str, state| AgentRowView {
        id: id.into(),
        label: format!("explore \u{b7} {label}"),
        ..agent(state)
    };
    let mut h = Harness::new();
    let mut snapshot = fixture(vec![
        AgentRowView {
            last_title: Some("src/router.rs".into()),
            started_ms: Some(now - 125_000),
            ..one("a", "Find the callers", AgentState::Running)
        },
        AgentRowView {
            parent_id: Some("a".into()),
            last_title: Some("npm test".into()),
            ..one("b", "Run the tests", AgentState::WaitingApproval)
        },
        AgentRowView { ms: Some(41_000), ..one("c", "Read the docs", AgentState::Done) },
    ]);
    snapshot.past_agents = vec![one("d", "Look for the flag", AgentState::Failed)];
    h.push(&snapshot);
    h.wait_for("chat", |s| s.contains(CHAT_MARK));
    h.ctrl_key("a");
    let wanted = [
        "Helpers",
        "1 working, 1 waiting for your yes, 1 done, 1 didn't finish",
        "At work",
        "Find the callers",
        "Reading src/router.rs",
        "2m",
        "\u{21b3} ",
        "Run the tests",
        "Waiting for your yes: npm test",
        "Finished",
        "Read the docs",
        "Done",
        "41s",
        "Look for the flag",
        "It didn't finish",
        "enter opens it   k stops it",
    ];
    // One row each on a wide window, what it does under its name on others.
    for cols in [COLS, 60] {
        h.term.backend_mut().resize(cols, ROWS);
        h.wait_for("the last row", |s| s.contains("Look for the flag"));
        let screen = h.screen();
        let mut at = 0;
        for text in wanted {
            // Its mark says it on a narrow one, and the time is before that.
            if cols == 60 && ["2m", "Done"].contains(&text) {
                continue;
            }
            let found = screen[at..]
                .find(text)
                .unwrap_or_else(|| panic!("missing or out of order: {text:?}\n{screen}"));
            at += found + text.len();
        }
    }
    h.key("ArrowDown");
    h.key("k");
    h.wait_for("the question", |s| s.contains("Run the tests?   y yes"));
    h.key("y");
    assert_eq!(h.action(), Some(UiAction::KillAgent("b".into())));
}

#[test]
fn typing_a_slash_shows_suggestions_and_esc_hides_them_keeping_the_text() {
    let mut h = chat_with(vec![]);
    h.type_text("/co");
    h.wait_for("compact suggestion", compact_row);
    h.key("Escape");
    h.wait_for("suggestions hidden", |s| !compact_row(s));
    assert!(h.screen().contains("/co"), "the typed text stays\n{}", h.screen());
    // Esc hid the list, so it did not interrupt the run.
    assert_eq!(h.action(), None);
}

#[test]
fn enter_runs_the_chosen_command_and_writes_one_that_needs_words() {
    let mut h = chat_with(vec![]);
    h.type_text("/co");
    h.wait_for("compact suggestion", compact_row);
    h.key("Enter");
    assert_eq!(h.action(), Some(UiAction::Compact(String::new())));
    h.wait_draft("");
    // Tab only writes it, for words of yours.
    h.type_text("/co");
    h.wait_for("compact suggestion", compact_row);
    h.key("Tab");
    assert_eq!(h.action(), None);
    h.wait_draft("/compact ");
    h.key("Enter");
    assert_eq!(h.action(), Some(UiAction::Compact(String::new())));
    // `/rename` has nothing to do without a title.
    h.wait_draft("");
    h.type_text("/rena");
    h.wait_for("rename suggestion", |s| s.contains("/rename <title>"));
    h.key("Enter");
    assert_eq!(h.action(), None);
    h.wait_draft("/rename ");
}

#[test]
fn f1_and_a_question_mark_open_help_and_esc_closes_it() {
    let mut h = chat_with(vec![]);
    // Help has three tabs: General opens first, Tab steps to Commands and on to Shortcuts.
    h.key("F1");
    h.wait_for("help screen", |s| s.contains("General") && s.contains("Shortcuts"));
    h.key("Tab");
    h.wait_for("commands tab", |s| s.contains("/model [name]"));
    h.key("Tab");
    h.wait_for("shortcuts tab", |s| s.contains("alt+p or f3"));
    h.key("Escape");
    h.wait_for("chat again", |s| s.contains(CHAT_MARK) && !s.contains("Shortcuts"));

    h.key("?");
    h.wait_for("help from the question mark", |s| s.contains("Shortcuts"));
    h.key("Escape");
    h.wait_for("chat after help", |s| s.contains(CHAT_MARK) && !s.contains("Shortcuts"));
}

#[test]
fn model_picker_filters_and_enter_switches_the_model() {
    let mut h = chat_with(vec![]);
    h.type_text("/model");
    h.key("Enter");
    assert_eq!(poll_action(|| h.action()), Some(UiAction::ListModels));
    h.wait_for("picker rows", |s| s.contains("Claude Haiku 5.5"));
    h.type_text("haiku");
    h.wait_for("filtered", |s| s.contains("\u{276f} haiku") && !s.contains("Claude Sonnet 5"));
    h.key("Enter");
    assert_eq!(h.action(), Some(UiAction::SelectModel("claude-haiku-5-5".into())));
    h.wait_for("chat again", |s| s.contains(CHAT_MARK));
}

#[test]
fn esc_clears_the_model_filter_before_closing_the_picker() {
    let mut h = chat_with(vec![]);
    h.type_text("/model");
    h.key("Enter");
    assert_eq!(poll_action(|| h.action()), Some(UiAction::ListModels));
    h.wait_for("picker", |s| s.contains("in use now"));
    h.type_text("zz");
    h.wait_for("no match", |s| s.contains("No model fits that."));
    h.key("Escape");
    h.wait_for("filter cleared", |s| s.contains("Type to search") && s.contains("in use now"));
    h.key("Escape");
    h.wait_for("chat", |s| s.contains(CHAT_MARK));
}

#[test]
fn delete_asks_inline_then_y_sends_the_delete_and_n_cancels() {
    let mut h = chat_with(vec![]);
    h.ctrl_key("o");
    assert_eq!(h.action(), Some(UiAction::ListSessions));
    h.wait_for("sessions", |s| s.contains("router fix"));
    h.key("d");
    h.wait_for("confirmation", |s| s.contains("Delete router fix?   y yes"));
    h.key("n");
    h.wait_for("cancelled", |s| !s.contains("Delete router fix?"));
    assert_eq!(h.action(), None);

    h.key("d");
    h.wait_for("confirmation again", |s| s.contains("Delete router fix?   y yes"));
    h.key("y");
    assert_eq!(h.action(), Some(UiAction::DeleteSession(Uuid::from_u128(IDS[0]))));
    assert_eq!(h.action(), Some(UiAction::ListSessions));
}

#[test]
fn the_agent_screen_steers_and_kills_with_confirmation() {
    let mut h = chat_with(vec![agent(AgentState::Running)]);
    open_agent(&mut h);
    h.wait_for("agent screen", |s| {
        s.contains("reviewer") && s.contains("Tell this helper something")
    });
    h.type_text("focus on tests");
    h.wait_for("typed", |s| s.contains("focus on tests"));
    h.key("Enter");
    assert_eq!(
        h.action(),
        Some(UiAction::SteerAgent { agent: AGENT.into(), text: "focus on tests".into() })
    );

    h.key("k");
    h.wait_for("kill confirmation", |s| s.contains("Kill reviewer?   y yes"));
    h.key("y");
    assert_eq!(h.action(), Some(UiAction::KillAgent(AGENT.into())));
}

#[test]
fn an_ended_agent_keeps_its_row_and_offers_no_kill() {
    let mut h = chat_with(vec![agent(AgentState::Running)]);
    open_agent(&mut h);
    h.wait_for("agent screen", |s| {
        s.contains("reviewer") && s.contains("Tell this helper something")
    });
    h.push(&fixture(vec![agent(AgentState::Killed)]));
    h.wait_for("final row", |s| s.contains("You stopped it") && s.contains("This helper is done"));
    h.key("k");
    assert_eq!(h.action(), None);
    assert!(!h.screen().contains("Kill reviewer?"), "{}", h.screen());
    h.key("Escape");
    h.wait_for("the overview", |s| s.contains("1 stopped"));
    h.key("Escape");
    h.wait_for("chat", |s| s.contains(CHAT_MARK));
}

#[test]
fn o_opens_an_ended_agents_own_session() {
    let child = Uuid::from_u128(0xc1);
    let mut h = chat_with(vec![agent(AgentState::Running)]);
    open_agent(&mut h);
    h.wait_for("agent screen", |s| {
        s.contains("reviewer") && s.contains("Tell this helper something")
    });
    // While it runs, `o` is steer text, not the open control.
    let running =
        AgentRowView { session_id: Some(child.to_string()), ..agent(AgentState::Running) };
    h.push(&fixture(vec![running]));
    assert!(!h.screen().contains("opens its own chat"), "{}", h.screen());
    let ended = AgentRowView { session_id: Some(child.to_string()), ..agent(AgentState::Done) };
    h.push(&fixture(vec![ended]));
    h.wait_for("open hint", |s| s.contains("o opens its own chat"));
    h.key("o");
    assert_eq!(h.action(), Some(UiAction::Attach(child)));
}

#[test]
fn ctrl_a_without_agents_does_nothing() {
    let mut h = chat_with(vec![]);
    h.ctrl_key("a");
    assert_eq!(h.action(), None);
    assert!(h.screen().contains(CHAT_MARK));
}

/// The `/compact` suggestion row: its command and description on one line
/// (the terminal aligns them in two columns).
fn compact_row(screen: &str) -> bool {
    screen.lines().any(|l| l.contains("/compact") && l.to_lowercase().contains("make room: sum up"))
}
