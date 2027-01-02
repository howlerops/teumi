//! Headless tests for the chat screen: NSH AppView rendered into ratatui's
//! TestBackend (120x40). Snapshots are built from the client core's public
//! types: `ViewModelSnapshot` and `PendingApprovalView` are plain structs with
//! pub fields, `DECISION_LABELS` is the core's decision copy, and transcript
//! rows go through the core's own `entry_lines`.

use std::{
    sync::{mpsc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use nsh_platform_tui::{AppOptions, AppView, CacheOptions, Input, Modifiers, Root};
use ratatui::{backend::TestBackend, Terminal};
use teumi_app::{
    chat::{link, Host, UiAction},
    clock::Instant as Clock,
    App, CLIENT,
};
use teumi_mobile_core::view::{StatusKind, StatusPart};
use teumi_mobile_core::{
    entry_lines, ConnectionState, DecisionOption, PendingApprovalView, RenderedRow,
    ViewModelSnapshot, DECISION_LABELS,
};
use teumi_view::TranscriptEntry;

const COLS: u16 = 120;
const ROWS: u16 = 40;
const TIMEOUT: Duration = Duration::from_secs(3);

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

    /// The rows of the conversation, without the side panel.
    fn talk(&self) -> Vec<String> {
        let cut = |line: &str| line.chars().take(80).collect::<String>().trim_end().to_string();
        self.screen().lines().map(cut).collect()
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
            let due = self.view.next_frame_deadline().map_or(deadline, |d| d.min(deadline));
            let wait = due.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
            let _ = self.wake.recv_timeout(wait);
        }
    }

    /// Draws for a short while, so the engine applies what the host sent
    /// (a recalled entry arrives in the composer a frame after the key).
    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            self.draw();
            let _ = self.wake.recv_timeout(Duration::from_millis(20));
        }
    }

    /// Routes a key the way the real host does: the link's filter first,
    /// then the NSH view.
    /// Returns true when the view got the key (the host did not consume it).
    fn send(&mut self, input: Input) -> bool {
        if let Some(input) = self.host.filter(input) {
            self.view.handle(input);
            true
        } else {
            false
        }
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.send(key(&c.to_string()));
        }
    }

    /// The prompt is taken to have shown a second ago, so the type-ahead
    /// window (300 ms) is closed for keys these tests send at once. The guard
    /// has its own tests below, with injected times.
    fn push(&mut self, snapshot: &ViewModelSnapshot) {
        self.host.push_at(&as_steps(snapshot), Clock::now() - Duration::from_secs(1));
    }

    /// Routes a key at the injected time `now`, as the host's filter does.
    /// Returns true when the view got the key (the host did not consume it).
    fn send_at(&mut self, input: Input, now: Clock) -> bool {
        if let Some(input) = self.host.filter_at(input, now) {
            self.view.handle(input);
            true
        } else {
            false
        }
    }

    /// The next action the view sent. Submit is produced by the engine while
    /// it processes the key, so draw and wait for it, as a real host would.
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

fn row(entry: TranscriptEntry) -> RenderedRow {
    RenderedRow { lines: entry_lines(&entry), entry }
}

/// The turns as steps, as the client makes them from the log.
fn as_steps(snapshot: &ViewModelSnapshot) -> ViewModelSnapshot {
    let mut out = snapshot.clone();
    let mut n = 0;
    let mut name = |event: &mut teumi_view::ToolEvent| {
        n += 1;
        event.call_id.get_or_insert_with(|| format!("call {n}"));
    };
    for row in &mut out.history {
        if let TranscriptEntry::ToolSummary { events, .. } = &mut row.entry {
            events.iter_mut().for_each(&mut name);
        }
    }
    out.live_tools.iter_mut().for_each(name);
    let entries = out.history.iter().map(|row| &row.entry);
    out.work.turns = teumi_view::worksteps::Turns::of(entries).list;
    out
}

fn fixture() -> ViewModelSnapshot {
    ViewModelSnapshot {
        connection: ConnectionState::Connected,
        connection_label: "connected".into(),
        server_version: "0.1.3".into(),
        running: true,
        running_label: "running".into(),
        status_line: "claude-opus-5 \u{b7} 18.4k tok \u{b7} cache 71% \u{b7} ask".into(),
        status_parts: vec![StatusPart { kind: StatusKind::Model, text: "claude-opus-5".into() }],
        approval_mode: Some(teumi_mobile_core::ApprovalModeWire::Ask),
        model: "claude-opus-5".into(),
        provider: "anthropic".into(),
        shown_provider: "anthropic".into(),
        history: vec![
            row(TranscriptEntry::Task { text: "fix the router crate".into() }),
            row(TranscriptEntry::Assistant { text: "Looking at the router now.".into() }),
            row(TranscriptEntry::Model { model: "claude-opus-5".into(), reason: "default".into() }),
        ],
        ..Default::default()
    }
}

fn pending(snapshot: &mut ViewModelSnapshot) {
    snapshot.pending_approval = Some(PendingApprovalView {
        request_id: "req-1".into(),
        tool: "edit".into(),
        args_summary: "crates/teumi-router/src/lib.rs".into(),
        arguments: serde_json::json!({}),
        arguments_text: "{}".into(),
        options: DECISION_LABELS
            .iter()
            .map(|(decision, label)| DecisionOption {
                decision: *decision,
                label: if *decision == teumi_protocol::Decision::AllowTool {
                    teumi_mobile_core::view::allow_tool_label("edit")
                } else {
                    (*label).into()
                },
            })
            .collect(),
        deadline_ms: None,
    });
}

#[test]
fn the_conversation_renders_in_order_without_the_routine_model_notes() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("task row", |s| s.contains("fix the router crate"));
    let screen = h.screen();
    let task = screen.find("\u{258c} fix the router crate").expect("your message on its bar");
    let answer = screen.find("Looking at the router now.").expect("the answer");
    assert!(task < answer, "{screen}");
    assert!(!screen.contains("(default)"), "a routine model note takes no row\n{screen}");
}

#[test]
fn turns_and_paragraphs_stand_apart_on_one_text_column() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.running = false;
    snapshot.running_label = "idle".into();
    snapshot.history.push(row(TranscriptEntry::Task { text: "now the tests".into() }));
    snapshot
        .history
        .push(row(TranscriptEntry::Assistant { text: "Running them.\nAll pass.".into() }));
    h.push(&snapshot);
    h.wait_for("second turn", |s| s.contains("All pass."));
    let screen = h.screen();
    let lines = h.talk();
    let at = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?}\n{screen}"))
    };
    for text in ["fix the router crate", "Looking at the router now.", "All pass."] {
        let line = &lines[at(text)];
        assert_eq!(line[..line.find(text).unwrap()].chars().count(), 2, "{text}\n{screen}");
    }
    let second = at("now the tests");
    assert!(lines[second - 1].trim().is_empty(), "no blank line before the turn\n{screen}");
    assert!(lines[second + 1].trim().is_empty(), "no blank line after it\n{screen}");
}

/// The bottom line says what goes on, how to stop it, and at the right edge
/// who answers and what it may do. The counts are the side panel's.
#[test]
fn the_bottom_line_says_what_goes_on_and_who_answers() {
    let mut h = Harness::new();
    h.push(&fixture());
    let foot = |s: &str| s.lines().last().unwrap_or_default().to_string();
    h.wait_for("the bottom line", |s| {
        foot(s).contains("Working, ") && foot(s).contains("s   esc stops it")
    });
    let screen = h.screen();
    assert!(foot(&screen).contains("Claude Opus 5, asks first"), "{screen}");
    assert!(!screen.contains("connected"), "a good connection takes no words\n{screen}");
    let mut idle = fixture();
    idle.running = false;
    h.push(&idle);
    h.wait_for("the keys", |s| foot(s).contains("enter sends   / commands   @ files   ? keys"));
}

/// The top line speaks up when something is wrong, without the address.
#[test]
fn a_lost_connection_is_named_at_the_top() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.connection = ConnectionState::Disconnected;
    snapshot.connection_label = "reconnecting in 4s".into();
    h.push(&snapshot);
    h.wait_for("the trouble", |s| {
        s.lines().next().is_some_and(|line| line.trim_end().ends_with("Reconnecting in 4s"))
    });
}

#[test]
fn a_provider_retry_shows_in_the_bottom_line() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.running_label = "retrying (2), waiting 2s".into();
    h.push(&snapshot);
    h.wait_for("retry", |s| s.contains("Retrying (2), waiting 2s"));
}

#[test]
fn the_message_box_stands_between_the_talk_and_the_bottom_line() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("status", |s| s.contains("esc stops it"));
    let screen = h.screen();
    let rows = h.talk();
    let prompt = rows
        .iter()
        .rposition(|r| r.contains("\u{276f} Add something while it works"))
        .unwrap_or_else(|| panic!("no message box\n{screen}"));
    // Without the terminal's colours the box is outlined.
    assert!(rows[prompt - 1].contains('\u{256d}') && rows[prompt + 1].contains('\u{2570}'));
    assert_eq!(prompt + 3, rows.len(), "the bottom line follows it\n{screen}");
    assert!(rows[prompt - 2].trim().is_empty(), "no air over the box\n{screen}");
}

