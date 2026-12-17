//! The idle composer reads plain in the terminal, with and without the
//! terminal's colors: no filled band, no reverse, no underline on its row,
//! and its placeholder dim (`modron_app::plain`).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use modron_app::plain::plain_composer;
use modron_app::{chat::link, App, CLIENT};
use nsh_platform_tui::{AppOptions, AppView, CacheOptions, Root};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use ratatui::{backend::TestBackend, Terminal};

const W: u16 = 80;
const H: u16 = 20;

/// The app's first frames, drawn as the terminal host draws them; `colors`
/// gives NSH the terminal's own background and foreground.
fn frame(colors: bool, plain: bool) -> Buffer {
    let (tx, wake) = mpsc::channel();
    let mut options = AppOptions::default();
    options.wake = Some(std::sync::Arc::new(move || {
        let _ = tx.send(());
    }));
    options.cache = CacheOptions::off();
    if colors {
        options.capabilities.background_color = Some([0x23, 0x26, 0x2e]);
        options.capabilities.foreground_color = Some([0xd0, 0xd0, 0xd0]);
    }
    let mut view = AppView::new(options);
    view.load(Root::of::<App>()).expect("load root");
    view.set_focused(true);
    let mut term = Terminal::new(TestBackend::new(W, H)).expect("terminal");
    let end = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < end {
        term.draw(|f| {
            let area = f.area();
            view.render(f, area);
            if plain {
                plain_composer(f.buffer_mut(), true);
            }
        })
        .expect("draw");
        let _ = wake.recv_timeout(Duration::from_millis(20));
    }
    term.backend().buffer().clone()
}

/// The row that holds the placeholder.
fn composer_row(buffer: &Buffer) -> u16 {
    (0..H)
        .find(|&y| {
            let row: String = (0..W).map(|x| buffer[(x, y)].symbol()).collect();
            row.starts_with("\u{276f} Message")
        })
        .expect("the composer row")
}

fn marked(buffer: &Buffer, y: u16) -> bool {
    (2..W).any(|x| {
        let cell = &buffer[(x, y)];
        cell.bg != Color::Reset
            || cell.modifier.intersects(Modifier::REVERSED | Modifier::UNDERLINED)
    })
}

#[test]
fn the_idle_composer_is_plain_with_and_without_terminal_colors() {
    let (_host, client) = link();
    *CLIENT.lock().expect("client slot") = Some(client);
    for colors in [false, true] {
        // NSH alone marks the field (the cause of the highlighted look).
        let raw = frame(colors, false);
        assert!(marked(&raw, composer_row(&raw)), "colors {colors}: NSH marks the field");
        let plain = frame(colors, true);
        let y = composer_row(&plain);
        assert!(!marked(&plain, y), "colors {colors}: the composer row is plain");
        assert!(
            plain[(2, y)].modifier.contains(Modifier::DIM),
            "colors {colors}: the placeholder is dim"
        );
        // The rules around it stay.
        assert_eq!(plain[(0, y - 1)].symbol(), "\u{2500}");
        assert_eq!(plain[(0, y + 1)].symbol(), "\u{2500}");
    }
}
