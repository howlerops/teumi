//! What goes along with the next message, above the box: the pictures as
//! pictures, and the first lines of a long paste.

use teumi_view::{human_bytes, terminal_text};

use super::editor::Editor;
use super::ink::{Band, Ink};
use super::row::{clip, clip_text, gap, row, runs_width, t, width, PictureAt, Row, Run};
use crate::chat::{PreviewStep, Staged, UiAction};
use crate::picture::large;

/// The room of a picture while it is small.
const SMALL_COLS: usize = 26;
const SMALL_ROWS: usize = 7;
/// Lines of a paste while it is small.
const SMALL_LINES: usize = 3;
/// With less room than this there are names only.
const LEAST: usize = 5;
const SPACE: usize = 2;

fn name(item: &Staged) -> String {
    terminal_text(&item.name).replace('\n', " ")
}

fn does(text: &str, step: PreviewStep) -> Run {
    t(text).ink(Ink::Info).hit(UiAction::Preview(step))
}

fn larger() -> &'static str {
    if large() {
        "ctrl+p smaller"
    } else {
        "ctrl+p larger"
    }
}

/// The pictures in at most `max` rows of `cols` columns.
pub fn pictures(staged: &[Staged], e: &Editor, cols: usize, max: usize) -> Vec<Row> {
    let shown: Vec<(usize, &Staged)> = staged.iter().enumerate().collect();
    let none = staged.iter().all(|item| item.picture.is_none());
    if staged.is_empty() {
        return Vec::new();
    }
    if none || max < LEAST {
        return names(&shown, e, cols);
    }
    let drops = if e.is_empty() { "   backspace drops the last" } else { "" };
    let keys = |drops: &str| t(format!("{}{drops}", larger())).ink(Ink::Faint);
    if let [item] = staged {
        return alone(item, e, cols, max);
    }
    // Side by side, the newest ones when not all fit.
    let rows = if large() { max - 2 } else { SMALL_ROWS.min(max - 2) };
    let wide = if large() { cols / staged.len().min(3) - SPACE } else { SMALL_COLS };
    let fit = ((cols + SPACE) / (wide + SPACE)).max(1);
    let first = staged.len().saturating_sub(fit);
    let sizes = shown[first..].iter().map(|(_, item)| {
        let size = item.picture.as_ref().map(|p| p.fit(wide, rows));
        size.unwrap_or((0, 0))
    });
    let sizes: Vec<(usize, usize)> = sizes.collect();
    let high = sizes.iter().map(|(_, rows)| *rows).max().unwrap_or(1).max(1);
    let mut out = vec![Row::default(); high];
    let mut captions: Vec<Run> = Vec::new();
    for ((n, item), (w, h)) in shown[first..].iter().zip(&sizes) {
        let x = runs_width(&captions);
        if let Some(picture) = &item.picture {
            for at in 0..*h {
                out[high - h + at].pictures.push(PictureAt {
                    picture: picture.clone(),
                    x,
                    cols: *w,
                    rows: *h,
                    at,
                });
            }
        }
        let room = wide - 4;
        let label = clip_text(&format!("{} {}", n + 1, name(item)), room);
        let pad = wide + SPACE - 2 - width(&label);
        captions.push(t(format!("{label} ")).muted());
        captions.push(does("\u{d7}", PreviewStep::Drop(*n)));
        captions.push(t(" ".repeat(pad)));
    }
    out.push(row(captions));
    let hidden = match first {
        0 => Vec::new(),
        1 => vec![t("1 more before these   ").muted()],
        n => vec![t(format!("{n} more before these   ")).muted()],
    };
    out.push(row([hidden, vec![keys(drops)]].concat()));
    out
}

