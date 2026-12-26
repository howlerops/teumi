//! An answer as rows: its markdown with links you can open, files that
//! exist, and code with its words told apart.

use std::path::Path;
use std::sync::Arc;

use ratatui::style::Modifier;

use super::ink::{Band, Ink};
use super::row::{row, t, Row, Run};
use crate::md::{render_width, LineKind, MdLine, SpanKind};

/// Long lines are harder to follow: text stops here on a wide window.
pub const TEXT_MAX: usize = 96;

/// The rule between a table's columns.
const RULE: &str = " \u{2502} ";

/// `text` as rows of at most `cols` columns. `folder` is where the session's
/// files are, for links to them.
pub fn rows(text: &str, cols: usize, folder: Option<&Path>) -> Vec<Row> {
    let text = teumi_view::terminal_text(text);
    // A code line has a column of ground on each side, or a bar before it.
    let lines = render_width(&text, cols.clamp(8, TEXT_MAX));
    let mut out: Vec<Row> = Vec::with_capacity(lines.len());
    let mut code: Vec<&MdLine> = Vec::new();
    let mut headed = false;
    for (n, line) in lines.iter().enumerate() {
        if line.kind == LineKind::Code {
            code.push(line);
            continue;
        }
        out.extend(code_rows(&std::mem::take(&mut code), cols));
        // A heading stands right on what it is about, but not on a table: its
        // first row is bold too. Nothing opens on an empty row.
        let table = || lines.get(n + 1).is_some_and(|next| next.text().contains(RULE));
        if line.text().is_empty() && ((headed && !table()) || out.is_empty()) {
            continue;
        }
        let bold = |span: &crate::md::Span| span.kind == SpanKind::Bold;
        headed = line.kind == LineKind::Heading
            || (!line.spans.is_empty() && line.spans.iter().all(bold));
        out.push(line_row(line, folder));
    }
    out.extend(code_rows(&code, cols));
    while out.last().is_some_and(Row::is_blank) {
        out.pop();
    }
    out
}

fn line_row(line: &MdLine, folder: Option<&Path>) -> Row {
    let heading = line.kind == LineKind::Heading;
    if line.kind == LineKind::Rule {
        return row([t(line.text()).ink(Ink::Faint)]);
    }
    row(line
        .spans
        .iter()
        .flat_map(|span| {
            // The rules between a table's columns are no part of its words.
            if span.kind == SpanKind::Plain && !heading && span.text.contains(RULE) {
                let cells =
                    span.text.split(RULE).flat_map(|cell| [t(RULE).ink(Ink::Faint), t(cell)]);
                return cells.skip(1).filter(|run| !run.text.is_empty()).collect();
            }
            if span.kind != SpanKind::Code && span.link.is_none() {
                if let Some(runs) = folder.and_then(|folder| named_files(span, folder)) {
                    return runs;
                }
            }
            let mut run = t(&span.text);
            if heading {
                run = run.bold();
            }
            run = match span.kind {
                SpanKind::Plain => run,
                SpanKind::Bold => run.bold(),
                SpanKind::Italic => run.mods(Modifier::ITALIC),
                SpanKind::Strike => run.muted().mods(Modifier::CROSSED_OUT),
                SpanKind::Code => run.ink(Ink::Info),
            };
            let file = || match span.kind {
                SpanKind::Code => file_link(&span.text, folder?),
                _ => None,
            };
            match span.link.clone().and_then(|url| address(&url, folder)).or_else(file) {
                Some(url) => vec![run.ink(Ink::Info).mods(Modifier::UNDERLINED).link(Some(url))],
                None => vec![run],
            }
        })
        .collect::<Vec<_>>())
}

