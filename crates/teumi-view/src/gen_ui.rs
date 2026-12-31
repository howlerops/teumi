//! gen_ui — generative UI: structured widgets the model emits inside a
//! fenced ```teumi-ui block, rendered natively by every client.
//!
//! The contract is deliberately boring: JSON in a code fence. No protocol
//! or engine change (the block rides in the assistant text), so what a chart
//! showed is in the session's log, its summaries and what a helper hands
//! back, number for number. The app draws it (`app/src/term/chart.rs`); what
//! goes to a program that does not know the block goes as [`markdown`].
//!
//! Small slips of the JSON are read as what they plainly mean ([`read`]). A
//! block that cannot be read stays visible as text: nothing is dropped.
//!
//! The `generative-ui` built-in skill teaches the model the schema.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The fence tag that marks a generative-UI block: ```teumi-ui
pub const FENCE_TAG: &str = "teumi-ui";
/// The tag before the rename: still parsed, so old transcripts and a model
/// that follows an old prompt keep rendering natively.
pub const LEGACY_FENCE_TAG: &str = "modron-ui";

/// One widget: a form the user fills (GUI submits the values as the next
/// message), a data table, or a chart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GenUi {
    Form {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submit_label: Option<String>,
        fields: Vec<GenField>,
    },
    Table {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Chart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        kind: ChartKind,
        points: Vec<GenPoint>,
    },
}

/// One form field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenField {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub kind: GenFieldKind,
    /// Options for `select` fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenFieldKind {
    #[default]
    Text,
    Number,
    Select,
    Check,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    Bar,
    Line,
    Pie,
}

/// One labeled data point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GenPoint {
    pub label: String,
    pub value: f64,
}

/// A piece of an assistant answer: plain text or one parsed widget.
#[derive(Clone, Debug, PartialEq)]
pub enum GenSegment {
    Text(String),
    Ui(GenUi),
}

/// The widgets in the body of a block; `None` when any of it cannot be read.
///
/// Read as meant, never guessed: a number where a text goes (a cell, a
/// label) is its text, a value in quotes is its number, `donut` is a `pie`, a
/// comma too many is left out, and one block may hold several widgets.
pub fn read(body: &str) -> Option<Vec<GenUi>> {
    let values = |text: &str| {
        serde_json::Deserializer::from_str(text)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .ok()
    };
    let found = values(body).or_else(|| values(&without_spare_commas(body)))?;
    let mut out = Vec::new();
    for value in found {
        match value {
            Value::Array(items) => {
                for item in &items {
                    out.push(widget(item)?);
                }
            }
            value => out.push(widget(&value)?),
        }
    }
    (!out.is_empty()).then_some(out)
}

fn widget(value: &Value) -> Option<GenUi> {
    let title = value.get("title").and_then(text);
    let kind = value["type"].as_str()?;
    match kind {
        "table" => {
            let rows = value["rows"].as_array()?.iter();
            let row = |row: &Value| row.as_array()?.iter().map(cell).collect();
            Some(GenUi::Table {
                title,
                columns: value["columns"]
                    .as_array()?
                    .iter()
                    .map(cell)
                    .collect::<Option<_>>()?,
                rows: rows.map(row).collect::<Option<_>>()?,
            })
        }
        "form" => {
            let fields = value["fields"].as_array()?.iter();
            Some(GenUi::Form {
                title: title.unwrap_or_default(),
                submit_label: value.get("submit_label").and_then(text),
                fields: fields.map(field).collect::<Option<_>>()?,
            })
        }
        // `{"type": "bar"}` says what `{"type": "chart", "kind": "bar"}` does.
        _ => {
            let kind = match kind {
                "chart" => value["kind"].as_str()?,
                kind => kind,
            };
            let points = value["points"].as_array()?.iter();
            let point = |point: &Value| {
                Some(GenPoint {
                    label: cell(point.get("label")?)?,
                    value: value_of(&point["value"])?,
                })
            };
            Some(GenUi::Chart {
                title,
                kind: match kind {
                    "bar" | "column" => ChartKind::Bar,
                    "line" | "area" => ChartKind::Line,
                    "pie" | "donut" | "doughnut" => ChartKind::Pie,
                    _ => return None,
                },
                points: points.map(point).collect::<Option<_>>()?,
            })
        }
    }
}

