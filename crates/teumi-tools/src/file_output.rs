//! Output of commands that only print workspace files (`cat a b c`,
//! `sed -n 28,60p x`, `head`, `tail`, `nl`, `awk`).
//!
//! File content is what the model asked to see. Trimming or eliding its
//! middle (the generic relay summary keeps 45 lines) makes the model re-read
//! the missing part, which costs a whole turn. So such output skips command
//! trimming and the 10KB elision and gets a larger cap
//! (`[tools] file_output_cap`, default 48KB). Past even that, the cut lands
//! on a file boundary where it can be located, and the note names what was
//! left out so the model can `read` it by range.
//!
//! Test and log output keeps today's trimming: this module only runs when
//! EVERY segment of the command prints files (see
//! `teumi_core::bash_intercept::file_prints`).

use std::sync::atomic::{AtomicUsize, Ordering};
use teumi_core::bash_intercept::{FilePrint, PrintKind};

/// Default cap for file-printing output (the `read` tool's cap).
pub const DEFAULT_FILE_OUTPUT_CAP: usize = 48 * 1024;

/// 0 = default.
static CAP: AtomicUsize = AtomicUsize::new(0);

/// The cap in force.
pub fn cap() -> usize {
    match CAP.load(Ordering::Relaxed) {
        0 => DEFAULT_FILE_OUTPUT_CAP,
        n => n,
    }
}

/// Applies `[tools] file_output_cap` (bytes). Values under 1KB are ignored.
pub fn configure(from_config: Option<usize>) {
    if let Some(n) = from_config.filter(|n| *n >= 1024) {
        CAP.store(n, Ordering::Relaxed);
    }
}

/// What the cap left out of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Omitted {
    pub file: String,
    /// Human text for the range: `lines 1-340`, `lines 120-340`.
    pub range: String,
}

/// Result of [`cap_file_output`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capped {
    /// The text to show (before the note).
    pub text: String,
    /// What was left out; empty when nothing was.
    pub omitted: Vec<Omitted>,
    /// The note for the model; empty when nothing was left out.
    pub note: String,
}

impl Capped {
    /// Whether the cap cut anything.
    pub fn was_cut(&self) -> bool {
        !self.note.is_empty()
    }

    /// Text plus note, as the model sees them.
    pub fn render(&self) -> String {
        if self.note.is_empty() {
            self.text.clone()
        } else {
            format!("{}\n{}", self.text, self.note)
        }
    }
}

/// The text one print should produce, when it can be derived from the file
/// alone. `read` returns a workspace file's text.
fn expected(print: &FilePrint, read: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    match &print.kind {
        PrintKind::Text(text) => Some(text.clone()),
        PrintKind::Unknown => None,
        PrintKind::Whole => read(&print.file),
        PrintKind::Head(n) => {
            let text = read(&print.file)?;
            Some(text.split_inclusive('\n').take(*n as usize).collect())
        }
        PrintKind::Tail(n) => {
            let text = read(&print.file)?;
            let lines: Vec<&str> = text.split_inclusive('\n').collect();
            let skip = lines.len().saturating_sub(*n as usize);
            Some(lines[skip..].concat())
        }
        PrintKind::Lines { start, end } => {
            let text = read(&print.file)?;
            let start = (*start).max(1) as usize;
            Some(
                text.split_inclusive('\n')
                    .enumerate()
                    .filter(|(i, _)| {
                        let n = i + 1;
                        n >= start && end.is_none_or(|e| n <= e as usize)
                    })
                    .map(|(_, l)| l)
                    .collect(),
            )
        }
    }
}

/// `lines A-B` of the file a print covers, given its derived text.
fn range_text(print: &FilePrint, text: Option<&str>, skip_lines: usize) -> String {
    let total = text.map(|t| t.lines().count());
    match (&print.kind, total) {
        (PrintKind::Lines { start, .. }, Some(n)) => {
            let first = *start as usize + skip_lines;
            format!("lines {first}-{}", *start as usize + n.max(1) - 1)
        }
        (PrintKind::Lines { start, end }, None) => match end {
            Some(e) => format!("lines {start}-{e}"),
            None => format!("lines {start}-end"),
        },
        (PrintKind::Head(n), _) => format!("lines {}-{}", 1 + skip_lines, n),
        (PrintKind::Tail(n), _) => format!("the last {n} lines"),
        (_, Some(n)) => format!("lines {}-{n}", 1 + skip_lines),
        (_, None) => "all of it".to_string(),
    }
}

