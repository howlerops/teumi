//! A unified diff as rows a client can show, walk and pin notes on, and a
//! page of text as the same rows, without the notes.

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    /// A changed file; the text is its path and its counts. On a page, a
    /// heading.
    File,
    /// Where the next lines are in the file.
    Hunk,
    Context,
    Added,
    Removed,
    /// Something git says about the file, or a part that is not shown.
    Info,
    /// A line of a page.
    Text,
}

/// One row of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRow {
    pub kind: DiffKind,
    /// The file it belongs to, as the change leaves it (a deleted file: as it
    /// was).
    pub path: String,
    /// The line in the new file; in the old one for a removed line.
    pub line: Option<u32>,
    /// Without the leading sign, tabs as spaces.
    pub text: String,
}

/// A change, ready to show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffView {
    pub title: String,
    pub rows: Vec<DiffRow>,
    /// The end is missing: the change is longer than is shown.
    pub cut: bool,
    /// Text to read: no change, and nothing to pin a note on.
    pub page: bool,
}

/// Read a page: a line that starts with `#` is a heading.
pub fn page_rows(text: &str) -> Vec<DiffRow> {
    text.trim_end()
        .lines()
        .map(|line| {
            let heading = line.trim_start_matches('#').strip_prefix(' ');
            let (kind, text) = match heading {
                Some(heading) if line.starts_with('#') => (DiffKind::File, heading),
                _ => (DiffKind::Text, line),
            };
            DiffRow {
                kind,
                path: String::new(),
                line: None,
                text: text.replace('\t', "    "),
            }
        })
        .collect()
}

/// Read a `git diff`.
pub fn diff_rows(diff: &str) -> Vec<DiffRow> {
    let mut rows: Vec<DiffRow> = Vec::new();
    // The file row being counted, its counts, and the lines a hunk still has.
    let mut file = None;
    let mut counts = (0, 0);
    let (mut old, mut new) = (0u32, 0u32);
    let (mut old_left, mut new_left) = (0u32, 0u32);
    for line in diff.lines() {
        let in_hunk = old_left > 0 || new_left > 0;
        if !in_hunk && line.starts_with("diff --git ") {
            close(&mut rows, file, counts);
            counts = (0, 0);
            file = Some(rows.len());
            rows.push(DiffRow {
                kind: DiffKind::File,
                path: git_line_path(line),
                line: None,
                text: String::new(),
            });
            continue;
        }
        let path = file
            .map(|at: usize| rows[at].path.clone())
            .unwrap_or_default();
        let mut push = |kind, line, text: &str| {
            rows.push(DiffRow {
                kind,
                path: path.clone(),
                line,
                text: text.replace('\t', "    "),
            });
        };
        if in_hunk {
            match line.chars().next() {
                Some('+') => {
                    push(DiffKind::Added, Some(new), &line[1..]);
                    counts.0 += 1;
                    new += 1;
                    new_left = new_left.saturating_sub(1);
                }
                Some('-') => {
                    push(DiffKind::Removed, Some(old), &line[1..]);
                    counts.1 += 1;
                    old += 1;
                    old_left = old_left.saturating_sub(1);
                }
                Some('\\') => {}
                _ => {
                    // Some tools drop the space of an empty context line.
                    push(DiffKind::Context, Some(new), line.get(1..).unwrap_or(""));
                    old += 1;
                    new += 1;
                    old_left = old_left.saturating_sub(1);
                    new_left = new_left.saturating_sub(1);
                }
            }
        } else if let Some(((old_at, old_count), (new_at, new_count))) = hunk(line) {
            push(DiffKind::Hunk, None, line);
            (old, new) = (old_at, new_at);
            (old_left, new_left) = (old_count, new_count);
        } else if let Some(name) = line.strip_prefix("+++ ").or(line.strip_prefix("--- ")) {
            // The exact name, unless this side has none (`/dev/null`).
            if let (Some(at), Some(name)) = (file, side_path(name)) {
                rows[at].path = name;
            }
        } else if !(line.is_empty() || line.starts_with("index ") || line.starts_with('\\')) {
            push(DiffKind::Info, None, line);
        }
    }
    close(&mut rows, file, counts);
    rows
}

/// Write a file row's text now that its lines are counted.
fn close(rows: &mut [DiffRow], file: Option<usize>, (added, removed): (u32, u32)) {
    if let Some(at) = file {
        rows[at].text = format!("{}  +{added} -{removed}", rows[at].path);
    }
}

/// The path in `diff --git a/x b/x`, for a file with no `+++` line. A path
/// with spaces makes the line ambiguous; both halves are the same then.
fn git_line_path(line: &str) -> String {
    let names = line.trim_start_matches("diff --git ");
    let half = names.len() / 2;
    match (names.get(..half), names.get(half + 1..)) {
        (Some(a), Some(b)) if a.get(2..) == b.get(2..) => side_path(b),
        _ => names.rsplit_once(" b/").map(|(_, b)| b.to_string()),
    }
    .unwrap_or_else(|| names.to_string())
}

