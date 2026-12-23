//! The message box through the host, key by key: what it shows, where the
//! caret stands, and what is sent. The editing itself has its unit tests in
//! `src/term/editor.rs`.

use std::{
    sync::{mpsc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use nsh_platform_tui::{AppOptions, AppView, CacheOptions, Input, Modifiers, Root};
use ratatui::{backend::TestBackend, style::Color, Terminal};
use teumi_app::{
    chat::{composer_text, link, Host, UiAction},
    term::ink::{set_terminal, Depth},
    App, CLIENT,
};
use teumi_mobile_core::{ConnectionState, ViewModelSnapshot};

const COLS: u16 = 80;
const ROWS: u16 = 30;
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

    fn action(&mut self) -> Option<UiAction> {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if let Some(action) = self.host.try_action() {
                return Some(action);
            }
            self.draw();
            let _ = self.wake.recv_timeout(Duration::from_millis(20));
        }
        None
    }

    /// Presses keys: `ctrl+w`, `alt+ArrowLeft`, or the key alone.
    fn press(&mut self, names: &[&str]) {
        for name in names {
            let mut modifiers = Modifiers::default();
            let mut key = *name;
            for (word, flag) in [
                ("ctrl+", &mut modifiers.ctrl),
                ("alt+", &mut modifiers.alt),
                ("shift+", &mut modifiers.shift),
            ] {
                if let Some(rest) = key.strip_prefix(word) {
                    *flag = true;
                    key = rest;
                }
            }
            self.send(Input::Key { key: key.to_string(), modifiers, release: false });
        }
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(&[&c.to_string()]);
        }
    }

    /// The column and row of the first cell of `text`.
    fn find(&self, text: &str) -> (u16, u16) {
        let screen = self.screen();
        let (y, line) = screen
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(text))
            .unwrap_or_else(|| panic!("no {text:?}\n{screen}"));
        (line[..line.find(text).unwrap()].chars().count() as u16, y as u16)
    }

    fn caret(&self) -> (u16, u16) {
        let at = teumi_app::term::frame().caret.expect("a caret");
        (at.x, at.y)
    }
}

/// A box with nothing in it.
fn ready() -> Harness {
    let mut h = Harness::new();
    h.host.push(&ViewModelSnapshot {
        connection: ConnectionState::Connected,
        connection_label: "connected".into(),
        ..Default::default()
    });
    h.wait_for("the box", |s| s.contains("What should we work on?"));
    h
}

#[test]
fn an_empty_box_says_what_it_is_for_with_the_caret_in_front() {
    let mut h = ready();
    assert_eq!(h.caret(), h.find("What should we work on?"));
    h.type_text("hi");
    h.wait_for("typed", |s| s.contains("\u{276f} hi") && !s.contains("What should"));
    let (x, y) = h.find("hi");
    assert_eq!(h.caret(), (x + 2, y));
}

/// A terminal that says what its colours are gets a box with a ground; any
/// other gets an outline, which needs none.
#[test]
fn the_box_is_a_band_where_the_terminal_says_its_colours() {
    let mut h = ready();
    assert!(h.screen().contains('\u{256d}'), "{}", h.screen());
    set_terminal(Depth::True, Some(((22, 24, 29), (214, 214, 214))));
    h.type_text("x");
    h.wait_for("no outline", |s| s.contains("\u{276f} x") && !s.contains('\u{256d}'));
    let (x, y) = h.find("\u{276f} x");
    let ground = h.term.backend().buffer()[(x, y)].bg;
    set_terminal(Depth::Indexed, None);
    assert!(matches!(ground, Color::Rgb(..)), "{ground:?}");
}

#[test]
fn a_long_message_grows_the_box_and_wraps_at_words() {
    let mut h = ready();
    let words = "every word of this stays whole ".repeat(6);
    h.type_text(words.trim_end());
    h.wait_for("three lines", |s| s.matches("every word").count() >= 3);
    let screen = h.screen();
    for line in screen.lines().filter(|line| line.contains("stays")) {
        let said = line.trim_matches(|c| " \u{2502}\u{276f}".contains(c));
        for word in said.split_whitespace() {
            assert!(words.split_whitespace().any(|w| w == word), "{word:?} was cut\n{screen}");
        }
    }
    h.press(&["Enter"]);
    assert_eq!(h.action(), Some(UiAction::Send(words.trim_end().into())));
}

