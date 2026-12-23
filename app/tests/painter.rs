//! The terminal shows what the app drew (`teumi_app::painter`): a small
//! terminal reads the bytes the app's backend writes and its screen is
//! compared with the frame, after text the painter does not know about.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::{Terminal, TerminalOptions, Viewport};
use teumi_app::painter::{rewrite, CellBackend, Repair, Rows};
use teumi_app::plain::finish_frame;
use teumi_app::term::row::{Link, Marks};
use teumi_app::term::Frame;

const W: usize = 72;
const H: usize = 10;

/// What a terminal does with the bytes ratatui writes: text at the cursor,
/// tabs, line feeds, cursor moves, clears. `wide_vs16` draws an emoji with a
/// variation selector in two columns, as some terminals do and others do not.
struct Screen {
    cells: Vec<Vec<char>>,
    /// The address of each cell, and of the text being written (OSC 8).
    linked: Vec<Vec<String>>,
    link: String,
    x: usize,
    y: usize,
    pending: Vec<u8>,
    wide_vs16: bool,
}

impl Screen {
    /// Reads what was written so far (crossterm writes in small pieces).
    fn settle(&mut self) {
        let text = String::from_utf8(std::mem::take(&mut self.pending)).expect("whole writes");
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match c {
                '\u{1b}' => {
                    match chars.next() {
                        Some('[') => {}
                        Some(']') => {
                            let osc: String =
                                chars.by_ref().take_while(|c| *c != '\u{1b}').collect();
                            assert_eq!(chars.next(), Some('\\'), "a link ends whole");
                            let rest = osc.strip_prefix("8;").expect("links only");
                            self.link = rest.split_once(';').expect("id;address").1.into();
                            continue;
                        }
                        other => panic!("no such sequence: {other:?}"),
                    }
                    let mut args = String::new();
                    let end = loop {
                        match chars.next().expect("a whole sequence") {
                            c @ '@'..='~' => break c,
                            c => args.push(c),
                        }
                    };
                    match end {
                        'H' => {
                            let (y, x) = args.split_once(';').expect("row;column");
                            self.y = y.parse::<usize>().expect("row") - 1;
                            self.x = x.parse::<usize>().expect("column") - 1;
                        }
                        'J' | 'K' => panic!("nothing here clears the screen"),
                        _ => {}
                    }
                }
                '\t' => self.x = ((self.x / 8 + 1) * 8).min(W - 1),
                '\r' => self.x = 0,
                '\n' => self.y = (self.y + 1).min(H - 1),
                '\u{fe0f}' if self.wide_vs16 => self.put(' '),
                '\u{fe0f}' => {}
                c => self.put(c),
            }
        }
    }

    fn put(&mut self, c: char) {
        if self.x < W {
            self.cells[self.y][self.x] = c;
            self.linked[self.y][self.x] = self.link.clone();
        }
        self.x += 1;
    }

    fn rows(&mut self) -> Vec<String> {
        self.settle();
        self.cells.iter().map(|row| row.iter().collect()).collect()
    }
}

#[derive(Clone)]
struct Tty(Rc<RefCell<Screen>>);

impl Write for Tty {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().pending.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Rig {
    tty: Tty,
    term: Terminal<CellBackend<CrosstermBackend<Tty>>>,
    links: Vec<Link>,
}

/// The rewrite request is one per process, so the tests take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

impl Rig {
    fn new(wide_vs16: bool) -> Self {
        let screen = Screen {
            cells: vec![vec![' '; W]; H],
            linked: vec![vec![String::new(); W]; H],
            link: String::new(),
            x: 0,
            y: 0,
            pending: Vec::new(),
            wide_vs16,
        };
        let tty = Tty(Rc::new(RefCell::new(screen)));
        let term = Terminal::with_options(
            CellBackend(CrosstermBackend::new(tty.clone())),
            TerminalOptions { viewport: Viewport::Fixed(Rect::new(0, 0, W as u16, H as u16)) },
        )
        .expect("terminal");
        Self { tty, term, links: Vec::new() }
    }

    /// Draws transcript rows over the composer, one cell per character (NSH
    /// puts a tab in a cell as it is), with the cursor in the composer.
    /// Returns the frame's rows.
    fn draw(&mut self, transcript: &[&str]) -> Vec<String> {
        let mut rows: Vec<String> = transcript.iter().map(|r| r.to_string()).collect();
        rows.resize(H - 4, String::new());
        let rule = "\u{2500}".repeat(W);
        rows.extend([rule.clone(), "\u{276f} Message".into(), rule, "running".into()]);
        let mut shown = Vec::new();
        self.term
            .draw(|frame| {
                let buffer = frame.buffer_mut();
                for (y, row) in rows.iter().enumerate() {
                    put(buffer, y as u16, row);
                }
                let place = Frame {
                    dock: Some(H as u16 - 4),
                    marks: Marks { links: self.links.clone(), ..Marks::default() },
                    ..Frame::default()
                };
                finish_frame(buffer, &place);
                shown = (0..H as u16)
                    .map(|y| (0..W as u16).map(|x| buffer[(x, y)].symbol()).collect())
                    .collect();
                frame.set_cursor_position((2, H as u16 - 3));
            })
            .expect("draw");
        shown.into_iter().map(|row: String| row.replace('\u{fe0f}', "")).collect()
    }

    fn screen(&self) -> Vec<String> {
        self.tty.0.borrow_mut().rows()
    }

