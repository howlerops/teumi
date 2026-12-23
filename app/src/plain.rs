//! The terminal composer, drawn plain.
//!
//! NSH 0.6 marks every text field: the field the keys go to is reversed in
//! the accent and underlined (the look of a terminal whose colors the host
//! does not report), or a tinted band (with them), and a field without the
//! keys is underlined along its last row. teumi's composer is already set
//! apart by its rules and its prompt mark, and the terminal's cursor shows
//! where the keys go, as in Claude Code and oh-my-pi. So the terminal host
//! clears those marks from the composer's rows after each frame
//! ([`run_app`]), and an empty composer's placeholder stays dim.

use std::time::{Duration, Instant};

use nsh_platform_tui::{AppView, Input, RunEvent};
use ratatui::backend::Backend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use ratatui::Terminal;

use crate::chat::{composer_text, PROMPT_GLYPH};
use crate::painter;

/// The rows of the composer the most rows can take before the rule under it.
const MAX_ROWS: u16 = 16;

/// Clears the field marks from the composer's rows in `buffer`: the
/// composer is the last row that starts with the prompt mark right under a
/// rule across the whole width, with the rows after it up to the next rule.
/// `empty` dims the placeholder. Returns the row of the rule above the
/// composer, when the screen has one.
pub fn plain_composer(buffer: &mut Buffer, empty: bool) -> Option<u16> {
    let area = buffer.area;
    if area.width == 0 || area.height < 2 {
        return None;
    }
    let glyph = PROMPT_GLYPH.trim_end();
    let rule = |buffer: &Buffer, y: u16| {
        (area.x..area.right()).all(|x| buffer[(x, y)].symbol() == "\u{2500}")
    };
    // The last match: nothing below the composer looks like it, but a
    // transcript row could above it.
    let start = (area.y + 1..area.bottom()).rev().find_map(|y| {
        let at = (area.x..area.right()).find(|&x| buffer[(x, y)].symbol() != " ")?;
        (buffer[(at, y)].symbol() == glyph && rule(buffer, y - 1)).then_some((at, y))
    });
    let (at, top) = start?;
    let ground = buffer[(at, top - 1)].bg;
    let end = (top..area.bottom().min(top + MAX_ROWS))
        .find(|&y| y > top && rule(buffer, y))
        .unwrap_or(area.bottom().min(top + MAX_ROWS));
    for y in top..end {
        for x in at..area.right() {
            if y == top && x == at {
                continue;
            }
            let cell = &mut buffer[(x, y)];
            if cell.modifier.contains(Modifier::REVERSED) {
                // Reversed in the accent: its text is the accent.
                cell.fg = Color::Reset;
            }
            cell.modifier -= Modifier::REVERSED | Modifier::UNDERLINED;
            cell.bg = ground;
            if empty && cell.symbol() != " " && x > at + 1 {
                cell.modifier |= Modifier::DIM;
            }
        }
    }
    Some(top - 1)
}

/// Finishes a frame NSH rendered into `buffer`: no control characters, the
/// composer drawn plain (`empty` dims its placeholder), and the rows a
/// [`painter::rewrite`] asked for marked.
pub fn finish_frame(buffer: &mut Buffer, empty: bool) {
    painter::no_controls(buffer);
    let composer = plain_composer(buffer, empty);
    painter::mark_rewrite(buffer, composer);
}

/// NSH's `run_app` loop, with [`finish_frame`] on each frame and `paint` run
/// last over it (the mouse selection, `crate::mouse`).
pub fn run_app<B: Backend>(
    terminal: &mut Terminal<B>,
    view: &mut AppView,
    mut paint: impl FnMut(&mut Buffer),
    mut poll: impl FnMut(Duration) -> Result<RunEvent, B::Error>,
) -> Result<(), B::Error> {
    const POLL_INTERVAL: Duration = Duration::from_millis(16);
    let result = (|| {
        let mut redraw = true;
        // The terminal may draw over the surface while it has no focus.
        let mut focused = true;
        let mut repaint = false;
        loop {
            if redraw
                || painter::rewrite_waits()
                || view.next_frame_deadline().is_some_and(|due| due <= Instant::now())
            {
                if std::mem::take(&mut repaint) {
                    terminal.clear()?;
                }
                terminal.draw(|frame| {
                    let area = frame.area();
                    view.render(frame, area);
                    finish_frame(frame.buffer_mut(), composer_text().is_empty());
                    paint(frame.buffer_mut());
                })?;
                redraw = false;
            }
            if view.exit_requested() {
                return Ok(());
            }
            let wait = view.next_frame_deadline().map_or(POLL_INTERVAL, |due| {
                due.saturating_duration_since(Instant::now()).min(POLL_INTERVAL)
            });
            let waiting = Instant::now();
            match poll(wait)? {
                RunEvent::Input(input) => {
                    if let Input::Focus(now) = input {
                        repaint |= now && !focused;
                        focused = now;
                    }
                    view.handle(input);
                }
                RunEvent::Redraw => redraw = true,
                RunEvent::Idle => {
                    let remaining = wait.saturating_sub(waiting.elapsed());
                    let remaining = view.next_frame_deadline().map_or(remaining, |due| {
                        remaining.min(due.saturating_duration_since(Instant::now()))
                    });
                    if !remaining.is_zero() {
                        std::thread::sleep(remaining);
                    }
                }
                RunEvent::Exit => return Ok(()),
                // Anything newer: draw again.
                _ => redraw = true,
            }
        }
    })();
    view.stop();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn put(buffer: &mut Buffer, y: u16, text: &str) {
        buffer.set_string(0, y, text, ratatui::style::Style::default());
    }

    #[test]
    fn only_the_composer_under_a_full_rule_is_cleared() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 6));
        let rule = "\u{2500}".repeat(10);
        // A transcript task row under a short rule keeps its marks.
        put(&mut buffer, 0, &"\u{2500}".repeat(4));
        put(&mut buffer, 1, "\u{276f} fix it");
        put(&mut buffer, 2, &rule);
        put(&mut buffer, 3, "\u{276f} hi");
        put(&mut buffer, 4, "  there");
        put(&mut buffer, 5, &rule);
        for y in [1, 3, 4] {
            for x in 0..10 {
                let cell = &mut buffer[(x, y)];
                cell.modifier = Modifier::REVERSED | Modifier::UNDERLINED;
                cell.fg = Color::Blue;
            }
        }
        plain_composer(&mut buffer, false);
        assert!(buffer[(2, 1)].modifier.contains(Modifier::REVERSED), "not the composer");
        for y in [3, 4] {
            for x in 1..10 {
                let cell = &buffer[(x, y)];
                assert_eq!(cell.modifier, Modifier::empty(), "({x}, {y})");
                assert_eq!(cell.fg, Color::Reset);
            }
        }
        // The prompt mark keeps its own look; the rule under it stays.
        assert!(buffer[(0, 3)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buffer[(0, 5)].symbol(), "\u{2500}");
    }
}