fn field(value: &Value) -> Option<GenField> {
    let options: Vec<String> = match value.get("options") {
        Some(options) => {
            let options = options.as_array()?.iter();
            options.map(cell).collect::<Option<_>>()?
        }
        None => Vec::new(),
    };
    let label = value.get("label").and_then(text);
    let name = value.get("name").and_then(text).or_else(|| label.clone())?;
    let kind = match value["kind"].as_str() {
        Some("text" | "string") => GenFieldKind::Text,
        Some("number" | "integer") => GenFieldKind::Number,
        Some("select" | "choice" | "radio") => GenFieldKind::Select,
        Some("check" | "checkbox" | "boolean") => GenFieldKind::Check,
        None if !options.is_empty() => GenFieldKind::Select,
        None => GenFieldKind::Text,
        Some(_) => return None,
    };
    Some(GenField {
        name,
        label,
        kind,
        options,
        placeholder: value.get("placeholder").and_then(text),
    })
}

/// A cell's text: a number, yes or no, or nothing are texts too.
fn cell(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some(String::new()),
        Value::Array(_) | Value::Object(_) => None,
        value => text(value),
    }
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(yes) => Some(if *yes { "yes" } else { "no" }.into()),
        _ => None,
    }
}

fn value_of(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => text.trim().parse().ok().filter(|v: &f64| v.is_finite()),
        value => value.as_f64(),
    }
}

/// `text` without the commas that stand before a `]` or `}`.
fn without_spare_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut quoted, mut escaped) = (false, false);
    for c in text.chars() {
        if quoted {
            quoted = c != '"' || escaped;
            escaped = c == '\\' && !escaped;
        } else if c == '"' {
            quoted = true;
        } else if matches!(c, ']' | '}') {
            let kept = out.trim_end();
            if let Some(kept) = kept.strip_suffix(',') {
                out.truncate(kept.len());
            }
        }
        out.push(c);
    }
    out
}

/// A block in an answer: where its fence starts, its body, and what follows.
struct Fence<'a> {
    at: usize,
    body: &'a str,
    /// `None` while the block has no end.
    after: Option<&'a str>,
}

/// The first block of `text`. The fence may be indented, as in a list.
fn next_fence(text: &str) -> Option<Fence<'_>> {
    let mut offset = 0;
    let mut open: Option<(usize, usize)> = None;
    // Inside another block, a fence is that block's text.
    let mut other = false;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let Some(info) = line.trim().strip_prefix("```") else {
            continue;
        };
        let info = info.trim_start_matches('`').trim();
        if info.contains('`') {
            continue; // code within a line
        }
        match open {
            Some((at, body)) if info.is_empty() => {
                return Some(Fence {
                    at,
                    body: &text[body..start],
                    after: Some(&text[offset..]),
                });
            }
            Some(_) => {}
            None if other => other = !info.is_empty(),
            None if info == FENCE_TAG || info == LEGACY_FENCE_TAG => open = Some((start, offset)),
            None => other = true,
        }
    }
    open.map(|(at, body)| Fence {
        at,
        body: &text[body..],
        after: None,
    })
}

/// Where a block starts that has not arrived whole, in text that is still
/// arriving. A client shows what is before it, not half of its data.
pub fn unfinished(text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(fence) = next_fence(&text[from..]) {
        match fence.after {
            Some(after) => from = text.len() - after.len(),
            None => return Some(from + fence.at),
        }
    }
    None
}

/// Split an assistant answer into text segments and parsed widgets. A block
/// that cannot be read stays as text, fence and all (the model sees its own
/// output next turn and can fix the JSON).
pub fn split_generative_ui(text: &str) -> Vec<GenSegment> {
    let mut segments = Vec::new();
    let mut rest = text;
    let say = |segments: &mut Vec<GenSegment>, text: &str| {
        let text = text.trim_matches('\n');
        if !text.trim().is_empty() {
            segments.push(GenSegment::Text(text.to_string()));
        }
    };
    while let Some(fence) = next_fence(rest) {
        say(&mut segments, &rest[..fence.at]);
        match read(fence.body) {
            Some(found) => segments.extend(found.into_iter().map(GenSegment::Ui)),
            None => {
                let end = fence
                    .after
                    .map_or(rest.len(), |after| rest.len() - after.len());
                say(&mut segments, &rest[fence.at..end]);
            }
        }
        rest = fence.after.unwrap_or_default();
    }
    say(&mut segments, rest);
    segments
}

