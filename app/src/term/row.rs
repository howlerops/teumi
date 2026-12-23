//! The rows every terminal screen is made of: runs of text on the left, runs
//! at the right edge, and the ground behind them. A screen is a function from
//! the state and a width to rows; [`paint`] puts them into the frame.

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::ink::{Band, Ink, Palette};
use crate::chat::UiAction;
use crate::mascot::{half_row, Sprite};
use crate::picture::{self, Picture};

/// The columns `text` takes.
pub fn width(text: &str) -> usize {
    text.width()
}

fn char_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Text in one look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub ink: Ink,
    pub mods: Modifier,
    /// Its own ground, over the row's.
    pub band: Band,
    /// The address it opens.
    pub link: Option<Arc<str>>,
    /// What a click on it does, over the row's.
    pub hit: Option<Box<UiAction>>,
}

/// A plain run.
pub fn t(text: impl Into<String>) -> Run {
    Run { text: text.into(), ..Run::default() }
}

impl Run {
    pub fn ink(mut self, ink: Ink) -> Self {
        self.ink = ink;
        self
    }
    pub fn muted(self) -> Self {
        self.ink(Ink::Muted)
    }
    pub fn gold(self) -> Self {
        self.ink(Ink::Gold)
    }
    pub fn bold(mut self) -> Self {
        self.mods |= Modifier::BOLD;
        self
    }
    pub fn mods(mut self, mods: Modifier) -> Self {
        self.mods |= mods;
        self
    }
    pub fn on(mut self, band: Band) -> Self {
        self.band = band;
        self
    }
    pub fn link(mut self, url: Option<Arc<str>>) -> Self {
        self.link = url;
        self
    }
    pub fn hit(mut self, action: UiAction) -> Self {
        self.hit = Some(Box::new(action));
        self
    }
    /// The same look around other text.
    pub fn with(&self, text: impl Into<String>) -> Self {
        Self { text: text.into(), ..self.clone() }
    }
    pub fn width(&self) -> usize {
        width(&self.text)
    }
}

/// The columns runs take.
pub fn runs_width(runs: &[Run]) -> usize {
    runs.iter().map(Run::width).sum()
}

/// One row of the screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub left: Vec<Run>,
    pub right: Vec<Run>,
    pub band: Band,
    /// What a click on the row does.
    pub hit: Option<UiAction>,
    /// A row of the fox, before the text.
    pub sprite: Option<(Sprite, usize)>,
    /// Lines of pictures, on the row's own ground: the text leaves them room.
    pub pictures: Vec<PictureAt>,
}

/// A line of a picture in a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureAt {
    pub picture: Arc<Picture>,
    /// Its first column in the row.
    pub x: usize,
    /// The room the whole picture takes, and which of its lines this is.
    pub cols: usize,
    pub rows: usize,
    pub at: usize,
}

/// A row of runs.
pub fn row(left: impl Into<Vec<Run>>) -> Row {
    Row { left: left.into(), ..Row::default() }
}

/// A blank row.
pub fn gap() -> Row {
    Row::default()
}

impl Row {
    pub fn right(mut self, right: impl Into<Vec<Run>>) -> Self {
        self.right = right.into();
        self
    }
    pub fn on(mut self, band: Band) -> Self {
        self.band = band;
        self
    }
    pub fn hit(mut self, action: UiAction) -> Self {
        self.hit = Some(action);
        self
    }
    /// The row `cols` further in.
    pub fn pad(mut self, cols: usize) -> Self {
        if cols > 0 && !self.is_blank() {
            self.left.insert(0, t(" ".repeat(cols)));
        }
        for picture in &mut self.pictures {
            picture.x += cols;
        }
        self
    }
    pub fn is_blank(&self) -> bool {
        self.left.is_empty()
            && self.right.is_empty()
            && self.band == Band::None
            && self.sprite.is_none()
            && self.pictures.is_empty()
    }
    /// The words of the row, for tests and for copying.
    pub fn text(&self) -> String {
        let join = |runs: &[Run]| runs.iter().map(|r| r.text.as_str()).collect::<String>();
        let (left, right) = (join(&self.left), join(&self.right));
        match (left.is_empty(), right.is_empty()) {
            (_, true) => left,
            (true, false) => right,
            _ => format!("{left}  {right}"),
        }
    }
    fn sprite_width(&self) -> usize {
        self.sprite.map_or(0, |(sprite, _)| sprite_lead(sprite) + sprite.cols() + 1)
    }
    /// The row as runs that fill exactly `cols` columns.
    pub fn flat(&self, cols: usize) -> Vec<Run> {
        let mut right = clip(&self.right, cols);
        let mut room = cols.saturating_sub(runs_width(&right));
        // The right side gives way to a left side it would squeeze.
        if !right.is_empty() && room < 8.min(runs_width(&self.left)) + 1 {
            right.clear();
            room = cols;
        }
        let tight = usize::from(!right.is_empty());
        let mut out = clip(&self.left, room.saturating_sub(tight));
        let used = runs_width(&out) + runs_width(&right);
        if used < cols {
            out.push(t(" ".repeat(cols - used)));
        }
        out.extend(right);
        out
    }
}

