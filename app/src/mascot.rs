//! Teumi, the modron mascot: a Teumessian fox kit eating the code hydra
//! (its heads are bugs). Pixel sprites drawn in the terminal with half
//! blocks: one Cell holds two pixels, `▀` with the top pixel as its
//! foreground and the bottom one as its background (`▄` when only the
//! bottom one is set), so a 16 × 16 icon takes 16 columns and 8 rows.
//!
//! NSH's terminal painter maps app colors onto the terminal's 16 theme
//! colors, which would flatten a sprite, so the sprite is a native
//! component ([`MascotView`], registered by the terminal binary as
//! [`COMPONENT`]) that writes its Cells into the frame itself: true color
//! where the terminal says it has it (`COLORTERM`), else the nearest xterm
//! 256-color entry. `NO_COLOR` turns the mascot off. The web keeps its own
//! welcome and draws no mascot. Source art: modron mascot canvas (Dec 2026).

/// The native component's registered name.
pub const COMPONENT: &str = "modron/mascot";

/// Pixel colors by sprite letter; `.` is transparent.
pub const PALETTE: &[(char, (u8, u8, u8))] = &[
    ('F', (247, 176, 79)),
    ('G', (155, 224, 122)),
    ('R', (168, 64, 26)),
    ('Y', (246, 215, 116)),
    ('f', (224, 122, 34)),
    ('g', (76, 175, 80)),
    ('k', (27, 22, 38)),
    ('m', (90, 26, 42)),
    ('p', (240, 138, 138)),
    ('r', (229, 72, 77)),
    ('w', (255, 248, 231)),
    ('y', (217, 165, 32)),
];

/// The 16 × 16 icon: the welcome banner (8 terminal rows).
pub const ICON: &[&str] = &[
    "..kRk..kRk......",
    "..kfk..kfk..kkk.",
    ".kfmfkkfmfk.kwwk",
    ".kyYyYrYyYk.kwwk",
    ".kFFFFFFffkkfffk",
    ".kFkFFFkffkkfYfk",
    "GkpwwkkwwpkkfYRk",
    "GggwgggwgggkfYRk",
    "rgkmmmmmkkgkffRk",
    ".kkfffffkkgkfRk.",
    "..kfwwfffkGGgk..",
    "..kfwwffffkkkRk.",
    "..kfwwffffffRRk.",
    "..kffffffffRRk..",
    "...kRRkkkRRkk...",
    "....kk...kk.....",
];

/// The 6 × 2 badge: one terminal row, at the start of the status bar.
pub const BADGE: &[&str] = &["RyryRw", "FkFkfR"];

/// Which sprite a mounted view draws (its `sprite` prop).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sprite {
    Icon,
    Badge,
}

impl Sprite {
    pub fn rows(self) -> &'static [&'static str] {
        match self {
            Sprite::Icon => ICON,
            Sprite::Badge => BADGE,
        }
    }

    /// Its width in Cells.
    pub fn cols(self) -> usize {
        self.rows().first().map_or(0, |r| r.len())
    }

    /// Its height in terminal rows (two pixel rows each).
    pub fn cell_rows(self) -> usize {
        self.rows().len().div_ceil(2)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn from_prop(name: &str) -> Self {
        if name == "badge" {
            Sprite::Badge
        } else {
            Sprite::Icon
        }
    }
}

/// One terminal Cell of a sprite: its glyph and the colors behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HalfCell {
    /// `▀`, `▄`, `█` or a space.
    pub glyph: char,
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
}

/// The color of a sprite letter (`None` for `.` or an unknown letter).
pub fn color(letter: char) -> Option<(u8, u8, u8)> {
    PALETTE.iter().find(|(c, _)| *c == letter).map(|(_, rgb)| *rgb)
}

