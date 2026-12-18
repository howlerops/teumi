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

/// Renders markdown `text` as visual lines, unwrapped.
pub fn render(text: &str) -> Vec<MdLine> {
    render_width(text, usize::MAX)
}

/// Renders markdown `text` as visual lines no wider than `width` columns:
/// paragraphs, list items (hanging under their marker), quotes and headings
/// are word-wrapped, code lines are cut, and tables wrap their cells (or
/// become one `Header: value` block per row when the columns cannot fit).
pub fn render_width(text: &str, width: usize) -> Vec<MdLine> {
    let width = width.max(1);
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
                for part in cut(line, width) {
                    out.push(MdLine::new(LineKind::Code, vec![Span::new(SpanKind::Code, part)]));
                }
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
            out.extend(table(&lines[start..index], width));
            continue;
        }
        out.extend(block_line(line, width));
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

/// A line cut into pieces of at most `width` characters.
fn cut(line: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= width {
        return vec![line.to_string()];
    }
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

/// The marker of a numbered list item (`12. ` or `3) `) at the start of
/// `trimmed`, with the item's text after it.
fn numbered(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let rest = &trimmed[digits..];
    let mark = rest.chars().next().filter(|c| *c == '.' || *c == ')')?;
    let body = rest[mark.len_utf8()..].strip_prefix(' ')?;
    Some((&trimmed[..digits + 1], body))
}

/// One line outside code and tables, wrapped to `width`.
fn block_line(line: &str, width: usize) -> Vec<MdLine> {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        let title = trimmed[hashes..].trim().trim_end_matches('#').trim_end();
        let spans: Vec<Span> = inline(title)
            .into_iter()
            .map(|s| {
                Span::new(
                    if s.kind == SpanKind::Code { SpanKind::Code } else { SpanKind::Bold },
                    s.text,
                )
            })
            .collect();
        return wrap_spans(&spans, width)
            .into_iter()
            .map(|l| MdLine::new(LineKind::Heading, l))
            .collect();
    }
    if is_rule(trimmed) {
        return vec![MdLine::new(
            LineKind::Rule,
            vec![Span::new(SpanKind::Plain, "\u{2500}".repeat(24.min(width)))],
        )];
    }
    // `first` leads the first visual line, `hang` every later one.
    let (first, hang, rest) = if let Some(item) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        (format!("{indent}\u{2022} "), " ".repeat(indent.chars().count() + 2), item)
    } else if let Some((mark, item)) = numbered(trimmed) {
        let first = format!("{indent}{mark} ");
        let hang = " ".repeat(first.chars().count());
        (first, hang, item)
    } else if let Some(quote) =
        trimmed.strip_prefix("> ").or_else(|| (trimmed == ">").then_some(""))
    {
        let lead = format!("{indent}\u{2502} ");
        (lead.clone(), lead, quote)
    } else {
        (indent.to_string(), indent.to_string(), trimmed)
    };
    // A marker too wide to leave room for text does not hang.
    let hang = if hang.chars().count() + 4 > width { String::new() } else { hang };
    let room = width.saturating_sub(hang.chars().count()).max(1);
    let body = merge(inline(rest));
    wrap_spans(&body, room)
        .into_iter()
        .enumerate()
        .map(|(n, spans)| {
            let lead = if n == 0 { &first } else { &hang };
            let mut all = Vec::new();
            if !lead.is_empty() {
                all.push(Span::new(SpanKind::Plain, lead.as_str()));
            }
            all.extend(spans);
            MdLine::new(LineKind::Body, merge(all))
        })
        .collect()
}

