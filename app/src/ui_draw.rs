//! The web's drawing of what an answer can hold (`teumi-ui` blocks, see
//! `teumi_view::gen_ui`): bars, a line, shares, a table, the questions of a
//! form. The numbers, their words and the scale are the shared ones that the
//! terminal draws from (`term/chart.rs`); this file is how they look.

use nsh_core::element::{AnyElement, ImageSrc};
use nsh_core::prelude::*;
use nsh_core::ResizeMode;
use teumi_view::gen_ui::{
    field_label, number, percents, scale, ChartKind, GenField, GenFieldKind, GenPoint, GenSegment,
    GenUi,
};

use crate::ui::tok;

/// The parts of a whole, in order (theme tokens).
const PARTS: [&str; 6] = ["info", "chart-3", "chart-1", "chart-2", "chart-5", "muted-foreground"];
/// How tall a line chart is, and how wide a table's column is at least.
const LINE_H: f32 = 180.0;
const COLUMN_W: f32 = 112.0;

/// `ui` as elements. A row on its own in the transcript.
pub fn drawn(ui: &GenUi) -> AnyElement {
    let title = match ui {
        GenUi::Form { title, .. } => Some(title.clone()),
        GenUi::Table { title, .. } | GenUi::Chart { title, .. } => title.clone(),
    };
    let title = title.filter(|title| !title.is_empty());
    let body = match ui {
        GenUi::Chart { points, .. } if points.is_empty() => {
            crate::ui::caption("No numbers to draw").into_element()
        }
        GenUi::Chart { kind, points, .. } => match (kind, percents(points)) {
            (ChartKind::Line, _) if points.len() > 1 => line(points),
            (ChartKind::Pie, Some(parts)) if parts.len() <= PARTS.len() => shares(points, &parts),
            (ChartKind::Pie, Some(parts)) => bars(points, Some(&parts)),
            _ => bars(points, None),
        },
        GenUi::Table { columns, rows, .. } => table(columns, rows),
        GenUi::Form { fields, .. } => questions(fields),
    };
    view()
        .flex_col()
        .w_full()
        .pb(px(12.0))
        .child(title.map(|title| {
            view()
                .pb(px(8.0))
                .child(words(title).text_size(px(15.0)).font_weight(FontWeight::SEMIBOLD))
        }))
        .child(body)
        .into_element()
}

/// Text that is still arriving: a drawing in it is its title until the
/// answer is whole, and never its data.
pub fn arriving(text: &str) -> String {
    let end = teumi_view::gen_ui::unfinished(text);
    let whole = &text[..end.unwrap_or(text.len())];
    let mut parts: Vec<String> = teumi_view::split_generative_ui(whole)
        .into_iter()
        .map(|segment| match segment {
            GenSegment::Text(text) => text,
            GenSegment::Ui(GenUi::Form { title, .. }) => title,
            GenSegment::Ui(GenUi::Table { title, .. } | GenUi::Chart { title, .. }) => {
                title.unwrap_or_default()
            }
        })
        .collect();
    if end.is_some() {
        parts.push("Drawing\u{2026}".into());
    }
    parts.retain(|part| !part.is_empty());
    parts.join("\n\n")
}

fn words(line: impl IntoReactive<SharedString>) -> Text {
    text(line).text_size(px(14.0)).line_height(px(20.0)).text_color(tok("foreground"))
}

fn quiet(line: impl IntoReactive<SharedString>) -> Text {
    words(line).text_color(tok("muted-foreground"))
}

/// One row each: the name, the bar, the number.
fn bars(points: &[GenPoint], parts: Option<&[f64]>) -> AnyElement {
    let most = points.iter().map(|p| p.value.abs()).fold(0.0, f64::max);
    let mut rows = view().flex_col().gap(px(6.0));
    for (at, point) in points.iter().enumerate() {
        let share = if most > 0.0 { point.value.abs() / most } else { 0.0 };
        let value = match parts {
            Some(parts) => format!("{:.0}%  {}", parts[at], number(point.value)),
            None => number(point.value),
        };
        let ink = if point.value < 0.0 { "destructive" } else { "info" };
        rows = rows.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    view()
                        .w(relative(0.3))
                        .flex_shrink_0()
                        .child(quiet(point.label.clone()).text_right()),
                )
                .child(
                    // The number follows the bar, so the longest leaves it room.
                    view()
                        .flex_1()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            view()
                                .h(px(18.0))
                                .w(relative(share as f32 * 0.7))
                                .min_w(px(if share > 0.0 { 2.0 } else { 0.0 }))
                                .rounded(px(3.0))
                                .bg(tok(ink)),
                        )
                        .child(words(value).flex_shrink_0()),
                ),
        );
    }
    rows.into_element()
}

fn shares(points: &[GenPoint], parts: &[f64]) -> AnyElement {
    let mut strip = view().flex_row().w_full().h(px(20.0)).rounded(px(3.0)).overflow_hidden();
    let mut legend = view().flex_col().gap(px(4.0)).pt(px(10.0));
    for ((point, part), ink) in points.iter().zip(parts).zip(PARTS) {
        strip = strip.child(view().h_full().w(relative(*part as f32 / 100.0)).bg(tok(ink)));
        legend = legend.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(view().size(px(10.0)).rounded(px(2.0)).flex_shrink_0().bg(tok(ink)))
                .child(words(point.label.clone()))
                .child(words(format!("{part:.0}%")).font_weight(FontWeight::SEMIBOLD))
                .child(quiet(number(point.value))),
        );
    }
    view().flex_col().child(strip).child(legend).into_element()
}

