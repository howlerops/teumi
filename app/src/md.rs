//! Markdown in the terminal transcript: assistant text is split into visual
//! lines, each with its kind (heading, body, code, table) and its inline
//! spans (bold, italic, code), so `###`, `**` and raw table pipes never show
//! as typed. The web draws its own prose and code blocks (`ui_chat`).
//!
//! The parse is deliberately small: ATX headings, fenced code, pipe tables,
//! bullet lists, block quotes, rules and the three inline marks. Anything it
//! does not recognise stays as written.

/// How a span of a line is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Plain,
    Bold,
    Italic,
    Code,
}

/// One run of text in one look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub kind: SpanKind,
    pub text: String,
}

impl Span {
    pub fn new(kind: SpanKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }
}

/// What a visual line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    /// Body text (paragraphs, list items, quotes, table cells).
    Body,
    /// A heading (`#` .. `######`), its marks removed.
    Heading,
    /// A line inside a fenced code block, verbatim.
    Code,
    /// A table rule or a horizontal rule.
    Rule,
}

/// One visual line of rendered markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdLine {
    pub kind: LineKind,
    pub spans: Vec<Span>,
}

impl MdLine {
    fn new(kind: LineKind, spans: Vec<Span>) -> Self {
        Self { kind, spans }
    }

    /// The line's text with its marks removed.
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

/// Renders markdown `text` as visual lines.
pub fn render(text: &str) -> Vec<MdLine> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut index = 0;
    let mut fence: Option<String> = None;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        if let Some(open) = &fence {
            if trimmed.starts_with(open.as_str())
                && trimmed.trim_start_matches(['`', '~']).trim().is_empty()
            {
                fence = None;
            } else {
                out.push(MdLine::new(LineKind::Code, vec![Span::new(SpanKind::Code, line)]));
            }
            index += 1;
            continue;
        }
        if let Some(open) = fence_open(trimmed) {
            fence = Some(open);
            index += 1;
            continue;
        }
        if is_table_row(trimmed) {
            let start = index;
            while index < lines.len() && is_table_row(lines[index].trim_start()) {
                index += 1;
            }
            out.extend(table(&lines[start..index]));
            continue;
        }
        out.push(block_line(line));
        index += 1;
    }
    out
}

/// The fence a line opens (three or more backticks or tildes), if any.
fn fence_open(trimmed: &str) -> Option<String> {
    for mark in ['`', '~'] {
        let count = trimmed.chars().take_while(|c| *c == mark).count();
        if count >= 3 {
            return Some(mark.to_string().repeat(count));
        }
    }
    None
}

/// One line outside code and tables.
fn block_line(line: &str) -> MdLine {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        let title = trimmed[hashes..].trim().trim_end_matches('#').trim_end();
        let spans = inline(title)
            .into_iter()
            .map(|s| {
                Span::new(
                    if s.kind == SpanKind::Code { SpanKind::Code } else { SpanKind::Bold },
                    s.text,
                )
            })
            .collect();
        return MdLine::new(LineKind::Heading, spans);
    }
    if is_rule(trimmed) {
        return MdLine::new(
            LineKind::Rule,
            vec![Span::new(SpanKind::Plain, "\u{2500}".repeat(24))],
        );
    }
    let mut spans = Vec::new();
    let rest = if let Some(item) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        spans.push(Span::new(SpanKind::Plain, format!("{indent}\u{2022} ")));
        item
    } else if let Some(quote) =
        trimmed.strip_prefix("> ").or_else(|| (trimmed == ">").then_some(""))
    {
        spans.push(Span::new(SpanKind::Plain, format!("{indent}\u{2502} ")));
        quote
    } else {
        if !indent.is_empty() {
            spans.push(Span::new(SpanKind::Plain, indent));
        }
        trimmed
    };
    spans.extend(inline(rest));
    MdLine::new(LineKind::Body, merge(spans))
}

/// A thematic break: three or more of one of `-`, `*`, `_`, nothing else.
fn is_rule(trimmed: &str) -> bool {
    let marks: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    marks.len() >= 3 && ['-', '*', '_'].iter().any(|m| marks.iter().all(|c| c == m))
}

fn is_table_row(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.trim_end().len() > 1 && trimmed.trim_end().ends_with('|')
}