#[test]
fn the_last_error_is_marked_and_the_last_note_is_not() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.last_note = Some("resumed session".into());
    snapshot.last_error = Some("provider `anthropic` error: connection error".into());
    h.push(&snapshot);
    h.wait_for("error row", |s| s.contains("\u{2717} Provider `anthropic` error"));
    let screen = h.screen();
    assert!(screen.contains("  Resumed session"), "{screen}");
    assert!(!screen.contains("\u{2717} Resumed session"), "note marked as an error\n{screen}");
}

/// The question in plain words, then one answer to a row with its key, the
/// narrowest yes first and chosen.
#[test]
fn an_approval_is_a_question_with_its_answers_under_it() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("the answers", |s| s.contains("Yes, this once"));
    let screen = h.screen();
    let rows: Vec<&str> = screen.lines().collect();
    let first = rows.iter().position(|r| r.contains("\u{276f} Yes, this once")).expect("chosen");
    for (n, (text, key)) in [
        ("Yes, this once", "y"),
        ("Yes, and don't ask again about edits this session", "s"),
        ("Yes to everything for the rest of this run", "a"),
        ("No", "n"),
    ]
    .into_iter()
    .enumerate()
    {
        let row = rows[first + n].trim_matches(|c| c == ' ' || c == '\u{2502}');
        assert!(row.contains(text) && row.ends_with(&format!(" {key}")), "{row:?}\n{screen}");
    }
    assert!(screen.contains("Or type what to do instead"), "{screen}");
    assert!(screen.contains("Waiting for you"), "{screen}");
}

/// The screen is asked for with what a yes means. There are two answers, and
/// `a`, which elsewhere says yes to everything, is a letter.
#[test]
fn the_question_for_the_screen_says_what_a_yes_means() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    let call = teumi_types::ToolCall {
        id: "c".into(),
        name: "use_screen".into(),
        arguments: serde_json::json!({
            "with": "deskdive", "first": "mcp__deskdive__desktop_observe", "arguments": {},
        }),
    };
    snapshot.pending_approval = Some(PendingApprovalView::new("req-1".into(), &call));
    h.push(&snapshot);
    h.wait_for("the answers", |s| s.contains("\u{276f} Yes, for this run"));
    let screen = h.screen();
    for text in [
        "Let Teumi see and use this computer's screen?",
        "can click and type there as you",
        "Esc stops it",
        "No",
    ] {
        assert!(screen.contains(text), "{text}\n{screen}");
    }
    assert!(!screen.contains("everything for the rest"), "{screen}");
    let later = Clock::now() + Duration::from_secs(1);
    h.send_at(key("a"), later);
    assert_eq!(h.host.try_action(), None);
}

/// The call a question is about has not run, so nothing says that it does.
#[test]
fn a_call_that_waits_for_a_yes_is_not_shown_as_running() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    let step = |name: &str, done| teumi_view::ToolEvent {
        name: name.into(),
        title: Some(format!("{name}.rs")),
        done,
        ..Default::default()
    };
    snapshot.live_tools = vec![step("read", true), step("edit", false)];
    h.push(&snapshot);
    h.wait_for("the answers", |s| s.contains("Yes, this once"));
    assert!(h.screen().contains("1 file"), "{}", h.screen());
    assert!(!h.screen().contains("Changing"), "{}", h.screen());
}

/// Up, Down and Enter answer it too, and not under a flying hand.
#[test]
fn the_arrows_and_enter_answer_an_approval() {
    let mut h = Harness::new();
    h.push(&approval_named("req-1"));
    h.wait_for("the answers", |s| s.contains("\u{276f} Yes, this once"));
    let shown = Clock::now();
    assert!(!h.send_at(key("Enter"), shown), "consumed");
    assert_eq!(h.host.try_action(), None, "it was typed for something else");
    let later = shown + Duration::from_secs(1);
    h.send_at(key("ArrowUp"), later);
    h.wait_for("the last one chosen", |s| s.contains("\u{276f} No"));
    h.send_at(key("Enter"), later);
    assert_eq!(h.action(), Some(decide("req-1", 3)));
}

#[test]
fn an_approval_near_its_deadline_says_when_it_auto_denies() {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
            as u64;
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    if let Some(p) = snapshot.pending_approval.as_mut() {
        p.deadline_ms = Some(now + 30_000);
    }
    h.push(&snapshot);
    h.wait_for("deadline note", |s| s.contains("auto-denies in"));
}

#[test]
fn an_approval_far_from_its_deadline_stays_quiet() {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
            as u64;
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    if let Some(p) = snapshot.pending_approval.as_mut() {
        p.deadline_ms = Some(now + 600_000);
    }
    h.push(&snapshot);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    assert!(!h.screen().contains("auto-denies"), "{}", h.screen());
}

#[test]
fn an_edit_approval_shows_the_change_itself() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    if let Some(p) = snapshot.pending_approval.as_mut() {
        p.arguments = serde_json::json!({
            "path": "crates/teumi-router/src/lib.rs",
            "old_string": "let tier = Tier::Cheap;",
            "new_string": "let tier = Tier::Strong;",
        });
    }
    h.push(&snapshot);
    h.wait_for("diff rows", |s| s.contains("+ let tier = Tier::Strong;"));
    let screen = h.screen();
    assert!(screen.contains("\u{2212} let tier = Tier::Cheap;"), "{screen}");
    let removed = screen.find("\u{2212} let tier").unwrap();
    let options = screen.find("Yes, this once").expect("options");
    assert!(removed < options, "the diff should sit above the options\n{screen}");
}

#[test]
fn typing_and_enter_submits_and_keeps_focus() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("hi");
    h.wait_for("typed hi", |s| s.contains("hi"));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("hi".into())));
    // Focus stayed in the composer: the next text lands in it.
    h.type_text("zq");
    h.wait_for("typed after submit", |s| s.contains("zq"));
}

#[test]
fn a_during_pending_approval_decides_option_one() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    // Each answer hides its strip, so every key meets a fresh request.
    for (id, (name, option)) in [("a", 1), ("y", 0), ("s", 2), ("n", 3)].into_iter().enumerate() {
        h.push(&approval_named(&format!("req-{id}")));
        h.wait_for("approval", |s| s.contains("Yes, this once"));
        h.send(key(name));
        assert_eq!(h.action(), Some(decide(&format!("req-{id}"), option)));
    }
}

#[test]
fn the_session_allow_option_names_the_tool() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("session option", |s| s.contains("don't ask again about edits this session"));
}

/// A call that offers to remember its command shows it on a row of its own,
/// on `c`, and deny keeps its place and its keys.
#[test]
fn a_command_that_can_be_remembered_is_offered_on_its_own_row() {
    let offer = |id: &str| {
        let mut snapshot = approval_named(id);
        let approval = snapshot.pending_approval.as_mut().unwrap();
        approval.options.insert(
            3,
            DecisionOption {
                decision: teumi_protocol::Decision::AllowCommand,
                label: "always allow cargo test in this project".into(),
            },
        );
        snapshot
    };
    let mut h = Harness::new();
    use teumi_protocol::Decision::{AllowCommand, Deny};
    for (id, name, decision) in [("a", "c", AllowCommand), ("b", "n", Deny), ("c", "Escape", Deny)]
    {
        h.push(&offer(id));
        h.wait_for("the offer", |s| {
            s.contains("Yes, and always allow cargo test in this project") && s.contains("  No ")
        });
        h.send(key(name));
        assert_eq!(
            h.action(),
            Some(UiAction::Decide { request_id: id.into(), decision }),
            "{name}"
        );
    }
    // A call that offers nothing has no such row, and `c` is typed.
    h.push(&approval_named("d"));
    h.wait_for("four options", |s| s.contains("Yes, this once") && !s.contains("always allow"));
}

#[test]
fn typing_text_during_an_approval_and_enter_denies_and_steers() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("approval", |s| s.contains("Or type what to do instead"));
    // `a`, `s` and `n` are letters of the steer once it has started.
    // One key at a time, as a person types: the router reads the composer
    // text the engine has applied, so each letter waits for the one before.
    let mut typed = String::new();
    for c in "use a sandbox".chars() {
        h.send(key(&c.to_string()));
        typed.push(c);
        h.wait_for("the letter applied", |_| teumi_app::chat::composer_text() == typed);
    }
    h.send(key("Enter"));
    assert_eq!(
        h.action(),
        Some(UiAction::DenySteer { request_id: "req-1".into(), text: "use a sandbox".into() })
    );
}