fn side_path(name: &str) -> Option<String> {
    let name = name.trim_end_matches('\t').trim_matches('"');
    let name = name.strip_prefix("a/").or(name.strip_prefix("b/"))?;
    Some(name.to_string())
}

type Side = (u32, u32);

/// The start and length of both sides of `@@ -1,2 +3,4 @@`.
fn hunk(line: &str) -> Option<(Side, Side)> {
    let (old, rest) = line.strip_prefix("@@ -")?.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let side = |text: &str| -> Option<Side> {
        let (at, count) = text.split_once(',').unwrap_or((text, "1"));
        Some((at.parse().ok()?, count.parse().ok()?))
    };
    Some((side(old)?, side(new)?))
}

/// The row as a terminal line: its line number and sign, then the text.
pub fn diff_row_text(row: &DiffRow) -> String {
    let sign = match row.kind {
        DiffKind::Added => '+',
        DiffKind::Removed => '-',
        DiffKind::Context => ' ',
        DiffKind::File | DiffKind::Hunk | DiffKind::Info | DiffKind::Text => {
            return row.text.clone()
        }
    };
    let line = row.line.map(|line| line.to_string()).unwrap_or_default();
    format!("{line:>5} {sign}{}", row.text)
}

/// The message that hands the notes pinned on a diff to the agent, in the
/// diff's order.
pub fn diff_notes_message(title: &str, notes: &[(&DiffRow, &str)]) -> String {
    let mut out = format!("Notes on the diff ({title}):\n");
    for (row, note) in notes {
        out.push_str("\n- `");
        out.push_str(&row.path);
        if let Some(line) = row.line {
            out.push_str(&format!(":{line}"));
        }
        out.push('`');
        if row.kind == DiffKind::Removed {
            out.push_str(" (removed line)");
        }
        out.push_str(&format!(": {}", note.trim()));
        if row.line.is_some() && !row.text.trim().is_empty() {
            out.push_str(&format!("\n  `{}`", row.text.trim().replace('`', "'")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1..2 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -3,3 +3,3 @@ fn a() {
 keep
-\told
+\tnew
 end
diff --git a/gone b/gone
deleted file mode 100644
--- a/gone
+++ /dev/null
@@ -1 +0,0 @@
---- dashes
diff --git a/logo.png b/logo.png
Binary files a/logo.png and b/logo.png differ
";

    #[test]
    fn rows_have_their_file_their_line_and_their_counts() {
        let rows = diff_rows(DIFF);
        let said: Vec<(DiffKind, Option<u32>, &str)> = rows
            .iter()
            .map(|r| (r.kind, r.line, r.text.as_str()))
            .collect();
        use DiffKind::*;
        assert_eq!(
            said,
            [
                (File, None, "src/a.rs  +1 -1"),
                (Hunk, None, "@@ -3,3 +3,3 @@ fn a() {"),
                (Context, Some(3), "keep"),
                (Removed, Some(4), "    old"),
                (Added, Some(4), "    new"),
                (Context, Some(5), "end"),
                (File, None, "gone  +0 -1"),
                (Info, None, "deleted file mode 100644"),
                (Hunk, None, "@@ -1 +0,0 @@"),
                (Removed, Some(1), "--- dashes"),
                (File, None, "logo.png  +0 -0"),
                (Info, None, "Binary files a/logo.png and b/logo.png differ"),
            ]
        );
        assert!(rows[6..10].iter().all(|r| r.path == "gone"));
        assert_eq!(diff_row_text(&rows[4]), "    4 +    new");
        assert_eq!(git_line_path("diff --git a/my file b/my file"), "my file");
        assert!(diff_rows("").is_empty());
    }

    #[test]
    fn a_page_is_headings_and_lines() {
        let rows = page_rows("# v1\n- a #1\n#2 is no heading\n\n");
        let said: Vec<(DiffKind, &str)> = rows.iter().map(|r| (r.kind, r.text.as_str())).collect();
        use DiffKind::*;
        assert_eq!(
            said,
            [(File, "v1"), (Text, "- a #1"), (Text, "#2 is no heading")]
        );
    }

    #[test]
    fn notes_name_the_line_and_quote_it() {
        let rows = diff_rows(DIFF);
        let text = diff_notes_message(
            "uncommitted changes",
            &[(&rows[4], "why? "), (&rows[6], "keep this file")],
        );
        assert_eq!(
            text,
            "Notes on the diff (uncommitted changes):\n\n- `src/a.rs:4`: why?\n  `new`\n\
             - `gone`: keep this file"
        );
    }
}
