//! Keeps the terminal's screen equal to what the app drew.
//!
//! ratatui writes only the cells that changed since its last frame, so text
//! it does not know about stays until something else is drawn there. Three
//! things put such text on the screen:
//!
//! - Another writer on the same terminal. The macOS kernel, for one, writes
//!   "nfs server ...: is alive again" to the terminal of a process that waits
//!   on a stalled mount. It lands at the cursor, in the composer. [`Repair`]
//!   says when to write rows again, changed or not ([`rewrite`]). The server
//!   the app starts has no terminal at all (`startup::ServerChild`).
//! - A control character in a cell (a tab in a reply): the terminal moves its
//!   cursor instead of drawing one column, and the rest of the run lands
//!   beside its cells. [`no_controls`] blanks those cells.
//! - A glyph the terminal draws wider or narrower than ratatui counts (an
//!   emoji with a variation selector): the same shift. [`CellBackend`] says
//!   where the next cell goes after each of them.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::{Position, Size};

/// Blanks the cells that hold a control character. A terminal acts on one
/// (a tab moves its cursor, an escape starts a sequence) instead of drawing
/// a column.
pub fn no_controls(buffer: &mut Buffer) {
    for cell in &mut buffer.content {
        if cell.symbol().contains(char::is_control) {
            cell.set_symbol(" ");
        }
    }
}

/// The rows a frame writes whether or not they changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rows {
    /// The composer (its cursor is where another writer's text lands) and
    /// everything under it. The transcript is left alone, so text selected
    /// there stays selected during a turn.
    Composer = 1,
    /// The whole screen.
    All = 2,
}

/// The rows the next frame writes again (0: only what changed).
static REWRITE: AtomicU8 = AtomicU8::new(0);

/// Asks the next frame to write `rows` again. Nothing is cleared first, so
/// the screen does not flicker.
pub fn rewrite(rows: Rows) {
    REWRITE.fetch_max(rows as u8, Ordering::SeqCst);
}

/// Whether a [`rewrite`] waits for a frame (the loop then draws one).
pub fn rewrite_waits() -> bool {
    REWRITE.load(Ordering::SeqCst) != 0
}

/// Marks the rows [`rewrite`] asked for, so that this frame writes them even
/// where they did not change. `composer` is the row of the rule above the
/// composer; without one the whole screen is written.
pub fn mark_rewrite(buffer: &mut Buffer, composer: Option<u16>) {
    let asked = REWRITE.swap(0, Ordering::SeqCst);
    if asked == 0 {
        return;
    }
    let area = buffer.area;
    let top = composer.filter(|_| asked < Rows::All as u8).unwrap_or(area.y);
    for y in top..area.bottom() {
        for x in area.x..area.right() {
            buffer[(x, y)].set_diff_option(CellDiffOption::AlwaysUpdate);
        }
    }
}

/// When the terminal loop asks for a [`rewrite`]: the composer's rows once a
/// second while a turn runs, the whole screen when the turn ends, and the
/// whole screen on a key when the app was idle. An idle app writes nothing
/// by itself, so it does not look busy to a terminal multiplexer.
#[derive(Debug, Default)]
pub struct Repair {
    running: bool,
    last: Option<Instant>,
}

impl Repair {
    /// The least time between two rewrites.
    pub const EVERY: Duration = Duration::from_secs(1);

    fn due(&mut self, now: Instant) -> bool {
        let due = self.last.is_none_or(|t| now.saturating_duration_since(t) >= Self::EVERY);
        if due {
            self.last = Some(now);
        }
        due
    }

    /// The rewrite due at `now`; the loop calls this on every pass.
    pub fn tick(&mut self, running: bool, now: Instant) -> Option<Rows> {
        let ended = self.running && !running;
        self.running = running;
        if ended {
            self.last = Some(now);
            return Some(Rows::All);
        }
        (running && self.due(now)).then_some(Rows::Composer)
    }

    /// The rewrite a key press at `now` asks for.
    pub fn key(&mut self, now: Instant) -> Option<Rows> {
        (!self.running && self.due(now)).then_some(Rows::All)
    }
}

/// Whether every terminal draws `symbol` as wide as ratatui counts it: one
/// character of the older alphabets, a line or a block. Emoji, sequences and
/// symbols are where terminals differ.
fn width_is_sure(symbol: &str) -> bool {
    let mut chars = symbol.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => c < '\u{300}' || matches!(c, '\u{2500}'..='\u{259f}'),
        (None, _) => true,
        _ => false,
    }
}

/// A backend that places the cursor again after each cell whose width is not
/// sure. ratatui's own writes the next cell without a move when it is one
/// column on, wherever the terminal's cursor really went.
pub struct CellBackend<B>(pub B);

impl<B: Backend> Backend for CellBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut content = content.peekable();
        while content.peek().is_some() {
            // Each draw of the inner backend starts with a cursor move.
            let mut unsure = false;
            self.0.draw(std::iter::from_fn(|| {
                if unsure {
                    return None;
                }
                let next = content.next()?;
                unsure = !width_is_sure(next.2.symbol());
                Some(next)
            }))?;
        }
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.0.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.0.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.0.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.0.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.0.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.0.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.0.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.0.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush()
    }
}
