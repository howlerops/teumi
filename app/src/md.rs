//! Markdown in the terminal transcript: assistant text is split into visual
//! lines, each with its kind (heading, body, code, table) and its inline
//! spans (bold, italic, code), so `###`, `**` and raw table pipes never show
//! as typed. The web draws its own prose and code blocks (`ui_chat`).
//!
//! The parse is deliberately small: ATX headings, fenced code, pipe tables,
//! bullet and task lists, block quotes, rules, links and the inline marks.
//! Anything it does not recognise stays as written.

use std::sync::Arc;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// How a span of a line is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Plain,
    Bold,
    Italic,
    Code,
    Strike,
}

/// One run of text in one look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub kind: SpanKind,
    pub text: String,
    /// The address the text opens (`[text](address)`, or a bare one).
    pub link: Option<Arc<str>>,
}

impl Span {
    pub fn new(kind: SpanKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into(), link: None }
    }

    fn linked(self, url: &Arc<str>) -> Self {
        Self { link: Some(url.clone()), ..self }
    }

    fn same_look(&self, other: &Span) -> bool {
        self.kind == other.kind && self.link == other.link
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
    /// The language a code line's fence names.
    pub lang: Arc<str>,
}

impl MdLine {
    pub fn new(kind: LineKind, spans: Vec<Span>) -> Self {
        Self { kind, spans, lang: Arc::default() }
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
    let mut fence: Option<(String, Arc<str>)> = None;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        if let Some((open, lang)) = &fence {
            if trimmed.starts_with(open.as_str())
                && trimmed.trim_start_matches(['`', '~']).trim().is_empty()
            {
                fence = None;
            } else {
                // Code has a column of ground on each side.
                for part in cut(line, width.saturating_sub(2).max(1)) {
                    let line = MdLine::new(LineKind::Code, vec![Span::new(SpanKind::Code, part)]);
                    out.push(MdLine { lang: lang.clone(), ..line });
                }
            }
            index += 1;
            continue;
        }
        if let Some(open) = fence_open(trimmed) {
            let info = trimmed.trim_start_matches(['`', '~']).trim();
            let lang = info.split([' ', ',', '{']).next().unwrap_or_default().to_lowercase();
            fence = Some((open, lang.into()));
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

/// The columns `text` takes.
fn columns(text: &str) -> usize {
    text.width()
}

/// A line cut into pieces of at most `width` columns.
fn cut(line: &str, width: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width && used > 0 {
            out.push(String::new());
            used = 0;
        }
        used += w;
        out.last_mut().expect("never empty").push(c);
    }
    out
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
            .map(|s| Span {
                kind: if s.kind == SpanKind::Code { SpanKind::Code } else { SpanKind::Bold },
                ..s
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
        let (mark, item) = match item.get(..4) {
            Some("[ ] ") => ("\u{2610}", &item[4..]),
            Some("[x] " | "[X] ") => ("\u{2611}", &item[4..]),
            _ => ("\u{2022}", item),
        };
        (format!("{indent}{mark} "), " ".repeat(columns(indent) + 2), item)
    } else if let Some((mark, item)) = numbered(trimmed) {
        let first = format!("{indent}{mark} ");
        let hang = " ".repeat(columns(&first));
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
    let hang = if columns(&hang) + 4 > width { String::new() } else { hang };
    let room = width.saturating_sub(columns(&hang)).max(1);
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

/// `spans` broken into lines of at most `width` columns at spaces (a word
/// longer than `width` is cut). Leading and trailing spaces of a line are
/// dropped; the marks of each span carry over.
pub fn wrap_spans(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    if span_len(spans) <= width {
        return vec![spans.to_vec()];
    }
    /// A character, its columns, and the span it is from.
    type Char = (char, usize, usize);
    let size = |part: &[Char]| part.iter().map(|(_, w, _)| w).sum::<usize>();
    let chars: Vec<Char> = spans
        .iter()
        .enumerate()
        .flat_map(|(at, s)| s.text.chars().map(move |c| (c, c.width().unwrap_or(0), at)))
        .collect();
    let mut lines: Vec<Vec<Char>> = Vec::new();
    let mut cur: Vec<Char> = Vec::new();
    let flush = |cur: &mut Vec<Char>, lines: &mut Vec<Vec<Char>>| {
        while cur.last().is_some_and(|(c, ..)| c.is_whitespace()) {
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
            continue;
        }
        if size(&cur) + size(token) > width && !cur.is_empty() {
            flush(&mut cur, &mut lines);
        }
        for &c in token {
            if size(&cur) + c.1 > width && !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            cur.push(c);
        }
    }
    flush(&mut cur, &mut lines);
    lines
        .into_iter()
        .map(|line| {
            let mut out: Vec<Span> = Vec::new();
            for (c, _, at) in line {
                match out.last_mut() {
                    Some(last) if last.same_look(&spans[at]) => last.text.push(c),
                    _ => out.push(Span { text: c.to_string(), ..spans[at].clone() }),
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

/// Whether a cell is a number, with its sign, unit mark or thousands: `1,234`,
/// `-3.5`, `12%`, `$0.04`.
pub(crate) fn is_number(cell: &str) -> bool {
    let digits = cell.trim().trim_start_matches(['+', '-', '\u{2212}', '$', '\u{20ac}', '~', '<']);
    let digits = digits.trim_end_matches('%').trim_end();
    digits.starts_with(|c: char| c.is_ascii_digit())
        && digits.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ','))
}

/// The columns a cell's spans take.
fn span_len(spans: &[Span]) -> usize {
    spans.iter().map(|s| columns(&s.text)).sum()
}

/// The longest unbreakable word in a cell.
fn longest_word(spans: &[Span]) -> usize {
    let text: String = spans.iter().map(|s| s.text.as_str()).collect();
    text.split_whitespace().map(columns).max().unwrap_or(0)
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
    // Numbers stand under each other by their last digit, and so does a
    // column that is marked so (`---:`).
    let words = |cell: &[Span]| cell.iter().map(|s| s.text.as_str()).collect::<String>();
    let ends: Vec<bool> = (0..columns)
        .map(|col| {
            if let Some(mark) = parsed.get(1).filter(|_| delimiter).and_then(|r| r.get(col)) {
                if mark.contains(':') {
                    return mark.ends_with(':') && !mark.starts_with(':');
                }
            }
            let rows = body.iter().filter(|(i, _)| !(delimiter && *i == 0));
            let cells = rows.filter_map(|(_, r)| r.get(col)).map(|cell| words(cell));
            let mut cells = cells.filter(|cell| !cell.is_empty()).peekable();
            cells.peek().is_some() && cells.all(|cell| is_number(&cell))
        })
        .collect();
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
                        Span { kind, ..s }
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
                let free = " ".repeat(width.saturating_sub(span_len(&part)));
                if ends[col] {
                    spans.push(Span::new(SpanKind::Plain, free));
                    spans.extend(part);
                } else {
                    spans.extend(part);
                    if col + 1 < widths.len() {
                        spans.push(Span::new(SpanKind::Plain, free));
                    }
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
            let hang = head.width();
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
/// `` `code` ``, `~~struck~~`, `[text](url)` links and bare addresses. A
/// mark with no closing partner stays as typed.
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
    // The marked text inside `range`, its plain parts in `kind`.
    let marked = |range: std::ops::Range<usize>, kind: SpanKind| {
        let inner: String = chars[range].iter().collect();
        inline(&inner).into_iter().map(move |span| match span.kind {
            SpanKind::Code => span,
            _ => Span { kind, ..span },
        })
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
        if matches!(c, '*' | '_' | '~') && chars.get(i + 1) == Some(&c) {
            if let Some(end) = find_closing(&chars, i + 2, c, 2) {
                flush(&mut plain, &mut out);
                let kind = if c == '~' { SpanKind::Strike } else { SpanKind::Bold };
                out.extend(marked(i + 2..end, kind));
                i = end + 2;
                continue;
            }
        }
        if c == '*' && chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != '*') {
            if let Some(end) = find_closing(&chars, i + 1, '*', 1) {
                flush(&mut plain, &mut out);
                out.extend(marked(i + 1..end, SpanKind::Italic));
                i = end + 1;
                continue;
            }
        }
        // `![alt](url)`: a terminal shows the words, and the link opens it.
        let image = c == '!' && chars.get(i + 1) == Some(&'[');
        if c == '[' || image {
            if let Some((label, url, next)) = link(&chars, i + usize::from(image)) {
                flush(&mut plain, &mut out);
                out.extend(inline(&label).into_iter().map(|span| span.linked(&url)));
                i = next;
                continue;
            }
        }
        if c == 'h' && !chars[..i].last().is_some_and(|c| c.is_alphanumeric()) {
            if let Some(len) = bare_url(&chars[i..]) {
                let url: String = chars[i..i + len].iter().collect();
                // `<https://...>`: the brackets are markup.
                let bracketed = plain.ends_with('<') && chars.get(i + len) == Some(&'>');
                if bracketed {
                    plain.pop();
                }
                flush(&mut plain, &mut out);
                let target: Arc<str> = url.as_str().into();
                out.push(Span::new(SpanKind::Plain, url).linked(&target));
                i += len + usize::from(bracketed);
                continue;
            }
        }
        plain.push(c);
        i += 1;
    }
    flush(&mut plain, &mut out);
    out
}

/// The length of the web address `chars` start with. The sentence's
/// punctuation after it, and a bracket it did not open, are not part of it.
fn bare_url(chars: &[char]) -> Option<usize> {
    let starts = |scheme: &str| scheme.chars().zip(chars).all(|(a, b)| a == *b);
    let scheme = ["https://", "http://"].into_iter().find(|s| starts(s))?.len();
    let mut end = chars
        .iter()
        .position(|c| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '|'))
        .unwrap_or(chars.len());
    while end > scheme {
        let last = chars[end - 1];
        let opened = |open| chars[..end].iter().filter(|c| **c == open).count();
        let stray = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '_' => true,
            ')' => opened('(') < opened(')'),
            ']' => opened('[') < opened(']'),
            _ => false,
        };
        if !stray {
            break;
        }
        end -= 1;
    }
    (end > scheme).then_some(end)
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

/// `[label](target)` at `start`: the label, the target and the index after
/// the `)`. Brackets inside either are matched, and a `"title"` is left out.
fn link(chars: &[char], start: usize) -> Option<(String, Arc<str>, usize)> {
    let closing = |from: usize, open: char, close: char| {
        let mut depth = 0usize;
        chars[from..].iter().position(|c| {
            depth += usize::from(*c == open);
            if *c == close {
                depth -= 1;
            }
            depth == 0
        })
    };
    let close = closing(start, '[', ']')? + start;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = closing(close + 1, '(', ')')? + close + 1;
    let label: String = chars[start + 1..close].iter().collect();
    let target: String = chars[close + 2..end].iter().collect();
    let target = target.trim().split(" \"").next().unwrap_or_default();
    let target = target.trim_start_matches('<').trim_end_matches('>');
    (!label.is_empty()).then(|| (label, target.into(), end + 1))
}

/// Joins neighbouring spans of the same kind.
fn merge(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.same_look(&span) => last.text.push_str(&span.text),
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
    fn links_keep_their_address_and_bare_ones_end_where_the_sentence_does() {
        let spans = inline("see [the **docs**](https://e.com/a_(b)) or https://x.dev/y.");
        let found: Vec<(&str, Option<&str>)> =
            spans.iter().map(|s| (s.text.as_str(), s.link.as_deref())).collect();
        assert_eq!(
            found,
            [
                ("see ", None),
                ("the ", Some("https://e.com/a_(b)")),
                ("docs", Some("https://e.com/a_(b)")),
                (" or ", None),
                ("https://x.dev/y", Some("https://x.dev/y")),
                (".", None),
            ]
        );
        assert_eq!(inline("<https://x.dev>")[0].text, "https://x.dev");
        assert_eq!(texts(&render("array[0](x")), vec!["array[0](x"]);
        // A wrapped link is one link on both lines.
        let lines = render_width("[one two three](https://e.com)", 8);
        assert!(lines.iter().all(|l| l.spans[0].link.is_some()), "{lines:?}");
    }

    #[test]
    fn task_lists_and_struck_text_have_their_marks() {
        assert_eq!(texts(&render("- [x] done\n- [ ] open")), ["\u{2611} done", "\u{2610} open"]);
        assert_eq!(inline("~~no~~ yes")[0], Span::new(SpanKind::Strike, "no"));
    }

    #[test]
    fn a_code_line_knows_its_language_and_wide_text_its_width() {
        assert_eq!(&*render("```Rust,ignore\nlet x;\n```")[0].lang, "rust");
        let lines = render_width("\u{4f60}\u{597d}\u{4f60}\u{597d}", 4);
        assert_eq!(lines.len(), 2);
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
            [
                "Name   \u{2502}  Size",
                rule.as_str(),
                "a      \u{2502} 10 KB",
                "longer \u{2502}     1",
            ]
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
    fn numbers_stand_under_each_other_by_their_last_digit() {
        let texts = |text: &str| -> Vec<String> {
            render_width(text, 60).iter().map(|line| line.text()).collect()
        };
        let out = texts(
            "| crate | lines | v |\n|---|---|---|\n| core | 48,210 | 1.2.3 |\n| mcp | 7 | 2 |",
        );
        assert!(out[0].contains(" lines") && out[2].contains("48,210"), "{out:?}");
        assert!(out[3].contains("\u{2502}      7 \u{2502}"), "{out:?}");
        let out = texts("| a | b |\n|---:|:---|\n| x | 1 |\n| long | 22 |");
        assert!(out[2].starts_with("   x \u{2502} 1"), "{out:?}");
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