/// The box stops growing and scrolls, and its edge says how much is hidden.
#[test]
fn a_very_long_message_says_how_much_is_out_of_sight() {
    let mut h = ready();
    for n in 1..=20 {
        h.type_text(&format!("line {n}"));
        h.press(&["shift+Enter"]);
    }
    h.wait_for("the end", |s| s.contains("line 20") && s.contains("\u{2191} 9 more"));
    assert!(!h.screen().contains("line 9 "), "{}", h.screen());
    h.press(&["ArrowUp"; 20]);
    h.wait_for("the start", |s| s.contains("line 1 ") && s.contains("\u{2193} 9 more"));
}

#[test]
fn the_shell_keys_cut_and_put_back() {
    let mut h = ready();
    h.type_text("fix the parser now");
    h.press(&["ctrl+w"]);
    assert_eq!(composer_text(), "fix the parser ");
    h.press(&["alt+ArrowLeft", "ctrl+k"]);
    assert_eq!(composer_text(), "fix the ");
    h.press(&["ctrl+a", "ctrl+y"]);
    assert_eq!(composer_text(), "parser fix the ");
    h.press(&["ctrl+z"]);
    assert_eq!(composer_text(), "fix the ");
    h.press(&["alt+z"]);
    assert_eq!(composer_text(), "parser fix the ");
    h.press(&["ctrl+e", "ctrl+u"]);
    assert_eq!(composer_text(), "");
    assert_eq!(h.action(), None, "none of them is a command");
}

/// A long paste is one word in the box and whole in what is sent.
#[test]
fn a_long_paste_folds_and_is_sent_in_full() {
    let mut h = ready();
    let pasted: String = (1..=30).map(|n| format!("\tline {n}\n")).collect();
    h.type_text("look: ");
    h.send(Input::Paste(pasted.clone()));
    h.wait_for("the fold", |s| s.contains("look: [Pasted text #1, 30 lines]"));
    assert!(!h.screen().contains("line 7"), "{}", h.screen());
    h.press(&["Enter"]);
    assert_eq!(h.action(), Some(UiAction::Send(format!("look: {}", pasted.trim_end()))));
    // One Backspace takes the whole of it.
    h.send(Input::Paste(pasted));
    h.wait_for("the next fold", |s| s.contains("[Pasted text #"));
    h.press(&["Backspace"]);
    assert_eq!(composer_text(), "");
}

#[test]
fn ctrl_r_finds_an_earlier_message() {
    let mut h = ready();
    for text in ["fix the parser", "run the tests", "write the notes"] {
        h.type_text(text);
        h.press(&["Enter"]);
        assert_eq!(h.action(), Some(UiAction::Send(text.into())));
    }
    h.type_text("half");
    h.press(&["ctrl+r"]);
    h.type_text("pars");
    h.wait_for("the find", |s| s.contains("\u{276f} fix the parser"));
    // Esc leaves the draft as it was; Enter takes what was found, unsent.
    h.press(&["Escape"]);
    assert_eq!(composer_text(), "half");
    h.press(&["ctrl+r"]);
    h.type_text("tests");
    h.press(&["Enter"]);
    assert_eq!(composer_text(), "run the tests");
    assert_eq!(h.action(), None);
}

#[test]
fn a_click_puts_the_caret_where_it_lands() {
    let mut h = ready();
    h.type_text("fix parser");
    h.wait_for("typed", |s| s.contains("fix parser"));
    let (x, y) = h.find("fix parser");
    assert!(h.host.click(x + 4, y));
    h.type_text("the ");
    assert_eq!(composer_text(), "fix the parser");
    // Past the end of the text is its end.
    h.wait_for("typed", |s| s.contains("fix the parser"));
    assert!(h.host.click(x + 40, y));
    h.type_text("!");
    assert_eq!(composer_text(), "fix the parser!");
}

/// What the menu shows is what Enter takes, and a click takes a row too.
#[test]
fn a_click_on_a_command_takes_it() {
    let mut h = ready();
    h.type_text("/mod");
    h.wait_for("the menu", |s| s.contains("/model"));
    let (x, y) = h.find("/model");
    assert!(h.host.click(x + 1, y));
    h.wait_for("taken", |_| composer_text().starts_with("/model"));
}