/// A number as a person writes it: `1,234.5`, `42`, `0.034`. It keeps what
/// tells values apart: two places, three digits below one.
pub fn number(value: f64) -> String {
    let size = value.abs();
    let places = match size {
        v if v == v.trunc() => 0,
        v if v >= 1.0 => 2,
        v => 3 + (-v.log10()).floor().clamp(0.0, 9.0) as usize,
    };
    let text = format!("{size:.places$}");
    let (whole, part) = text.split_once('.').unwrap_or((&text, ""));
    let mut out = String::new();
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && (whole.len() - at) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    let part = part.trim_end_matches('0');
    if !part.is_empty() {
        out.push('.');
        out.push_str(part);
    }
    if value < 0.0 && out != "0" {
        out.insert(0, '\u{2212}');
    }
    out
}

/// The ends of a line chart's scale: round like its middle, and from zero
/// unless the values are far from it.
pub fn scale(values: &[f64]) -> (f64, f64) {
    let high = values.iter().copied().fold(f64::MIN, f64::max);
    let low = values.iter().copied().fold(f64::MAX, f64::min);
    let low = if low > 0.0 && low < high * 0.6 {
        0.0
    } else {
        low
    };
    let least = ((high - low) / 2.0).max(high.abs().max(1.0) * 1e-6);
    let mut unit = 10f64.powf(least.log10().floor());
    loop {
        for step in [1.0, 2.0, 2.5, 5.0].map(|n| n * unit) {
            let from = (low / step).floor() * step;
            if from + 2.0 * step >= high - step * 1e-9 {
                return (from, from + 2.0 * step);
            }
        }
        unit *= 10.0;
    }
}

/// What part of the whole each point is, in percent, when they can be parts.
pub fn percents(points: &[GenPoint]) -> Option<Vec<f64>> {
    let total: f64 = points.iter().map(|p| p.value).sum();
    let parts = total > 0.0 && points.iter().all(|p| p.value >= 0.0);
    parts.then(|| points.iter().map(|p| p.value / total * 100.0).collect())
}

/// A bar of `share` (0 to 1) of `cols` columns, to an eighth of one.
pub fn bar(share: f64, cols: usize) -> String {
    let eighths = (share.clamp(0.0, 1.0) * cols as f64 * 8.0).round() as usize;
    let eighths = if share > 0.0 { eighths.max(1) } else { 0 };
    let mut out = "\u{2588}".repeat(eighths / 8);
    if let Some(last) = (eighths % 8).checked_sub(1) {
        let parts = [
            '\u{258f}', '\u{258e}', '\u{258d}', '\u{258c}', '\u{258b}', '\u{258a}', '\u{2589}',
        ];
        out.push(parts[last]);
    }
    out
}

