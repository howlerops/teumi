//! git: `status` without the hint lines, `log` one line per commit, and
//! push / pull / fetch / clone without transfer progress.

use super::{keep_unless, tidy_blanks};

/// Entries kept per `git status` section before the rest are counted.
const STATUS_SECTION_CAP: usize = 40;
/// Commits kept from a plain `git log`.
const LOG_CAP: usize = 60;

pub(super) fn status(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_section = 0usize;
    let mut hidden = 0usize;
    for line in lines {
        let trimmed = line.trim();
        // `(use "git add <file>..." to ...)` and friends.
        if trimmed.starts_with("(use \"git")
            || trimmed.starts_with("(commit or discard")
            || trimmed.starts_with("(fix conflicts")
            || trimmed.starts_with("(all conflicts fixed")
        {
            continue;
        }
        if trimmed.starts_with("no changes added to commit") {
            out.push("no changes added to commit".to_string());
            continue;
        }
        if trimmed.is_empty() {
            flush_hidden(&mut out, &mut hidden);
            in_section = 0;
            continue;
        }
        if line.starts_with('\t') || line.starts_with("        ") {
            in_section += 1;
            if in_section > STATUS_SECTION_CAP {
                hidden += 1;
                continue;
            }
        } else {
            flush_hidden(&mut out, &mut hidden);
            in_section = 0;
        }
        out.push(line.clone());
    }
    flush_hidden(&mut out, &mut hidden);
    out
}

fn flush_hidden(out: &mut Vec<String>, hidden: &mut usize) {
    if *hidden > 0 {
        out.push(format!("\t... and {hidden} more"));
        *hidden = 0;
    }
}

/// `commit <sha>` / `Author:` / `Date:` / message blocks become
/// `<sha7> <date> <author>: <subject>`, like `git log --oneline` with a
/// little more. Merge lines and anything unexpected are kept.
pub(super) fn log(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut commits = 0usize;
    let mut current: Option<Commit> = None;
    for line in lines {
        if let Some(rest) = line.strip_prefix("commit ") {
            if let Some(done) = current.take() {
                done.push_to(&mut out, &mut commits);
            }
            // `commit abc123 (HEAD -> main, origin/main)`: keep the refs.
            current = Some(Commit {
                sha: rest.trim().to_string(),
                ..Commit::default()
            });
            continue;
        }
        let Some(commit) = current.as_mut() else {
            out.push(line.clone());
            continue;
        };
        if let Some(rest) = line.strip_prefix("Author:") {
            commit.author = rest.split('<').next().unwrap_or("").trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Date:") {
            commit.date = short_date(rest.trim());
        } else if line.starts_with("Merge:") {
            // The subject says it is a merge.
        } else if let Some(text) = line.strip_prefix("    ") {
            if commit.subject.is_none() {
                commit.subject = Some(text.trim().to_string());
            } else if !text.trim().is_empty() {
                commit.extra_body += 1;
            }
        } else if !line.trim().is_empty() {
            out.push(line.clone());
        }
    }
    if let Some(done) = current.take() {
        done.push_to(&mut out, &mut commits);
    }
    if commits > LOG_CAP {
        out.push(format!("... and {} older commits", commits - LOG_CAP));
    }
    out
}

#[derive(Default)]
struct Commit {
    sha: String,
    author: String,
    date: String,
    subject: Option<String>,
    extra_body: usize,
}

impl Commit {
    fn push_to(self, out: &mut Vec<String>, commits: &mut usize) {
        *commits += 1;
        if *commits > LOG_CAP {
            return;
        }
        let mut row = format!("{} {}", short(&self.sha), self.date);
        if !self.author.is_empty() {
            row.push(' ');
            row.push_str(&self.author);
        }
        row.push_str(": ");
        row.push_str(self.subject.as_deref().unwrap_or(""));
        if self.extra_body > 0 {
            row.push_str(&format!(" (+{} body lines)", self.extra_body));
        }
        out.push(row);
    }
}

/// `abc123def... (HEAD -> main)` -> `abc123d (HEAD -> main)`.
fn short(sha: &str) -> String {
    let (hash, refs) = match sha.split_once(' ') {
        Some((h, r)) => (h, Some(r)),
        None => (sha, None),
    };
    let hash: String = hash.chars().take(7).collect();
    match refs {
        Some(r) => format!("{hash} {r}"),
        None => hash,
    }
}

