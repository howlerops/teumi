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

use ignore::overrides::OverrideBuilder;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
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

/// Files looked for in one output.
const MAX_SHOWN: usize = 50;

/// Entries of the project looked at for the names of printed files.
const MAX_LOOKED_AT: usize = 5_000;

/// Whether a command may print files that it finds by itself.
pub fn prints_found_files(command: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let prints = |w: &str| matches!(w, "cat" | "head" | "tail" | "sed" | "awk" | "nl");
    let finds =
        command.contains(['$', '`']) || command.contains("xargs") || command.contains("-exec");
    finds && command.split(|c| !word(c)).any(prints)
}

/// The project files that a command may have printed without naming them to the
/// program that prints: `find . -name a.py | xargs cat -n`, `for f in $(git
/// ls-files src); do echo "$f"; cat "$f"; done`. Their names stand in the
/// command or in its output; whether they were shown whole, [`shown_whole`]
/// tells by their text.
pub fn found_files(dir: &Path, command: &str, output: &str) -> Vec<String> {
    if !prints_found_files(command) {
        return Vec::new();
    }
    let named: HashSet<&str> = [command, output]
        .iter()
        .flat_map(|text| text.split(|c: char| c.is_whitespace() || "/'\"`:;()".contains(c)))
        .collect();
    let walk = crate::common::walk_builder_with(dir, |_| true).build();
    let files = walk.flatten().take(MAX_LOOKED_AT).filter(|entry| {
        entry.file_type().is_some_and(|kind| kind.is_file())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| named.contains(name))
    });
    let files = files.take(MAX_SHOWN);
    files
        .map(|entry| entry.path().display().to_string())
        .collect()
}

/// The files among `names` (globs in the last part allowed) whose text stands
/// whole in `output`, plain or as `cat -n` numbers it, with that text.
pub fn shown_whole(dir: &Path, names: &[String], output: &str) -> Vec<(PathBuf, String)> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for name in names {
        let path = crate::common::resolve_path(dir, name);
        if path.is_file() {
            paths.push(path);
        } else if let (Some(parent), true) = (path.parent(), name.contains(['*', '?', '['])) {
            let Ok(pattern) = path.strip_prefix(parent) else {
                continue;
            };
            let mut glob = OverrideBuilder::new(parent);
            let _ = glob.add(&pattern.to_string_lossy());
            let (Ok(glob), Ok(entries)) = (glob.build(), std::fs::read_dir(parent)) else {
                continue;
            };
            let found = entries.flatten().map(|entry| entry.path());
            let named = found.filter(|path| glob.matched(path, false).is_whitelist());
            paths.extend(named.filter(|path| path.is_file()).take(MAX_SHOWN));
        }
    }
    let small = |path: &PathBuf| {
        let size = std::fs::metadata(path).map(|meta| meta.len());
        size.is_ok_and(|size| size <= output.len() as u64)
    };
    let files = paths.into_iter().filter(small).take(MAX_SHOWN);
    let texts = files.filter_map(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        let numbered = || {
            let lines = text.lines().enumerate();
            let lines = lines.map(|(n, line)| format!("{:>6}\t{line}\n", n + 1));
            lines.collect::<String>()
        };
        let shown = !text.trim().is_empty() && (holds(output, &text) || holds(output, &numbered()));
        shown.then_some((path, text))
    });
    texts.collect()
}

/// Whether whole lines of `output` are `text`, blank ones at its end aside.
fn holds(output: &str, text: &str) -> bool {
    let text = text.trim_end_matches('\n');
    output.match_indices(text).any(|(at, _)| {
        let after = &output[at + text.len()..];
        (at == 0 || output[..at].ends_with('\n')) && (after.is_empty() || after.starts_with('\n'))
    })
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

    #[test]
    fn a_file_is_shown_whole_when_all_its_lines_stand_in_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let put = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        put("a.js", "one\ntwo\n");
        put("b.js", "three\n\n");
        put("c.txt", "four\n");
        put("empty.js", "\n");
        let shown = |names: &[&str], output: &str| {
            let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            let found = shown_whole(dir.path(), &names, output).into_iter();
            let mut found: Vec<String> = found
                .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            found.sort();
            found
        };
        assert_eq!(shown(&["a.js"], "x\none\ntwo\nthree"), ["a.js"]);
        assert_eq!(shown(&["a.js"], "     1\tone\n     2\ttwo"), ["a.js"]);
        assert_eq!(shown(&["*.js"], "one\ntwo\nthree\nfour"), ["a.js", "b.js"]);
        // Neither the first line alone nor a part of longer lines will do.
        for output in ["one", "none\ntwo", "one\ntwo more", ""] {
            assert!(shown(&["a.js", "empty.js", "gone.js"], output).is_empty());
        }
    }

    #[test]
    fn files_that_a_command_finds_by_itself_are_known_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        for name in ["store.py", "src/other.py", "last.py"] {
            std::fs::write(dir.path().join(name), "x = 1\n").unwrap();
        }
        let found = |command: &str, output: &str| {
            let found = found_files(dir.path(), command, output).into_iter();
            let mut found: Vec<String> = found
                .map(|path| path.rsplit('/').next().unwrap().to_string())
                .collect();
            found.sort();
            found
        };
        let find = "find . -name store.py -not -path '*/node_modules/*' | xargs cat -n";
        assert_eq!(found(find, "     1\tx = 1\n"), ["store.py"]);
        assert_eq!(
            found("find . -name store.py -exec cat {} +", "x = 1"),
            ["store.py"]
        );
        let each = "for f in $(git ls-files); do echo \"== $f\"; cat \"$f\"; done";
        let output = "== src/other.py\nx = 1\n== store.py\nx = 1\n";
        assert_eq!(found(each, output), ["other.py", "store.py"]);
        // Nothing is printed, or the files are named as they are.
        for command in [
            "find . -name store.py",
            "cat store.py",
            "echo $HOME store.py",
        ] {
            assert!(found(command, "store.py\n").is_empty(), "{command}");
        }
    }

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