/// The runs of plain words that name a file by its path (`src/main.rs:12`),
/// or None when none of them is a file here.
fn named_files(span: &crate::md::Span, folder: &Path) -> Option<Vec<Run>> {
    let styled = |text: &str| match span.kind {
        SpanKind::Bold => t(text).bold(),
        SpanKind::Italic => t(text).mods(Modifier::ITALIC),
        SpanKind::Strike => t(text).muted().mods(Modifier::CROSSED_OUT),
        _ => t(text),
    };
    let mut out = Vec::new();
    let (mut from, mut at) = (0, 0);
    for word in span.text.split_inclusive(char::is_whitespace) {
        let name = word.trim_start_matches(['(', '"', '\'']);
        let start = at + word.len() - name.len();
        let name = name.trim_end().trim_end_matches(['.', ',', ';', ':', ')', '"', '\'', '?', '!']);
        at += word.len();
        // A bare word is a word; a path or a line number means a file.
        let path = name.contains('/') || name.contains(".") && name.contains(':');
        if !path || !name.contains(char::is_alphanumeric) {
            continue;
        }
        if let Some(url) = file_link(name, folder) {
            out.push(styled(&span.text[from..start]));
            let run = styled(name).ink(Ink::Info).mods(Modifier::UNDERLINED);
            out.push(run.link(Some(url)));
            from = start + name.len();
        }
    }
    if out.is_empty() {
        return None;
    }
    out.push(styled(&span.text[from..]));
    out.retain(|run| !run.text.is_empty());
    Some(out)
}

/// Where a link goes: a web address as it is, a path when the file is there.
fn address(url: &str, folder: Option<&Path>) -> Option<Arc<str>> {
    let web = ["https://", "http://", "mailto:"].iter().any(|s| url.starts_with(s));
    if web {
        // What the terminal is told must not end its own sequence.
        return (!url.contains(char::is_control)).then(|| url.into());
    }
    file_link(url, folder?)
}

/// `path`, `path:12` or `path#L12` as a `file://` address, when the file is
/// in the session's folder (or is an absolute path) and exists here.
fn file_link(text: &str, folder: &Path) -> Option<Arc<str>> {
    let path = text.split_once("#L").map_or(text, |(path, _)| path);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-');
    let path = match path.split_once(':') {
        Some((path, at)) if at.split(':').all(digits) => path,
        _ => path,
    };
    let named = path.contains(['/', '.']) && !path.contains([' ', '*', '\n', '(']);
    if !named || path.starts_with('-') || path.len() > 400 {
        return None;
    }
    let full = folder.join(path);
    if !full.exists() {
        return None;
    }
    let mut url = String::from("file://");
    for byte in full.to_str()?.bytes() {
        match byte {
            b'/' | b'.' | b'-' | b'_' | b'~' => url.push(byte as char),
            _ if byte.is_ascii_alphanumeric() => url.push(byte as char),
            _ => url.push_str(&format!("%{byte:02X}")),
        }
    }
    Some(url.into())
}

/// A file's name as a link to it, when it exists here.
pub fn file_run(path: &str, folder: Option<&Path>) -> Run {
    let run = t(path);
    match folder.and_then(|folder| file_link(path, folder)) {
        Some(url) => run.link(Some(url)),
        None => run,
    }
}

/// A code block on its own ground, `cols` wide.
fn code_rows(lines: &[&MdLine], cols: usize) -> Vec<Row> {
    let mut open = None;
    lines
        .iter()
        .map(|line| {
            let mut runs = vec![t(" ")];
            runs.extend(highlight(&line.text(), &line.lang, &mut open));
            block(runs, Vec::new(), cols)
        })
        .collect()
}

/// A row on the sunk ground, exactly `cols` wide.
pub fn block(left: Vec<Run>, right: Vec<Run>, cols: usize) -> Row {
    let flat = row(left).right(right).flat(cols);
    row(flat.into_iter().map(|run| run.on(Band::Sunk)).collect::<Vec<_>>())
}

/// What is still open at the end of a code line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    Comment,
    Text(char),
}

