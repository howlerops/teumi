//! A session as a Markdown file (`/export`, `teumi sessions export`), and the
//! parts of it `/copy` puts on the clipboard. One formatter for every client.

use crate::TranscriptEntry;
use teumi_types::closing::ClosingCheck;

/// What `/copy` says when there is nothing to copy yet.
pub const COPY_NOTHING: &str = "nothing to copy yet";
/// What `/copy code` says when no answer has a code block.
pub const COPY_NO_CODE: &str = "no code block to copy yet";

/// The note after a copy, e.g. `copied the last answer (1.2 KB)`.
pub fn copied_text(code: bool, bytes: usize) -> String {
    let what = if code { "code block" } else { "answer" };
    format!(
        "copied the last {what} ({})",
        crate::human_bytes(bytes as u64)
    )
}

/// The newest answer in `entries`. What the model said to a closing check goes
/// with the answer from before it, by the rule of the engine.
pub fn last_answer<'a>(entries: impl Iterator<Item = &'a TranscriptEntry>) -> Option<String> {
    let entries: Vec<_> = entries.collect();
    let end = entries.iter().rposition(|entry| answer(entry).is_some())?;
    let is_task = |entry: &&TranscriptEntry| matches!(entry, TranscriptEntry::Task { .. });
    let turn = entries[..end].iter().rposition(is_task).unwrap_or(0);
    let mut said = String::new();
    let mut check = ClosingCheck::default();
    let mut reply = "";
    // As the engine did: each check with its reply, the first one first.
    for entry in &entries[turn..=end] {
        match entry {
            TranscriptEntry::User { text } if ClosingCheck::is_one(text) => {
                said = check.answer(&said, reply);
                (check, reply) = (ClosingCheck::start(text), "");
            }
            entry if changed_files(entry) => check.changed(),
            entry => reply = answer(entry).unwrap_or(reply),
        }
    }
    Some(check.answer(&said, reply))
}

fn changed_files(entry: &TranscriptEntry) -> bool {
    match entry {
        TranscriptEntry::ToolSummary { events, .. } => {
            !crate::steps::files_changed(events).is_empty()
        }
        _ => false,
    }
}

/// The last fenced code block of the newest answer that has one, without its
/// fence lines.
pub fn last_code_block<'a>(
    entries: impl DoubleEndedIterator<Item = &'a TranscriptEntry>,
) -> Option<String> {
    answers(entries).find_map(|text| code_blocks(text).pop())
}

fn answers<'a>(
    entries: impl DoubleEndedIterator<Item = &'a TranscriptEntry>,
) -> impl Iterator<Item = &'a str> {
    entries.rev().filter_map(answer)
}

fn answer(entry: &TranscriptEntry) -> Option<&str> {
    match entry {
        TranscriptEntry::Assistant { text } if !text.trim().is_empty() => Some(text.trim()),
        _ => None,
    }
}

/// The fence a line opens or closes: its mark (a run of three or more
/// backticks or tildes) and whether an info string follows.
fn fence(line: &str) -> Option<(char, usize, bool)> {
    let line = line.trim();
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = line.chars().take_while(|c| *c == mark).count();
    (run >= 3).then(|| (mark, run, line.chars().count() > run))
}

/// Every closed fenced block of `text`, in order, without its fence lines.
/// The indent of the opening fence (a block inside a list) is removed.
fn code_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<(char, usize, usize, Vec<&str>)> = None;
    for line in text.lines() {
        match (&mut open, fence(line)) {
            (None, Some((mark, run, _))) => {
                let indent = line.len() - line.trim_start().len();
                open = Some((mark, run, indent, Vec::new()));
            }
            (Some((mark, run, _, _)), Some((m, r, false))) if *mark == m && r >= *run => {
                if let Some((_, _, _, lines)) = open.take() {
                    blocks.push(lines.join("\n"));
                }
            }
            (Some((_, _, indent, lines)), _) => {
                let blank = line.len() - line.trim_start_matches(' ').len();
                lines.push(&line[blank.min(*indent)..]);
            }
            (None, None) => {}
        }
    }
    blocks
}