/// `Thu Dec 17 10:02:03 2026 -0700` -> `Dec 17 2026`; anything else as is.
fn short_date(date: &str) -> String {
    let parts: Vec<&str> = date.split_whitespace().collect();
    if parts.len() >= 5 && parts[3].contains(':') {
        format!("{} {} {}", parts[1], parts[2], parts[4])
    } else {
        date.to_string()
    }
}

/// Transfer progress that tells the model nothing.
pub(super) fn transfer(lines: &[String]) -> Vec<String> {
    const NOISE: [&str; 13] = [
        "Enumerating objects",
        "Counting objects",
        "Compressing objects",
        "Writing objects",
        "Receiving objects",
        "Resolving deltas",
        "Unpacking objects",
        "Delta compression using",
        "Total ",
        "Updating files",
        "Checking out files",
        "Filtering content",
        "Auto packing",
    ];
    let kept = keep_unless(lines, |line| {
        let body = line.trim().strip_prefix("remote:").unwrap_or(line).trim();
        body.is_empty() || NOISE.iter().any(|n| body.starts_with(n))
    });
    tidy_blanks(kept)
}

#[cfg(test)]
mod tests {
    use super::super::compress;

    #[test]
    fn status_drops_hints_and_caps_long_sections() {
        let mut raw = String::from(
            "On branch main\n\
             Your branch is up to date with 'origin/main'.\n\
             \n\
             Changes not staged for commit:\n\
             \x20 (use \"git add <file>...\" to update what will be committed)\n\
             \x20 (use \"git restore <file>...\" to discard changes in working directory)\n\
             \tmodified:   src/lib.rs\n\
             \n\
             Untracked files:\n\
             \x20 (use \"git add <file>...\" to include in what will be committed)\n",
        );
        for i in 0..50 {
            raw.push_str(&format!("\tnotes/file-{i}.txt\n"));
        }
        raw.push_str("\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n");
        let c = compress("git status", &raw, Some(0)).expect("trimmed");
        assert!(c
            .text
            .starts_with("On branch main\nYour branch is up to date"));
        assert!(c
            .text
            .contains("Changes not staged for commit:\n\tmodified:   src/lib.rs"));
        assert!(!c.text.contains("(use \"git"));
        assert!(c.text.contains("\tnotes/file-39.txt\n\t... and 10 more"));
        assert!(!c.text.contains("file-40"));
        assert!(c.text.ends_with("no changes added to commit"));
    }

    #[test]
    fn log_is_one_line_per_commit() {
        let mut raw = String::new();
        for i in 0..8 {
            raw.push_str(&format!(
                "commit {i}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa{}\n\
                 Author: Ada Lovelace <ada@example.com>\n\
                 Date:   Thu Dec 17 10:02:03 2026 -0700\n\
                 \n\
                 \x20   Fix the parser for case {i}\n\
                 \n\
                 \x20   Longer explanation that spans\n\
                 \x20   two lines.\n\
                 \n",
                if i == 0 {
                    " (HEAD -> main, origin/main)"
                } else {
                    ""
                }
            ));
        }
        let c = compress("git log", &raw, Some(0)).expect("trimmed");
        let lines: Vec<&str> = c.text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert_eq!(
            lines[0],
            "0aaaaaa (HEAD -> main, origin/main) Dec 17 2026 Ada Lovelace: Fix the parser for case 0 (+2 body lines)"
        );
    }

    #[test]
    fn push_keeps_result_and_errors_but_not_progress() {
        let raw = "Enumerating objects: 15, done.\n\
                   Counting objects: 100% (15/15), done.\n\
                   Delta compression using up to 10 threads\n\
                   Compressing objects: 100% (8/8), done.\n\
                   Writing objects: 100% (8/8), 1.20 KiB | 1.20 MiB/s, done.\n\
                   Total 8 (delta 6), reused 0 (delta 0), pack-reused 0\n\
                   remote: Resolving deltas: 100% (6/6), completed with 6 local objects.\n\
                   remote:\n\
                   remote: Create a pull request for 'feat' on GitHub by visiting:\n\
                   remote:      https://github.com/o/r/pull/new/feat\n\
                   remote:\n\
                   To github.com:o/r.git\n\
                   \x20! [rejected]        main -> main (fetch first)\n\
                   error: failed to push some refs to 'github.com:o/r.git'\n";
        let c = compress("git push", raw, Some(1)).expect("trimmed");
        assert_eq!(
            c.text,
            "remote: Create a pull request for 'feat' on GitHub by visiting:\n\
             remote:      https://github.com/o/r/pull/new/feat\n\
             To github.com:o/r.git\n\
             \x20! [rejected]        main -> main (fetch first)\n\
             error: failed to push some refs to 'github.com:o/r.git'"
        );
    }
}