    /// Another process writes to the terminal, at the cursor.
    fn outside(&self, text: &str) {
        self.tty.0.borrow_mut().pending.extend_from_slice(text.as_bytes());
    }
}

fn put(buffer: &mut Buffer, y: u16, row: &str) {
    let mut x = 0;
    for c in row.chars() {
        if c == '\u{fe0f}' {
            // The selector joins the character before it, two columns wide.
            let symbol = format!("{}\u{fe0f}", buffer[(x - 1, y)].symbol());
            buffer[(x - 1, y)].set_symbol(&symbol);
            x += 1;
            continue;
        }
        buffer[(x, y)].set_symbol(&c.to_string()).set_style(Style::default());
        x += 1;
    }
}

const NOTICE: &str = "nfs server </Users/me/files/nfs.sock>:/: is alive again\n";

#[test]
fn text_another_process_wrote_goes_with_the_next_rewrite() {
    let _serial = serial();
    for rows in [Rows::Composer, Rows::All] {
        let mut rig = Rig::new(false);
        let frame = rig.draw(&["one", "two"]);
        assert_eq!(rig.screen(), frame);
        rig.outside(NOTICE);
        // The same frame again changes nothing: this is what he saw.
        rig.draw(&["one", "two"]);
        assert!(rig.screen()[H - 3].contains("is alive again"), "{:?}", rig.screen());
        rewrite(rows);
        let frame = rig.draw(&["one", "two"]);
        assert_eq!(rig.screen(), frame, "{rows:?}");
    }
}

#[test]
fn a_composer_rewrite_leaves_the_transcript_alone() {
    let _serial = serial();
    let mut rig = Rig::new(false);
    rig.draw(&["one", "two"]);
    rig.screen();
    rig.tty.0.borrow_mut().cells[0][20] = 'x';
    rewrite(Rows::Composer);
    rig.draw(&["one", "two"]);
    assert_eq!(rig.screen()[0].trim_end(), format!("{:20}x", "one"));
    rewrite(Rows::All);
    let frame = rig.draw(&["one", "two"]);
    assert_eq!(rig.screen(), frame);
}

#[test]
fn control_characters_never_reach_the_terminal() {
    let _serial = serial();
    let mut rig = Rig::new(false);
    for transcript in [
        ["\treturn fmt.Errorf(\"gate\")", "a/r.rs\tcrates/l/k.rs\tone"],
        ["words of a plan in a row", "\u{1b}[2Jcleared\rback\u{7}"],
        ["", "short"],
    ] {
        let frame = rig.draw(&transcript);
        assert_eq!(rig.screen(), frame);
    }
}

#[test]
fn an_emoji_the_terminal_counts_differently_shifts_nothing() {
    let _serial = serial();
    for wide_vs16 in [false, true] {
        let mut rig = Rig::new(wide_vs16);
        for transcript in [
            ["the-words-of-the-row-before-it-with no gap where the emoji go", "x"],
            ["Status \u{26a0}\u{fe0f} gate \u{2714}\u{fe0f} done and the rest", "x"],
            ["  }", ""],
        ] {
            let frame = rig.draw(&transcript);
            assert_eq!(rig.screen(), frame, "wide {wide_vs16}");
        }
    }
}

#[test]
fn a_link_is_on_its_cells_and_leaves_with_them() {
    let _serial = serial();
    let mut rig = Rig::new(false);
    let link = |from, to, url: &str| Link { y: 0, from, to, url: url.into() };
    let linked = |rig: &Rig| {
        rig.screen();
        rig.tty.0.borrow().linked[0].clone()
    };
    rig.links = vec![link(4, 8, "https://a.example/x")];
    let frame = rig.draw(&["see here now", "two"]);
    assert_eq!(rig.screen(), frame);
    let on = linked(&rig);
    assert!(on[4..8].iter().all(|url| url == "https://a.example/x"), "{on:?}");
    assert!(on[..4].iter().chain(&on[8..]).all(String::is_empty));
    // The same words with another address, then with none.
    rig.links = vec![link(4, 8, "https://b.example/\u{1b}]0;no\u{7}")];
    rig.draw(&["see here now", "two"]);
    assert!(linked(&rig)[4..8].iter().all(|url| url == "https://b.example/]0;no"));
    rig.links.clear();
    rig.draw(&["see here now", "two"]);
    assert!(linked(&rig).iter().all(String::is_empty));
}

#[test]
fn repairs_run_each_second_of_a_turn_at_its_end_and_on_an_idle_key() {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut repair = Repair::default();
    assert_eq!(repair.tick(false, at(0)), None, "an idle app writes nothing by itself");
    assert_eq!(repair.key(at(10)), Some(Rows::All));
    assert_eq!(repair.key(at(200)), None, "fast typing does not write the screen each time");
    assert_eq!(repair.tick(false, at(5000)), None);
    assert_eq!(repair.tick(true, at(6000)), Some(Rows::Composer));
    assert_eq!(repair.tick(true, at(6900)), None);
    assert_eq!(repair.key(at(6950)), None, "a key in a turn leaves the transcript alone");
    assert_eq!(repair.tick(true, at(7000)), Some(Rows::Composer));
    assert_eq!(repair.tick(false, at(7100)), Some(Rows::All), "the turn ended");
    assert_eq!(repair.tick(false, at(7200)), None);
}