const WORDS: &[&str] = &[
    "abstract",
    "and",
    "as",
    "assert",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "def",
    "default",
    "defer",
    "del",
    "do",
    "done",
    "dyn",
    "elif",
    "else",
    "end",
    "enum",
    "except",
    "export",
    "extends",
    "extern",
    "false",
    "False",
    "fi",
    "final",
    "finally",
    "fn",
    "for",
    "from",
    "func",
    "function",
    "global",
    "go",
    "goto",
    "if",
    "impl",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "is",
    "lambda",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "new",
    "nil",
    "None",
    "not",
    "null",
    "or",
    "package",
    "pass",
    "private",
    "protected",
    "pub",
    "public",
    "raise",
    "range",
    "ref",
    "return",
    "select",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "switch",
    "then",
    "this",
    "throw",
    "trait",
    "true",
    "True",
    "try",
    "type",
    "typeof",
    "undefined",
    "unsafe",
    "use",
    "var",
    "void",
    "where",
    "while",
    "with",
    "yield",
    "SELECT",
    "FROM",
    "WHERE",
    "INSERT",
    "UPDATE",
    "DELETE",
    "JOIN",
    "ON",
    "GROUP",
    "ORDER",
    "BY",
    "LIMIT",
    "CREATE",
    "TABLE",
    "INTO",
    "VALUES",
    "AND",
    "OR",
    "NOT",
    "NULL",
];

/// A code line's runs: comments quiet, strings green, words of the language
/// violet, numbers yellow. Good enough for any language with these shapes.
fn highlight(line: &str, lang: &str, open: &mut Option<Open>) -> Vec<Run> {
    match lang {
        "" | "text" | "txt" | "plain" | "console" | "output" | "log" => return vec![t(line)],
        "diff" | "patch" => {
            let ink = match line.chars().next() {
                Some('+') => Ink::Good,
                Some('-') => Ink::Bad,
                Some('@') => Ink::Info,
                _ => Ink::Text,
            };
            return vec![t(line).ink(ink)];
        }
        _ => {}
    }
    let hash = matches!(
        lang,
        "py" | "python"
            | "sh"
            | "bash"
            | "zsh"
            | "shell"
            | "rb"
            | "ruby"
            | "yaml"
            | "yml"
            | "toml"
            | "makefile"
            | "dockerfile"
            | "r"
            | "perl"
            | "ini"
            | "elixir"
            | "nix"
    );
    let dash = matches!(lang, "sql" | "lua" | "haskell" | "hs" | "elm");
    // A quote opens a character or a lifetime there, not a string.
    let quote = !matches!(lang, "rust" | "rs" | "md" | "markdown");
    let mut out: Vec<Run> = Vec::new();
    let mut push = |text: &str, ink: Ink| match out.last_mut() {
        Some(last) if last.ink == ink => last.text.push_str(text),
        _ => out.push(t(text).ink(ink)),
    };
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        let (len, ink) = match *open {
            Some(Open::Comment) => match rest.find("*/") {
                Some(at) => {
                    *open = None;
                    (at + 2, Ink::Muted)
                }
                None => (rest.len(), Ink::Muted),
            },
            Some(Open::Text(q)) => {
                let (len, closed) = string_end(rest, q);
                if closed {
                    *open = None;
                }
                (len, Ink::Good)
            }
            None if rest.starts_with("/*") && !hash => {
                *open = Some(Open::Comment);
                (2, Ink::Muted)
            }
            None if (rest.starts_with("//") && !hash && !dash)
                || (c == '#' && hash)
                || (rest.starts_with("--") && dash) =>
            {
                (rest.len(), Ink::Muted)
            }
            None if c == '"' || c == '`' || (c == '\'' && quote) => {
                let (len, closed) = string_end(&rest[1..], c);
                if !closed && c == '`' {
                    *open = Some(Open::Text(c));
                }
                (len + 1, Ink::Good)
            }
            None if c.is_alphabetic() || c == '_' => {
                let len =
                    rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
                let word = &rest[..len];
                (len, if WORDS.contains(&word) { Ink::Violet } else { Ink::Text })
            }
            None if c.is_ascii_digit() => {
                let len = rest
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '_')
                    .unwrap_or(rest.len());
                (len, Ink::Warn)
            }
            None => (c.len_utf8(), Ink::Text),
        };
        push(&rest[..len], ink);
        rest = &rest[len..];
    }
    out
}