/// Caps `output` of a file-printing command at `cap` bytes. Within the cap
/// the text is returned unchanged. Past it, the cut lands after the last
/// whole file that fits when the output can be matched to the files
/// (`read` supplies their text), else at a line end; the note lists what is
/// missing.
pub fn cap_file_output(
    output: &str,
    prints: &[FilePrint],
    cap: usize,
    read: &dyn Fn(&str) -> Option<String>,
) -> Capped {
    if output.len() <= cap {
        return Capped {
            text: output.to_string(),
            omitted: Vec::new(),
            note: String::new(),
        };
    }
    let texts: Vec<Option<String>> = prints.iter().map(|p| expected(p, read)).collect();
    let exact = texts.iter().all(Option::is_some) && {
        let joined: String = texts.iter().flatten().map(String::as_str).collect();
        output == joined || output.starts_with(&joined)
    };
    if exact {
        let mut end = 0usize;
        let mut kept = 0usize;
        for text in texts.iter().flatten() {
            if end + text.len() > cap {
                break;
            }
            end += text.len();
            kept += 1;
        }
        if kept > 0 {
            let omitted: Vec<Omitted> = prints[kept..]
                .iter()
                .zip(&texts[kept..])
                .filter(|(p, _)| !matches!(p.kind, PrintKind::Text(_)))
                .map(|(p, t)| Omitted {
                    file: p.file.clone(),
                    range: range_text(p, t.as_deref(), 0),
                })
                .collect();
            let text = output[..end].trim_end_matches('\n').to_string();
            return finish(text, omitted, cap);
        }
        // The first file alone is over the cap: cut it at a line end.
        let first = &prints[0];
        let (cut, shown_lines) = line_cut(output, cap);
        let total = texts[0].as_deref().map_or(0, |t| t.lines().count());
        let mut omitted = vec![Omitted {
            file: first.file.clone(),
            range: match &first.kind {
                PrintKind::Lines { start, .. } => {
                    format!(
                        "lines {}-{}",
                        *start as usize + shown_lines,
                        *start as usize + total.max(1) - 1
                    )
                }
                _ => format!("lines {}-{total}", shown_lines + 1),
            },
        }];
        omitted.extend(
            prints[1..]
                .iter()
                .zip(&texts[1..])
                .filter(|(p, _)| !matches!(p.kind, PrintKind::Text(_)))
                .map(|(p, t)| Omitted {
                    file: p.file.clone(),
                    range: range_text(p, t.as_deref(), 0),
                }),
        );
        return finish(cut, omitted, cap);
    }
    // Unmatched output (numbered, awk, globs, a failing file): cut at a line
    // end and name the files the command printed.
    let (cut, shown_lines) = line_cut(output, cap);
    let total = output.lines().count();
    let files: Vec<&str> = prints
        .iter()
        .filter(|p| !p.file.is_empty())
        .map(|p| p.file.as_str())
        .collect();
    let omitted: Vec<Omitted> = vec![Omitted {
        file: files.join(", "),
        range: format!(
            "output lines {}-{total} (the command printed {} files in order)",
            shown_lines + 1,
            files.len()
        ),
    }];
    finish(cut, omitted, cap)
}

/// The longest prefix of `output` within `cap` bytes that ends at a line
/// end, and how many lines it holds.
fn line_cut(output: &str, cap: usize) -> (String, usize) {
    let mut cut = cap.min(output.len());
    while cut > 0 && !output.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &output[..cut];
    let head = match head.rfind('\n') {
        Some(i) => &head[..i],
        None => head,
    };
    (head.to_string(), head.lines().count())
}