/// One picture, with what it is beside it, or under it when it is large.
fn alone(item: &Staged, e: &Editor, cols: usize, max: usize) -> Vec<Row> {
    let Some(picture) = &item.picture else { return Vec::new() };
    let size = format!("{}, {}", picture.size(), human_bytes(item.bytes));
    let drops = if e.is_empty() { "backspace drops it" } else { "" };
    let remove = does("remove", PreviewStep::Drop(0));
    let beside = !large() && cols >= SMALL_COLS + 24;
    let (w, h) = match (large(), beside) {
        (true, _) => picture.fit(cols, max - 1),
        (false, true) => picture.fit(SMALL_COLS, SMALL_ROWS.min(max)),
        (false, false) => picture.fit(SMALL_COLS, SMALL_ROWS.min(max - 1)),
    };
    let line = |at| Row {
        pictures: vec![PictureAt { picture: picture.clone(), x: 0, cols: w, rows: h, at }],
        ..Row::default()
    };
    let mut out: Vec<Row> = (0..h).map(line).collect();
    if !beside {
        let left = vec![t(name(item)), t(format!("   {size}   ")).muted(), remove];
        out.push(row(left).right([t(larger()).ink(Ink::Faint)]));
        return out;
    }
    let room = cols - w - SPACE;
    let words = [
        vec![t(name(item))],
        vec![t(size).muted()],
        vec![remove],
        vec![t([larger(), drops].join("   ")).ink(Ink::Faint)],
    ];
    out.resize(h.max(words.len().min(max)), Row::default());
    for (line, words) in out.iter_mut().zip(words) {
        line.left = vec![t(" ".repeat(w + SPACE))];
        line.left.extend(clip(&words, room));
    }
    out
}

/// Without room, or without a picture that can be shown.
fn names(staged: &[(usize, &Staged)], e: &Editor, cols: usize) -> Vec<Row> {
    let mut runs = Vec::new();
    for (n, item) in staged {
        let text = format!(" {}, {} ", name(item), human_bytes(item.bytes));
        runs.push(t(text).ink(Ink::Info).on(Band::Soft));
        runs.push(does("\u{d7}", PreviewStep::Drop(*n)).on(Band::Soft));
        runs.push(t(" "));
    }
    let hint = if e.is_empty() { "backspace drops it" } else { "" };
    vec![row(row(runs).right([t(hint).ink(Ink::Faint)]).flat(cols))]
}