/// Keys and what they do, three spaces apart, in at most `cols` columns: the
/// ones before the last go first, since the last says how to leave.
pub fn keys(text: &str, cols: usize) -> String {
    let mut parts: Vec<&str> = text.split("   ").collect();
    while parts.len() > 1 && width(&parts.join("   ")) > cols {
        parts.remove(parts.len() - 2);
    }
    clip_text(&parts.join("   "), cols)
}

/// `runs` cut to `cols` columns, with an ellipsis when something is cut.
pub fn clip(runs: &[Run], cols: usize) -> Vec<Run> {
    if runs_width(runs) <= cols {
        return runs.to_vec();
    }
    let mut out = Vec::new();
    let mut room = cols.saturating_sub(1);
    for run in runs {
        let mut kept = String::new();
        for c in run.text.chars() {
            let w = char_width(c);
            if w > room {
                kept.push_str(if cols > 0 { "\u{2026}" } else { "" });
                out.push(run.with(kept));
                return out;
            }
            room -= w;
            kept.push(c);
        }
        out.push(run.with(kept));
    }
    out
}

/// `text` cut to `cols` columns.
pub fn clip_text(text: &str, cols: usize) -> String {
    clip(&[t(text)], cols).into_iter().map(|run| run.text).collect()
}

/// `runs` broken into lines of at most `cols` columns at spaces; a word that
/// is longer is cut. Blanks at the ends of a line go.
pub fn wrap(runs: &[Run], cols: usize) -> Vec<Vec<Run>> {
    let cols = cols.max(1);
    if runs_width(runs) <= cols {
        return vec![runs.to_vec()];
    }
    let chars: Vec<(char, usize)> = runs
        .iter()
        .enumerate()
        .flat_map(|(at, run)| run.text.chars().map(move |c| (c, at)))
        .collect();
    let size = |part: &[(char, usize)]| part.iter().map(|(c, _)| char_width(*c)).sum::<usize>();
    let mut lines: Vec<Vec<(char, usize)>> = Vec::new();
    let mut line: Vec<(char, usize)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let space = chars[i].0 == ' ';
        let end = chars[i..]
            .iter()
            .position(|(c, _)| (*c == ' ') != space)
            .map_or(chars.len(), |n| i + n);
        let word = &chars[i..end];
        i = end;
        if space {
            if !line.is_empty() || lines.is_empty() {
                line.extend_from_slice(word);
            }
            continue;
        }
        if size(&line) + size(word) > cols && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for &(c, at) in word {
            if size(&line) + char_width(c) > cols && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            line.push((c, at));
        }
    }
    lines.push(line);
    lines
        .into_iter()
        .map(|mut line| {
            while line.last().is_some_and(|(c, _)| *c == ' ') {
                line.pop();
            }
            let mut out: Vec<(usize, Run)> = Vec::new();
            for (c, at) in line {
                match out.last_mut() {
                    Some((last, run)) if *last == at => run.text.push(c),
                    _ => out.push((at, runs[at].with(c))),
                }
            }
            out.into_iter().map(|(_, run)| run).collect()
        })
        .collect()
}