/// `ui` as markdown, for a file and for a program that does not draw the
/// block: every name and number that it holds, none of its JSON.
pub fn markdown(ui: &GenUi) -> String {
    let cell = |text: &str| text.replace('|', "\\|").replace('\n', " ");
    let row = |cells: Vec<String>| format!("| {} |\n", cells.join(" | "));
    let mut out = String::new();
    let title = match ui {
        GenUi::Form { title, .. } => Some(title),
        GenUi::Table { title, .. } | GenUi::Chart { title, .. } => title.as_ref(),
    };
    if let Some(title) = title.filter(|title| !title.is_empty()) {
        out.push_str(&format!("**{}**\n\n", title.replace('\n', " ")));
    }
    match ui {
        GenUi::Table { columns, rows, .. } => {
            let wide = rows
                .iter()
                .map(Vec::len)
                .max()
                .unwrap_or(0)
                .max(columns.len());
            let line = |cells: &[String]| {
                let cells = (0..wide).map(|i| cells.get(i).map_or(String::new(), |c| cell(c)));
                row(cells.collect())
            };
            out.push_str(&line(columns));
            out.push_str(&format!("|{}\n", "---|".repeat(wide.max(1))));
            rows.iter().for_each(|cells| out.push_str(&line(cells)));
        }
        GenUi::Chart { kind, points, .. } => {
            let shares = percents(points).filter(|_| *kind == ChartKind::Pie);
            out.push_str(if shares.is_some() {
                "| | | |\n|---|---:|---:|\n"
            } else {
                "| | |\n|---|---:|\n"
            });
            for (at, point) in points.iter().enumerate() {
                let mut cells = vec![cell(&point.label), number(point.value)];
                if let Some(shares) = &shares {
                    cells.push(format!("{:.0}%", shares[at]));
                }
                out.push_str(&row(cells));
            }
        }
        GenUi::Form { fields, .. } => {
            for field in fields {
                let more = match field.kind {
                    GenFieldKind::Select => field.options.join(", "),
                    GenFieldKind::Check => "yes or no".into(),
                    _ => field.placeholder.clone().unwrap_or_default(),
                };
                let more = if more.is_empty() {
                    more
                } else {
                    format!(": {more}")
                };
                out.push_str(&format!("- {}{more}\n", field_label(field)));
            }
        }
    }
    out.trim_end().to_string()
}

/// `text` with each block as [`markdown`].
pub fn plain(text: &str) -> String {
    let segments = split_generative_ui(text);
    if !segments.iter().any(|s| matches!(s, GenSegment::Ui(_))) {
        return text.to_string();
    }
    let parts: Vec<String> = segments
        .iter()
        .map(|segment| match segment {
            GenSegment::Text(text) => text.clone(),
            GenSegment::Ui(ui) => markdown(ui),
        })
        .collect();
    parts.join("\n\n")
}

/// [`plain`] for an answer that arrives piece by piece: each block is held
/// back until it is whole, and all other text goes on as it comes.
#[derive(Debug, Default)]
pub struct PlainStream {
    /// What was not passed on yet: a line that may be a fence, or a block.
    held: String,
    /// The current line was passed on in part, so it is no fence.
    begun: bool,
    /// Inside a block of these; inside another code block.
    block: bool,
    other: bool,
}

impl PlainStream {
    /// What can be passed on now that `piece` has come.
    pub fn push(&mut self, piece: &str) -> String {
        let mut out = String::new();
        for part in piece.split_inclusive('\n') {
            let ends = part.ends_with('\n');
            if self.begun {
                out.push_str(part);
                self.begun = !ends;
                continue;
            }
            self.held.push_str(part);
            let line_at = self
                .held
                .trim_end_matches('\n')
                .rfind('\n')
                .map_or(0, |at| at + 1);
            let line = self.held[line_at..].trim();
            if ends {
                self.line_ended(line_at, &mut out);
            } else if !self.block && !"```".starts_with(line) && !line.starts_with("```") {
                out.push_str(&std::mem::take(&mut self.held));
                self.begun = true;
            }
        }
        out
    }

    fn line_ended(&mut self, line_at: usize, out: &mut String) {
        let info = self.held[line_at..].trim().strip_prefix("```");
        let info = info.map(|info| info.trim_start_matches('`').trim());
        let info = info.filter(|info| !info.contains('`'));
        match info {
            Some("") if self.block => {
                out.push_str(&plain(self.held.trim_end_matches('\n')));
                out.push('\n');
                self.held.clear();
                self.block = false;
            }
            _ if self.block => {}
            Some(FENCE_TAG | LEGACY_FENCE_TAG) if !self.other => self.block = true,
            info => {
                if let Some(info) = info {
                    self.other = !self.other || !info.is_empty();
                }
                out.push_str(&std::mem::take(&mut self.held));
            }
        }
    }

    /// The rest, when the message is over.
    pub fn finish(&mut self) -> String {
        plain(&std::mem::take(self).held)
    }
}