/// The paste the caret stands at, else the last one, in at most `max` rows.
pub fn paste(e: &Editor, cols: usize, max: usize) -> Vec<Row> {
    let Some((word, text)) = e.paste_in_sight() else {
        return Vec::new();
    };
    if max < LEAST {
        return Vec::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    let room = max - 1;
    let many = if large() { room } else { SMALL_LINES.min(room) };
    // One more than fits is not worth a line that says so.
    let kept = if lines.len() <= many { lines.len() } else { many - 1 };
    let label = word.trim_matches(['[', ']']).to_string();
    let keys = if lines.len() > SMALL_LINES { larger() } else { "" };
    let head =
        row(vec![t(label), t("   "), does("edit it here", PreviewStep::Unfold(word.to_string()))])
            .right([t(keys).ink(Ink::Faint)]);
    let mut out = vec![row(head.flat(cols))];
    let line = |text: String| {
        let text = terminal_text(&text).replace('\t', "    ");
        let runs = [t("\u{2502} ").ink(Ink::Faint), t(clip_text(&text, cols - 2)).muted()];
        row(runs)
    };
    out.extend(lines[..kept].iter().map(|text| line(text.to_string())));
    if kept < lines.len() {
        out.push(line(format!("\u{2026} {} more lines", lines.len() - kept)));
    }
    out
}

/// Both, with a blank row after each, in at most `max` rows.
pub fn rows(staged: &[Staged], e: &Editor, cols: usize, max: usize) -> Vec<Row> {
    // With pictures too, a large paste has half of the room.
    let half = if staged.is_empty() { max } else { max.div_ceil(2).max(LEAST + 1) };
    let paste = paste(e, cols, half.min(max).saturating_sub(1));
    let taken = if paste.is_empty() { 0 } else { paste.len() + 1 };
    let mut out = pictures(staged, e, cols, max.saturating_sub(taken + 1));
    if out.len() > 1 {
        out.push(gap());
    }
    if !paste.is_empty() {
        out.extend(paste);
        out.push(gap());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::{set_large, two_colours};

    /// The size of the previews is one for the whole program, so the tests
    /// that change or rely on it take turns.
    fn size() -> impl Drop {
        static SIZE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SIZE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn staged(name: &str, picture: bool) -> Staged {
        let png = [b"\x89PNG\r\n\x1a\n".as_slice(), b"x"].concat();
        let picture = picture.then(|| two_colours(800, 400));
        Staged { picture, ..Staged::new(name.into(), "image/png", &png).unwrap() }
    }

    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.text().trim_end().to_string()).collect()
    }

    fn high(rows: &[Row]) -> usize {
        rows.iter().filter(|r| !r.pictures.is_empty()).count()
    }

    #[test]
    fn a_picture_stands_beside_what_it_is() {
        let _turn = size();
        let e = Editor::default();
        let one = [staged("shot.png", true)];
        let seen = pictures(&one, &e, 100, 20);
        assert_eq!((seen.len(), high(&seen)), (7, 7));
        let said = texts(&seen);
        assert!(said[0].ends_with("shot.png") && said[1].contains("800 x 400, 9 B"), "{said:?}");
        assert!(said[3].contains("backspace drops it"));
        let drop = UiAction::Preview(PreviewStep::Drop(0));
        assert!(seen[2].left.iter().any(|run| run.hit.as_deref() == Some(&drop)));
        // A narrow window has the words under it, a low one only them.
        assert!(texts(&pictures(&one, &e, 40, 20)).last().unwrap().starts_with("shot.png"));
        let low = texts(&pictures(&one, &e, 100, 3)).remove(0);
        assert!(low.starts_with(" shot.png, 9 B \u{d7}") && low.ends_with("backspace drops it"));
        // One that cannot be read shows by name.
        assert_eq!(high(&pictures(&[staged("a.gif", false)], &e, 100, 20)), 0);
    }

    #[test]
    fn several_pictures_stand_side_by_side_the_newest_when_not_all_fit() {
        let _turn = size();
        let e = Editor::default();
        let four: Vec<_> = (1..5).map(|n| staged(&format!("{n}.png"), true)).collect();
        let seen = pictures(&four, &e, 60, 20);
        let said = texts(&seen);
        assert_eq!(seen[6].pictures.len(), 2);
        assert_eq!(seen[6].pictures[1].x, SMALL_COLS + SPACE);
        let captions = &said[said.len() - 2];
        assert!(captions.starts_with("3 3.png \u{d7}") && captions.contains("4 4.png \u{d7}"));
        assert!(said.last().unwrap().starts_with("2 more before these"));
    }

    #[test]
    fn a_long_paste_shows_how_it_starts_and_opens() {
        let _turn = size();
        let mut e = Editor::default();
        assert!(rows(&[], &e, 80, 20).is_empty());
        let text: Vec<String> = (1..41).map(|n| format!("line {n}")).collect();
        e.paste(&text.join("\n"));
        let said = texts(&rows(&[], &e, 80, 20));
        assert!(said[0].starts_with("Pasted text #1, 40 lines   edit it here"), "{said:?}");
        let bar = "\u{2502} ";
        assert_eq!(
            said[1..4],
            [
                format!("{bar}line 1"),
                format!("{bar}line 2"),
                format!("{bar}\u{2026} 38 more lines")
            ]
        );
        // A picture beside it gets the rest of the room.
        let both = rows(&[staged("shot.png", true)], &e, 100, 13);
        assert!(both.len() <= 13 && high(&both) == 7, "{}", high(&both));
        set_large(true);
        let long = rows(&[], &e, 80, 20);
        set_large(false);
        assert_eq!(long.len(), 20);
        e.unfold("[Pasted text #1, 40 lines]");
        assert_eq!(e.text(), text.join("\n"));
        assert!(rows(&[], &e, 80, 20).is_empty());
    }
}