/// `spans` broken into lines of at most `width` characters at spaces (a word
/// longer than `width` is cut). Leading and trailing spaces of a line are
/// dropped; the marks of each span carry over.
pub fn wrap_spans(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    let total: usize = spans.iter().map(|s| s.text.chars().count()).sum();
    if total <= width {
        return vec![spans.to_vec()];
    }
    let chars: Vec<(char, SpanKind)> =
        spans.iter().flat_map(|s| s.text.chars().map(move |c| (c, s.kind))).collect();
    let mut lines: Vec<Vec<(char, SpanKind)>> = Vec::new();
    let mut cur: Vec<(char, SpanKind)> = Vec::new();
    let flush = |cur: &mut Vec<(char, SpanKind)>, lines: &mut Vec<Vec<(char, SpanKind)>>| {
        while cur.last().is_some_and(|(c, _)| c.is_whitespace()) {
            cur.pop();
        }
        lines.push(std::mem::take(cur));
    };
    let mut i = 0;
    while i < chars.len() {
        let space = chars[i].0.is_whitespace();
        let mut j = i;
        while j < chars.len() && chars[j].0.is_whitespace() == space {
            j += 1;
        }
        let token = &chars[i..j];
        i = j;
        if space {
            if !cur.is_empty() {
                cur.extend_from_slice(token);
            }
        } else if cur.len() + token.len() <= width {
            cur.extend_from_slice(token);
        } else {
            if !cur.is_empty() {
                flush(&mut cur, &mut lines);
            }
            let mut rest = token;
            while rest.len() > width {
                lines.push(rest[..width].to_vec());
                rest = &rest[width..];
            }
            cur.extend_from_slice(rest);
        }
    }
    flush(&mut cur, &mut lines);
    lines
        .into_iter()
        .map(|line| {
            let mut out: Vec<Span> = Vec::new();
            for (c, kind) in line {
                match out.last_mut() {
                    Some(last) if last.kind == kind => last.text.push(c),
                    _ => out.push(Span::new(kind, c.to_string())),
                }
            }
            out
        })
        .collect()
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

/// The characters in a cell's spans.
fn span_len(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.text.chars().count()).sum()
}

/// The longest unbreakable word in a cell.
fn longest_word(spans: &[Span]) -> usize {
    let text: String = spans.iter().map(|s| s.text.as_str()).collect();
    text.split_whitespace().map(|w| w.chars().count()).max().unwrap_or(0)
}

/// Column widths for a table of `width` columns: natural widths when they
/// fit, else every column starts at its narrowest (its longest word, at
/// least 3) and the spare room is shared by how much each still wants.
/// `None` when even the narrowest widths do not fit.
fn column_widths(natural: &[usize], narrow: &[usize], width: usize) -> Option<Vec<usize>> {
    let seps = 3 * natural.len().saturating_sub(1);
    if natural.iter().sum::<usize>() + seps <= width {
        return Some(natural.to_vec());
    }
    let mins: Vec<usize> =
        natural.iter().zip(narrow).map(|(nat, word)| (*word).clamp(3, (*nat).max(3))).collect();
    let min_total = mins.iter().sum::<usize>() + seps;
    if min_total > width {
        return None;
    }
    let mut widths = mins.clone();
    let mut spare = width - min_total;
    let deficit: Vec<usize> =
        natural.iter().zip(&mins).map(|(nat, min)| nat.saturating_sub(*min)).collect();
    let want: usize = deficit.iter().sum();
    if want > 0 {
        for (w, d) in widths.iter_mut().zip(&deficit) {
            let share = (spare * d).checked_div(want).unwrap_or(0).min(*d);
            *w += share;
        }
        spare = width - seps - widths.iter().sum::<usize>();
        // Rounding left a few columns; give them out by remaining want.
        while spare > 0 {
            let next = (0..widths.len())
                .filter(|c| widths[*c] < natural[*c])
                .max_by_key(|c| natural[*c] - widths[*c]);
            let Some(c) = next else { break };
            widths[c] += 1;
            spare -= 1;
        }
    }
    Some(widths)
}

