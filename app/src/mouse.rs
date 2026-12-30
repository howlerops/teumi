//! The mouse in the terminal app: the wheel scrolls, a drag copies.
//!
//! The app draws on the alternate screen, which has no scrollback, and there
//! many terminals (and multiplexers such as herdr) send the wheel to an app
//! that does not ask for the mouse as Up and Down key presses ("alternate
//! scroll", mode 1007). In this app those keys recall sent messages, so
//! scrolling used to change the message box. The wheel and the keys cannot be
//! told apart once they are the same bytes, so the app asks for the mouse
//! ([`Capture::Mouse`]) and the wheel arrives as itself.
//!
//! A terminal that reports the mouse no longer selects text on a plain drag,
//! so the app does it ([`Select`]): drag, or double-click a word, and the
//! text is on the clipboard when the button comes up. The screen holds still
//! while the button is down, so output that streams in cannot move the text
//! under the pointer. The terminal's own selection still works with its
//! modifier held (Shift in most, Option in iTerm2, Fn in Terminal.app).
//!
//! `mouse = false` in `app.toml` (or `TEUMI_MOUSE=0`) leaves the mouse to the
//! terminal: its selection is back on a plain drag, and the wheel does
//! nothing here, because alternate scroll is switched off too
//! ([`Capture::Off`]). `scroll_lines = n` sets the rows of a wheel step.

use std::fmt;
use std::time::{Duration, Instant};

use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use crossterm::Command;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;

/// Rows a wheel step scrolls, unless `scroll_lines` says otherwise (the
/// step of vim and of herdr's own scrollback).
pub const SCROLL_LINES: usize = 3;
/// The most rows `scroll_lines` may set.
const SCROLL_LINES_MAX: usize = 20;
/// Wheel events taken in one go. A flick sends hundreds; the rest wait for
/// the next round, after a frame.
pub const WHEEL_BATCH: usize = 256;
/// Two presses on one cell within this long are a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// A held drag with no mouse event for this long is over: its release was
/// lost (a window switch), and the screen must not stay still for it.
const DRAG_LOST: Duration = Duration::from_secs(10);

/// What the user's settings say about the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub scroll_lines: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true, scroll_lines: SCROLL_LINES }
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

impl Settings {
    /// The settings in `app.toml`'s text, with `TEUMI_MOUSE` (`env`) over the
    /// file. A value that does not parse counts as not set.
    pub fn from(file: &str, env: Option<&str>) -> Self {
        let mut settings = Self::default();
        for line in file.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.split('#').next().unwrap_or("").trim().trim_matches('"');
            match key.trim() {
                "mouse" => settings.enabled = parse_bool(value).unwrap_or(settings.enabled),
                "scroll_lines" => {
                    if let Ok(n) = value.parse::<usize>() {
                        settings.scroll_lines = n.clamp(1, SCROLL_LINES_MAX);
                    }
                }
                _ => {}
            }
        }
        settings.enabled = env.and_then(parse_bool).unwrap_or(settings.enabled);
        settings
    }

    /// The user's settings (the file the theme is saved in, and the
    /// environment).
    pub fn load() -> Self {
        let file = crate::theme::FileStore::default_path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        Self::from(&file, teumi_types::brand::env_var("TEUMI_MOUSE").as_deref())
    }

    pub fn capture(self) -> Capture {
        if self.enabled {
            Capture::Mouse
        } else {
            Capture::Off
        }
    }
}

/// What the app asks of the terminal's mouse while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    /// Report presses, drags and the wheel (not every move: nothing here
    /// hovers).
    Mouse,
    /// Report nothing, and do not turn the wheel into arrow keys.
    Off,
}

/// Sets a [`Capture`].
pub struct Start(pub Capture);
/// Undoes a [`Capture`].
pub struct Stop(pub Capture);

impl Command for Start {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str(match self.0 {
            // Presses, drags, and SGR coordinates (no column limit).
            Capture::Mouse => "\x1b[?1000h\x1b[?1002h\x1b[?1006h",
            // The terminal's own choice for 1007 is saved, for Stop.
            Capture::Off => "\x1b[?1007s\x1b[?1007l",
        })
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        match self.0 {
            Capture::Mouse => crossterm::event::EnableMouseCapture.execute_winapi(),
            Capture::Off => Ok(()),
        }
    }
}

impl Command for Stop {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str(match self.0 {
            Capture::Mouse => "\x1b[?1006l\x1b[?1002l\x1b[?1000l",
            Capture::Off => "\x1b[?1007r",
        })
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        match self.0 {
            Capture::Mouse => crossterm::event::DisableMouseCapture.execute_winapi(),
            Capture::Off => Ok(()),
        }
    }
}