/// Rows of wrapped runs, each `lead` columns in.
pub fn wrapped(runs: &[Run], cols: usize, lead: usize) -> Vec<Row> {
    wrap(runs, cols.saturating_sub(lead)).into_iter().map(|line| row(line).pad(lead)).collect()
}

/// `rows` in a rounded box of `cols` columns, one column of air inside.
pub fn boxed(rows: Vec<Row>, ink: Ink, cols: usize) -> Vec<Row> {
    let inner = cols.saturating_sub(4);
    let line = "\u{2500}".repeat(cols.saturating_sub(2));
    let mut out = vec![row([t(format!("\u{256d}{line}\u{256e}")).ink(ink)])];
    for r in rows {
        let mut runs = vec![t("\u{2502} ").ink(ink)];
        runs.extend(r.flat(inner).into_iter().map(|run| match run.band {
            Band::None => run.on(r.band),
            _ => run,
        }));
        runs.push(t(" \u{2502}").ink(ink));
        out.push(Row { hit: r.hit, ..row(runs) });
    }
    out.push(row([t(format!("\u{2570}{line}\u{256f}")).ink(ink)]));
    out
}

/// A linked stretch of the frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub y: u16,
    pub from: u16,
    pub to: u16,
    pub url: Arc<str>,
}

/// What a frame put where: the links, and the rows that take a click.
#[derive(Clone, Debug, Default)]
pub struct Marks {
    pub links: Vec<Link>,
    pub hits: Vec<(Rect, UiAction)>,
    /// The pictures the terminal shows itself.
    pub pictures: Vec<picture::Line>,
}

/// Draws `rows` from the top of `area`; what does not fit is left out.
pub fn paint(rows: &[Row], area: Rect, buffer: &mut Buffer, palette: &Palette, marks: &mut Marks) {
    let area = area.intersection(buffer.area);
    for (r, y) in rows.iter().zip(area.y..area.bottom()) {
        let line = Rect { y, height: 1, ..area };
        if let Some(ground) = palette.ground(r.band) {
            buffer.set_style(line, Style::default().bg(ground));
        } else if r.band == Band::Pick {
            // No ground to give: the mark and the weight say it.
            buffer.set_style(line, Style::default().add_modifier(Modifier::BOLD));
        }
        if let Some(action) = &r.hit {
            marks.hits.push((line, action.clone()));
        }
        let mut x = area.x;
        let pictures = &r.pictures;
        if let Some((sprite, at)) = r.sprite {
            paint_sprite(sprite, at, line, buffer);
            x = x.saturating_add(r.sprite_width() as u16).min(area.right());
        }
        for run in r.flat(usize::from(area.right() - x)) {
            let room = usize::from(area.right() - x);
            if room == 0 {
                break;
            }
            let mut style = palette.style(run.ink).add_modifier(run.mods);
            if let Some(ground) = palette.ground(run.band) {
                style = style.bg(ground);
            }
            let from = x;
            (x, _) = buffer.set_stringn(x, y, &run.text, room, style);
            if let Some(action) = run.hit.filter(|_| x > from) {
                let at = Rect { x: from, width: x - from, ..line };
                marks.hits.push((at, *action));
            }
            if let Some(url) = run.link.filter(|_| x > from) {
                marks.links.push(Link { y, from, to: x, url });
            }
        }
        for one in pictures {
            paint_picture(one, line, buffer, marks);
        }
    }
}

/// A line of a picture: a place for the terminal to put it, or half blocks.
fn paint_picture(one: &PictureAt, line: Rect, buffer: &mut Buffer, marks: &mut Marks) {
    let x = line.x.saturating_add(one.x as u16);
    let cols = one.cols as u16;
    if x.saturating_add(cols) > line.right() {
        return;
    }
    if picture::shown_whole() {
        marks.pictures.push(picture::Line {
            picture: one.picture.clone(),
            x,
            y: line.y,
            cols,
            rows: one.rows as u16,
            at: one.at as u16,
        });
        return;
    }
    for (cell, x) in one.picture.cells(one.cols, one.rows, one.at).into_iter().zip(x..) {
        let (glyph, fg, bg) = match cell {
            (Some(top), low) => ('\u{2580}', top, low),
            (None, Some(low)) => ('\u{2584}', low, None),
            (None, None) => continue,
        };
        let Some(color) = dot_colour() else { return };
        let target = &mut buffer[(x, line.y)];
        target.set_char(glyph).set_fg(color(fg));
        if let Some(bg) = bg {
            target.set_bg(color(bg));
        }
    }
}