/// The cells of a table row, trimmed.
fn cells(row: &str) -> Vec<String> {
    let inner = row.trim().trim_start_matches('|').trim_end_matches('|');
    inner.split('|').map(|c| c.trim().to_string()).collect()
}

/// A delimiter row: every cell is dashes with optional colons.
fn is_delimiter(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.contains('-') && c.chars().all(|ch| ch == '-' || ch == ':')
        })
}

/// A pipe table with its columns aligned: cells padded to the widest in
/// their column, `│` between them, a `─┼─` rule under the header. The
/// header cells are bold.
fn table(rows: &[&str]) -> Vec<MdLine> {
    let parsed: Vec<Vec<String>> = rows.iter().map(|r| cells(r)).collect();
    let delimiter = parsed.get(1).is_some_and(|r| is_delimiter(r));
    let body: Vec<(usize, Vec<Vec<Span>>)> = parsed
        .iter()
        .enumerate()
        .filter(|(i, r)| !(delimiter && *i == 1) && !is_delimiter(r))
        .map(|(i, r)| (i, r.iter().map(|c| merge(inline(c))).collect()))
        .collect();
    let columns = body.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; columns];
    for (_, row) in &body {
        for (col, cell) in row.iter().enumerate() {
            let width = cell.iter().map(|s| s.text.chars().count()).sum::<usize>();
            widths[col] = widths[col].max(width);
        }
    }
    let mut out = Vec::new();
    for (i, row) in &body {
        let header = delimiter && *i == 0;
        let mut spans = Vec::new();
        for (col, width) in widths.iter().enumerate() {
            if col > 0 {
                spans.push(Span::new(SpanKind::Plain, " \u{2502} "));
            }
            let cell = row.get(col).cloned().unwrap_or_default();
            let used: usize = cell.iter().map(|s| s.text.chars().count()).sum();
            for span in cell {
                let kind =
                    if header && span.kind == SpanKind::Plain { SpanKind::Bold } else { span.kind };
                spans.push(Span::new(kind, span.text));
            }
            if col + 1 < widths.len() {
                spans.push(Span::new(SpanKind::Plain, " ".repeat(width - used)));
            }
        }
        out.push(MdLine::new(LineKind::Body, merge(spans)));
        if header {
            let rule = widths
                .iter()
                .map(|w| "\u{2500}".repeat(*w))
                .collect::<Vec<_>>()
                .join("\u{2500}\u{253c}\u{2500}");
            out.push(MdLine::new(LineKind::Rule, vec![Span::new(SpanKind::Plain, rule)]));
        }
    }
    out
}

/// The inline marks of one line: `**bold**` (and `__bold__`), `*italic*`,
/// `` `code` ``, and `[text](url)` links shown as their text. A mark with
/// no closing partner stays as typed.
pub fn inline(text: &str) -> Vec<Span> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<Span> = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    let flush = |plain: &mut String, out: &mut Vec<Span>| {
        if !plain.is_empty() {
            out.push(Span::new(SpanKind::Plain, std::mem::take(plain)));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            let ticks = chars[i..].iter().take_while(|ch| **ch == '`').count();
            if let Some(end) = find_run(&chars, i + ticks, '`', ticks) {
                flush(&mut plain, &mut out);
                let code: String = chars[i + ticks..end].iter().collect();
                out.push(Span::new(SpanKind::Code, code.trim().to_string()));
                i = end + ticks;
                continue;
            }
        }
        if (c == '*' || c == '_') && chars.get(i + 1) == Some(&c) {
            if let Some(end) = find_closing(&chars, i + 2, c, 2) {
                flush(&mut plain, &mut out);
                let inner: String = chars[i + 2..end].iter().collect();
                for span in inline(&inner) {
                    let kind =
                        if span.kind == SpanKind::Code { SpanKind::Code } else { SpanKind::Bold };
                    out.push(Span::new(kind, span.text));
                }
                i = end + 2;
                continue;
            }
        }
        if c == '*' && chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != '*') {
            if let Some(end) = find_closing(&chars, i + 1, '*', 1) {
                flush(&mut plain, &mut out);
                let inner: String = chars[i + 1..end].iter().collect();
                out.push(Span::new(SpanKind::Italic, inner));
                i = end + 1;
                continue;
            }
        }
        if c == '[' {
            if let Some((label, next)) = link(&chars, i) {
                plain.push_str(&label);
                i = next;
                continue;
            }
        }
        plain.push(c);
        i += 1;
    }
    flush(&mut plain, &mut out);
    out
}