/// The status note after a copy.
pub fn copied_note(text: &str) -> String {
    match text.lines().count() {
        1 => format!("copied {} characters", text.chars().count()),
        n => format!("copied {n} lines"),
    }
}

/// One wheel event as steps toward the older end (up is positive); None for
/// anything else. Sideways wheels are none of the app's.
pub fn wheel_step(event: &Event) -> Option<isize> {
    match event {
        Event::Mouse(MouseEvent { kind: MouseEventKind::ScrollUp, .. }) => Some(1),
        Event::Mouse(MouseEvent { kind: MouseEventKind::ScrollDown, .. }) => Some(-1),
        _ => None,
    }
}

/// The cell under the pointer.
pub fn pointer(event: &Event) -> Option<(u16, u16)> {
    match event {
        Event::Mouse(mouse) => Some((mouse.column, mouse.row)),
        _ => None,
    }
}

/// Adds up the wheel events that wait behind the first (`steps`), so a fast
/// flick is one scroll and one frame. `next` gives the event that is ready
/// now, or None. The first event that is not the wheel ends the sum and is
/// returned: it is the next to handle.
pub fn drain_wheel<E>(
    mut steps: isize,
    mut next: impl FnMut() -> Result<Option<Event>, E>,
) -> Result<(isize, Option<Event>), E> {
    for _ in 1..WHEEL_BATCH {
        let Some(event) = next()? else {
            break;
        };
        match wheel_step(&event) {
            Some(step) => steps += step,
            None => return Ok((steps, Some(event))),
        }
    }
    Ok((steps, None))
}

/// What a mouse event did to the selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selected {
    /// Nothing to show.
    Nothing,
    /// The highlight changed: draw.
    Changed,
    /// The button came up over a selection: copy this text.
    Copy(String),
    /// The button came up where it went down.
    Click(Position),
}

struct Drag {
    /// The screen when the button went down. It is drawn, and copied from,
    /// until the button comes up.
    screen: Buffer,
    from: Position,
    to: Position,
    /// The part of the screen the drag started in: the text beside the side
    /// panel is copied without the panel.
    pane: Rect,
    /// The pointer left the cell it went down on, or a word was taken.
    taken: bool,
    last_event: Instant,
}

/// The text selection: a press, a drag, a release.
#[derive(Default)]
pub struct Select {
    /// The last frame drawn, which is what the user sees when they press.
    shown: Buffer,
    drag: Option<Drag>,
    last_press: Option<(Position, Instant)>,
}

/// Whether a double-click takes this character into the word (paths, flags
/// and URLs count whole).
fn in_word(symbol: &str) -> bool {
    symbol.chars().next().is_some_and(|c| {
        c.is_alphanumeric() || "_-./~:@%+=#?&\\".contains(c) || (c as u32) > 0x2fff
    })
}

