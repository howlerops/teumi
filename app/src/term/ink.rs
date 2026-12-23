//! Colours of the terminal target. Accents are the terminal's own sixteen
//! colours, so they fit the user's theme; the soft bands and the quiet greys
//! are mixed from the terminal's own background and text colour, which the
//! host asks for at start ([`ask`]). A terminal that does not say (some
//! multiplexers), or has sixteen colours only, gets no bands: the layout
//! then sets things apart with bars and boxes.

use std::sync::RwLock;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};

use crate::mascot::ansi256;
use crate::theme::Choice;

pub type Rgb = (u8, u8, u8);

/// What a run of text is drawn in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ink {
    #[default]
    Text,
    /// Secondary words.
    Muted,
    /// Barely there: placeholders, rules.
    Faint,
    /// Teumi's gold: what is yours, and what waits for you.
    Gold,
    Good,
    Bad,
    Warn,
    Info,
    Violet,
}

/// The ground behind a run or a row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Band {
    #[default]
    None,
    /// A code block.
    Sunk,
    /// The typing box, what the user said.
    Soft,
    /// The selected row of a list.
    Pick,
}

/// How many colours the terminal takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    True,
    Indexed,
    Sixteen,
    /// `NO_COLOR`.
    None,
}

/// The depth from `NO_COLOR`, `COLORTERM` and `TERM`.
pub fn depth_from(no_color: Option<&str>, colorterm: Option<&str>, term: Option<&str>) -> Depth {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return Depth::None;
    }
    if matches!(colorterm.map(str::to_ascii_lowercase).as_deref(), Some("truecolor" | "24bit")) {
        return Depth::True;
    }
    match term {
        Some("linux" | "ansi" | "xterm" | "xterm-color" | "screen" | "vt100" | "vt220") => {
            Depth::Sixteen
        }
        _ => Depth::Indexed,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub depth: Depth,
    /// The terminal's background and text colour, when known.
    pub page: Option<(Rgb, Rgb)>,
}

/// Teumi's gold on a dark and on a light page.
const GOLD: (Rgb, Rgb) = ((226, 179, 64), (146, 98, 0));
/// What a page is taken to be when the user picked the look and the terminal
/// does not say.
const DARK_PAGE: (Rgb, Rgb) = ((22, 24, 29), (214, 214, 214));
const LIGHT_PAGE: (Rgb, Rgb) = ((251, 250, 247), (36, 38, 43));

fn mix(a: Rgb, b: Rgb, share: f32) -> Rgb {
    let one = |a: u8, b: u8| {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * share).round().clamp(0.0, 255.0) as u8
    };
    (one(a.0, b.0), one(a.1, b.1), one(a.2, b.2))
}

fn light(rgb: Rgb) -> f32 {
    (0.299 * f32::from(rgb.0) + 0.587 * f32::from(rgb.1) + 0.114 * f32::from(rgb.2)) / 255.0
}

impl Palette {
    /// The palette of a terminal of `depth` whose reported page is `page`,
    /// for the look the user picked.
    pub fn new(depth: Depth, page: Option<(Rgb, Rgb)>, choice: Choice) -> Self {
        let page = match depth {
            Depth::Sixteen | Depth::None => None,
            _ => page.or(match choice {
                Choice::Dark => Some(DARK_PAGE),
                Choice::Light => Some(LIGHT_PAGE),
                Choice::System => None,
            }),
        };
        Self { depth, page }
    }

    fn color(&self, rgb: Rgb) -> Color {
        match self.depth {
            Depth::True => Color::Rgb(rgb.0, rgb.1, rgb.2),
            _ => Color::Indexed(ansi256(rgb)),
        }
    }

    /// Whether rows can be set apart by their ground.
    pub fn banded(&self) -> bool {
        self.page.is_some()
    }

    pub fn ground(&self, band: Band) -> Option<Color> {
        let (back, text) = self.page?;
        let share = match band {
            Band::None => return None,
            Band::Sunk => 0.05,
            Band::Soft => 0.09,
            Band::Pick => 0.15,
        };
        Some(self.color(mix(back, text, share)))
    }

    pub fn style(&self, ink: Ink) -> Style {
        let style = Style::default();
        if self.depth == Depth::None {
            return match ink {
                Ink::Muted | Ink::Faint => style.add_modifier(Modifier::DIM),
                _ => style,
            };
        }
        let quiet = |share: f32| match self.page {
            Some((back, text)) => style.fg(self.color(mix(back, text, share))),
            None => style.add_modifier(Modifier::DIM),
        };
        match ink {
            Ink::Text => style,
            Ink::Muted => quiet(0.62),
            Ink::Faint => quiet(0.38),
            Ink::Gold => match self.page {
                Some((back, _)) if light(back) > 0.5 => style.fg(self.color(GOLD.1)),
                Some(_) => style.fg(self.color(GOLD.0)),
                None => style.fg(Color::Yellow),
            },
            Ink::Good => style.fg(Color::Green),
            Ink::Bad => style.fg(Color::Red),
            Ink::Warn => style.fg(Color::Yellow),
            Ink::Info => style.fg(Color::Blue),
            Ink::Violet => style.fg(Color::Magenta),
        }
    }
}

/// How many colours the terminal has, and its ground and text colours when it
/// says them.
type Found = (Depth, Option<(Rgb, Rgb)>);

/// What the host found out at start: the depth and the page.
static FOUND: RwLock<Option<Found>> = RwLock::new(None);

/// Records what the terminal is (the host, once; tests).
pub fn set_terminal(depth: Depth, page: Option<(Rgb, Rgb)>) {
    *FOUND.write().unwrap_or_else(|e| e.into_inner()) = Some((depth, page));
}

