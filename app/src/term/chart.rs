//! The widgets an answer can hold (`teumi-ui` blocks), drawn with the
//! terminal's own characters: bars to an eighth of a column, lines in
//! braille, shares as one bar with its legend, tables and forms.

use teumi_view::gen_ui::{
    field_label as label, number, percents, scale, ChartKind, GenField, GenFieldKind, GenPoint,
    GenUi,
};

use super::ink::Ink;
use super::row::{clip_text, gap, row, t, width, wrapped, Row, Run};

/// Charts stop growing here on a wide window.
const CHART_MAX: usize = 72;
/// Rows a line chart is tall: odd, so its middle is a row.
const LINE_ROWS: usize = 9;
/// The parts of a whole, in order.
const PARTS: [Ink; 6] = [Ink::Info, Ink::Gold, Ink::Good, Ink::Violet, Ink::Bad, Ink::Muted];

/// `ui` as rows of at most `cols` columns.
pub fn rows(ui: &GenUi, cols: usize) -> Vec<Row> {
    let cols = cols.max(12);
    match ui {
        GenUi::Chart { title, kind, points } => {
            let mut out = titled(title.as_deref(), cols);
            let wide = cols.min(CHART_MAX);
            let parts = percents(points).filter(|_| *kind == ChartKind::Pie);
            let points: Vec<&GenPoint> = points.iter().collect();
            out.extend(match (kind, parts) {
                _ if points.is_empty() => vec![row([t("No numbers to draw").muted()])],
                (ChartKind::Line, _) if points.len() > 1 => line(&points, wide),
                // With more parts than colours, each gets a bar of its own.
                (_, Some(parts)) if parts.len() <= PARTS.len() => shares(&points, &parts, wide),
                (_, Some(parts)) => bars(&points, wide, Some(&parts)),
                _ => bars(&points, wide, None),
            });
            out
        }
        GenUi::Table { title, columns, rows } => {
            let mut out = titled(title.as_deref(), cols);
            out.extend(table(columns, rows, cols));
            out
        }
        GenUi::Form { title, fields, .. } => {
            let mut out = titled(Some(title), cols);
            for field in fields {
                out.extend(wrapped(&form_field(field), cols, 2));
            }
            let Some(example) = fields.first().map(label) else { return out };
            out.push(gap());
            let ask = t("Answer below, one line each, like ").muted();
            out.extend(wrapped(&[ask, t(format!("{example}: \u{2026}"))], cols, 0));
            out
        }
    }
}

fn titled(title: Option<&str>, cols: usize) -> Vec<Row> {
    title
        .filter(|title| !title.is_empty())
        .map(|title| wrapped(&[t(teumi_view::terminal_text(title)).bold()], cols, 0))
        .unwrap_or_default()
}

/// A bar of `share` (0 to 1) of `cols` columns, to an eighth of one.
fn bar(share: f64, cols: usize) -> String {
    let eighths = (share.clamp(0.0, 1.0) * cols as f64 * 8.0).round() as usize;
    let eighths = if share > 0.0 { eighths.max(1) } else { 0 };
    let mut out = "\u{2588}".repeat(eighths / 8);
    if let Some(last) = (eighths % 8).checked_sub(1) {
        let parts =
            ['\u{258f}', '\u{258e}', '\u{258d}', '\u{258c}', '\u{258b}', '\u{258a}', '\u{2589}'];
        out.push(parts[last]);
    }
    out
}

/// The names, at most a third of the line each; more, up to half of it, when
/// names that are cut would read the same. The end tells such names apart
/// (`crates/teumi-core/src/a.rs`, `.../b.rs`), so the cut is before it.
fn labels(points: &[&GenPoint], cols: usize) -> (Vec<String>, usize) {
    let full: Vec<String> =
        points.iter().map(|p| teumi_view::terminal_text(&p.label).replace('\n', " ")).collect();
    let cut = |most: usize, clip: fn(&str, usize) -> String| -> Vec<String> {
        full.iter().map(|name| clip(name, most)).collect()
    };
    let apart = |names: &[String]| {
        let shown: std::collections::HashSet<&String> = names.iter().collect();
        shown.len() == full.iter().collect::<std::collections::HashSet<_>>().len()
    };
    let mut names = cut((cols / 3).max(6), clip_text);
    if !apart(&names) {
        names = cut((cols / 2).max(6), clip_middle);
    }
    let wide = names.iter().map(|name| width(name)).max().unwrap_or(0);
    (names, wide)
}