impl Select {
    /// Handles a mouse event at `now` (the wheel is [`wheel_step`]'s).
    pub fn event(&mut self, event: MouseEvent, now: Instant) -> Selected {
        let area = self.shown.area;
        if area.is_empty() {
            return Selected::Nothing;
        }
        let at = Position::new(
            event.column.clamp(area.x, area.right() - 1),
            event.row.clamp(area.y, area.bottom() - 1),
        );
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let frame = crate::term::frame();
                // A second press on a row that opens closes it again: it is no
                // double-click on its words.
                let opens = frame.marks.hits.iter().any(|(area, action)| {
                    area.contains(at) && matches!(action, crate::chat::UiAction::Work(_))
                });
                let double = self.last_press.take().is_some_and(|(cell, when)| {
                    cell == at && now.saturating_duration_since(when) <= DOUBLE_CLICK
                });
                let had = self.drag.take().is_some_and(|drag| drag.taken);
                let double = double && !opens;
                let word = double.then(|| word_at(&self.shown, at)).flatten();
                if !double {
                    self.last_press = Some((at, now));
                }
                let (from, to) = word.unwrap_or((at, at));
                let pane = frame.panes.into_iter().find(|pane| pane.contains(at)).unwrap_or(area);
                self.drag = Some(Drag {
                    screen: self.shown.clone(),
                    from,
                    to,
                    pane: pane.intersection(area),
                    taken: word.is_some(),
                    last_event: now,
                });
                if had || word.is_some() {
                    Selected::Changed
                } else {
                    Selected::Nothing
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(drag) = &mut self.drag else {
                    return Selected::Nothing;
                };
                drag.last_event = now;
                let pane = drag.pane;
                let at = Position::new(
                    at.x.clamp(pane.x, pane.right() - 1),
                    at.y.clamp(pane.y, pane.bottom() - 1),
                );
                if drag.to == at || (!drag.taken && drag.from == at) {
                    return Selected::Nothing;
                }
                drag.to = at;
                drag.taken = true;
                self.last_press = None;
                Selected::Changed
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(drag) = self.drag.take() else {
                    return Selected::Nothing;
                };
                if !drag.taken {
                    return Selected::Click(drag.from);
                }
                let text = text_between(&drag.screen, drag.pane, drag.from, drag.to);
                if text.trim().is_empty() {
                    Selected::Changed
                } else {
                    Selected::Copy(text)
                }
            }
            _ => Selected::Nothing,
        }
    }

    /// Ends a selection in progress (a key, the wheel, a resize). True when
    /// it was on screen.
    pub fn cancel(&mut self) -> bool {
        self.last_press = None;
        self.drag.take().is_some_and(|drag| drag.taken)
    }

    /// Ends a drag whose release never came. True when it was on screen.
    pub fn expire(&mut self, now: Instant) -> bool {
        let lost = self
            .drag
            .as_ref()
            .is_some_and(|drag| now.saturating_duration_since(drag.last_event) > DRAG_LOST);
        lost && self.cancel()
    }

    /// Runs over every frame: with a selection in progress, the screen as it
    /// was at the press with the selection reversed; otherwise the frame is
    /// remembered for the next press.
    pub fn paint(&mut self, frame: &mut Buffer) {
        if self.drag.as_ref().is_some_and(|drag| drag.screen.area != frame.area) {
            self.cancel();
        }
        match &self.drag {
            Some(drag) if drag.taken => {
                frame.clone_from(&drag.screen);
                for (y, columns) in rows_between(drag.pane, drag.from, drag.to) {
                    for x in columns {
                        frame[(x, y)].modifier.toggle(Modifier::REVERSED);
                    }
                }
            }
            _ => self.shown.clone_from(frame),
        }
    }
}

/// The columns each row of a selection covers, both ends included, whichever
/// way it was dragged: the first row from its cell on, the last row up to its
/// cell, the rows between whole.
fn rows_between(
    area: Rect,
    a: Position,
    b: Position,
) -> impl Iterator<Item = (u16, std::ops::Range<u16>)> {
    let (first, last) = if (a.y, a.x) <= (b.y, b.x) { (a, b) } else { (b, a) };
    (first.y..=last.y).map(move |y| {
        let start = if y == first.y { first.x } else { area.x };
        let end = if y == last.y { last.x + 1 } else { area.right() };
        (y, start..end)
    })
}

/// The text of a row's columns, without the blanks at its end and the scroll
/// bar in the last column. A wide character owns the cells after it, which
/// hold nothing of their own.
fn row_text(buffer: &Buffer, y: u16, mut columns: std::ops::Range<u16>) -> String {
    let last = buffer.area.right() - 1;
    if columns.contains(&last) && matches!(buffer[(last, y)].symbol(), "\u{2502}" | "\u{2503}") {
        columns.end = last;
    }
    let mut text = String::new();
    let mut skip = 0;
    for x in columns {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let symbol = buffer[(x, y)].symbol();
        skip = ratatui::text::Span::raw(symbol).width().saturating_sub(1);
        text.push_str(symbol);
    }
    text.truncate(text.trim_end().len());
    text
}