/// Terminal row `row` of `sprite` as half-block Cells; past its last row,
/// blank Cells (so a taller block of rows keeps its indent).
pub fn half_row(sprite: Sprite, row: usize) -> Vec<HalfCell> {
    let rows = sprite.rows();
    let pixel = |y: usize, x: usize| rows.get(y).and_then(|r| r.chars().nth(x)).and_then(color);
    (0..sprite.cols())
        .map(|x| match (pixel(row * 2, x), pixel(row * 2 + 1, x)) {
            (Some(t), Some(b)) if t == b => HalfCell { glyph: '\u{2588}', fg: Some(t), bg: None },
            (Some(t), Some(b)) => HalfCell { glyph: '\u{2580}', fg: Some(t), bg: Some(b) },
            (Some(t), None) => HalfCell { glyph: '\u{2580}', fg: Some(t), bg: None },
            (None, Some(b)) => HalfCell { glyph: '\u{2584}', fg: Some(b), bg: None },
            (None, None) => HalfCell { glyph: ' ', fg: None, bg: None },
        })
        .collect()
}

/// The xterm 256-color index nearest to `rgb` (the 6 × 6 × 6 cube or the
/// gray ramp, whichever is closer).
pub fn ansi256((r, g, b): (u8, u8, u8)) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let step = |v: u8| -> usize {
        let v = i32::from(v);
        LEVELS.iter().enumerate().min_by_key(|(_, l)| (*l - v).abs()).map_or(0, |(i, _)| i)
    };
    let (cr, cg, cb) = (step(r), step(g), step(b));
    let dist = |a: (i32, i32, i32)| {
        let d = (a.0 - i32::from(r), a.1 - i32::from(g), a.2 - i32::from(b));
        d.0 * d.0 + d.1 * d.1 + d.2 * d.2
    };
    let cube = dist((LEVELS[cr], LEVELS[cg], LEVELS[cb]));
    let mean = (i32::from(r) + i32::from(g) + i32::from(b)) / 3;
    let gray = ((mean - 8 + 5) / 10).clamp(0, 23);
    let gray_level = 8 + 10 * gray;
    if dist((gray_level, gray_level, gray_level)) < cube {
        232 + gray as u8
    } else {
        16 + 36 * cr as u8 + 6 * cg as u8 + cb as u8
    }
}

/// How the terminal takes the sprite's colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    TrueColor,
    Ansi256,
    /// `NO_COLOR`: no mascot.
    Off,
}

/// The depth from the environment's `NO_COLOR` and `COLORTERM`.
pub fn depth_from(no_color: Option<&str>, colorterm: Option<&str>) -> Depth {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return Depth::Off;
    }
    match colorterm.map(str::to_ascii_lowercase).as_deref() {
        Some("truecolor" | "24bit") => Depth::TrueColor,
        _ => Depth::Ansi256,
    }
}

/// This process's depth (read once).
pub fn depth() -> Depth {
    static DEPTH: std::sync::OnceLock<Depth> = std::sync::OnceLock::new();
    *DEPTH.get_or_init(|| {
        depth_from(
            std::env::var("NO_COLOR").ok().as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
        )
    })
}

/// Whether the terminal draws the mascot.
pub fn enabled() -> bool {
    depth() != Depth::Off
}