/// ASCII rendering for text surfaces (the TUI): aligned tables, horizontal
/// bars, checkable field lists. One string per display line.
pub fn render_ascii(ui: &GenUi) -> Vec<String> {
    match ui {
        GenUi::Table {
            title,
            columns,
            rows,
        } => {
            let mut out = Vec::new();
            if let Some(title) = title {
                out.push(title.clone());
            }
            let widths: Vec<usize> = columns
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    let widest = rows
                        .iter()
                        .map(|row| row.get(i).map(|c| c.chars().count()).unwrap_or(0))
                        .max()
                        .unwrap_or(0);
                    col.chars().count().max(widest).max(3)
                })
                .collect();
            let header: Vec<String> = columns
                .iter()
                .enumerate()
                .map(|(i, col)| pad(col, widths[i]))
                .collect();
            out.push(header.join(" | "));
            out.push(
                widths
                    .iter()
                    .map(|w| "-".repeat(*w))
                    .collect::<Vec<_>>()
                    .join("-+-"),
            );
            for row in rows {
                let cells: Vec<String> = columns
                    .iter()
                    .enumerate()
                    .map(|(i, _)| pad(row.get(i).map(String::as_str).unwrap_or(""), widths[i]))
                    .collect();
                out.push(cells.join(" | "));
            }
            out
        }
        GenUi::Chart {
            title,
            kind,
            points,
        } => {
            let mut out = Vec::new();
            if let Some(title) = title {
                out.push(title.clone());
            }
            let max = points
                .iter()
                .map(|p| p.value.abs())
                .fold(0.0_f64, f64::max)
                .max(1.0);
            let total: f64 = points.iter().map(|p| p.value).sum();
            for p in points {
                let n = ((p.value.abs() / max) * 32.0).round() as usize;
                let bar = "#".repeat(n.max(if p.value != 0.0 { 1 } else { 0 }));
                match kind {
                    ChartKind::Pie => {
                        let pct = if total > 0.0 {
                            format!(" {:.0}%", (p.value / total) * 100.0)
                        } else {
                            String::new()
                        };
                        out.push(format!("{:<12} | {bar}{pct}", p.label));
                    }
                    _ => out.push(format!("{:<12} | {bar} {}", p.label, p.value)),
                }
            }
            if kind == &ChartKind::Line {
                out.push("(line data drawn as bars)".into());
            }
            out
        }
        GenUi::Form { title, fields, .. } => {
            let mut out = Vec::new();
            out.push(title.clone());
            for field in fields {
                match field.kind {
                    GenFieldKind::Check => {
                        out.push(format!("[ ] {}", field_label(field)));
                    }
                    GenFieldKind::Select if !field.options.is_empty() => {
                        out.push(format!(
                            "[ ] {}: {}",
                            field_label(field),
                            field.options.join("/")
                        ));
                    }
                    _ => out.push(format!("[ ] {} ({:?})", field_label(field), field.kind)),
                }
            }
            out.push("(answer in chat with one `name: value` per field)".into());
            out
        }
    }
}

/// What a field is called.
pub fn field_label(field: &GenField) -> String {
    field.label.clone().unwrap_or_else(|| field.name.clone())
}

fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_form_table_chart() {
        let form: GenUi = serde_json::from_value(json!({
            "type": "form",
            "title": "Ship it?",
            "fields": [
                {"name": "env", "label": "Environment", "kind": "select", "options": ["dev", "prod"]},
                {"name": "note", "kind": "text"}
            ]
        }))
        .unwrap();
        assert!(matches!(form, GenUi::Form { ref title, .. } if title == "Ship it?"));

        let table: GenUi = serde_json::from_value(json!({
            "type": "table",
            "title": "deps",
            "columns": ["crate", "version"],
            "rows": [["serde", "1"]]
        }))
        .unwrap();
        assert!(matches!(table, GenUi::Table { .. }));

        let chart: GenUi = serde_json::from_value(json!({
            "type": "chart", "kind": "bar",
            "points": [{"label": "a", "value": 3.0}]
        }))
        .unwrap();
        assert!(matches!(
            chart,
            GenUi::Chart {
                kind: ChartKind::Bar,
                ..
            }
        ));
    }

    #[test]
    fn splits_text_and_blocks() {
        let text = "before\n```teumi-ui\n{\"type\":\"table\",\"columns\":[\"a\"],\"rows\":[[\"1\"]]}\n```\nafter";
        let segments = split_generative_ui(text);
        assert_eq!(segments.len(), 3);
        assert!(matches!(&segments[0], GenSegment::Text(t) if t == "before"));
        assert!(matches!(&segments[1], GenSegment::Ui(GenUi::Table { .. })));
        assert!(matches!(&segments[2], GenSegment::Text(t) if t == "after"));
    }

    #[test]
    fn the_old_modron_ui_fence_still_renders() {
        let block = "{\"type\":\"table\",\"columns\":[\"a\"],\"rows\":[[\"1\"]]}";
        let old = format!("x\n```modron-ui\n{block}\n```\ny");
        let segments = split_generative_ui(&old);
        assert_eq!(segments.len(), 3, "{segments:?}");
        assert!(matches!(&segments[1], GenSegment::Ui(GenUi::Table { .. })));
        // Both tags in one answer come out in order.
        let mixed = format!("```modron-ui\n{block}\n```\n```teumi-ui\n{block}\n```");
        let segments = split_generative_ui(&mixed);
        let uis = segments
            .iter()
            .filter(|s| matches!(s, GenSegment::Ui(_)))
            .count();
        assert_eq!(uis, 2, "{segments:?}");
    }

    #[test]
    fn malformed_blocks_stay_visible_as_text() {
        let text = "```teumi-ui\n{not json}\n```";
        let segments = split_generative_ui(text);
        assert_eq!(segments.len(), 1);
        assert!(matches!(&segments[0], GenSegment::Text(t) if t.contains("{not json}")));
    }

    fn uis(text: &str) -> Vec<GenUi> {
        split_generative_ui(text)
            .into_iter()
            .filter_map(|segment| match segment {
                GenSegment::Ui(ui) => Some(ui),
                GenSegment::Text(_) => None,
            })
            .collect()
    }

    fn block(body: &str) -> String {
        format!("```teumi-ui\n{body}\n```")
    }

    #[test]
    fn small_slips_are_read_as_what_they_mean() {
        let table = uis(&block(
            r#"{"type":"table","columns":["Crate",2026],"rows":[["core",48210],["cli",0.5],[true,null]]}"#,
        ));
        assert_eq!(
            table,
            [GenUi::Table {
                title: None,
                columns: vec!["Crate".into(), "2026".into()],
                rows: vec![
                    vec!["core".into(), "48210".into()],
                    vec!["cli".into(), "0.5".into()],
                    vec!["yes".into(), String::new()],
                ],
            }]
        );
        let donut =
            r#"{"type":"donut","points":[{"label":2025,"value":"12"},{"label":"b","value":7},]}"#;
        let points = vec![
            GenPoint {
                label: "2025".into(),
                value: 12.0,
            },
            GenPoint {
                label: "b".into(),
                value: 7.0,
            },
        ];
        let chart = GenUi::Chart {
            title: None,
            kind: ChartKind::Pie,
            points,
        };
        assert_eq!(uis(&block(donut)), [chart]);
        // Two in one block, one after the other or in a list.
        assert_eq!(uis(&block(&format!("{donut}\n{donut}"))).len(), 2);
        assert_eq!(uis(&block(&format!("[{donut},{donut}]"))).len(), 2);
        // A comma in a text stays there.
        let quoted = r#"{"type":"table","columns":["a, ]"],"rows":[["\",}"],]}"#;
        let GenUi::Table { columns, rows, .. } = &uis(&block(quoted))[0] else {
            panic!("a table")
        };
        assert_eq!((columns[0].as_str(), rows[0][0].as_str()), ("a, ]", "\",}"));
        let form = uis(&block(
            r#"{"type":"form","fields":[{"name":"env","options":["dev",2]},{"label":"Why"}]}"#,
        ));
        let GenUi::Form { title, fields, .. } = &form[0] else {
            panic!("a form")
        };
        assert_eq!((title.as_str(), fields[0].kind), ("", GenFieldKind::Select));
        assert_eq!(
            (fields[1].name.as_str(), fields[1].kind),
            ("Why", GenFieldKind::Text)
        );
    }

    #[test]
    fn what_cannot_be_read_is_shown_and_nothing_is_guessed() {
        for body in [
            r#"{"type":"chart","kind":"bar","points":[{"label":"a","value":"about 12"}]}"#,
            r#"{"type":"chart","kind":"radar","points":[]}"#,
            r#"{"type":"table","columns":["a"],"rows":[[{"b":1}]]}"#,
            r#"{"type":"form","fields":[{"name":"a","kind":"slider"}]}"#,
            "{}",
            "",
        ] {
            let text = block(body);
            assert_eq!(
                split_generative_ui(&text),
                [GenSegment::Text(text.clone())],
                "{body}"
            );
        }
    }

    #[test]
    fn a_block_in_a_list_is_drawn_and_one_that_is_shown_as_code_is_not() {
        let bar = r#"{"type":"chart","kind":"bar","points":[{"label":"a","value":1}]}"#;
        let listed = format!("1. So:\n\n   ```teumi-ui\n   {bar}\n   ```\n\n2. Next.");
        let segments = split_generative_ui(&listed);
        assert!(matches!(&segments[1], GenSegment::Ui(_)), "{segments:?}");
        assert_eq!(segments[2], GenSegment::Text("2. Next.".into()));
        let quoted = format!("````markdown\n```teumi-ui\n{bar}\n````");
        assert_eq!(uis(&quoted), []);
        assert_eq!(uis(&format!("Use ```x``` here.\n{}", block(bar))).len(), 1);
    }

    #[test]
    fn a_block_that_ends_with_the_answer_is_drawn_and_one_that_arrives_waits() {
        let bar = r#"{"type":"chart","kind":"bar","points":[{"label":"a","value":1}]}"#;
        assert_eq!(uis(&format!("```teumi-ui\n{bar}")).len(), 1);
        let whole = format!("a\n{}\nb\n", block(bar));
        assert_eq!(unfinished(&whole), None);
        let half = format!("{whole}```teumi-ui\n{{\"type\"");
        assert_eq!(unfinished(&half), Some(whole.len()));
    }

    #[test]
    fn numbers_read_as_people_write_them_and_stay_apart() {
        for (value, text) in [
            (1234567.0, "1,234,567"),
            (1234.5, "1,234.5"),
            (42.0, "42"),
            (12.34, "12.34"),
            (0.034, "0.034"),
            (0.0004, "0.0004"),
            (1.0 / 3.0, "0.333"),
            (-5.5, "\u{2212}5.5"),
            (99.996, "100"),
            (0.0, "0"),
        ] {
            assert_eq!(number(value), text);
        }
    }

    #[test]
    fn a_stream_holds_back_a_block_only_and_loses_nothing() {
        let bar = r#"{"type":"bar","points":[{"label":"a","value":1}]}"#;
        let drawn = "| | |\n|---|---:|\n| a | 1 |";
        let text = format!(
            "One `x`\n```rust\nlet a = 1;\n```\n  so:\n```teumi-ui\n{bar}\n```\nand\n```teumi-ui\n{{no}}\n```\nend``"
        );
        let told = text.replace(&block(bar), drawn);
        for size in [1, 2, 3, 7, 50, 1000] {
            let mut stream = PlainStream::default();
            let chars: Vec<char> = text.chars().collect();
            let mut out = String::new();
            for piece in chars.chunks(size) {
                out.push_str(&stream.push(&piece.iter().collect::<String>()));
                assert!(!out.contains("\"type\""), "{out}");
            }
            out.push_str(&stream.finish());
            assert_eq!(out, told, "in pieces of {size}");
        }
        let mut stream = PlainStream::default();
        assert_eq!(stream.push("word"), "word", "it waits for no line end");
        assert_eq!(stream.push(&format!("\n```teumi-ui\n{bar}")), "\n");
        assert_eq!(
            stream.finish(),
            drawn,
            "the end of the answer ends the block"
        );
    }

    #[test]
    fn a_scale_has_round_ends_and_a_round_middle() {
        assert_eq!(scale(&[0.0, 9.3]), (0.0, 10.0));
        assert_eq!(scale(&[10.0, 40.0]), (0.0, 40.0));
        assert_eq!(scale(&[95.0, 100.0]), (95.0, 100.0));
        for (low, high) in [
            (7.0, 7.0),
            (0.0, 0.0),
            (-3.0, 12.0),
            (0.001, 0.0042),
            (1e9, 3e9),
        ] {
            let (from, to) = scale(&[low, high]);
            assert!(
                from <= low && to >= high && to > from,
                "{low}..{high}: {from}..{to}"
            );
        }
    }

    #[test]
    fn markdown_holds_every_name_and_number() {
        let text = format!(
            "Look:\n{}\nand\n{}",
            block(
                r#"{"type":"pie","title":"Tokens","points":[{"label":"a|b","value":3},{"label":"c","value":1}]}"#
            ),
            block(r#"{"type":"table","columns":["a"],"rows":[["1","2"]]}"#),
        );
        assert_eq!(
            plain(&text),
            "Look:\n\n**Tokens**\n\n| | | |\n|---|---:|---:|\n| a\\|b | 3 | 75% |\n| c | 1 | 25% |\n\n\
             and\n\n| a |  |\n|---|---|\n| 1 | 2 |"
        );
        let form = r#"{"type":"form","title":"Deploy","fields":[{"name":"env","options":["dev","prod"]},{"name":"tell","kind":"check"}]}"#;
        assert_eq!(
            plain(&block(form)),
            "**Deploy**\n\n- env: dev, prod\n- tell: yes or no"
        );
        assert_eq!(plain("no block\n"), "no block\n");
    }

    #[test]
    fn unterminated_block_keeps_as_text() {
        let segments = split_generative_ui("```teumi-ui\n{\"type\":");
        assert_eq!(segments.len(), 1);
        assert!(matches!(&segments[0], GenSegment::Text(_)));
    }

    #[test]
    fn ascii_table_aligns_columns() {
        let ui = GenUi::Table {
            title: Some("t".into()),
            columns: vec!["crate".into(), "v".into()],
            rows: vec![vec!["serde".into(), "1.0".into()]],
        };
        let lines = render_ascii(&ui);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "t", "title first");
        assert!(lines[1].starts_with("crate | v  "));
        assert!(
            lines[2].contains("-+-") && lines[2].len() == 11,
            "separator: {:?}",
            lines[2]
        );
        assert!(lines[3].starts_with("serde | 1.0"));
    }

    #[test]
    fn ascii_chart_draws_bars_and_pie_percent() {
        let bar = GenUi::Chart {
            title: None,
            kind: ChartKind::Bar,
            points: vec![
                GenPoint {
                    label: "big".into(),
                    value: 8.0,
                },
                GenPoint {
                    label: "small".into(),
                    value: 2.0,
                },
            ],
        };
        let lines = render_ascii(&bar);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("########"));
        assert!(lines[1].contains("##"));

        let pie = GenUi::Chart {
            title: None,
            kind: ChartKind::Pie,
            points: vec![
                GenPoint {
                    label: "a".into(),
                    value: 1.0,
                },
                GenPoint {
                    label: "b".into(),
                    value: 1.0,
                },
            ],
        };
        let lines = render_ascii(&pie);
        assert!(lines[0].contains("50%"));
        assert!(lines[1].contains("50%"));
    }

    #[test]
    fn ascii_form_lists_fields() {
        let ui = GenUi::Form {
            title: "Deploy".into(),
            submit_label: Some("ship it".into()),
            fields: vec![
                GenField {
                    name: "env".into(),
                    label: Some("Env".into()),
                    kind: GenFieldKind::Select,
                    options: vec!["dev".into(), "prod".into()],
                    placeholder: None,
                },
                GenField {
                    name: "note".into(),
                    label: None,
                    kind: GenFieldKind::Text,
                    options: vec![],
                    placeholder: None,
                },
            ],
        };
        let lines = render_ascii(&ui);
        assert_eq!(lines[0], "Deploy");
        assert!(lines[1].contains("[ ] Env: dev/prod"));
        assert!(lines[2].contains("[ ] note (Text)"));
        assert!(lines[3].contains("answer in chat"));
    }
}
