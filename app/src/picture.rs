//! The pictures that wait for the next message, small enough to look at.
//!
//! A terminal that takes them gets the picture itself (Kitty's graphics
//! protocol: Kitty, Ghostty, WezTerm, iTerm2, and herdr inside one of them);
//! any other gets it in half blocks, two dots to a cell. PNG is read here.
//! Other kinds go through the Mac's own `sips` first, and elsewhere show by
//! name only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
/// The longest side that is kept: enough for a preview of a whole window.
const KEPT: usize = 800;
#[cfg(not(target_arch = "wasm32"))]
/// The most dots a file may have (a hostile one names billions).
const MAX_DOTS: usize = 64 * 1024 * 1024;

/// A picture as it is shown: its real size, and its dots made fewer.
#[derive(Debug, PartialEq, Eq)]
pub struct Picture {
    pub id: u32,
    /// What the file has.
    pub width: usize,
    pub height: usize,
    /// What is kept of it, as RGBA.
    cols: usize,
    rows: usize,
    dots: Vec<u8>,
}

/// A cell of a picture in half blocks: the colour of its upper half, and of
/// its lower.
pub type Cell = (Option<(u8, u8, u8)>, Option<(u8, u8, u8)>);

impl Picture {
    /// A picture of `width` by `height` dots, given as RGBA.
    #[cfg(not(target_arch = "wasm32"))]
    fn new(width: usize, height: usize, rgba: &[u8]) -> Option<Self> {
        use std::sync::atomic::AtomicU32;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        if width == 0 || height == 0 || rgba.len() < width * height * 4 {
            return None;
        }
        let side = width.max(height);
        let kept = |n: usize| if side > KEPT { (n * KEPT / side).max(1) } else { n };
        let (cols, rows) = (kept(width), kept(height));
        let mut dots = Vec::with_capacity(cols * rows * 4);
        for y in 0..rows {
            for x in 0..cols {
                let from = (x * width / cols, y * height / rows);
                let to = ((x + 1) * width / cols, (y + 1) * height / rows);
                dots.extend(mean(rgba, width, from, to));
            }
        }
        // The ids of this window: another one's pictures have other ones.
        let id = 0x7e_0000
            + (std::process::id() % 0xff) * 0x100
            + NEXT.fetch_add(1, Ordering::Relaxed) % 0x100;
        Some(Self { id, width, height, cols, rows, dots })
    }

    /// `1,280 x 720`.
    pub fn size(&self) -> String {
        let n = |n: usize| match n {
            0..1000 => n.to_string(),
            _ => format!("{},{:03}", n / 1000, n % 1000),
        };
        format!("{} x {}", n(self.width), n(self.height))
    }

    /// The cells it takes in a room of `cols` by `rows`, a cell being twice as
    /// high as it is wide. A small picture stays small.
    pub fn fit(&self, cols: usize, rows: usize) -> (usize, usize) {
        const DOTS_A_CELL: usize = 8;
        let cols = cols.min(self.width.div_ceil(DOTS_A_CELL)).max(1);
        let high = (cols * self.height).div_ceil(self.width * 2).max(1);
        if high <= rows {
            return (cols, high);
        }
        let wide = (rows * 2 * self.width / self.height).clamp(1, cols);
        (wide, rows.max(1))
    }

    /// Line `at` of the picture in `cols` by `rows` half blocks.
    pub fn cells(&self, cols: usize, rows: usize, at: usize) -> Vec<Cell> {
        let dot = |x: usize, y: usize| {
            let from = (x * self.cols / cols, y * self.rows / (rows * 2));
            let to = ((x + 1) * self.cols / cols, (y + 1) * self.rows / (rows * 2));
            let [r, g, b, a] = mean(&self.dots, self.cols, from, to);
            (a > 127).then_some((r, g, b))
        };
        (0..cols).map(|x| (dot(x, at * 2), dot(x, at * 2 + 1))).collect()
    }
}

/// The mean of the dots from `from` up to `to`, one at least.
fn mean(rgba: &[u8], width: usize, from: (usize, usize), to: (usize, usize)) -> [u8; 4] {
    let (mut sum, mut seen) = ([0u32; 4], 0u32);
    for y in from.1..to.1.max(from.1 + 1) {
        for x in from.0..to.0.max(from.0 + 1) {
            let at = (y * width + x) * 4;
            let Some(dot) = rgba.get(at..at + 4) else { continue };
            // What cannot be seen has no say in the colour.
            let alpha = u32::from(dot[3]);
            for (sum, part) in sum.iter_mut().zip(&dot[..3]) {
                *sum += u32::from(*part) * alpha / 255;
            }
            sum[3] += alpha;
            seen += 1;
        }
    }
    let alpha = sum[3].max(1);
    let part = |n: usize| (sum[n] * 255 / alpha).min(255) as u8;
    [part(0), part(1), part(2), (sum[3] / seen.max(1)) as u8]
}