/// The line between its scale and its names. The drawing itself is an SVG
/// that fills its box; words stay text, so they never stretch.
fn line(points: &[GenPoint]) -> AnyElement {
    let values: Vec<f64> = points.iter().map(|p| p.value).collect();
    let (low, high) = scale(&values);
    let y = |value: f64| 4.0 + (high - value) / (high - low) * 392.0;
    let x = |at: usize| 4.0 + at as f64 / (values.len() - 1) as f64 * 992.0;
    let path: Vec<String> =
        values.iter().enumerate().map(|(at, v)| format!("{:.1},{:.1}", x(at), y(*v))).collect();
    let rules: String = [low, (low + high) / 2.0, high]
        .iter()
        .map(|v| format!("<line x1='0' x2='1000' y1='{0:.1}' y2='{0:.1}'/>", y(*v)))
        .collect();
    let markup = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1000 400' \
         preserveAspectRatio='none' fill='none' stroke='currentColor'>\
         <g stroke-opacity='0.25' stroke-width='1' vector-effect='non-scaling-stroke'>{rules}</g>\
         <polyline stroke-width='2.5' stroke-linejoin='round' \
         vector-effect='non-scaling-stroke' points='{}'/></svg>",
        path.join(" ")
    );
    let marks = view()
        .flex_col()
        .justify_between()
        .h(px(LINE_H))
        .flex_shrink_0()
        .children([high, (low + high) / 2.0, low].map(|v| quiet(number(v)).text_right()));
    // The first name, the last, and the one in the middle when there is one.
    let last = points.len() - 1;
    let middle = last.is_multiple_of(2).then(|| quiet(points[last / 2].label.clone()));
    let names = view()
        .flex_row()
        .justify_between()
        .pt(px(4.0))
        .child(quiet(points[0].label.clone()))
        .child(middle)
        .child(quiet(points[last].label.clone()));
    view()
        .flex_row()
        .gap(px(8.0))
        .child(marks)
        .child(
            view()
                .flex_col()
                .flex_1()
                .child(
                    svg(ImageSrc::svg_markup(&markup))
                        .object_fit(ResizeMode::Stretch)
                        .w_full()
                        .h(px(LINE_H))
                        .text_color(tok("info")),
                )
                .child(names),
        )
        .into_element()
}

fn table(columns: &[String], rows: &[Vec<String>]) -> AnyElement {
    let wide = rows.iter().map(Vec::len).max().unwrap_or(0).max(columns.len()).max(1);
    let is_number = |col: usize| {
        let mut cells = rows.iter().filter_map(|row| row.get(col)).filter(|c| !c.is_empty());
        let any = rows.iter().any(|row| row.get(col).is_some_and(|c| !c.is_empty()));
        any && cells.all(|cell| crate::md::is_number(cell))
    };
    let ends: Vec<bool> = (0..wide).map(is_number).collect();
    let row = |cells: &[String], head: bool| {
        let mut out = view().flex_row().border_b(px(1.0)).border_b_color(tok("border"));
        for (col, end) in ends.iter().enumerate() {
            let mut cell = words(cells.get(col).cloned().unwrap_or_default());
            if head {
                cell = cell.font_weight(FontWeight::SEMIBOLD);
            }
            if *end {
                cell = cell.text_right();
            }
            out =
                out.child(view().flex_1().min_w(px(COLUMN_W)).px(px(8.0)).py(px(6.0)).child(cell));
        }
        out
    };
    let mut body = view().flex_col().w_full().min_w(px(COLUMN_W * wide as f32));
    body = body.child(row(columns, true));
    for cells in rows {
        body = body.child(row(cells, false));
    }
    if rows.is_empty() {
        body = body.child(view().px(px(8.0)).py(px(6.0)).child(quiet("No rows")));
    }
    scroll().horizontal().child(body).into_element()
}

fn questions(fields: &[GenField]) -> AnyElement {
    let mut out = view().flex_col().gap(px(6.0));
    for field in fields {
        let more = match field.kind {
            GenFieldKind::Select => field.options.join(", "),
            GenFieldKind::Check => "yes or no".into(),
            GenFieldKind::Number => field.placeholder.clone().unwrap_or_else(|| "a number".into()),
            GenFieldKind::Text => field.placeholder.clone().unwrap_or_default(),
        };
        out = out.child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(words(field_label(field)).font_weight(FontWeight::SEMIBOLD))
                .child(quiet(more)),
        );
    }
    let ask = fields.first().map(|field| {
        quiet(format!("Answer below, one line each, like {}: \u{2026}", field_label(field)))
    });
    out.child(ask).into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_arrives_never_shows_a_drawings_data() {
        let half = "Here:\n```teumi-ui\n{\"type\":\"chart\",\"poi";
        assert_eq!(arriving(half), "Here:\n\nDrawing\u{2026}");
        let whole = "Here:\n```teumi-ui\n{\"type\":\"chart\",\"kind\":\"bar\",\"title\":\"Sizes\",\
                     \"points\":[{\"label\":\"a\",\"value\":2}]}\n```\nDone.";
        assert_eq!(arriving(whole), "Here:\n\nSizes\n\nDone.");
        assert_eq!(arriving("plain **text**\n"), "plain **text**");
    }
}
