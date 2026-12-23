//! The terminal's loop: NSH's own, with what a frame of Teumi's needs after
//! it is drawn ([`finish_frame`]) and the caret put where the text is typed.

use std::time::{Duration, Instant};

use nsh_platform_tui::{AppView, Input, RunEvent};
use ratatui::backend::Backend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::Terminal;

use crate::painter;
use crate::term::{self, Frame};

/// Finishes a frame rendered into `buffer`, where `frame` says what is where:
/// no control characters, the links for the backend, and the rows a
/// [`painter::rewrite`] asked for marked.
pub fn finish_frame(buffer: &mut Buffer, frame: &Frame) {
    painter::no_controls(buffer);
    painter::set_links(buffer, &frame.marks.links);
    painter::mark_rewrite(buffer, frame.dock);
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
                let mut park = None;
                terminal.draw(|frame| {
                    let area = frame.area();
                    view.render(frame, area);
                    let shown = term::frame();
                    finish_frame(frame.buffer_mut(), &shown);
                    paint(frame.buffer_mut());
                    // The terminal's own cursor is the caret.
                    match shown.caret {
                        Some(at) => frame.set_cursor_position(at),
                        None => park = Some(Position::new(area.x, shown.dock.unwrap_or(area.y))),
                    }
                })?;
                // Hidden, but still where another writer's text lands: on
                // the rows that are written again (see `painter`).
                if let Some(at) = park {
                    terminal.set_cursor_position(at)?;
                }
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