#[test]
fn a_slash_command_during_an_approval_is_still_a_command() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    let mut typed = String::new();
    for c in "/help".chars() {
        h.send(key(&c.to_string()));
        typed.push(c);
        h.wait_for("the letter applied", |_| teumi_app::chat::composer_text() == typed);
    }
    h.send(key("Enter"));
    assert!(!matches!(h.action(), Some(UiAction::DenySteer { .. })));
}

#[test]
fn escape_sends_interrupt() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.send(key("Escape"));
    assert_eq!(h.action(), Some(UiAction::Interrupt));
}

#[test]
fn esc_on_an_idle_composer_clears_the_text_and_sends_nothing() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.running = false;
    h.push(&snapshot);
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("zz");
    h.wait_for("typed", |s| s.contains("zz"));
    h.send(key("Escape"));
    h.wait_for("cleared", |s| !s.contains("zz"));
    assert_eq!(h.action(), None);
}

/// `/btw`: the side conversation stands in for the transcript, takes what is
/// typed, and Esc leaves it while the run goes on.
#[test]
fn a_side_conversation_takes_the_words_and_esc_goes_back() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    h.push(&snapshot);
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("/btw why");
    h.wait_for("the command typed", |_| teumi_app::chat::composer_text() == "/btw why");
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::AskSide("why".into())));

    snapshot.side = Some(teumi_mobile_core::view::SideView {
        rows: vec![row(TranscriptEntry::Task { text: "why".into() })],
        waiting: true,
    });
    h.push(&snapshot);
    h.wait_for("the question", |s| s.contains("not part of the chat"));
    let shown = h.screen();
    assert!(shown.contains("why") && shown.contains("Thinking"), "{shown}");
    assert!(!shown.contains("fix the router crate"), "{shown}");

    h.type_text("and then");
    h.wait_for("typed", |s| s.contains("and then"));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::AskSide("and then".into())));
    h.send(key("Escape"));
    assert_eq!(h.action(), Some(UiAction::ShowSide(false)));
    snapshot.side = None;
    h.push(&snapshot);
    h.wait_for("the transcript again", |s| s.contains("fix the router crate"));
}

#[test]
fn a_bare_limit_command_shows_the_snapshot_numbers_as_a_note() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.running = false;
    snapshot.context_label = "ctx 41% (74k/180k)".into();
    snapshot.cumulative_tokens = 1234;
    snapshot.session_cache_pct = Some(33.0);
    h.push(&snapshot);
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("/max-tokens");
    h.wait_for("the command typed", |_| teumi_app::chat::composer_text() == "/max-tokens");
    h.send(key("Enter"));
    // The host makes the note when it pumps the action; the action never
    // reaches the driver, so every pump returns nothing.
    let want = "context: ctx 41% (74k/180k) \u{b7} 1234 tok \u{b7} cache 33%";
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert_eq!(h.host.try_action(), None);
        h.draw();
        if h.screen().contains(want) {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for the note\n{}", h.screen());
        let _ = h.wake.recv_timeout(Duration::from_millis(20));
    }
}

#[test]
fn a_standing_goal_shows_in_the_header() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.goal = "ship the parity packet".into();
    h.push(&snapshot);
    h.wait_for("goal", |s| s.contains("Goal: ship the parity packet"));
    snapshot.goal = String::new();
    h.push(&snapshot);
    h.wait_for("goal cleared", |s| !s.contains("Goal:"));
}

/// A blank session on a wide terminal shows Teumi beside the welcome, as half
/// blocks in the sprite's own colors, and says what happens when you type; a
/// narrow one keeps the words.
#[test]
fn a_blank_session_shows_teumi_beside_the_welcome() {
    if !teumi_app::mascot::enabled() {
        return; // NO_COLOR: no mascot to look for.
    }
    let mut h = Harness::new();
    let blank = ViewModelSnapshot {
        connection: ConnectionState::Connected,
        connection_label: "connected".into(),
        model: "m1".into(),
        ..Default::default()
    };
    h.push(&blank);
    let half = |l: &str| l.contains('\u{2580}') || l.contains('\u{2584}');
    h.wait_for("teumi beside the welcome", |s| {
        s.lines().any(|l| half(l) && l.contains("Say what you want done, in your own words."))
    });
    assert!(h.screen().contains("/mode ask makes it check with you first."), "{}", h.screen());
    // The diadem's gold, in true color or as its xterm-256 entry.
    let gold = [ratatui::style::Color::Rgb(217, 165, 32), ratatui::style::Color::Indexed(178)];
    let buf = h.term.backend().buffer();
    assert!(buf.content.iter().any(|c| gold.contains(&c.fg)), "no gold cell\n{}", h.screen());
    h.term.backend_mut().resize(60, ROWS);
    h.draw();
    let narrow: String = h.term.backend().buffer().content.iter().map(|c| c.symbol()).collect();
    assert!(narrow.contains("  Say what you want done, in your own words."), "{narrow}");
}

#[test]
fn streaming_text_appears_and_clears() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.streaming_text = "Migrating the router now".into();
    h.push(&snapshot);
    h.wait_for("streaming text", |s| s.contains("Migrating the router now"));
    snapshot.streaming_text = String::new();
    h.push(&snapshot);
    h.wait_for("streaming text cleared", |s| !s.contains("Migrating the router now"));
}

/// A live turn: a step that is done, one that runs, a helper and a note.
fn live_activity(snapshot: &mut ViewModelSnapshot) {
    let step = |name: &str, title: &str, done| teumi_view::ToolEvent {
        name: name.into(),
        title: Some(title.into()),
        output_lines: 40,
        done,
        ..Default::default()
    };
    snapshot.live_tools =
        vec![step("read", "src/router.rs", true), step("bash", "cargo test", false)];
    snapshot.agents = vec![teumi_mobile_core::view::AgentRowView {
        id: "a1".into(),
        label: "reviewer".into(),
        text: "\u{23f5} [reviewer] running \u{b7} 1 turns".into(),
        state: teumi_types::AgentState::Running,
        state_word: "running".into(),
        running: true,
        session_id: None,
        ..Default::default()
    }];
    snapshot.last_note = Some("compacted 12 events: older turns".into());
}

/// A window too narrow for the panel has the steps in the conversation.
#[test]
fn live_steps_helpers_and_notes_stand_under_the_talk_in_order() {
    let mut h = Harness::new();
    h.term.backend_mut().resize(100, ROWS);
    let mut snapshot = fixture();
    live_activity(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("the note", |s| s.contains("Compacted 12 events"));
    let screen = h.screen();
    let wanted = [
        "Looking at the router now.",
        "\u{2713} Read src/router.rs",
        "Running cargo test",
        "Helpers  1 working",
        "reviewer  Thinking",
        "Compacted 12 events: older turns",
        "Add something while it works",
    ];
    let mut at = 0;
    for text in wanted {
        let found = screen[at..]
            .find(text)
            .unwrap_or_else(|| panic!("missing or out of order: {text:?}\n{screen}"));
        at += found + text.len();
    }
    snapshot.live_tools.clear();
    snapshot.agents.clear();
    h.push(&snapshot);
    h.wait_for("no steps", |s| !s.contains("cargo test") && !s.contains("reviewer"));
}

/// What a running command printed last stands under it, with the panel too.
#[test]
fn a_running_command_shows_what_it_prints() {
    let mut h = Harness::new();
    h.term.backend_mut().resize(100, ROWS);
    let mut snapshot = fixture();
    live_activity(&mut snapshot);
    let lines = (1..=9).map(|n| format!("test {n} passed")).collect();
    snapshot.live_tools[1].output = lines;
    snapshot.live_tools[0].output = vec!["a line of the file".into()];
    h.push(&snapshot);
    h.wait_for("its last lines", |s| s.contains("test 9 passed"));
    let screen = h.screen();
    let at = |needle: &str| screen.find(needle).unwrap_or_else(|| panic!("{needle}\n{screen}"));
    assert!(at("Running cargo test") < at("test 5 passed"));
    assert!(at("test 5 passed") < at("test 9 passed"));
    assert!(!screen.contains("test 4 passed"), "only the last five\n{screen}");
    assert!(!screen.contains("a line of the file"), "a finished step has none\n{screen}");

    h.term.backend_mut().resize(COLS, ROWS);
    h.push(&snapshot);
    h.wait_for("the panel", |s| s.contains("Steps   Files"));
    let screen = h.screen();
    assert!(screen.contains("test 9 passed"), "{screen}");
    assert!(screen.contains("Running cargo test") && screen.contains("now      cargo test"));
    snapshot.live_tools[1].done = true;
    h.push(&snapshot);
    h.wait_for("gone once done", |s| !s.contains("test 9 passed"));
}

/// A wide one has them in the side panel, unless it is turned off.
#[test]
fn a_wide_window_has_a_side_panel_that_can_be_turned_off() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    live_activity(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("the panel", |s| s.contains("Steps   Files"));
    let screen = h.screen();
    let row = |needle: &str| screen.lines().find(|l| l.contains(needle)).unwrap_or_default();
    assert!(row("now      cargo test").contains('\u{2502}'), "beside a rule\n{screen}");
    assert!(
        row("Looking at the router now").contains("Steps   Files") || screen.contains("Helpers")
    );
    assert!(screen.contains("looked   1 file") && screen.contains("1 at work"), "{screen}");
    h.type_text("/panel off");
    h.send(key("Enter"));
    assert_eq!(h.action(), None, "the host's own");
    h.wait_for("no panel", |s| !s.contains("Steps   Files"));
    assert!(h.screen().contains("Running cargo test"), "{}", h.screen());
}

#[test]
fn prompt_marker_takes_a_theme_colour() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("task row", |s| s.contains("fix the router crate"));
    let buf = h.term.backend().buffer();
    let cell =
        buf.content.iter().find(|c| c.symbol() == "\u{276f}").expect("prompt marker on screen");
    assert_ne!(cell.fg, ratatui::style::Color::Reset, "primary token not applied");
}