/// A pipe table fitted to `width`: cells padded to their column, `│`
/// between them, a `─┼─` rule under the header. The header cells are bold.
/// When the natural widths do not fit, cell text wraps inside its column
/// (a rule then separates the rows); when even the narrowest columns do not
/// fit, each row becomes a block of `Header: value` lines.
fn table(rows: &[&str], width: usize) -> Vec<MdLine> {
    let parsed: Vec<Vec<String>> = rows.iter().map(|r| cells(r)).collect();
    let delimiter = parsed.get(1).is_some_and(|r| is_delimiter(r));
    let body: Vec<(usize, Vec<Vec<Span>>)> = parsed
        .iter()
        .enumerate()
        .filter(|(i, r)| !(delimiter && *i == 1) && !is_delimiter(r))
        .map(|(i, r)| (i, r.iter().map(|c| merge(inline(c))).collect()))
        .collect();
    let columns = body.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
    let mut natural = vec![0usize; columns];
    let mut narrow = vec![0usize; columns];
    for (_, row) in &body {
        for (col, cell) in row.iter().enumerate() {
            natural[col] = natural[col].max(span_len(cell));
            narrow[col] = narrow[col].max(longest_word(cell));
        }
    }
    let Some(widths) = column_widths(&natural, &narrow, width) else {
        return records(&body, delimiter, columns, width);
    };
    let wrapped = widths != natural;
    let rule = widths
        .iter()
        .map(|w| "\u{2500}".repeat(*w))
        .collect::<Vec<_>>()
        .join("\u{2500}\u{253c}\u{2500}");
    let mut out = Vec::new();
    let last_row = body.len().saturating_sub(1);
    for (n, (i, row)) in body.iter().enumerate() {
        let header = delimiter && *i == 0;
        let cols: Vec<Vec<Vec<Span>>> = (0..columns)
            .map(|col| {
                let cell = row.get(col).cloned().unwrap_or_default();
                let cell: Vec<Span> = cell
                    .into_iter()
                    .map(|s| {
                        let kind = if header && s.kind == SpanKind::Plain {
                            SpanKind::Bold
                        } else {
                            s.kind
                        };
                        Span::new(kind, s.text)
                    })
                    .collect();
                wrap_spans(&cell, widths[col])
            })
            .collect();
        let height = cols.iter().map(Vec::len).max().unwrap_or(1);
        for k in 0..height {
            let mut spans = Vec::new();
            for (col, width) in widths.iter().enumerate() {
                if col > 0 {
                    spans.push(Span::new(SpanKind::Plain, " \u{2502} "));
                }
                let part = cols[col].get(k).cloned().unwrap_or_default();
                let used = span_len(&part);
                spans.extend(part);
                if col + 1 < widths.len() {
                    spans.push(Span::new(SpanKind::Plain, " ".repeat(width - used)));
                }
            }
            out.push(MdLine::new(LineKind::Body, merge(spans)));
        }
        if header || (wrapped && n < last_row) {
            out.push(MdLine::new(LineKind::Rule, vec![Span::new(SpanKind::Plain, rule.clone())]));
        }
    }
    out
}