type ToColour = fn((u8, u8, u8)) -> ratatui::style::Color;

/// How the terminal is told a dot's colour; none without colours.
fn dot_colour() -> Option<ToColour> {
    use crate::mascot::{ansi256, depth, Depth};
    use ratatui::style::Color;
    match depth() {
        Depth::Off => None,
        Depth::TrueColor => Some(|(r, g, b)| Color::Rgb(r, g, b)),
        _ => Some(|rgb| Color::Indexed(ansi256(rgb))),
    }
}

/// The big fox starts where the text does; the badge's row is set in already.
fn sprite_lead(sprite: Sprite) -> usize {
    if sprite == Sprite::Icon {
        2
    } else {
        0
    }
}

fn paint_sprite(sprite: Sprite, at: usize, line: Rect, buffer: &mut Buffer) {
    let Some(color) = dot_colour() else { return };
    for (cell, x) in
        half_row(sprite, at).into_iter().zip(line.x + sprite_lead(sprite) as u16..line.right())
    {
        if cell.fg.is_none() && cell.bg.is_none() {
            continue;
        }
        let target = &mut buffer[(x, line.y)];
        target.set_char(cell.glyph);
        if let Some(fg) = cell.fg {
            target.set_fg(color(fg));
        }
        if let Some(bg) = cell.bg {
            target.set_bg(color(bg));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(runs: &[Run]) -> String {
        runs.iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn a_row_fills_its_width_and_keeps_its_right_side() {
        let r = row([t("a long left side")]).right([t("4s")]);
        assert_eq!(text(&r.flat(12)), "a long l\u{2026} 4s");
        assert_eq!(text(&r.flat(24)), "a long left side      4s");
        // Too narrow for both: the left side wins.
        assert_eq!(
            text(&row([t("npm run test")]).right([t("a long note")]).flat(13)),
            "npm run test "
        );
    }

    #[test]
    fn wrapping_keeps_the_looks_and_cuts_long_words() {
        let runs = [t("plain "), t("bold words here").bold(), t(" end")];
        let lines = wrap(&runs, 12);
        let texts: Vec<String> = lines.iter().map(|l| text(l)).collect();
        assert_eq!(texts, ["plain bold", "words here", "end"]);
        assert!(lines[1][0].mods.contains(Modifier::BOLD));
        assert_eq!(wrap(&[t("abcdefgh")], 3).len(), 3);
        // Wide characters count as two columns.
        assert_eq!(wrap(&[t("\u{4f60}\u{597d}\u{4f60}")], 4).len(), 2);
    }

    #[test]
    fn a_box_is_as_wide_as_asked() {
        let rows = boxed(vec![row([t("hi")])], Ink::Gold, 10);
        let texts: Vec<String> = rows.iter().map(Row::text).collect();
        assert_eq!(
            texts,
            [
                "\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}",
                "\u{2502} hi     \u{2502}",
                "\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}"
            ]
        );
    }

    #[test]
    fn links_and_clicks_are_marked_where_they_were_drawn() {
        let palette = Palette { depth: crate::term::ink::Depth::Sixteen, page: None };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 2));
        let mut marks = Marks::default();
        let rows = [
            row([t("see "), t("docs").link(Some("https://e.com".into()))]),
            row([t("yes")]).hit(UiAction::Interrupt),
        ];
        paint(&rows, Rect::new(2, 0, 18, 2), &mut buffer, &palette, &mut marks);
        assert_eq!(marks.links, [Link { y: 0, from: 6, to: 10, url: "https://e.com".into() }]);
        assert_eq!(marks.hits, [(Rect::new(2, 1, 18, 1), UiAction::Interrupt)]);
    }
}