/// The palette in use, for the look the user picked.
pub fn palette(choice: Choice) -> Palette {
    let found = *FOUND.read().unwrap_or_else(|e| e.into_inner());
    let (depth, page) = found.unwrap_or_else(|| (env_depth(), None));
    Palette::new(depth, page, choice)
}

/// The depth this process's environment names.
pub fn env_depth() -> Depth {
    let var = |name: &str| std::env::var(name).ok();
    depth_from(var("NO_COLOR").as_deref(), var("COLORTERM").as_deref(), var("TERM").as_deref())
}

/// The question: whether it takes pictures (terminals that do not say nothing
/// to it), the text colour (OSC 10), the background (OSC 11), then the
/// device attributes, which nearly every terminal answers, so that one which
/// knows no OSC 11 is not waited for.
const QUESTION: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[c";

/// One `rgb:RRRR/GGGG/BBBB` colour (one to four digits a part).
fn parse_rgb(text: &str) -> Option<Rgb> {
    let body = text.strip_prefix("rgb:").or_else(|| text.strip_prefix("rgba:"))?;
    let mut parts = body.split('/').map(|part| {
        let max = (1u32 << (4 * part.len() as u32)).checked_sub(1).filter(|max| *max > 0)?;
        let value = u32::from_str_radix(part, 16).ok()?;
        u8::try_from(value * 255 / max).ok()
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// The page the terminal's reply names: `(background, text)`.
pub fn parse_reply(reply: &str) -> Option<(Rgb, Rgb)> {
    let color = |code: &str| {
        let at = reply.find(&format!("\x1b]{code};"))? + 3 + code.len();
        let end = reply[at..].find(['\x07', '\x1b'])? + at;
        parse_rgb(&reply[at..end])
    };
    Some((color("11")?, color("10")?))
}

/// Whether the reply to the closing question (`ESC [ ? ... c`) is there.
fn answered(reply: &str) -> bool {
    reply.rfind("\x1b[?").is_some_and(|at| reply[at + 3..].contains('c'))
}

/// Asks the terminal for its colours. Raw mode must be on and nothing else
/// may read the input. Waits at most `wait`.
#[cfg(unix)]
pub fn ask(wait: Duration) -> Option<(Rgb, Rgb)> {
    use std::io::Write;
    let mut out = std::io::stdout();
    // tmux and screen would take the first question for a window title.
    let inside = ["TMUX", "STY"].iter().any(|name| std::env::var_os(name).is_some());
    let pictures = if inside { "" } else { crate::picture::QUESTION };
    out.write_all(pictures.as_bytes())
        .and_then(|()| out.write_all(QUESTION))
        .and_then(|()| out.flush())
        .ok()?;
    let until = Instant::now() + wait;
    let mut reply = String::new();
    while !answered(&reply) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd on this stack, and its count.
        let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis().min(1000) as libc::c_int) };
        if ready <= 0 {
            continue;
        }
        let mut bytes = [0u8; 256];
        // SAFETY: the buffer is valid for its length.
        let got = unsafe { libc::read(libc::STDIN_FILENO, bytes.as_mut_ptr().cast(), bytes.len()) };
        if got <= 0 {
            break;
        }
        reply.push_str(&String::from_utf8_lossy(&bytes[..got as usize]));
    }
    crate::picture::set_shown_whole(crate::picture::answer(&reply));
    parse_reply(&reply)
}

#[cfg(not(unix))]
pub fn ask(_wait: Duration) -> Option<(Rgb, Rgb)> {
    let _ = (QUESTION, answered as fn(&str) -> bool, Instant::now());
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reply_names_the_page_with_either_ending() {
        let st = "\x1b]10;rgb:d6d6/d6d6/d6d6\x1b\\\x1b]11;rgb:1616/1818/1d1d\x1b\\\x1b[?62;c";
        assert_eq!(parse_reply(st), Some(((22, 24, 29), (214, 214, 214))));
        assert!(answered(st));
        let bel = "\x1b]10;rgb:ff/ff/ff\x07\x1b]11;rgb:0/0/0\x07";
        assert_eq!(parse_reply(bel), Some(((0, 0, 0), (255, 255, 255))));
        assert!(!answered(bel));
        assert_eq!(parse_reply("\x1b[?1;2c"), None, "it answered, and knows no colours");
        assert_eq!(parse_reply("\x1b]11;rgb:zz/0/0\x07"), None);
    }

    #[test]
    fn bands_need_a_known_page_and_more_than_sixteen_colours() {
        let page = Some(((0, 0, 0), (255, 255, 255)));
        let known = Palette::new(Depth::True, page, Choice::System);
        assert_eq!(known.ground(Band::Soft), Some(Color::Rgb(23, 23, 23)));
        assert_eq!(known.ground(Band::None), None);
        assert!(!Palette::new(Depth::True, None, Choice::System).banded());
        assert!(!Palette::new(Depth::Sixteen, page, Choice::Dark).banded());
        // The user said what it is.
        assert!(Palette::new(Depth::Indexed, None, Choice::Light).banded());
    }

    #[test]
    fn the_depth_follows_the_environment() {
        assert_eq!(depth_from(Some("1"), Some("truecolor"), None), Depth::None);
        assert_eq!(depth_from(None, Some("TrueColor"), Some("xterm")), Depth::True);
        assert_eq!(depth_from(None, None, Some("xterm-256color")), Depth::Indexed);
        assert_eq!(depth_from(None, None, Some("linux")), Depth::Sixteen);
    }

    #[test]
    fn no_color_still_tells_quiet_words_from_loud_ones() {
        let p = Palette::new(Depth::None, None, Choice::Dark);
        assert_eq!(p.style(Ink::Bad), Style::default());
        assert_eq!(p.style(Ink::Muted), Style::default().add_modifier(Modifier::DIM));
    }
}