fn shifted(name: &str) -> Input {
    Input::Key {
        key: name.to_string(),
        modifiers: Modifiers { shift: true, ..Modifiers::default() },
        release: false,
    }
}

#[test]
fn shift_enter_adds_a_line_and_enter_submits_the_whole_draft() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("a");
    h.wait_for("typed a", |s| s.contains('a'));
    h.send(shifted("Enter"));
    assert_eq!(h.action(), None, "shift+enter must not submit");
    h.type_text("b");
    h.wait_for("typed b", |s| s.contains('b'));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("a\nb".into())));
}

#[test]
fn a_pasted_block_lands_whole_and_nothing_submits() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.send(Input::Paste("one\ntwo\nthree".into()));
    assert_eq!(h.action(), None, "a paste must not submit");
    h.wait_for("pasted lines", |s| s.contains("one") && s.contains("three"));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("one\ntwo\nthree".into())));
}

#[test]
fn a_trailing_backslash_continues_the_line_and_does_not_submit() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("first\\");
    h.wait_for("typed the backslash", |s| s.contains("first\\"));
    h.send(key("Enter"));
    assert_eq!(h.action(), None, "a backslash line must not submit");
    h.type_text("second");
    h.wait_for("typed second", |s| s.contains("second"));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("first\nsecond".into())));
}

#[test]
fn up_recalls_the_last_sent_input_and_down_restores_the_draft() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("one");
    h.wait_for("typed one", |s| s.contains("one"));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("one".into())));
    h.send(key("ArrowUp"));
    h.settle();
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("one".into())), "recalled text submits");
    h.settle();
    h.type_text("dr");
    h.wait_for("typed draft", |s| s.contains("dr"));
    h.send(key("ArrowUp"));
    h.settle();
    h.send(key("ArrowDown"));
    h.settle();
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("dr".into())));
}

#[test]
fn esc_denies_a_pending_approval_instead_of_interrupting() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    h.send(key("Escape"));
    assert_eq!(h.action(), Some(decide("req-1", 3)));
}

#[test]
fn paging_keys_scroll_without_touching_the_composer() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.send(key("PageUp"));
    h.send(key("PageDown"));
    h.send(key("Home"));
    h.send(key("End"));
    assert_eq!(h.action(), None, "paging is the host's, not an action");
    h.type_text("z");
    h.wait_for("typed after paging", |s| s.contains('z'));
    h.send(key("Enter"));
    assert_eq!(h.action(), Some(UiAction::Send("z".into())));
}

/// A fixture with one pending approval, named `id` (a queued second approval
/// is the same prompt with another request id).
/// The decision action for option `index` (protocol order) of request `id`.
fn decide(id: &str, index: usize) -> UiAction {
    UiAction::Decide { request_id: id.into(), decision: DECISION_LABELS[index].0 }
}

fn approval_named(id: &str) -> ViewModelSnapshot {
    let mut snapshot = fixture();
    pending(&mut snapshot);
    snapshot.pending_approval.as_mut().expect("approval").request_id = id.into();
    snapshot
}

const GUARD_MS: u64 = 300;

#[test]
fn a_decision_key_inside_the_window_is_ignored_and_the_same_key_after_it_decides() {
    let mut h = Harness::new();
    let shown = Clock::now();
    h.host.push_at(&approval_named("req-1"), shown);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    // Typed right as the prompt appears: consumed (the view never sees it),
    // and no decision is sent.
    let early = shown + Duration::from_millis(100);
    assert!(!h.send_at(key("a"), early), "the guard must consume the key");
    assert!(!h.send_at(key("Escape"), shown + Duration::from_millis(GUARD_MS - 1)));
    assert_eq!(h.host.try_action(), None);
    // The prompt is still up, and the key pressed again decides it.
    assert!(!h.send_at(key("a"), shown + Duration::from_millis(GUARD_MS)));
    assert_eq!(h.action(), Some(decide("req-1", 1)));
}

#[test]
fn a_queued_approval_gets_its_own_window_and_a_repush_does_not_restart_it() {
    let mut h = Harness::new();
    let first = Clock::now();
    h.host.push_at(&approval_named("req-1"), first);
    h.wait_for("first approval", |s| s.contains("Yes, this once"));
    // req-1 is answered a second later; req-2 becomes the front prompt.
    let second = first + Duration::from_secs(1);
    h.host.push_at(&approval_named("req-2"), second);
    assert!(!h.send_at(key("y"), second + Duration::from_millis(100)));
    // The same request id pushed again (a new snapshot) does not restart it:
    // the window still closes 300 ms after req-2 first showed.
    h.host.push_at(&approval_named("req-2"), second + Duration::from_millis(200));
    assert!(!h.send_at(key("y"), second + Duration::from_millis(GUARD_MS)));
    assert_eq!(h.action(), Some(decide("req-2", 0)));
}

#[test]
fn a_new_prompt_restarts_the_window_even_when_the_last_one_was_old() {
    let mut h = Harness::new();
    let first = Clock::now();
    h.host.push_at(&approval_named("req-1"), first);
    h.wait_for("first approval", |s| s.contains("Yes, this once"));
    assert!(!h.send_at(key("n"), first + Duration::from_secs(5)));
    assert_eq!(h.action(), Some(decide("req-1", 3)));
    // A later prompt with a fresh id, shown at 10 s: a key at 10.1 s is ignored.
    let later = first + Duration::from_secs(10);
    h.host.push_at(&approval_named("req-3"), later);
    assert!(!h.send_at(key("y"), later + Duration::from_millis(100)));
    assert_eq!(h.host.try_action(), None);
}

#[test]
fn plan_keys_follow_the_same_window() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.plan_pending = Some(teumi_mobile_core::PendingPlanView::new(&[]));
    let shown = Clock::now();
    h.host.push_at(&snapshot, shown);
    h.wait_for("plan", |_| true);
    assert!(!h.send_at(key("y"), shown + Duration::from_millis(100)));
    assert_eq!(h.host.try_action(), None);
    assert!(!h.send_at(key("y"), shown + Duration::from_millis(GUARD_MS)));
    assert_eq!(h.action(), Some(UiAction::DecidePlan { approve: true, note: None }));
}

#[test]
fn ordinary_typing_during_the_window_still_reaches_the_composer() {
    let mut h = Harness::new();
    let shown = Clock::now();
    h.host.push_at(&approval_named("req-1"), shown);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    assert!(h.send_at(key("x"), shown + Duration::from_millis(10)));
}

// Untested DONE rows (docs/APP_PARITY.md, "Untested DONE rows"), app level.

#[test]
fn left_and_right_move_the_caret_and_typing_lands_there() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("ab");
    h.wait_for("typed ab", |_| teumi_app::chat::composer_text() == "ab");
    h.send(key("ArrowLeft"));
    h.type_text("x");
    h.wait_for("x inserted before b", |_| teumi_app::chat::composer_text() == "axb");
    h.send(key("ArrowRight"));
    h.type_text("y");
    h.wait_for("y at the end", |_| teumi_app::chat::composer_text() == "axby");
}

#[test]
fn delete_removes_the_character_under_the_caret() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("abc");
    h.wait_for("typed abc", |_| teumi_app::chat::composer_text() == "abc");
    h.send(key("ArrowLeft"));
    h.send(key("Delete"));
    h.wait_for("c deleted", |_| teumi_app::chat::composer_text() == "ab");
}

#[test]
fn up_and_down_move_the_caret_between_lines_of_a_draft() {
    let mut h = Harness::new();
    h.push(&fixture());
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("a");
    h.send(shifted("Enter"));
    h.type_text("b");
    h.wait_for("two lines", |_| teumi_app::chat::composer_text() == "a\nb");
    // Up from the end of "b" lands at column 1 of the first line (after "a").
    h.send(key("ArrowUp"));
    h.type_text("x");
    h.wait_for("x after a on the first line", |_| teumi_app::chat::composer_text() == "ax\nb");
    // Down from column 2 of the first line lands at the end of "b".
    h.send(key("ArrowDown"));
    h.type_text("z");
    h.wait_for("z after b on the second line", |_| teumi_app::chat::composer_text() == "ax\nbz");
}