/// A table too narrow for its columns: one block per row, `Header: value`
/// lines, the value hanging under its first character, a blank line between
/// rows.
fn records(
    body: &[(usize, Vec<Vec<Span>>)],
    delimiter: bool,
    columns: usize,
    width: usize,
) -> Vec<MdLine> {
    let labels: Vec<String> = (0..columns)
        .map(|col| match body.first() {
            Some((_, header)) if delimiter => header
                .get(col)
                .map(|c| c.iter().map(|s| s.text.as_str()).collect())
                .unwrap_or_default(),
            _ => format!("col {}", col + 1),
        })
        .collect();
    let rows = body.iter().filter(|(i, _)| !(delimiter && *i == 0));
    let mut out = Vec::new();
    for (n, (_, row)) in rows.enumerate() {
        if n > 0 {
            out.push(MdLine::new(LineKind::Body, Vec::new()));
        }
        for (col, label) in labels.iter().enumerate() {
            let value = row.get(col).cloned().unwrap_or_default();
            let head = format!("{label}: ");
            let hang = head.chars().count();
            // A label that leaves little room puts its value on its own lines.
            let stacked = hang + 8 > width;
            let room = if stacked { width.saturating_sub(2).max(1) } else { width - hang };
            let parts = wrap_spans(&value, room);
            if stacked {
                out.push(MdLine::new(
                    LineKind::Body,
                    vec![Span::new(SpanKind::Bold, label.as_str())],
                ));
            }
            for (k, part) in parts.into_iter().enumerate() {
                let mut spans = Vec::new();
                if stacked {
                    spans.push(Span::new(SpanKind::Plain, "  "));
                } else if k == 0 {
                    spans.push(Span::new(SpanKind::Bold, head.as_str()));
                } else {
                    spans.push(Span::new(SpanKind::Plain, " ".repeat(hang)));
                }
                spans.extend(part);
                out.push(MdLine::new(LineKind::Body, merge(spans)));
            }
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

    const TABLE: &str = "| Decision | Choice | Rationale |\n|---|---|---|\n\
| Tax base | Subtotal after discount | This is how sales tax usually works, and it keeps the discount semantics unchanged. |\n\
| Rate source | taxRate in config.json | One default in config, and tests can inject a rate. |\n\
| Rounding | Math.round once | Matches applyCode. |";

    fn widest(lines: &[MdLine]) -> usize {
        lines.iter().map(|l| l.text().chars().count()).max().unwrap_or(0)
    }

    #[test]
    fn nothing_is_wider_than_the_width() {
        let doc = format!(
            "# A heading that is quite long indeed for a narrow terminal\n\n\
             - a bullet whose text runs on and on past the edge of the screen\n\
             1. a numbered item whose text runs on and on past the edge\n\
             > a quote whose text runs on and on past the edge of the screen\n\
             ```\nlet a_very_long_code_line = call_something(with, many, arguments, here);\n```\n{TABLE}"
        );
        for width in [40, 70, 120] {
            let lines = render_width(&doc, width);
            assert!(widest(&lines) <= width, "width {width}: {:?}", texts(&lines));
        }
    }

    #[test]
    fn list_items_hang_under_their_text() {
        let lines = render_width("- alpha beta gamma delta epsilon", 16);
        assert_eq!(texts(&lines), ["\u{2022} alpha beta", "  gamma delta", "  epsilon"]);
        let lines = render_width("10. alpha beta gamma delta", 16);
        assert_eq!(texts(&lines), ["10. alpha beta", "    gamma delta"]);
        let lines = render_width("  - nested item that wraps around", 16);
        assert_eq!(texts(&lines), ["  \u{2022} nested item", "    that wraps", "    around"]);
    }

    #[test]
    fn quotes_repeat_their_bar_when_they_wrap() {
        let lines = render_width("> alpha beta gamma delta", 14);
        assert_eq!(texts(&lines), ["\u{2502} alpha beta", "\u{2502} gamma delta"]);
    }

    #[test]
    fn wrapping_keeps_the_marks() {
        let lines = render_width("plain **bold words here** end", 12);
        assert_eq!(texts(&lines), ["plain bold", "words here", "end"]);
        assert_eq!(lines[1].spans[0].kind, SpanKind::Bold);
    }

    fn columns_of(line: &str) -> Vec<usize> {
        line.char_indices()
            .filter(|(_, c)| matches!(c, '\u{2502}' | '\u{253c}'))
            .map(|(i, _)| line[..i].chars().count())
            .collect()
    }

    #[test]
    fn a_wide_table_wraps_inside_its_cells_and_stays_aligned() {
        for width in [40, 70, 120] {
            let lines = render_width(TABLE, width);
            let texts = texts(&lines);
            assert!(widest(&lines) <= width, "width {width}: {texts:?}");
            let Some(rule) = texts.iter().find(|t| t.contains('\u{253c}')) else { continue };
            let want = columns_of(rule);
            for line in texts.iter().filter(|t| t.contains('\u{2502}')) {
                assert_eq!(columns_of(line), want, "width {width}: misaligned {line:?}");
            }
        }
        let at70 = texts(&render_width(TABLE, 70));
        assert!(at70.len() > 5, "cells wrapped onto more lines: {at70:?}");
    }

    #[test]
    fn a_table_that_fits_is_unchanged_at_any_larger_width() {
        let small = "| a | b |\n|---|---|\n| 1 | 2 |";
        assert_eq!(texts(&render_width(small, 40)), texts(&render(small)));
    }

    #[test]
    fn a_table_too_narrow_for_its_columns_becomes_records() {
        let lines = render_width(TABLE, 24);
        let texts = texts(&lines);
        assert!(widest(&lines) <= 24, "{texts:?}");
        assert_eq!(texts[0], "Decision: Tax base");
        assert!(texts.iter().any(|t| t.starts_with("Rationale: ")), "{texts:?}");
        assert!(texts.iter().all(|t| !t.contains('\u{2502}')), "{texts:?}");
        assert!(texts.iter().any(String::is_empty), "records are separated: {texts:?}");
    }
}