/// The start of the next run of exactly `count` `mark`s at or after `from`.
fn find_run(chars: &[char], from: usize, mark: char, count: usize) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == mark {
            let run = chars[i..].iter().take_while(|ch| **ch == mark).count();
            if run == count {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// A closing run of `count` `mark`s after `from` that follows a non-space
/// character, with at least one character between.
fn find_closing(chars: &[char], from: usize, mark: char, count: usize) -> Option<usize> {
    let mut i = from + 1;
    while i + count <= chars.len() {
        if chars[i..i + count].iter().all(|ch| *ch == mark)
            && !chars[i - 1].is_whitespace()
            && chars.get(i + count) != Some(&mark)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// `[label](target)` at `start`: the label and the index after the `)`.
fn link(chars: &[char], start: usize) -> Option<(String, usize)> {
    let close = chars[start..].iter().position(|c| *c == ']')? + start;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = chars[close + 2..].iter().position(|c| *c == ')')? + close + 2;
    let label: String = chars[start + 1..close].iter().collect();
    (!label.is_empty()).then_some((label, end + 1))
}

/// Joins neighbouring spans of the same kind.
fn merge(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.kind == span.kind => last.text.push_str(&span.text),
            _ => out.push(span),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[MdLine]) -> Vec<String> {
        lines.iter().map(MdLine::text).collect()
    }

    #[test]
    fn headings_lose_their_marks_and_are_bold() {
        let lines = render("### Plan\nbody");
        assert_eq!(lines[0].kind, LineKind::Heading);
        assert_eq!(lines[0].spans, vec![Span::new(SpanKind::Bold, "Plan")]);
        assert_eq!(lines[1].kind, LineKind::Body);
    }

    #[test]
    fn inline_marks_become_spans() {
        assert_eq!(
            inline("run **cargo test** then `fmt` and *check*"),
            vec![
                Span::new(SpanKind::Plain, "run "),
                Span::new(SpanKind::Bold, "cargo test"),
                Span::new(SpanKind::Plain, " then "),
                Span::new(SpanKind::Code, "fmt"),
                Span::new(SpanKind::Plain, " and "),
                Span::new(SpanKind::Italic, "check"),
            ]
        );
    }

    #[test]
    fn unclosed_marks_and_lone_stars_stay_as_typed() {
        assert_eq!(texts(&render("2 * 3 = 6, a **b")), vec!["2 * 3 = 6, a **b"]);
        assert_eq!(texts(&render("snake_case_name")), vec!["snake_case_name"]);
    }

    #[test]
    fn links_show_their_text() {
        assert_eq!(
            texts(&render("see [the docs](https://example.com) now")),
            vec!["see the docs now"]
        );
    }

    #[test]
    fn fenced_code_is_verbatim_without_fences() {
        let lines = render("before\n```rust\nlet **x** = 1;\n```\nafter");
        assert_eq!(texts(&lines), vec!["before", "let **x** = 1;", "after"]);
        assert_eq!(lines[1].kind, LineKind::Code);
    }

    #[test]
    fn tables_are_aligned_with_a_header_rule() {
        let lines = render("| Name | Size |\n|---|---:|\n| a | 10 KB |\n| longer | 1 |");
        let rule = format!("{}\u{253c}{}", "\u{2500}".repeat(7), "\u{2500}".repeat(6));
        assert_eq!(
            texts(&lines),
            ["Name   \u{2502} Size", rule.as_str(), "a      \u{2502} 10 KB", "longer \u{2502} 1",]
        );
        assert_eq!(lines[0].spans[0].kind, SpanKind::Bold);
        assert_eq!(lines[1].kind, LineKind::Rule);
    }

    #[test]
    fn bullets_and_quotes_get_their_marks() {
        assert_eq!(
            texts(&render("- one\n  * two\n> said")),
            vec!["\u{2022} one", "  \u{2022} two", "\u{2502} said"]
        );
    }

    #[test]
    fn a_rule_is_a_line() {
        let lines = render("---");
        assert_eq!(lines[0].kind, LineKind::Rule);
    }
}