/// Reads an image file's bytes; none for a kind that cannot be read here.
#[cfg(not(target_arch = "wasm32"))]
pub fn read(mime: &str, bytes: &[u8]) -> Option<Arc<Picture>> {
    let picture = match mime {
        "image/png" => png(bytes),
        _ => png(&native::as_png(bytes)?),
    };
    picture.map(Arc::new)
}

#[cfg(target_arch = "wasm32")]
pub fn read(_mime: &str, _bytes: &[u8]) -> Option<Arc<Picture>> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn png(bytes: &[u8]) -> Option<Picture> {
    let mut decoder = png::Decoder::new(bytes);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width as usize, reader.info().height as usize);
    if width.checked_mul(height).is_none_or(|dots| dots > MAX_DOTS) {
        return None;
    }
    let mut data = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut data).ok()?;
    let data = &data[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            data.as_chunks::<3>().0.iter().flat_map(|d| [d[0], d[1], d[2], 255]).collect()
        }
        png::ColorType::GrayscaleAlpha => {
            data.as_chunks::<2>().0.iter().flat_map(|d| [d[0], d[0], d[0], d[1]]).collect()
        }
        png::ColorType::Grayscale => data.iter().flat_map(|d| [*d, *d, *d, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Picture::new(width, height, &rgba)
}

/// Whether the previews are large.
static LARGE: AtomicBool = AtomicBool::new(false);

pub fn large() -> bool {
    LARGE.load(Ordering::Relaxed)
}

pub fn set_large(large: bool) {
    LARGE.store(large, Ordering::Relaxed);
}

/// Where a frame has a line of a picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub picture: Arc<Picture>,
    pub x: u16,
    pub y: u16,
    /// The room the whole picture takes, and which of its lines this is.
    pub cols: u16,
    pub rows: u16,
    pub at: u16,
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::*;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::{AtomicBool, Line, Ordering, Picture};
    use std::fmt::Write;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Asks whether the terminal takes pictures; the answer names this id.
    pub const QUESTION: &str = "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\";

    /// Whether the terminal's answer says that it does.
    pub fn answer(reply: &str) -> bool {
        reply.contains("\x1b_Gi=31;OK")
    }

    static TAKES: AtomicBool = AtomicBool::new(false);

    /// Whether the terminal shows pictures itself.
    pub fn shown_whole() -> bool {
        TAKES.load(Ordering::Relaxed)
    }

    pub fn set_shown_whole(takes: bool) {
        TAKES.store(takes, Ordering::Relaxed);
    }

    /// A picture's lines that follow each other.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Place {
        first: Line,
        count: u16,
    }

    impl Place {
        /// Its number among the places of the same picture.
        fn number(&self) -> usize {
            usize::from(self.first.y) * 1000 + usize::from(self.first.x) + 1
        }
    }

    /// What the terminal has: the pictures it was given, and where they are.
    #[derive(Default)]
    struct Shown {
        given: Vec<u32>,
        places: Vec<Place>,
        /// The screen is written anew: they may be gone from it.
        unsure: bool,
    }

    static SHOWN: Mutex<Shown> =
        Mutex::new(Shown { given: Vec::new(), places: Vec::new(), unsure: false });

    /// The screen is written anew, and the pictures with it.
    pub fn repaint() {
        if let Ok(mut shown) = SHOWN.lock() {
            shown.unsure = true;
        }
    }

    /// What takes the terminal from the last frame's pictures to those in
    /// `lines`; nothing when they are the same.
    pub fn update(lines: &[Line]) -> String {
        let mut places: Vec<Place> = Vec::new();
        for line in lines {
            let goes_on = |place: &&mut Place| {
                let first = &place.first;
                (first.picture.id, first.x, first.cols, first.rows)
                    == (line.picture.id, line.x, line.cols, line.rows)
                    && first.y + place.count == line.y
                    && first.at + place.count == line.at
            };
            match places.iter_mut().find(goes_on) {
                Some(place) => place.count += 1,
                None => places.push(Place { first: line.clone(), count: 1 }),
            }
        }
        let Ok(mut shown) = SHOWN.lock() else { return String::new() };
        let unsure = std::mem::take(&mut shown.unsure);
        if shown.places == places && !unsure {
            return String::new();
        }
        let mut out = String::new();
        for old in shown.places.iter().filter(|old| unsure || !places.contains(old)) {
            let (id, number) = (old.first.picture.id, old.number());
            let _ = write!(out, "\x1b_Ga=d,d=i,i={id},p={number},q=2\x1b\\");
        }
        for new in &places {
            let (line, picture) = (&new.first, &new.first.picture);
            if shown.places.contains(new) && !unsure {
                continue;
            }
            if !shown.given.contains(&picture.id) {
                give(&mut out, picture);
                shown.given.push(picture.id);
            }
            // The part of it that the lines on the screen are.
            let part = |n: u16| usize::from(n) * picture.rows / usize::from(line.rows);
            let (top, high) = (part(line.at), part(new.count).max(1));
            let _ = write!(
                out,
                "\x1b7\x1b[{};{}H\x1b_Ga=p,i={},p={},c={},r={},y={top},h={high},C=1,q=2\x1b\\\x1b8",
                line.y + 1,
                line.x + 1,
                picture.id,
                new.number(),
                line.cols,
                new.count,
            );
        }
        shown.places = places;
        out
    }

    /// Takes every picture away again and frees it: Teumi leaves.
    pub fn leave() -> String {
        let Ok(mut shown) = SHOWN.lock() else { return String::new() };
        shown.places.clear();
        let given = std::mem::take(&mut shown.given);
        given.iter().map(|id| format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")).collect()
    }

    /// Gives the terminal a picture, in the pieces the protocol wants.
    fn give(out: &mut String, picture: &Picture) {
        const PIECE: usize = 4096;
        let data = teumi_mobile_core::base64_encode(&as_file(picture));
        let mut rest = data.as_str();
        let mut head = format!("a=t,f=100,t=d,i={},q=2,", picture.id);
        while !rest.is_empty() {
            let (piece, after) = rest.split_at(rest.len().min(PIECE));
            let more = u8::from(!after.is_empty());
            let _ = write!(out, "\x1b_G{head}m={more};{piece}\x1b\\");
            head.clear();
            rest = after;
        }
    }

    /// The kept dots as a PNG file.
    fn as_file(picture: &Picture) -> Vec<u8> {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, picture.cols as u32, picture.rows as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let written =
            encoder.write_header().and_then(|mut writer| writer.write_image_data(&picture.dots));
        if written.is_err() {
            return Vec::new();
        }
        file
    }

    /// A JPEG, GIF or WebP as PNG, by the Mac's own tool.
    pub(super) fn as_png(bytes: &[u8]) -> Option<Vec<u8>> {
        use crate::clipboard::{Process, Runner};
        if !cfg!(target_os = "macos") {
            return None;
        }
        let dir = std::env::temp_dir().join(format!("teumi-picture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let (from, to) = (dir.join("from"), dir.join("to.png"));
        let made = std::fs::write(&from, bytes).ok().and_then(|()| {
            let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
            let side = super::KEPT.to_string();
            let args = ["-s", "format", "png", "-Z", &side, &from, "--out", &to];
            Process.stdout("sips", &args)?;
            std::fs::read(&*to).ok()
        });
        let _ = std::fs::remove_file(&from);
        let _ = std::fs::remove_file(&to);
        let _ = std::fs::remove_dir(&dir);
        made
    }

    /// The image files a paste is made of and nothing else, which is what a
    /// terminal makes of files dropped on it: paths with their spaces
    /// escaped, in quotes, or as `file://`.
    pub fn dropped(text: &str) -> Vec<PathBuf> {
        const KINDS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];
        const MOST: usize = 4096;
        if text.len() > MOST {
            return Vec::new();
        }
        let mut paths = Vec::new();
        for word in shell_words(text) {
            let path = match word.strip_prefix("file://") {
                Some(url) => PathBuf::from(unescape(url)),
                None => PathBuf::from(word),
            };
            let kind = path.extension().map(|e| e.to_string_lossy().to_lowercase());
            let image = kind.is_some_and(|kind| KINDS.contains(&kind.as_str()));
            if !path.is_absolute() || !image || !path.is_file() {
                return Vec::new();
            }
            paths.push(path);
        }
        paths
    }

    fn shell_words(text: &str) -> Vec<String> {
        let (mut words, mut word) = (Vec::new(), String::new());
        let mut quote = None;
        let mut chars = text.trim().chars();
        while let Some(c) = chars.next() {
            match (c, quote) {
                ('\\', None | Some('"')) => word.extend(chars.next()),
                ('"' | '\'', None) => quote = Some(c),
                (c, Some(open)) if c == open => quote = None,
                (c, None) if c.is_whitespace() => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                }
                _ => word.push(c),
            }
        }
        if !word.is_empty() {
            words.push(word);
        }
        words
    }

    /// `%20` as a space.
    fn unescape(url: &str) -> String {
        let bytes = url.as_bytes();
        let (mut out, mut at) = (Vec::new(), 0);
        while at < bytes.len() {
            let hex = url.get(at + 1..at + 3).filter(|_| bytes[at] == b'%');
            match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                Some(byte) => {
                    out.push(byte);
                    at += 3;
                }
                None => {
                    out.push(bytes[at]);
                    at += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// A picture of one colour above another, for tests.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn two_colours(width: usize, height: usize) -> Arc<Picture> {
    let half = |y: usize| if y * 2 < height { [200, 0, 0, 255] } else { [0, 0, 200, 255] };
    let dots: Vec<u8> = (0..height).flat_map(|y| half(y).repeat(width)).collect();
    Arc::new(Picture::new(width, height, &dots).unwrap())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn a_picture_keeps_its_shape_in_any_room() {
        let wide = two_colours(1600, 800);
        assert_eq!((wide.cols, wide.rows), (800, 400));
        assert_eq!(wide.size(), "1,600 x 800");
        assert_eq!(wide.fit(24, 10), (24, 6));
        assert_eq!(wide.fit(100, 5), (20, 5));
        assert_eq!(two_colours(16, 16).fit(24, 10), (2, 1), "an icon stays small");
        assert_eq!(two_colours(10, 4000).fit(24, 6).1, 6);
        let (cols, rows) = wide.fit(24, 10);
        let red = Some((200, 0, 0));
        assert!(wide.cells(cols, rows, 0).iter().all(|cell| *cell == (red, red)));
        let blue = Some((0, 0, 200));
        assert!(wide.cells(cols, rows, 5).iter().all(|cell| *cell == (blue, blue)));
    }

    #[test]
    fn png_files_of_every_kind_are_read() {
        for (color, dot) in [
            (png::ColorType::Rgba, vec![9, 8, 7, 255]),
            (png::ColorType::Rgb, vec![9, 8, 7]),
            (png::ColorType::Grayscale, vec![9]),
            (png::ColorType::GrayscaleAlpha, vec![9, 255]),
        ] {
            let mut file = Vec::new();
            let mut encoder = png::Encoder::new(&mut file, 3, 2);
            encoder.set_color(color);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&dot.repeat(6)).unwrap();
            drop(writer);
            let picture = read("image/png", &file).unwrap();
            assert_eq!((picture.width, picture.height), (3, 2));
            assert_eq!(picture.dots[0], 9);
            assert_eq!(picture.dots.len(), 24);
        }
        assert!(read("image/png", b"\x89PNG\r\n\x1a\nnot really").is_none());
    }

    #[test]
    fn the_terminal_is_given_a_picture_once_and_told_when_it_moves() {
        let picture = two_colours(160, 80);
        let lines = |y: u16, at: std::ops::Range<u16>| -> Vec<Line> {
            let line =
                |at| Line { picture: picture.clone(), x: 2, y: y + at, cols: 20, rows: 5, at };
            at.map(line).collect()
        };
        let first = update(&lines(3, 0..5));
        assert!(first.starts_with("\x1b_Ga=t,f=100"), "{first:?}");
        let place = format!(
            "\x1b7\x1b[4;3H\x1b_Ga=p,i={},p=3003,c=20,r=5,y=0,h=80,C=1,q=2\x1b\\\x1b8",
            picture.id
        );
        assert!(first.ends_with(&place), "{first:?}");
        assert_eq!(update(&lines(3, 0..5)), "", "it is there");
        let moved = update(&lines(1, 0..5));
        assert!(moved.starts_with("\x1b_Ga=d,d=i") && !moved.contains("a=t"), "{moved:?}");
        // The top of it is out of the window.
        assert!(update(&lines(0, 2..5)).contains("r=3,y=32,h=48"));
        repaint();
        let again = update(&lines(0, 2..5));
        assert!(again.starts_with("\x1b_Ga=d,d=i") && again.contains("r=3,y=32,h=48"));
        assert!(update(&[]).starts_with("\x1b_Ga=d,d=i"));
        assert!(leave().contains(&format!("d=I,i={}", picture.id)));
        assert_eq!(leave(), "");
        assert!(answer("\x1b_Gi=31;OK\x1b\\\x1b[?62;c") && !answer("\x1b[?62;c"));
    }

    #[test]
    fn dropped_files_are_images_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("teumi drop {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a b.png"), dir.join("c.JPG"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "x").unwrap();
        let (plain, other) = (a.to_string_lossy(), b.to_string_lossy());
        let escaped = plain.replace(' ', "\\ ");
        assert_eq!(dropped(&escaped), std::slice::from_ref(&a));
        assert_eq!(dropped(&format!("'{plain}' \"{other}\"\n")), [a.clone(), b]);
        assert_eq!(dropped(&format!("file://{}", plain.replace(' ', "%20"))), [a]);
        for text in ["", "look at /tmp/a.png", "/nowhere/a.png", "a.png", &format!("{escaped} x")] {
            assert!(dropped(text).is_empty(), "{text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