#[test]
fn clear_hides_the_transcript_rows_on_screen_and_sends_nothing() {
    let mut h = Harness::new();
    let mut idle = fixture();
    idle.running = false;
    h.push(&idle);
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    h.type_text("/clear");
    h.wait_for("the command typed", |_| teumi_app::chat::composer_text() == "/clear");
    h.send(key("Enter"));
    // Clear is applied by the host while it drains its actions: nothing is
    // left for the driver.
    assert_eq!(h.action(), None, "/clear is local: nothing is sent");
    h.wait_for("rows hidden", |s| !s.contains("fix the router crate"));
}

#[test]
fn exit_asks_the_host_to_quit() {
    let mut h = Harness::new();
    let mut idle = fixture();
    idle.running = false;
    h.push(&idle);
    h.wait_for("transcript", |s| s.contains("fix the router crate"));
    assert!(!teumi_app::chat::quit_requested());
    h.type_text("/exit");
    h.wait_for("command typed", |_| teumi_app::chat::composer_text() == "/exit");
    h.send(key("Enter"));
    assert_eq!(h.action(), None, "/exit is applied by the host");
    assert!(teumi_app::chat::quit_requested());
}

#[test]
fn the_context_gauge_shows_the_warning_mark_at_eighty_percent() {
    // The core decides when it is time to say so (`StatusKind::ContextHigh`).
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.status_parts =
        vec![StatusPart { kind: StatusKind::ContextHigh, text: "ctx 85%! (153k/180k)".into() }];
    h.push(&snapshot);
    h.wait_for("the warning gauge in the status line", |s| s.contains("Memory 85%! (153k/180k)"));
    let mut calm = fixture();
    calm.context_gauge = Some(teumi_protocol::ContextGaugeWire { used: 74_000, window: 180_000 });
    h.push(&calm);
    // A calm one is the side panel's to say.
    h.wait_for("the calm gauge", |s| s.contains("41% full"));
    assert!(!h.screen().contains("ctx"));
}

#[test]
fn assistant_markdown_renders_without_its_marks() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.running = false;
    snapshot.running_label = "idle".into();
    snapshot.history.push(row(TranscriptEntry::Assistant {
        text: "### Findings\nThe **router** uses `match` arms.\n\n| File | Size |\n|---|---|\n| lib.rs | 5.9 KB |\n| a.rs | 12 B |\n```\nlet **x** = 1;\n```".into(),
    }));
    h.push(&snapshot);
    h.wait_for("markdown row", |s| s.contains("Findings"));
    let screen = h.screen();
    assert!(!screen.contains("###"), "heading marks shown\n{screen}");
    assert!(screen.contains("The router uses match arms."), "inline marks shown\n{screen}");
    assert!(screen.contains("File   \u{2502} Size"), "table header not aligned\n{screen}");
    assert!(screen.contains("lib.rs \u{2502} 5.9 KB"), "table row not aligned\n{screen}");
    assert!(screen.contains("a.rs   \u{2502} 12 B"), "table row not aligned\n{screen}");
    assert!(screen.contains("let **x** = 1;"), "code is not verbatim\n{screen}");
    assert!(!screen.contains("```"), "fences shown\n{screen}");
    // The bold run is drawn bold.
    let buf = h.term.backend().buffer();
    let (row_index, line) =
        screen.lines().enumerate().find(|(_, l)| l.contains("The router uses")).expect("body line");
    let start = line[..line.find("router").expect("router")].chars().count();
    let cell = &buf.content[row_index * COLS as usize + start];
    assert_eq!(cell.symbol(), "r");
    assert!(cell.modifier.contains(ratatui::style::Modifier::BOLD), "bold run not bold\n{screen}");
}

#[test]
fn a_sign_in_fallback_shows_as_a_bold_warning() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.history.push(row(TranscriptEntry::Model {
        model: "glm-5.4".into(),
        reason: "tier fallback (strong): claude-opus-5 failed auth on anthropic".into(),
    }));
    h.push(&snapshot);
    h.wait_for("warning row", |s| s.contains("could not sign in"));
    let screen = h.screen();
    assert!(
        screen.contains("claude-opus-5 could not sign in to anthropic, so this turn uses glm-5.4."),
        "warning words\n{screen}"
    );
    assert!(!screen.contains("fallback after a sign-in error"), "quiet note kept\n{screen}");
    let (row_index, line) =
        screen.lines().enumerate().find(|(_, l)| l.contains("could not sign in")).expect("row");
    let start = line[..line.find("claude-opus-5").expect("model")].chars().count();
    let cell = &h.term.backend().buffer().content[row_index * COLS as usize + start];
    assert_eq!(cell.fg, ratatui::style::Color::Yellow, "not a warning\n{screen}");
}

#[test]
fn your_message_has_a_band_and_everything_said_to_you_is_bright() {
    use ratatui::style::{Color, Modifier};
    use teumi_app::term::ink::{set_terminal, Depth};
    let mut h = Harness::new();
    // A terminal that says what its colours are gets grounds.
    set_terminal(Depth::True, Some(((22, 24, 29), (214, 214, 214))));
    let mut snapshot = fixture();
    snapshot.running = false;
    snapshot.running_label = "idle".into();
    let event = teumi_view::ToolEvent { name: "read".into(), done: true, ..Default::default() };
    snapshot
        .history
        .push(row(TranscriptEntry::ToolSummary { line: String::new(), events: vec![event] }));
    snapshot.history.push(row(TranscriptEntry::Assistant { text: "The router is fixed.".into() }));
    h.push(&snapshot);
    h.wait_for("answer", |s| s.contains("The router is fixed."));
    let screen = h.screen();
    let buf = h.term.backend().buffer().clone();
    set_terminal(Depth::Indexed, None);
    let cell_of = |needle: &str| {
        let (row_index, line) =
            screen.lines().enumerate().find(|(_, l)| l.contains(needle)).expect(needle);
        let start = line[..line.find(needle).expect(needle)].chars().count();
        (row_index, buf.content[row_index * COLS as usize + start].clone())
    };
    // Your message is bold on a band that runs past its text.
    let (prompt_row, prompt) = cell_of("fix the router crate");
    assert!(prompt.modifier.contains(Modifier::BOLD), "prompt not bold\n{screen}");
    assert_eq!(buf.content[prompt_row * COLS as usize + 60].bg, prompt.bg, "{screen}");
    let (_, answer) = cell_of("The router is fixed.");
    assert_ne!(prompt.bg, answer.bg, "prompt has no band\n{screen}");
    // What is said before more steps is as bright as the answer.
    let (_, said) = cell_of("Looking at the router now.");
    assert_eq!(answer.fg, Color::Reset);
    assert_eq!(said.fg, answer.fg, "{screen}");
}

/// What a finished turn did is one quiet line, and Ctrl+T opens all of it.
#[test]
fn finished_steps_fold_into_one_line() {
    use teumi_view::ToolEvent;
    let mut h = Harness::new();
    let mut snapshot = fixture();
    snapshot.running = false;
    snapshot.running_label = "idle".into();
    let events = vec![
        ToolEvent {
            name: "read".into(),
            done: true,
            title: Some("src/router.rs".into()),
            ms: Some(200),
            ..ToolEvent::default()
        },
        ToolEvent {
            name: "bash".into(),
            done: true,
            title: Some("cargo test -p router".into()),
            output: vec!["test case 1 ... ok".into()],
            exit: Some(101),
            ms: Some(9_400),
            ..ToolEvent::default()
        },
    ];
    snapshot.history.push(row(TranscriptEntry::ToolSummary { line: String::new(), events }));
    h.push(&snapshot);
    h.wait_for("the line", |s| s.contains("1 failed: 1 command, 1 file read"));
    assert!(!h.screen().contains("test case 1"), "{}", h.screen());
    let modifiers = Modifiers { ctrl: true, ..Modifiers::default() };
    h.send(Input::Key { key: "t".into(), modifiers, release: false });
    h.wait_for("the step", |s| s.contains("What it did") && s.contains("1 failed \u{203a}"));
    h.send(key("Enter"));
    h.wait_for("its command", |s| s.contains("ran      cargo test -p router"));
    // Its row opens to what it printed.
    h.send(key("End"));
    h.send(key("Enter"));
    h.wait_for("what it printed", |s| s.contains("test case 1 ... ok"));
}