/// The text of a selection. The margin before the text (at most two columns)
/// is the screen's, not the text's.
fn text_between(buffer: &Buffer, pane: Rect, a: Position, b: Position) -> String {
    rows_between(pane, a, b)
        .map(|(y, mut columns)| {
            let edge = pane.x + 2.min(pane.width);
            let blank = |x: u16| buffer[(x, y)].symbol() == " ";
            while columns.len() > 1 && columns.start < edge && blank(columns.start) {
                columns.start += 1;
            }
            row_text(buffer, y, columns)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first and last cell of the word at `at`; None between words. The
/// sentence's punctuation after it is not part of it.
fn word_at(buffer: &Buffer, at: Position) -> Option<(Position, Position)> {
    let area = buffer.area;
    let word = |x: u16| in_word(buffer[(x, at.y)].symbol());
    if !word(at.x) {
        return None;
    }
    let start = (area.x..=at.x).rev().take_while(|&x| word(x)).last()?;
    let mut end = (at.x..area.right()).take_while(|&x| word(x)).last()?;
    while end > at.x && matches!(buffer[(end, at.y)].symbol(), "." | ":" | "?") {
        end -= 1;
    }
    Some((Position::new(start, at.y), Position::new(end, at.y)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Style;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }
    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    fn screen(lines: &[&str]) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 24, lines.len() as u16));
        for (y, line) in lines.iter().enumerate() {
            buffer.set_string(0, y as u16, line, Style::default());
        }
        buffer
    }

    fn select(lines: &[&str]) -> Select {
        let mut select = Select::default();
        select.paint(&mut screen(lines));
        select
    }

    #[test]
    fn the_file_and_the_environment_set_the_mouse() {
        assert_eq!(Settings::from("", None), Settings { enabled: true, scroll_lines: 3 });
        let off =
            Settings::from("theme = \"system\"\nmouse = false # mine\nscroll_lines = 5", None);
        assert_eq!(off, Settings { enabled: false, scroll_lines: 5 });
        assert!(Settings::from("mouse = false", Some("1")).enabled, "the environment wins");
        assert!(!Settings::from("", Some("off")).enabled);
        // Nonsense counts as not set; the step stays within its bounds.
        let odd = Settings::from("mouse = maybe\nscroll_lines = lots", Some(""));
        assert_eq!(odd, Settings::default());
        assert_eq!(Settings::from("scroll_lines = 0", None).scroll_lines, 1);
        assert_eq!(Settings::from("scroll_lines = 900", None).scroll_lines, 20);
    }

    #[test]
    fn every_mode_set_is_undone_and_hover_is_never_asked_for() {
        let text = |c: &dyn Fn(&mut String)| {
            let mut out = String::new();
            c(&mut out);
            out
        };
        let start = text(&|o| Start(Capture::Mouse).write_ansi(o).expect("start"));
        let stop = text(&|o| Stop(Capture::Mouse).write_ansi(o).expect("stop"));
        for mode in ["1000", "1002", "1006"] {
            assert!(start.contains(&format!("\x1b[?{mode}h")), "{mode}");
            assert!(stop.contains(&format!("\x1b[?{mode}l")), "{mode}");
        }
        assert!(!start.contains("1003"));
        // Off: no wheel as arrow keys, and the terminal's own choice back.
        let start = text(&|o| Start(Capture::Off).write_ansi(o).expect("start"));
        assert_eq!(start, "\x1b[?1007s\x1b[?1007l");
        let stop = text(&|o| Stop(Capture::Off).write_ansi(o).expect("stop"));
        assert_eq!(stop, "\x1b[?1007r");
    }

    #[test]
    fn a_flick_is_one_sum_and_the_key_behind_it_is_kept() {
        let up = Event::Mouse(mouse(MouseEventKind::ScrollUp, 3, 3));
        let down = Event::Mouse(mouse(MouseEventKind::ScrollDown, 3, 3));
        let key = Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let mut queue: Vec<Event> = vec![up.clone(); 59];
        queue.extend([down.clone(), key.clone(), up.clone()]);
        let mut queue = queue.into_iter();
        let first = wheel_step(&up).expect("a wheel event");
        let (steps, rest) = drain_wheel(first, || Ok::<_, ()>(queue.next())).expect("drain");
        assert_eq!((steps, rest), (59, Some(key.clone())));
        assert_eq!(queue.next(), Some(up.clone()), "nothing behind the key is taken");
        // A wheel that never stops still lets a frame in.
        let (steps, rest) = drain_wheel(1, || Ok::<_, ()>(Some(up.clone()))).expect("drain");
        assert_eq!((steps, rest), (WHEEL_BATCH as isize, None));
        // An arrow key is not the wheel.
        assert_eq!(wheel_step(&key), None);
        assert_eq!(wheel_step(&Event::Mouse(mouse(DOWN, 1, 1))), None);
    }

    #[test]
    fn a_drag_either_way_copies_the_rows_it_covers() {
        let now = Instant::now();
        for (from, to) in [((4, 0), (3, 2)), ((3, 2), (4, 0))] {
            let mut s = select(&["one two   ", "three", "four five"]);
            assert_eq!(s.event(mouse(DOWN, from.0, from.1), now), Selected::Nothing);
            assert_eq!(s.event(mouse(DRAG, to.0, to.1), now), Selected::Changed);
            let copied = s.event(mouse(UP, to.0, to.1), now);
            assert_eq!(copied, Selected::Copy("two\nthree\nfour".into()));
        }
    }

    #[test]
    fn the_screen_holds_still_under_a_drag_and_moves_on_after_it() {
        let now = Instant::now();
        let mut s = select(&["alpha", "beta"]);
        s.event(mouse(DOWN, 0, 0), now);
        s.event(mouse(DRAG, 4, 0), now);
        // Output arrives and moves the rows up: the frame drawn is the old
        // one, with the selection reversed, and the copy is what it shows.
        let mut frame = screen(&["beta", "gamma"]);
        s.paint(&mut frame);
        assert_eq!(row_text(&frame, 0, 0..24), "alpha");
        assert!(frame[(4, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!frame[(5, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!(s.event(mouse(UP, 4, 0), now), Selected::Copy("alpha".into()));
        let mut frame = screen(&["beta", "gamma"]);
        s.paint(&mut frame);
        assert_eq!(frame, screen(&["beta", "gamma"]));
    }

    #[test]
    fn a_click_copies_nothing_and_a_double_click_copies_the_word() {
        let t0 = Instant::now();
        let mut s = select(&["see src/a_b.rs:12. (ok)"]);
        assert_eq!(s.event(mouse(DOWN, 6, 0), t0), Selected::Nothing);
        assert_eq!(s.event(mouse(UP, 6, 0), t0), Selected::Click(Position::new(6, 0)));
        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(s.event(mouse(DOWN, 6, 0), t1), Selected::Changed);
        assert_eq!(s.event(mouse(UP, 6, 0), t1), Selected::Copy("src/a_b.rs:12".into()));
        // Slow clicks are two clicks; a double-click on a gap takes nothing.
        let t2 = t1 + Duration::from_secs(2);
        s.event(mouse(DOWN, 6, 0), t2);
        s.event(mouse(UP, 6, 0), t2);
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(s.event(mouse(DOWN, 6, 0), t3), Selected::Nothing);
        s.event(mouse(UP, 6, 0), t3);
        s.event(mouse(DOWN, 3, 0), t3);
        s.event(mouse(UP, 3, 0), t3);
        assert_eq!(s.event(mouse(DOWN, 3, 0), t3), Selected::Nothing);
    }

    #[test]
    fn the_scroll_bar_is_not_copied() {
        let now = Instant::now();
        let bar = |text: &str| format!("{text:<23}\u{2503}");
        let mut s = select(&[&bar("alpha"), &bar("beta"), "gamma"]);
        s.event(mouse(DOWN, 0, 0), now);
        s.event(mouse(DRAG, 4, 2), now);
        assert_eq!(s.event(mouse(UP, 4, 2), now), Selected::Copy("alpha\nbeta\ngamma".into()));
    }

    #[test]
    fn a_wide_character_is_copied_once() {
        let now = Instant::now();
        let mut s = select(&["\u{4f60}\u{597d} ok"]);
        s.event(mouse(DOWN, 0, 0), now);
        s.event(mouse(DRAG, 6, 0), now);
        assert_eq!(s.event(mouse(UP, 6, 0), now), Selected::Copy("\u{4f60}\u{597d} ok".into()));
    }

    #[test]
    fn a_lost_release_a_resize_and_a_cancel_let_the_screen_go() {
        let now = Instant::now();
        let mut s = select(&["alpha", "beta"]);
        s.event(mouse(DOWN, 0, 0), now);
        s.event(mouse(DRAG, 4, 0), now);
        assert!(!s.expire(now + Duration::from_secs(9)), "a slow hand is still a drag");
        assert!(s.expire(now + Duration::from_secs(11)));
        assert_eq!(s.event(mouse(UP, 4, 0), now), Selected::Nothing);

        s.event(mouse(DOWN, 0, 0), now + DOUBLE_CLICK * 2);
        s.event(mouse(DRAG, 4, 0), now);
        let mut frame = screen(&["one", "two", "three"]);
        s.paint(&mut frame);
        assert_eq!(frame, screen(&["one", "two", "three"]), "a resized screen is drawn as it is");

        s.event(mouse(DOWN, 0, 1), now);
        s.event(mouse(DRAG, 2, 1), now);
        assert!(s.cancel());
        assert!(!s.cancel());
    }

    #[test]
    fn a_pointer_past_the_edge_stays_on_the_screen() {
        let now = Instant::now();
        let mut s = select(&["alpha", "beta"]);
        s.event(mouse(DOWN, 0, 0), now);
        s.event(mouse(DRAG, 500, 500), now);
        assert_eq!(s.event(mouse(UP, 500, 500), now), Selected::Copy("alpha\nbeta".into()));
        // Before the first frame there is nothing to select.
        assert_eq!(Select::default().event(mouse(DOWN, 0, 0), now), Selected::Nothing);
    }
}