/// `text` in at most `most` columns, with its start and its end.
fn clip_middle(text: &str, most: usize) -> String {
    if width(text) <= most {
        return text.to_string();
    }
    let tail = most.saturating_sub(1) * 2 / 3;
    let mut from = text.len();
    for (at, _) in text.char_indices().rev() {
        if width(&text[at..]) > tail {
            break;
        }
        from = at;
    }
    let end = &text[from..];
    // The head brings the dots along.
    format!("{}{end}", clip_text(text, most - width(end)))
}

/// `parts`: what each is of the whole, in percent.
fn bars(points: &[&GenPoint], cols: usize, parts: Option<&[f64]>) -> Vec<Row> {
    let (names, wide) = labels(points, cols);
    let values: Vec<String> = points
        .iter()
        .enumerate()
        .map(|(at, p)| match parts {
            Some(parts) => format!("{:.0}%  {}", parts[at], number(p.value)),
            None => number(p.value),
        })
        .collect();
    let digits = values.iter().map(|v| width(v)).max().unwrap_or(0);
    let most = points.iter().map(|p| p.value.abs()).fold(0.0, f64::max);
    let room = cols.saturating_sub(wide + digits + 3).max(4);
    names
        .into_iter()
        .zip(points)
        .zip(values)
        .map(|((name, point), value)| {
            let share = if most > 0.0 { point.value.abs() / most } else { 0.0 };
            let ink = if point.value < 0.0 { Ink::Bad } else { Ink::Info };
            row([
                t(format!("{}{name}  ", " ".repeat(wide - width(&name)))).muted(),
                t(bar(share, room)).ink(ink),
                t(format!(" {value}")),
            ])
        })
        .collect()
}

fn shares(points: &[&GenPoint], parts: &[f64], cols: usize) -> Vec<Row> {
    // Every part gets its share of the bar, the last one what is left.
    let mut strip: Vec<Run> = Vec::new();
    let (mut sum, mut drawn) = (0.0, 0);
    for (part, ink) in parts.iter().zip(PARTS) {
        sum += part;
        let to = (sum / 100.0 * cols as f64).round() as usize;
        strip.push(t("\u{2588}".repeat(to.saturating_sub(drawn))).ink(ink));
        drawn = drawn.max(to);
    }
    let (names, wide) = labels(points, cols);
    let mut out = vec![row(strip), gap()];
    out.extend(names.into_iter().zip(points).zip(parts.iter().zip(PARTS)).map(
        |((name, point), (part, ink))| {
            row([
                t("\u{25a0} ").ink(ink),
                t(format!("{name}{}", " ".repeat(wide - width(&name)))),
                t(format!("  {part:>3.0}%")),
                t(format!("  {}", number(point.value))).muted(),
            ])
        },
    ));
    out
}

fn line(points: &[&GenPoint], cols: usize) -> Vec<Row> {
    let values: Vec<f64> = points.iter().map(|p| p.value).collect();
    let (low, high) = scale(&values);
    let span = high - low;
    let marks = [number(high), number(low + span / 2.0), number(low)];
    let gutter = marks.iter().map(|m| width(m)).max().unwrap_or(0);
    let room = cols.saturating_sub(gutter + 2).max(8);
    let (wide, tall) = (room * 2, LINE_ROWS * 4);
    let mut dots = vec![[0u8; LINE_ROWS]; room];
    let mut set = |x: usize, y: usize| {
        const BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
        let (x, y) = (x.min(wide - 1), y.min(tall - 1));
        dots[x / 2][y / 4] |= BITS[y % 4][x % 2];
    };
    let at = |i: usize| {
        let x = i as f64 / (values.len() - 1) as f64 * (wide - 1) as f64;
        let y = (high - values[i]) / span * (tall - 1) as f64;
        (x, y)
    };
    for i in 1..values.len() {
        let ((x0, y0), (x1, y1)) = (at(i - 1), at(i));
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as usize;
        for step in 0..=steps {
            let part = step as f64 / steps as f64;
            let (x, y) = (x0 + (x1 - x0) * part, y0 + (y1 - y0) * part);
            // Two dots thick: one is hard to see.
            let (x, y) = (x.round().max(0.0) as usize, y.round().max(0.0) as usize);
            set(x, y.min(tall - 2));
            set(x, y.min(tall - 2) + 1);
        }
    }
    let mut out: Vec<Row> = (0..LINE_ROWS)
        .map(|y| {
            let mark = match y {
                0 => marks[0].as_str(),
                y if y == LINE_ROWS / 2 => marks[1].as_str(),
                y if y + 1 == LINE_ROWS => marks[2].as_str(),
                _ => "",
            };
            let cells: String = dots
                .iter()
                .map(|column| char::from_u32(0x2800 + u32::from(column[y])).unwrap_or(' '))
                .map(|c| if c == '\u{2800}' { ' ' } else { c })
                .collect();
            let tick = if mark.is_empty() { "\u{2502}" } else { "\u{2524}" };
            row([
                t(format!("{mark:>gutter$}")).muted(),
                t(tick).ink(Ink::Faint),
                t(cells).ink(Ink::Info),
            ])
        })
        .collect();
    out.push(row([
        t(" ".repeat(gutter)),
        t(format!("\u{2514}{}", "\u{2500}".repeat(room))).ink(Ink::Faint),
    ]));
    out.push(row([t(" ".repeat(gutter + 1)), t(axis(points, room)).muted()]));
    out
}