/// A finished turn ends with the files it changed and their lines.
#[test]
fn a_finished_turn_ends_with_how_much_it_changed() {
    let mut h = Harness::new();
    let mut snapshot = fixture();
    let change =
        |path: &str| teumi_view::steps::FileChange { path: path.into(), added: 1_204, removed: 7 };
    let step = |files| teumi_view::ToolEvent {
        name: "edit".into(),
        title: Some("src/router.rs".into()),
        done: true,
        files,
        ..Default::default()
    };
    let summary = |events| row(TranscriptEntry::ToolSummary { line: String::new(), events });
    snapshot.history.push(summary(vec![step(vec![change("src/router.rs")])]));
    snapshot.history.push(row(TranscriptEntry::Assistant { text: "It is fixed.".into() }));
    h.push(&snapshot);
    h.wait_for("the answer", |s| s.contains("It is fixed."));
    let talk = h.talk().join("\n");
    assert!(!talk.contains("+1,204"), "not while it runs\n{talk}");
    snapshot.running = false;
    snapshot.running_label = "idle".into();
    h.push(&snapshot);
    h.wait_for("its file", |s| s.contains("Changed src/router.rs"));
    assert!(h.screen().contains("+1,204 \u{2212}7"), "{}", h.screen());
    // Two are a number, and the names are in the list.
    snapshot.history.insert(4, summary(vec![step(vec![change("src/lib.rs")])]));
    h.push(&snapshot);
    h.wait_for("both", |s| s.contains("2 files changed"));
    assert!(h.screen().contains("+2,408 \u{2212}14"), "{}", h.screen());
}