fn finish(text: String, omitted: Vec<Omitted>, cap: usize) -> Capped {
    let list = omitted
        .iter()
        .map(|o| format!("{} ({})", o.file, o.range))
        .collect::<Vec<_>>()
        .join(", ");
    let note = format!(
        "[teumi: file output capped at {cap} bytes. Not shown: {list}. Read them with the `read` tool (offset/limit).]"
    );
    Capped {
        text,
        omitted,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(file: &str) -> FilePrint {
        FilePrint {
            file: file.into(),
            kind: PrintKind::Whole,
        }
    }

    fn files(pairs: &[(&str, String)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    fn body(tag: &str, lines: usize) -> String {
        (1..=lines).map(|i| format!("{tag} line {i}\n")).collect()
    }

    #[test]
    fn output_within_the_cap_is_unchanged() {
        let a = body("a", 10);
        let read = files(&[("a.ts", a.clone())]);
        let out = cap_file_output(&a, &[whole("a.ts")], 10_000, &read);
        assert_eq!(out.text, a);
        assert!(!out.was_cut());
        assert_eq!(out.render(), a);
    }

    #[test]
    fn the_cut_lands_on_a_file_boundary_and_names_the_rest() {
        let (a, b, c) = (body("a", 20), body("b", 20), body("c", 30));
        let read = files(&[
            ("a.ts", a.clone()),
            ("b.ts", b.clone()),
            ("c.ts", c.clone()),
        ]);
        let output = format!("{a}{b}{c}");
        let cap = a.len() + b.len() + 10;
        let out = cap_file_output(
            &output,
            &[whole("a.ts"), whole("b.ts"), whole("c.ts")],
            cap,
            &read,
        );
        assert_eq!(out.text, format!("{a}{b}").trim_end_matches('\n'));
        assert_eq!(
            out.omitted,
            vec![Omitted {
                file: "c.ts".into(),
                range: "lines 1-30".into()
            }]
        );
        assert!(out.note.contains("c.ts (lines 1-30)"), "{}", out.note);
        assert!(out.note.contains("`read`"));
    }

    #[test]
    fn a_first_file_over_the_cap_is_cut_at_a_line_and_the_remainder_named() {
        let (a, b) = (body("a", 100), body("b", 5));
        let read = files(&[("a.ts", a.clone()), ("b.ts", b.clone())]);
        let output = format!("{a}{b}");
        let out = cap_file_output(&output, &[whole("a.ts"), whole("b.ts")], 200, &read);
        assert!(out.text.len() <= 200);
        assert!(out.text.ends_with(char::is_numeric), "{}", out.text);
        let shown = out.text.lines().count();
        assert_eq!(out.omitted[0].file, "a.ts");
        assert_eq!(out.omitted[0].range, format!("lines {}-100", shown + 1));
        assert_eq!(out.omitted[1].file, "b.ts");
    }

    #[test]
    fn sed_ranges_report_original_line_numbers() {
        let a = body("a", 100);
        let read = files(&[("a.ts", a.clone())]);
        let print = FilePrint {
            file: "a.ts".into(),
            kind: PrintKind::Lines {
                start: 20,
                end: Some(80),
            },
        };
        let shown: String = a.split_inclusive('\n').skip(19).take(61).collect();
        let out = cap_file_output(&shown, &[print], 100, &read);
        let first_shown = out.text.lines().count();
        assert_eq!(
            out.omitted[0].range,
            format!("lines {}-80", 20 + first_shown)
        );
    }

    #[test]
    fn echo_separators_are_part_of_the_boundary_math() {
        let (a, b) = (body("a", 20), body("b", 20));
        let read = files(&[("a.ts", a.clone()), ("b.ts", b.clone())]);
        let output = format!("{a}---\n{b}");
        let prints = [
            whole("a.ts"),
            FilePrint {
                file: String::new(),
                kind: PrintKind::Text("---\n".into()),
            },
            whole("b.ts"),
        ];
        let out = cap_file_output(&output, &prints, a.len() + 10, &read);
        assert_eq!(out.omitted.len(), 1);
        assert_eq!(out.omitted[0].file, "b.ts");
    }

    #[test]
    fn output_that_does_not_match_the_files_falls_back_to_a_line_cut() {
        let a = body("a", 50);
        let read = files(&[("a.ts", "something else\n".into())]);
        let out = cap_file_output(&a, &[whole("a.ts")], 100, &read);
        assert!(out.was_cut());
        assert!(out.text.len() <= 100);
        assert!(out.omitted[0].file.contains("a.ts"));
        assert!(out.note.contains("Not shown"));
    }

    #[test]
    fn configure_ignores_tiny_values() {
        configure(Some(10));
        assert_eq!(cap(), DEFAULT_FILE_OUTPUT_CAP);
    }
}