/// The terminal's native view of one sprite row (`sprite` prop: `icon` or
/// `badge`; `row` prop: the terminal row of the sprite to draw, from 0).
#[cfg(not(target_arch = "wasm32"))]
pub struct MascotView {
    sprite: Sprite,
    row: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl MascotView {
    pub fn new() -> Self {
        Self { sprite: Sprite::Icon, row: 0 }
    }

    /// The factory the terminal binary registers under [`COMPONENT`].
    pub fn factory() -> nsh_platform_tui::ComponentFactory {
        Box::new(|| Box::new(MascotView::new()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for MascotView {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn ink(rgb: (u8, u8, u8), depth: Depth) -> ratatui::style::Color {
    match depth {
        Depth::TrueColor => ratatui::style::Color::Rgb(rgb.0, rgb.1, rgb.2),
        _ => ratatui::style::Color::Indexed(ansi256(rgb)),
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl nsh_platform_tui::NativeComponent for MascotView {
    fn render(&mut self, area: ratatui::layout::Rect, buffer: &mut ratatui::buffer::Buffer) {
        let depth = depth();
        if depth == Depth::Off {
            return;
        }
        // Each mounted view is one terminal row tall; a taller area draws
        // the following rows of the sprite under it.
        for dy in 0..area.height {
            let cells = half_row(self.sprite, self.row + usize::from(dy));
            for (dx, cell) in cells.iter().enumerate() {
                let Ok(dx) = u16::try_from(dx) else { break };
                if dx >= area.width {
                    break;
                }
                let Some(target) = buffer.cell_mut((area.x + dx, area.y + dy)) else {
                    continue;
                };
                if cell.fg.is_none() && cell.bg.is_none() {
                    continue;
                }
                target.reset();
                target.set_char(cell.glyph);
                if let Some(fg) = cell.fg {
                    target.set_fg(ink(fg, depth));
                }
                if let Some(bg) = cell.bg {
                    target.set_bg(ink(bg, depth));
                }
            }
        }
    }

    fn set_props(&mut self, props: &[(std::sync::Arc<str>, Option<nsh_core::JsonValue>)]) {
        for (name, value) in props {
            match (&**name, value) {
                ("sprite", Some(v)) => self.sprite = Sprite::from_prop(v.as_str().unwrap_or("")),
                ("row", Some(v)) => self.row = v.as_u64().unwrap_or(0) as usize,
                _ => {}
            }
        }
    }

    fn command(&mut self, _command: &nsh_core::Command) -> bool {
        false
    }
}

/// The welcome rows beside the icon: banner row `i` sits right of icon row
/// `i`, the banner padded with blank rows to the icon's height.
pub fn welcome_rows(banner: &[String]) -> Vec<String> {
    let mut rows = banner.to_vec();
    while rows.len() < Sprite::Icon.cell_rows() {
        // Keep the closing blank line last: pad before it.
        let at =
            if rows.last().is_some_and(String::is_empty) { rows.len() - 1 } else { rows.len() };
        rows.insert(at, String::new());
    }
    rows
}

/// Columns the icon takes before the banner text (the icon and one gap).
pub const ICON_LEAD: usize = 17;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprites_are_rectangular_and_use_only_palette_letters() {
        for sprite in [Sprite::Icon, Sprite::Badge] {
            let rows = sprite.rows();
            let w = sprite.cols();
            assert!(w > 0);
            for row in rows {
                assert_eq!(row.chars().count(), w, "{row}");
                for c in row.chars() {
                    assert!(c == '.' || color(c).is_some(), "unknown letter {c}");
                }
            }
        }
        assert_eq!((Sprite::Icon.cols(), Sprite::Icon.cell_rows()), (16, 8));
        assert_eq!((Sprite::Badge.cols(), Sprite::Badge.cell_rows()), (6, 1));
    }

    #[test]
    fn half_rows_pair_two_pixel_rows_per_cell() {
        let top = color(BADGE[0].chars().next().unwrap());
        let bottom = color(BADGE[1].chars().next().unwrap());
        let first = half_row(Sprite::Badge, 0)[0];
        assert_eq!((first.glyph, first.fg, first.bg), ('\u{2580}', top, bottom));
        assert!(half_row(Sprite::Icon, 8).iter().all(|c| c.glyph == ' '), "past the last row");
        // A transparent top over a set bottom is a lower half block.
        let row = half_row(Sprite::Icon, 0);
        assert!(row.iter().any(|c| c.glyph == '\u{2584}'));
    }

    #[test]
    fn ansi256_finds_the_cube_and_the_gray_ramp() {
        assert_eq!(ansi256((255, 0, 0)), 196);
        assert_eq!(ansi256((0, 0, 0)), 16);
        assert_eq!(ansi256((128, 128, 128)), 244);
        assert_eq!(ansi256((217, 165, 32)), 178);
    }

    #[test]
    fn depth_follows_no_color_and_colorterm() {
        assert_eq!(depth_from(Some("1"), Some("truecolor")), Depth::Off);
        assert_eq!(depth_from(Some(""), Some("24bit")), Depth::TrueColor);
        assert_eq!(depth_from(None, Some("TrueColor")), Depth::TrueColor);
        assert_eq!(depth_from(None, None), Depth::Ansi256);
    }

    #[test]
    fn welcome_rows_pad_to_the_icon_before_the_closing_blank() {
        let banner: Vec<String> =
            ["", "title", "  tag", "", "  keys", ""].map(String::from).to_vec();
        let rows = welcome_rows(&banner);
        assert_eq!(rows.len(), 8);
        assert_eq!(&rows[..5], &banner[..5]);
        assert!(rows[5..].iter().all(String::is_empty));
        let long: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        assert_eq!(welcome_rows(&long), long);
    }
}