/// The first label, the last, and the ones between that fit.
fn axis(points: &[&GenPoint], room: usize) -> String {
    let last = points.len() - 1;
    let most = (room / 3).max(4);
    let name = |i: usize| clip_text(&teumi_view::terminal_text(&points[i].label), most);
    let end = name(last);
    let mut out = name(0);
    let limit = room.saturating_sub(width(&end) + 2);
    for i in 1..last {
        let text = name(i);
        let x = i * (room - 1) / last;
        let from = x.saturating_sub(width(&text) / 2);
        if from >= width(&out) + 2 && from + width(&text) <= limit {
            out.push_str(&" ".repeat(from - width(&out)));
            out.push_str(&text);
        }
    }
    let gap = room.saturating_sub(width(&out) + width(&end));
    out.push_str(&" ".repeat(gap));
    out.push_str(&end);
    out
}

fn table(columns: &[String], cells: &[Vec<String>], cols: usize) -> Vec<Row> {
    // The answer's own tables know how to fit: the same drawing for both.
    let line = |cells: &[String]| {
        let cells: Vec<String> =
            cells.iter().map(|c| c.replace('|', "\u{2502}").replace('\n', " ")).collect();
        format!("| {} |\n", cells.join(" | "))
    };
    // A row may hold more cells than there are names: they show, too.
    let wide = cells.iter().map(Vec::len).max().unwrap_or(0).max(columns.len());
    let full = |row: &[String]| {
        let mut row = row.to_vec();
        row.resize(wide, String::new());
        line(&row)
    };
    if wide == 0 {
        return vec![row([t("An empty table").muted()])];
    }
    let mut text = full(columns);
    text.push_str(&format!("|{}\n", "---|".repeat(wide)));
    for row in cells {
        text.push_str(&full(row));
    }
    let mut out = super::rich::rows(&text, cols, None);
    if cells.is_empty() {
        out.push(row([t("No rows").muted()]));
    }
    out
}