/// Where the string `text` is inside of ends (past the quote), and whether
/// it does on this line.
fn string_end(text: &str, quote: char) -> (usize, bool) {
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return (at + c.len_utf8(), true);
        }
    }
    (text.len(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_has_links_and_code_on_its_own_ground() {
        let out = rows("See [the docs](https://e.com).\n\n```js\nlet a = 1; // one\n```", 40, None);
        let link = out[0].left.iter().find(|run| run.link.is_some()).expect("a link");
        assert_eq!((link.text.as_str(), link.link.as_deref()), ("the docs", Some("https://e.com")));
        assert!(out[1].is_blank());
        assert!(out[2].left.iter().all(|run| run.band == Band::Sunk));
        assert_eq!(out[2].text().len(), 40, "the ground is a block");
        let word = |text: &str| out[2].left.iter().find(|r| r.text.contains(text)).map(|r| r.ink);
        assert_eq!(word("let"), Some(Ink::Violet));
        assert_eq!(word("// one"), Some(Ink::Muted));
    }

    #[test]
    fn a_heading_stands_on_its_text_but_not_on_a_table() {
        let out = rows("## One\n\nwords\n\n## Two\n\n| a | b |\n|---|---|\n| 1 | 2 |", 40, None);
        let text: Vec<String> = out.iter().map(|r| r.text().trim().to_string()).collect();
        assert_eq!(text[..5], ["One", "words", "", "Two", ""]);
        assert!(text[5].starts_with("a") && text[5].contains('\u{2502}'), "{text:?}");
    }

    #[test]
    fn a_long_line_of_code_goes_on_in_the_next_row_whole() {
        let code = "hits = hits.filter((t) => now - t < windowMs);";
        let out = rows(&format!("```js\n{code}\n```"), 42, None);
        let all: String = out.iter().map(|r| r.text().trim().to_string()).collect();
        assert_eq!(out.len(), 2);
        assert_eq!(all, code);
    }

    #[test]
    fn a_file_is_a_link_only_when_it_is_there() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR"));
        let link = file_link("src/lib.rs:12", folder).expect("it exists");
        assert!(link.starts_with("file:///") && link.ends_with("/src/lib.rs"), "{link}");
        for text in ["src/nope.rs", "cargo test", "--help.x", "lib"] {
            assert_eq!(file_link(text, folder), None, "{text}");
        }
        assert_eq!(address("javascript:alert(1)", Some(folder)), None);
        // In a sentence, too, without what stands around it.
        let said = rows("see (src/lib.rs:12), and/or no/such.rs, or lib.rs", 80, Some(folder));
        let linked: Vec<&str> =
            said[0].left.iter().filter(|r| r.link.is_some()).map(|r| r.text.as_str()).collect();
        assert_eq!(linked, ["src/lib.rs:12"]);
        assert_eq!(said[0].text(), "see (src/lib.rs:12), and/or no/such.rs, or lib.rs");
        assert_eq!(address("https://e.com/\u{1b}]", None), None);
    }

    #[test]
    fn strings_and_comments_carry_over_lines() {
        let mut open = None;
        highlight("/* one", "js", &mut open);
        let next = highlight("two */ let x = \"a\\\"b\";", "js", &mut open);
        assert_eq!((next[0].text.as_str(), next[0].ink), ("two */", Ink::Muted));
        assert!(next.iter().any(|r| r.text == "\"a\\\"b\"" && r.ink == Ink::Good), "{next:?}");
        // A lifetime is no string.
        let rust = highlight("fn a<'a>(x: &'a str) {}", "rust", &mut open);
        assert!(rust.iter().all(|r| r.ink != Ink::Good), "{rust:?}");
    }
}