/// A file name for a session's export: `teumi-<title words>-<short id>.md`.
pub fn export_file_name(title: &str, id: &str) -> String {
    let words = crate::slash::skill_slug(title);
    let short: String = id.chars().take(8).collect();
    if words.is_empty() {
        format!("teumi-{short}.md")
    } else {
        format!("teumi-{words}-{short}.md")
    }
}

/// `lines` in a fence longer than any backtick run they hold.
fn fenced(info: &str, lines: &[String]) -> String {
    let longest = lines
        .iter()
        .flat_map(|line| line.split(|c| c != '`'))
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{info}\n{}\n{fence}", lines.join("\n"))
}

fn quoted(lines: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    lines
        .into_iter()
        .map(|line| format!("> {}", line.as_ref()).trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The session as a Markdown document: what each side said in full, tool
/// activity as its one-line summary, and the shell commands the user ran.
/// Tool output and private (`!!`) commands stay out.
pub fn export_markdown(title: &str, id: &str, entries: &[TranscriptEntry]) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = if title.is_empty() {
        "Teumi session"
    } else {
        &title
    };
    let mut parts = vec![format!("# {title}"), format!("_Teumi session {id}_")];
    // Who spoke last, so consecutive answers share one heading.
    let mut speaker = "";
    for (i, entry) in entries.iter().enumerate() {
        let (who, block) = match entry {
            TranscriptEntry::Task { text } => {
                speaker = "";
                ("You", text.trim().to_string())
            }
            TranscriptEntry::Assistant { text } => ("Teumi", text.trim().to_string()),
            TranscriptEntry::User { text } => (speaker, quoted(crate::harness_note_rows(text))),
            TranscriptEntry::ToolSummary { line, .. } => ("Teumi", quoted([line])),
            TranscriptEntry::Swarm { lines } => ("Teumi", quoted(lines)),
            TranscriptEntry::Shell {
                command,
                lines,
                private: false,
                ..
            } => (
                "You",
                fenced("console", &crate::shell_rows(command, lines, false)),
            ),
            TranscriptEntry::Shell { .. } => continue,
            TranscriptEntry::Compaction { .. } => (
                speaker,
                "_Older turns were compacted here for the model._".to_string(),
            ),
            // Only the plan as it ended up: each write replaces the last.
            TranscriptEntry::Plan { items } => {
                let later = entries[i + 1..]
                    .iter()
                    .take_while(|e| !matches!(e, TranscriptEntry::Task { .. }))
                    .any(|e| matches!(e, TranscriptEntry::Plan { .. }));
                if later || items.is_empty() {
                    continue;
                }
                let rows = items.iter().map(|item| {
                    let mark = if item.status == "done" { 'x' } else { ' ' };
                    format!("- [{mark}] {}", item.text)
                });
                ("Teumi", rows.collect::<Vec<_>>().join("\n"))
            }
            TranscriptEntry::GenerativeUi { ui } => ("Teumi", crate::gen_ui::markdown(ui)),
            TranscriptEntry::Review {
                summary, findings, ..
            } => (
                "Teumi",
                quoted(
                    std::iter::once(summary.clone())
                        .chain(findings.iter().map(|f| format!("- {f}"))),
                ),
            ),
            TranscriptEntry::Note { text } => (speaker, quoted([text])),
            TranscriptEntry::Model { .. }
            | TranscriptEntry::Steered
            | TranscriptEntry::Changes { .. }
            | TranscriptEntry::Usage { .. } => continue,
        };
        if block.is_empty() {
            continue;
        }
        if who != speaker && !who.is_empty() {
            parts.push(format!("## {who}"));
            speaker = who;
        }
        parts.push(block);
    }
    parts.join("\n\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(text: &str) -> TranscriptEntry {
        TranscriptEntry::Task { text: text.into() }
    }
    fn answer(text: &str) -> TranscriptEntry {
        TranscriptEntry::Assistant { text: text.into() }
    }
    fn shell(command: &str, private: bool) -> TranscriptEntry {
        TranscriptEntry::Shell {
            command: command.into(),
            lines: vec!["a ``` b".into()],
            is_error: false,
            private,
        }
    }
    fn plan(status: &str) -> TranscriptEntry {
        TranscriptEntry::Plan {
            items: vec![teumi_types::PlanItem {
                text: "fix it".into(),
                done_criteria: "works".into(),
                status: status.into(),
            }],
        }
    }

    #[test]
    fn copy_keeps_the_answer_from_before_a_closing_check() {
        let summary = "The parser is in.\n\nIt takes tabs too.";
        let why = "The `todo!()` stays: you asked for the frame only.";
        let fix = "The port is 9090 now.";
        let check = |text: &str| TranscriptEntry::User { text: text.into() };
        let edit = TranscriptEntry::ToolSummary {
            line: "edited 1 file".into(),
            events: vec![crate::ToolEvent {
                name: "edit".into(),
                files: vec![crate::steps::FileChange::default()],
                ..crate::ToolEvent::default()
            }],
        };
        let copied = |entries: &[TranscriptEntry]| last_answer(entries.iter()).unwrap();
        let shortcuts = || check("Before you finish: these places in your work");
        let looked = [task("t"), answer(summary), shortcuts(), answer(why)];
        assert_eq!(copied(&looked), format!("{summary}\n\n{why}"));
        // Two checks, the first of which led to a change.
        let both = [
            task("t"),
            answer(summary),
            check("Before finishing: re-check"),
            edit,
            answer(fix),
            shortcuts(),
            answer(why),
        ];
        assert_eq!(copied(&both), format!("{summary}\n\n{fix}\n\n{why}"));
        // The next question has an answer of its own.
        let next = [&looked[..], &[task("and?"), answer("No.")]].concat();
        assert_eq!(copied(&next), "No.");
    }

    #[test]
    fn copy_takes_the_newest_answer_and_the_newest_code_block() {
        let entries = [
            task("t"),
            answer("```rust\nfn a() {}\n```\nand\n\n1. x\n   ~~~sh\n   ls\n     -l\n   ~~~\n"),
            answer("Done, no code."),
            answer("  "),
        ];
        assert_eq!(
            last_answer(entries.iter()).as_deref(),
            Some("Done, no code.")
        );
        assert_eq!(last_code_block(entries.iter()).as_deref(), Some("ls\n  -l"));
        assert_eq!(last_answer([task("t")].iter()), None);
        assert_eq!(last_code_block([answer("```\nnever closed")].iter()), None);
        // A longer fence holds a shorter one.
        let nested = [answer("````md\n```\nx\n```\n````")];
        assert_eq!(
            last_code_block(nested.iter()).as_deref(),
            Some("```\nx\n```")
        );
    }

    #[test]
    fn the_export_reads_as_a_conversation() {
        let entries = vec![
            task("fix the bug"),
            plan("pending"),
            TranscriptEntry::ToolSummary {
                line: "2 tools".into(),
                events: vec![],
            },
            plan("done"),
            answer("Fixed."),
            TranscriptEntry::User {
                text: "Verification passed:\nall ok".into(),
            },
            shell("ls", false),
            shell("cat secret", true),
            task("thanks"),
            answer("Any time."),
        ];
        let text = export_markdown("Fix  the\nbug", "1a2b", &entries);
        assert_eq!(
            text,
            "# Fix the bug\n\n_Teumi session 1a2b_\n\n## You\n\nfix the bug\n\n## Teumi\n\n> 2 tools\n\n\
             - [x] fix it\n\nFixed.\n\n> \u{21b3} verification passed\n\n## You\n\n\
             ````console\n$ ls\na ``` b\n````\n\n## You\n\nthanks\n\n## Teumi\n\nAny time.\n"
        );
    }

    #[test]
    fn export_names_are_safe_file_names() {
        let id = "1a2b3c4d-0000";
        assert_eq!(
            export_file_name("Fix ../the Bug!", id),
            "teumi-fix-the-bug-1a2b3c4d.md"
        );
        assert_eq!(export_file_name("\u{4f60}", id), "teumi-1a2b3c4d.md");
    }
}