fn form_field(field: &GenField) -> Vec<Run> {
    let mut out = vec![t("\u{25cb} ").gold(), t(label(field)).bold()];
    let more = match field.kind {
        GenFieldKind::Select => field.options.join(", "),
        GenFieldKind::Check => "yes or no".into(),
        GenFieldKind::Number => field.placeholder.clone().unwrap_or_else(|| "a number".into()),
        GenFieldKind::Text => field.placeholder.clone().unwrap_or_default(),
    };
    if !more.is_empty() {
        out.push(t(format!("  {more}")).muted());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart(kind: ChartKind, points: &[(&str, f64)]) -> Vec<String> {
        let points = points
            .iter()
            .map(|(label, value)| GenPoint { label: (*label).into(), value: *value })
            .collect();
        rows(&GenUi::Chart { title: Some("Builds".into()), kind, points }, 30)
            .iter()
            .map(Row::text)
            .collect()
    }

    #[test]
    fn bars_are_as_long_as_their_numbers() {
        let out = chart(ChartKind::Bar, &[("api", 40.0), ("web", 10.0), ("none", 0.0)]);
        assert_eq!(out[0], "Builds");
        let blocks = |line: &str| line.chars().filter(|c| *c == '\u{2588}').count();
        assert!(out[1].starts_with(" api  \u{2588}") && out[1].ends_with(" 40"), "{out:?}");
        assert!(blocks(&out[1]) >= 4 * blocks(&out[2]), "{out:?}");
        assert_eq!(blocks(&out[3]), 0);
        assert!(out.iter().all(|line| width(line) <= 30), "{out:?}");
    }

    #[test]
    fn shares_add_up_and_name_each_part() {
        let out = chart(ChartKind::Pie, &[("rust", 60.0), ("ts", 40.0)]);
        assert_eq!(width(&out[1]), 30);
        assert!(out[3].contains("rust") && out[3].contains("60%"), "{out:?}");
        assert!(out[4].contains("40%"));
    }

    #[test]
    fn a_line_has_its_scale_and_its_ends() {
        let out =
            chart(ChartKind::Line, &[("Jan", 10.0), ("Feb", 30.0), ("Mar", 20.0), ("Apr", 40.0)]);
        assert_eq!(out.len(), 1 + LINE_ROWS + 2);
        assert!(out[1].starts_with("40\u{2524}"), "{out:?}");
        assert!(out[LINE_ROWS].starts_with(" 0\u{2524}"), "it starts at zero: {out:?}");
        let last = out.last().expect("the axis");
        assert!(last.trim_start().starts_with("Jan") && last.ends_with("Apr"), "{last:?}");
        assert!(out[1..=LINE_ROWS]
            .iter()
            .any(|l| l.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))));
        // One point is a bar, and none says so.
        assert!(chart(ChartKind::Line, &[("a", 1.0)])[1].contains('\u{2588}'));
        assert_eq!(chart(ChartKind::Bar, &[])[1], "No numbers to draw");
    }

    #[test]
    fn many_parts_are_bars_and_long_names_keep_what_tells_them_apart() {
        let parts: Vec<(String, f64)> = (0..9).map(|n| (format!("part {n}"), 10.0)).collect();
        let parts: Vec<(&str, f64)> = parts.iter().map(|(name, v)| (name.as_str(), *v)).collect();
        let out = chart(ChartKind::Pie, &parts);
        assert_eq!(out.len(), 10, "{out:?}");
        assert!(out[9].contains("part 8") && out[9].ends_with("11%  10"), "{out:?}");
        let out = chart(
            ChartKind::Bar,
            &[("crates/teumi-core/src/one.rs", 2.0), ("crates/teumi-core/src/two.rs", 1.0)],
        );
        assert!(out[1].contains("one.rs") && out[2].contains("two.rs"), "{out:?}");
        assert!(out.iter().all(|line| width(line) <= 30), "{out:?}");
    }

    #[test]
    fn a_table_drops_no_cell_and_says_when_it_is_empty() {
        let table = |columns: &[&str], cells: &[&[&str]]| -> Vec<String> {
            let own = |cells: &[&str]| cells.iter().map(|c| c.to_string()).collect();
            let rows = cells.iter().map(|row| own(row)).collect();
            super::rows(&GenUi::Table { title: None, columns: own(columns), rows }, 40)
                .iter()
                .map(Row::text)
                .collect()
        };
        let out = table(&["a"], &[&["1", "2"]]);
        assert!(out[2].contains('1') && out[2].contains('2'), "{out:?}");
        assert!(table(&[], &[&["x"]]).iter().any(|line| line.contains('x')));
        assert_eq!(table(&["a", "b"], &[]).last().map(String::as_str), Some("No rows"));
        assert_eq!(table(&[], &[]), ["An empty table"]);
    }

    #[test]
    fn a_table_and_a_form_fit_the_width() {
        let table = GenUi::Table {
            title: None,
            columns: vec!["crate".into(), "what it does".into()],
            rows: vec![
                vec!["serde".into(), "reads and writes data in many formats".into()],
                vec!["one".into()],
            ],
        };
        assert!(rows(&table, 30).iter().all(|r| width(&r.text()) <= 30));
        let form: GenUi = serde_json::from_value(serde_json::json!({
            "type": "form", "title": "Deploy", "fields": [
                {"name": "env", "label": "Environment", "kind": "select", "options": ["dev", "prod"]}]
        }))
        .expect("a form");
        let text: Vec<String> = rows(&form, 60).iter().map(Row::text).collect();
        assert!(text[1].contains("Environment  dev, prod"), "{text:?}");
        assert!(text[3].ends_with("Environment: \u{2026}"), "{text:?}");
    }
}