#[test]
fn the_plan_of_a_running_turn_is_its_steps_and_not_in_the_talk() {
    let mut h = Harness::new();
    h.term.backend_mut().resize(100, ROWS);
    let mut snapshot = fixture();
    let item = |text: &str, status: &str| teumi_types::PlanItem {
        text: text.into(),
        status: status.into(),
        done_criteria: String::new(),
    };
    snapshot.history.push(row(TranscriptEntry::Plan {
        items: vec![
            item("read the router", "done"),
            item("fix the match arms", "active"),
            item("run the tests", "pending"),
        ],
    }));
    let long = (0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
    snapshot.history.push(row(TranscriptEntry::Assistant { text: long }));
    h.push(&snapshot);
    h.wait_for("the line", |s| s.contains("fix the match arms  step 2 of 3"));
    assert!(!h.screen().contains("run the tests"), "{}", h.screen());
    h.click("fix the match arms  step 2 of 3");
    h.wait_for("the page", |s| s.contains("What it did"));
    for text in ["\u{2713} read the router", "fix the match arms", "run the tests"] {
        assert!(h.screen().contains(text), "{text}\n{}", h.screen());
    }
}

/// A server that started with no usable provider: the credentials rows and
/// the server's one-line reason.
fn no_provider_snapshot() -> ViewModelSnapshot {
    ViewModelSnapshot {
        connection: ConnectionState::Connected,
        connection_label: "connected".into(),
        server_version: "0.1.3".into(),
        model: "claude-opus-5".into(),
        provider: "anthropic".into(),
        shown_provider: "anthropic".into(),
        providers: vec![
            teumi_protocol::AuthProviderWire {
                id: "anthropic".into(),
                label: "Anthropic (Claude)".into(),
                status: "not configured".into(),
                oauth_capable: true,
                accounts: Vec::new(),
            },
            teumi_protocol::AuthProviderWire {
                id: "groq".into(),
                label: "Groq".into(),
                status: "not configured".into(),
                oauth_capable: false,
                accounts: Vec::new(),
            },
        ],
        provider_setup: Some(teumi_protocol::ProviderSetupWire {
            provider: "anthropic".into(),
            reason: "anthropic: no API key \u{2014} add one below".into(),
            reusable: Vec::new(),
        }),
        ..Default::default()
    }
}

#[test]
fn a_server_with_no_provider_asks_for_an_account() {
    let mut h = Harness::new();
    h.push(&no_provider_snapshot());
    h.wait_for("setup screen", |s| s.contains("Connect an AI account"));
    let screen = h.screen();
    let at = |needle: &str| screen.find(needle).unwrap_or_else(|| panic!("{needle}\n{screen}"));
    assert!(at("Use a subscription you have") < at("\u{276f} Claude"), "{screen}");
    assert!(at("Use an API key") < at("Anthropic") && at("Anthropic") < at("Groq"), "{screen}");
    assert!(screen.contains("esc skips for now"), "{screen}");
    assert!(!screen.contains("Opus"), "no model is named before there is one: {screen}");
    assert!(!screen.contains("could not reach") && !screen.contains("log"), "{screen}");
}

/// Two ChatGPT sign-ins: each has its line, with how it is, and the keys say
/// what can be done with the chosen one. A provider with one looks as before.
#[test]
fn several_accounts_are_listed_in_order_under_their_provider() {
    use teumi_protocol::{AccountKind, AccountWire};
    let mut snapshot = no_provider_snapshot();
    snapshot.provider_setup = None;
    let account = |number: u32, state: &str| AccountWire {
        kind: AccountKind::SignIn,
        number,
        label: format!("ja\u{2026}1{number}@example.com (plus)"),
        state: state.into(),
        in_use: state == "in use",
        expired: false,
    };
    let mut openai = snapshot.providers[0].clone();
    openai.id = "openai-compat".into();
    openai.status = "subscription (oauth)".into();
    openai.accounts = vec![account(1, "used up until 14:05"), account(2, "in use")];
    snapshot.providers[0] = openai;
    let mut h = Harness::new();
    h.push(&snapshot);
    h.wait_for("the chat", |s| !s.trim().is_empty());
    h.type_text("/auth");
    h.settle();
    h.send(key("Enter"));
    assert!(h.action().is_some(), "the page asks for its rows");
    h.wait_for("the page", |s| s.contains("2 sign-ins") && s.contains("b adds a backup"));
    let screen = h.screen();
    let line = |needle: &str| {
        let found = screen.lines().find(|l| l.contains(needle));
        found.unwrap_or_else(|| panic!("{needle}\n{screen}")).to_string()
    };
    assert!(line("1. ja").contains("(plus)") && line("1. ja").contains("used up until 14:05"));
    assert!(line("2. ja").contains("\u{2713} in use"), "{screen}");
    h.send(key("ArrowDown"));
    h.send(key("ArrowDown"));
    h.wait_for("the second one's keys", |s| s.contains("enter uses it first"));
}

#[test]
fn a_saved_key_moves_setup_to_the_model_step_and_a_pick_lands_in_the_chat() {
    let mut h = Harness::new();
    let mut snapshot = no_provider_snapshot();
    h.push(&snapshot);
    h.wait_for("step 1", |s| s.contains("Connect an AI account"));
    // The server saved a key and cleared its no-provider mark.
    snapshot.providers[1].status = "api key".into();
    snapshot.provider_setup = None;
    snapshot.models = vec![
        teumi_mobile_core::view::ModelRowView {
            id: "claude-opus-5".into(),
            provider: "anthropic".into(),
            text: "claude-opus-5 - anthropic".into(),
            available: false,
            current: false,
        },
        teumi_mobile_core::view::ModelRowView {
            id: "llama-3.3-70b".into(),
            provider: "groq".into(),
            text: "llama-3.3-70b - groq".into(),
            available: true,
            current: false,
        },
    ];
    h.push(&snapshot);
    h.wait_for("step 2", |s| s.contains("You're signed in to Groq"));
    let screen = h.screen();
    assert!(screen.contains("Which model should answer?"), "{screen}");
    assert!(screen.contains("llama-3.3-70b"), "{screen}");
    assert!(!screen.contains("Opus"), "other providers hidden\n{screen}");

    h.send(key("Enter"));
    let mut actions = Vec::new();
    while let Some(action) = h.action() {
        actions.push(action);
    }
    assert!(
        actions.contains(&UiAction::SaveDefaultModel {
            model: "llama-3.3-70b".into(),
            provider: "groq".into(),
        }),
        "the pick is saved as the default: {actions:?}"
    );
    h.wait_for("chat", |s| s.contains("What should we work on?"));
}

#[test]
fn the_approval_strip_goes_the_moment_the_decision_is_sent() {
    let mut h = Harness::new();
    let mut snapshot = approval_named("req-1");
    h.push(&snapshot);
    h.wait_for("approval", |s| s.contains("Yes, this once"));
    h.send(key("y"));
    assert_eq!(h.action(), Some(decide("req-1", 0)));
    // No snapshot has arrived since the answer: the strip is already gone.
    h.wait_for("strip gone", |s| !s.contains("Yes, this once"));
    // A second press is dead (the same approval is never counted twice).
    h.send(key("y"));
    assert_eq!(h.host.try_action(), None);
    // The core still lists the request until the server echoes it: the
    // strip stays hidden through that stale snapshot.
    h.push(&snapshot);
    h.wait_for("still hidden", |s| !s.contains("Yes, this once"));
    // The server refused the answer: the core restored the request and set
    // an error, so the strip returns.
    snapshot.last_error = Some("refused".into());
    h.push(&snapshot);
    h.wait_for("strip back", |s| s.contains("Yes, this once"));
}

#[test]
fn the_next_queued_approval_shows_after_the_first_is_answered() {
    let mut h = Harness::new();
    h.push(&approval_named("req-1"));
    h.wait_for("first", |s| s.contains("Yes, this once"));
    h.send(key("y"));
    assert_eq!(h.action(), Some(decide("req-1", 0)));
    h.wait_for("strip gone", |s| !s.contains("Yes, this once"));
    h.push(&approval_named("req-2"));
    h.wait_for("second", |s| s.contains("Yes, this once"));
}

/// A transcript of `n` numbered rows.
fn numbered(n: usize) -> ViewModelSnapshot {
    let mut snapshot = fixture();
    let text = (0..n).map(|i| format!("line {i:03}")).collect::<Vec<_>>().join("\n");
    snapshot.history = vec![row(TranscriptEntry::Assistant { text })];
    snapshot
}

/// The first and last numbered rows on screen.
fn span(screen: &str) -> (usize, usize) {
    let shown: Vec<usize> = screen
        .match_indices("line ")
        .filter_map(|(at, _)| screen.get(at + 5..at + 8)?.parse().ok())
        .collect();
    (*shown.first().expect("rows on screen"), *shown.last().expect("rows on screen"))
}

#[test]
fn rows_that_arrive_while_scrolled_up_do_not_pull_the_view_down() {
    let mut h = Harness::new();
    h.push(&numbered(100));
    h.wait_for("the tail", |s| s.contains("line 099"));
    h.send(key("PageUp"));
    h.wait_for("a page up", |s| !s.contains("line 099"));
    let before = span(&h.screen());
    // A run writes 60 rows underneath: the view stays where it is.
    h.push(&numbered(160));
    h.settle();
    assert_eq!(span(&h.screen()).0, before.0, "new rows moved the view");
    // The next step up goes up from here, not from the new end.
    h.send(key("PageUp"));
    h.settle();
    let after = span(&h.screen());
    assert_eq!(after.0 + 10, before.0, "a page up from {before:?} went to {after:?}");
}

#[test]
fn the_wheel_scrolls_the_chat_and_never_touches_the_message_box() {
    let mut h = Harness::new();
    h.push(&numbered(100));
    h.wait_for("the tail", |s| s.contains("line 099"));
    // Scrolled first: the strip that says how far takes a row of its own.
    h.host.wheel_steps(1, 3);
    h.wait_for("scrolled", |s| s.contains("lines above"));
    // A sent message, so that there is something to recall.
    h.type_text("an earlier message");
    h.wait_for("typed", |s| s.contains("an earlier message"));
    h.send(key("Enter"));
    h.wait_for("sent", |s| !s.contains("an earlier message"));
    h.host.wheel_steps(1, 3);
    h.wait_for("scrolled", |s| s.contains("lines above"));
    let tail = span(&h.screen());
    h.host.wheel_steps(1, 3);
    h.wait_for("three rows up", |s| span(s).1 == tail.1 - 3);
    assert!(!h.screen().contains("an earlier message"), "the wheel recalled a message");
    // A draft and the text cursor stay while the view moves both ways.
    h.type_text("my draft");
    h.wait_for("the draft", |s| s.contains("my draft"));
    h.host.wheel_steps(5, 3);
    h.wait_for("further up", |s| span(s).1 == tail.1 - 18 && s.contains("my draft"));
    // Down past the end stops at the newest row.
    h.host.wheel_steps(-200, 3);
    h.wait_for("the tail again", |s| s.contains("line 099") && s.contains("my draft"));
    // The arrow keys are still the ones that recall.
    for _ in 0.."my draft".len() {
        h.send(key("Backspace"));
    }
    h.wait_for("an empty box", |s| !s.contains("my draft"));
    h.send(key("ArrowUp"));
    h.wait_for("the recall", |s| s.contains("an earlier message"));
    // A recalled message stays through a scroll, too.
    h.host.wheel_steps(4, 3);
    h.wait_for("scrolled", |s| !s.contains("line 099") && s.contains("an earlier message"));
    h.send(key("ArrowDown"));
    h.wait_for("the live draft", |s| !s.contains("an earlier message"));
}

#[test]
fn the_wheel_stops_at_the_first_row_and_turns_back_at_once() {
    let mut h = Harness::new();
    h.push(&numbered(100));
    h.wait_for("the tail", |s| s.contains("line 099"));
    // A flick far past the top: one sum, and the first row leads.
    h.host.wheel_steps(256, 3);
    h.wait_for("the top", |s| span(s).0 == 0);
    h.settle();
    assert_eq!(span(&h.screen()).0, 0);
    assert!(h.screen().contains("The start of the chat"), "{}", h.screen());
    // The first step down moves the view: nothing past the top was counted.
    h.host.wheel_steps(-1, 3);
    h.settle();
    let at = span(&h.screen()).0;
    assert!((1..=3).contains(&at), "one step down from the top went to row {at}");
    // The same from the Home key.
    h.send(key("Home"));
    h.wait_for("home", |s| span(s).0 == 0);
    h.host.wheel_steps(-1, 3);
    h.settle();
    let at = span(&h.screen()).0;
    assert!((1..=3).contains(&at), "one step down from Home went to row {at}");
}

#[test]
fn one_row_up_is_enough_to_stay_put_during_a_run() {
    let mut h = Harness::new();
    h.push(&numbered(100));
    h.wait_for("the tail", |s| s.contains("line 099"));
    h.host.wheel_steps(1, 1);
    h.settle();
    let at = span(&h.screen()).0;
    for n in 101..130 {
        h.push(&numbered(n));
        h.draw();
    }
    h.settle();
    // The "new output" strip that opens takes one row; 29 rows arrived.
    let now = span(&h.screen()).0;
    assert!((at..=at + 1).contains(&now), "new rows pulled the view from {at} to {now}");
    assert!(h.screen().contains("new output below"));
    // The wheel all the way down follows the newest row again.
    h.host.wheel_steps(-40, 3);
    h.wait_for("the tail", |s| s.contains("line 128"));
    h.push(&numbered(140));
    h.wait_for("following", |s| s.contains("line 139"));
}

#[test]
fn another_session_opens_at_its_newest_row() {
    let mut h = Harness::new();
    let mut first = numbered(100);
    first.session_id = Some(uuid::Uuid::from_u128(1));
    h.push(&first);
    h.wait_for("the tail", |s| s.contains("line 099"));
    h.host.wheel_steps(10, 3);
    h.wait_for("scrolled", |s| !s.contains("line 099"));
    let mut second = numbered(150);
    second.session_id = Some(uuid::Uuid::from_u128(2));
    h.push(&second);
    h.wait_for("its newest row", |s| s.contains("line 149"));
}

#[test]
fn the_wheel_moves_the_open_screen_and_not_the_chat_behind_it() {
    let mut h = Harness::new();
    let mut snapshot = numbered(100);
    // Sixty messages before it, each with one step.
    for n in (0..60).rev() {
        let read = teumi_view::ToolEvent {
            name: "read".into(),
            title: Some(format!("{n}.rs")),
            done: true,
            ..Default::default()
        };
        let ask = TranscriptEntry::Task { text: format!("Ask {n:02}") };
        let events = TranscriptEntry::ToolSummary { line: String::new(), events: vec![read] };
        snapshot.history.splice(0..0, [row(ask), row(events)]);
    }
    h.push(&snapshot);
    h.wait_for("the tail", |s| s.contains("line 099"));
    // Help: the rows move, and stop at both ends.
    h.send(key("F1"));
    h.send(key("Tab"));
    h.wait_for("help", |s| s.contains("Commands"));
    h.settle();
    let top = h.screen();
    h.host.wheel_steps(-2, 3);
    h.settle();
    assert_ne!(h.screen(), top, "help did not scroll");
    h.host.wheel_steps(50, 3);
    h.settle();
    assert_eq!(h.screen(), top);
    h.send(key("Escape"));
    h.wait_for("the chat where it was", |s| s.contains("line 099"));
    // The page of the steps scrolls its list.
    let modifiers = Modifiers { ctrl: true, ..Modifiers::default() };
    h.send(Input::Key { key: "t".into(), modifiers, release: false });
    h.wait_for("the page", |s| s.contains("What it did") && s.contains("Ask 58"));
    h.host.wheel_steps(20, 3);
    h.wait_for("the first rows", |s| s.contains("Ask 00") && !s.contains("Ask 58"));
    h.send(key("Escape"));
    h.wait_for("the chat where it was", |s| s.contains("line 099"));
}

/// A turn that works, with one step done and what the server says of it.
fn with_work() -> ViewModelSnapshot {
    use teumi_view::filekinds::{FileKind, FileList, StepFiles, Swap, Totals, Work, WorkFile};
    let mut snapshot = fixture();
    let event = |id: &str, name: &str, title: &str, files: &[&str]| teumi_view::ToolEvent {
        name: name.into(),
        title: Some(title.into()),
        call_id: Some(id.into()),
        done: true,
        files: files
            .iter()
            .map(|path| teumi_view::steps::FileChange {
                path: path.to_string(),
                added: 2,
                removed: 1,
            })
            .collect(),
        ..Default::default()
    };
    let events = vec![
        event("c1", "read", "src/router.rs", &[]),
        event("c2", "bash", "rename all", &["src/router.rs", "src/a.rs", "src/b.rs"]),
    ];
    snapshot.history.push(row(TranscriptEntry::ToolSummary { line: String::new(), events }));
    let snapshot = as_steps(&snapshot);
    let id = snapshot.work.turns[0].steps(&[], true)[0].id.clone();
    let file = |path: &str, kind| WorkFile {
        path: path.into(),
        kind,
        added: 2,
        removed: 1,
        ..WorkFile::default()
    };
    let files = vec![
        file("src/router.rs", FileKind::Read),
        file("src/a.rs", FileKind::Same),
        file("src/b.rs", FileKind::Same),
    ];
    let list = FileList { files, more: 0 };
    let work = Work {
        turn: Totals::of(&list.files),
        steps: vec![StepFiles { id, list: list.clone() }],
        all: list,
        swaps: vec![Swap { old: "modron".into(), new: "teumi".into() }],
        outside: 3,
    };
    let mut out = snapshot;
    out.work.work.insert("c1".into(), std::sync::Arc::new(work));
    out
}

impl Harness {
    /// The first cell of `text`, which must be on screen.
    fn cell(&self, text: &str) -> (u16, u16) {
        let screen = self.screen();
        let at = screen.lines().enumerate().find_map(|(y, line)| {
            let x = line.find(text)?;
            Some((line[..x].chars().count() as u16, y as u16))
        });
        at.unwrap_or_else(|| panic!("no {text:?}\n{screen}"))
    }

    fn click(&mut self, text: &str) {
        let (x, y) = self.cell(text);
        assert!(self.host.click(x, y), "a click on {text:?} did nothing\n{}", self.screen());
        self.settle();
    }
}

#[test]
fn a_click_opens_a_step_and_a_file_and_esc_goes_back_before_it_stops() {
    use teumi_view::filekinds::WorkLine;
    let mut h = Harness::new();
    let mut snapshot = with_work();
    h.push(&snapshot);
    h.wait_for("the panel", |s| s.contains("Files 3") && s.contains("1 to read"));
    assert!(h.screen().contains("2 folded"), "{}", h.screen());
    // The step that goes on is open; a click on its line in the talk goes to it.
    h.click("Looking at the router now  ");
    assert!(!h.screen().contains("1 to read"), "closed by hand\n{}", h.screen());
    h.click("1 command, 1 file read");
    h.wait_for("open again", |s| s.contains("1 to read"));
    h.click("changed  1 to read");
    let screen = h.screen();
    for text in ["Step 1: Looking at", "To read, 1", "Same change, 2", "modron \u{2192} teumi"] {
        assert!(screen.contains(text), "{text}\n{screen}");
    }
    assert!(!screen.contains("outside the steps"), "that is no step's\n{screen}");
    h.click("all  \u{2715}");
    assert!(h.screen().contains("3 files changed outside the"), "{}", h.screen());
    h.click("\u{203a} src");
    h.click("    router.rs");
    let asked: Vec<UiAction> = std::iter::from_fn(|| h.host.try_action()).collect();
    assert!(asked.contains(&UiAction::ReadWorkFile("src/router.rs".into())), "{asked:?}");
    assert!(h.screen().contains("\u{2039} Conversation"), "{}", h.screen());
    let line = |add, n, text: &str, shared| WorkLine { add, n, text: text.into(), shared };
    snapshot.work.file = Some(std::sync::Arc::new(teumi_mobile_core::view::FilePage {
        path: "src/router.rs".into(),
        file: snapshot.work.work["c1"].all.files.first().cloned(),
        lines: vec![line(true, 1, "use teumi;", true), line(true, 40, "let own = 1;", false)],
        ..Default::default()
    }));
    h.push(&snapshot);
    h.wait_for("its lines", |s| s.contains("let own = 1;"));
    let screen = h.screen();
    assert!(!screen.contains("use teumi;"), "{screen}");
    assert!(screen.contains("1 line with only the rename is hidden"), "{screen}");
    assert!(screen.contains("Changed in step 1"), "{screen}");
    h.click("1 line with only");
    assert!(h.screen().contains("use teumi;"), "{}", h.screen());
    // The message box stays, and Esc closes the file first.
    assert!(h.screen().contains("esc closes the file"), "{}", h.screen());
    h.type_text("go on");
    h.send(key("Escape"));
    h.wait_for("the talk", |s| s.contains("fix the router crate") && s.contains("esc stops it"));
    assert!(h.screen().contains("go on"), "{}", h.screen());
    assert!(std::iter::from_fn(|| h.host.try_action()).all(|a| a != UiAction::Interrupt));
    h.send(key("Escape"));
    let actions: Vec<UiAction> = std::iter::from_fn(|| h.host.try_action()).collect();
    assert!(actions.contains(&UiAction::Interrupt), "{actions:?}");
}

#[test]
fn a_narrow_window_has_the_line_and_the_page_has_it_all_by_keys() {
    let mut h = Harness::new();
    h.term.backend_mut().resize(80, 30);
    let mut snapshot = with_work();
    h.push(&snapshot);
    h.wait_for("the line", |s| s.contains("step 1, 3 files"));
    h.click("step 1, 3 files");
    h.wait_for("the page", |s| s.contains("What it did"));
    h.send(key("/"));
    h.type_text("a.r");
    h.wait_for("one file", |s| s.contains("Find: a.r") && s.contains("1 file found"));
    h.send(key("Enter"));
    h.wait_for("the file", |s| s.contains("\u{2039} Files") && s.contains("Reading it"));
    // Back to what was found, then to all of it, then to the talk.
    h.send(key("Escape"));
    h.wait_for("the search", |s| s.contains("1 file found"));
    h.send(key("Escape"));
    h.wait_for("the files", |s| s.contains("To read, 1"));
    h.send(key("Escape"));
    h.wait_for("the talk", |s| !s.contains("What it did"));
    assert!(std::iter::from_fn(|| h.host.try_action()).all(|a| a != UiAction::Interrupt));
    snapshot.running = false;
    snapshot.running_label = "idle".into();
    h.push(&snapshot);
    h.wait_for("how it ended", |s| s.contains("1 step  3 files, 1 to read"));
    // A question waits in the talk: the page says so.
    h.send(Input::Key {
        key: "t".into(),
        modifiers: Modifiers { ctrl: true, ..Modifiers::default() },
        release: false,
    });
    pending(&mut snapshot);
    h.push(&snapshot);
    h.wait_for("the word", |s| s.contains("Waiting for you, in the chat"));
}

#[test]
fn the_wheel_scrolls_what_is_under_the_pointer() {
    let mut h = Harness::new();
    let mut snapshot = numbered(100);
    for n in (0..60).rev() {
        let read = teumi_view::ToolEvent {
            name: "read".into(),
            title: Some(format!("{n}.rs")),
            done: true,
            ..Default::default()
        };
        let ask = TranscriptEntry::Task { text: format!("Ask {n:02}") };
        let events = TranscriptEntry::ToolSummary { line: String::new(), events: vec![read] };
        snapshot.history.splice(0..0, [row(ask), row(events)]);
    }
    h.push(&snapshot);
    h.wait_for("both ends", |s| s.contains("line 099") && s.contains("Ask 58"));
    h.host.wheel_at(20, 3, Some((100, 10)));
    h.wait_for("the first rows of the panel", |s| s.contains("Ask 00"));
    assert!(h.screen().contains("line 099"), "the talk stays\n{}", h.screen());
    h.host.wheel_at(2, 3, Some((10, 10)));
    h.wait_for("the talk moves", |s| !s.contains("line 099") && s.contains("Ask 00"));
}

/// The second press of two on a row closes it again; elsewhere two presses
/// take the word.
#[test]
fn two_quick_clicks_on_a_row_are_two_clicks() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use teumi_app::mouse::{Select, Selected};
    let mut h = Harness::new();
    h.push(&with_work());
    h.wait_for("the panel", |s| s.contains("changed  1 to read"));
    let mut select = Select::default();
    select.paint(&mut h.term.backend().buffer().clone());
    let mut press = |(column, row): (u16, u16)| {
        let mut last = Selected::Nothing;
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)]
        {
            let event = MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
            last = select.event(event, Instant::now());
        }
        last
    };
    let at = h.cell("changed  1 to read");
    assert!(matches!(press(at), Selected::Click(_)));
    assert!(matches!(press(at), Selected::Click(_)), "no word is copied");
    let words = h.cell("fix the router");
    assert!(matches!(press(words), Selected::Click(_)));
    assert!(matches!(press(words), Selected::Copy(_)));
}
