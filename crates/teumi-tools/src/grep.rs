//! `grep` tool (LEDGER T1) — case-insensitive regex search over text files.

use crate::common::{arg_str, resolve_path, tool_err, MAX_INPUT_BYTES};
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use crate::walk::{self, Walk};
use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use teumi_core::{Result, Tool, ToolCtx, ToolOutcome, ToolSpec};

/// Maximum number of matches returned per call.
pub const MAX_MATCHES: usize = 50;
/// Per-line display cap (in chars) before truncation.
pub const MAX_LINE_CHARS: usize = 240;
const MAX_BYTES: usize = 48 * 1024;

/// Case-insensitive regex search across text files. Honors `.gitignore`,
/// skips hidden entries, vendored/build dirs and binary (NUL-containing)
/// files. Output is `path:lineno: line`, capped at 50 matches. No matches is
/// an error outcome (expected failure), matching the frozen `Tool` contract.
pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Case-insensitive regex search over text files under path (default \
                          `.`). Respects .gitignore, skips binary files. Output \
                          `path:lineno: line`, capped at 50 matches; prefer targeted patterns."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Rust regex, matched case-insensitively."},
                    "path": {"type": "string", "description": "File or dir to search (default `.`)."}
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        const NAME: &str = "grep";
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(pattern) = arg_str(&args, "pattern") else {
            return Ok(tool_err(NAME, "missing `pattern`", MAX_BYTES));
        };
        let re = match RegexBuilder::new(pattern)
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
        {
            Ok(re) => re,
            Err(e) => {
                return Ok(tool_err(
                    NAME,
                    format!("invalid regex `{pattern}`: {e}"),
                    MAX_BYTES,
                ))
            }
        };
        let root = resolve_path(&ctx.working_dir, arg_str(&args, "path").unwrap_or("."));
        match std::fs::metadata(&root) {
            Err(_) => {
                return Ok(tool_err(
                    NAME,
                    format!("path not found: {}", root.display()),
                    MAX_BYTES,
                ))
            }
            Ok(meta) if !meta.is_dir() && !meta.is_file() => {
                return Ok(tool_err(
                    NAME,
                    format!("not a regular file: {}", root.display()),
                    MAX_BYTES,
                ))
            }
            Ok(_) => {}
        }

        // Display paths relative to the working dir, not the search root.
        let display_root = ctx.working_dir.clone();
        let pattern_owned = pattern.to_string();
        let found: Arc<Found> = Arc::default();
        let walked = {
            let (root, found) = (root.clone(), Arc::clone(&found));
            walk::watch(&root.clone(), walk::Limits::default(), move |walk| {
                collect_matches(walk, &root, &display_root, &re, &pattern_owned, &found);
            })
            .await
        };
        let gaps = walked.gaps(&ctx.working_dir).join("\n");
        let (matches, skipped) = found.take_sorted();
        let skipped_note = format!("{skipped} files skipped (too large or not regular)");

        if matches.is_empty() {
            let mut message = "no matches".to_string();
            if skipped > 0 {
                message.push_str(&format!("\n{skipped_note}"));
            }
            if !gaps.is_empty() {
                message.push_str(&format!("\n{gaps}"));
            }
            return Ok(tool_err(NAME, message, MAX_BYTES));
        }
        let truncated = matches.len() > MAX_MATCHES;
        let mut body = matches
            .into_iter()
            .take(MAX_MATCHES)
            .collect::<Vec<_>>()
            .join("\n");
        if truncated {
            body.push_str("\n… [more matches elided]");
        }
        if skipped > 0 {
            body.push_str(&format!("\n{skipped_note}"));
        }
        if !gaps.is_empty() {
            body.push_str(&format!("\n{gaps}"));
        }
        Ok(ToolOutcome::ok(reduce_output(body, MAX_BYTES)))
    }
}

/// Matches kept before the walk stops: well past [`MAX_MATCHES`], so the 50
/// shown (the first in path order among those found) are stable, but a
/// pattern that matches everywhere does not read the whole tree.
const STOP_AFTER: usize = MAX_MATCHES * 4;

/// A regex that matches wherever the line regex does, run once over a whole
/// file to rule it out without scanning line by line. `None` when the
/// pattern holds an anchor (`\A`, `\z`) or an inline flag change that the
/// whole-file view would read differently.
fn file_prefilter(pattern: &str) -> Option<Regex> {
    if pattern.contains("\\A") || pattern.contains("\\z") || pattern.contains("(?-") {
        return None;
    }
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .multi_line(true)
        .crlf(true)
        .size_limit(1 << 20)
        .build()
        .ok()
}

/// One file's result.
enum FileResult {
    Skipped,
    Matches(Vec<(usize, String)>),
}

/// Reads `path` (a regular file within the size cap, not binary) and returns
/// its matching lines, at most [`STOP_AFTER`] of them.
fn search_file(path: &std::path::Path, re: &Regex, prefilter: Option<&Regex>) -> FileResult {
    use std::io::Read;
    // One open and one fstat, not two stats and an open. O_NONBLOCK keeps
    // the open of a FIFO from waiting for a writer; the fstat then refuses
    // anything that is not a regular file (a device behind a symlink, a
    // FIFO) before a byte is read.
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return FileResult::Skipped;
    };
    let Ok(meta) = file.metadata() else {
        return FileResult::Skipped;
    };
    if !meta.is_file() || meta.len() > MAX_INPUT_BYTES {
        return FileResult::Skipped;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    if file
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return FileResult::Skipped;
    }
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return FileResult::Skipped; // grew past the cap between stat and read
    }
    if bytes.contains(&0) {
        return FileResult::Matches(Vec::new()); // binary: skip entirely
    }
    let text = String::from_utf8_lossy(&bytes);
    if prefilter.is_some_and(|p| !p.is_match(&text)) {
        return FileResult::Matches(Vec::new());
    }
    let mut found = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if re.is_match(line) {
            found.push((idx + 1, truncate_line(line)));
            if found.len() >= STOP_AFTER {
                break;
            }
        }
    }
    FileResult::Matches(found)
}

/// What a search has found so far. Shared, so that a walk that is cut short
/// still leaves its matches.
#[derive(Default)]
struct Found {
    /// (display path, line number, line)
    hits: Mutex<Vec<(String, usize, String)>>,
    count: AtomicUsize,
    skipped: AtomicUsize,
}

impl Found {
    fn hits(&self) -> std::sync::MutexGuard<'_, Vec<(String, usize, String)>> {
        self.hits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The matches as `path:line: text`, sorted by path then line, plus the
    /// number of files skipped because they were not regular files, were over
    /// [`MAX_INPUT_BYTES`], or could not be read.
    fn take_sorted(&self) -> (Vec<String>, usize) {
        let mut hits = std::mem::take(&mut *self.hits());
        hits.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let lines = hits
            .into_iter()
            .map(|(rel, n, text)| format!("{rel}:{n}: {text}"))
            .collect();
        (lines, self.skipped.load(Ordering::Relaxed))
    }
}

/// Walks `root` (in parallel, honouring `.gitignore`) and adds the matching
/// lines to `found`. Devices and FIFOs are never opened, so a stray
/// `/dev/zero` in the tree cannot stall the search. The walk stops early once
/// [`STOP_AFTER`] matches are in hand.
fn collect_matches(
    walk: &Arc<Walk>,
    root: &Path,
    display_root: &Path,
    re: &Regex,
    pattern: &str,
    found: &Found,
) {
    let prefilter = file_prefilter(pattern);
    let visit = |path: &Path| {
        let result = {
            let _reading = walk.reading(path);
            search_file(path, re, prefilter.as_ref())
        };
        match result {
            FileResult::Skipped => {
                found.skipped.fetch_add(1, Ordering::Relaxed);
            }
            FileResult::Matches(lines) if lines.is_empty() => {}
            FileResult::Matches(lines) => {
                found.count.fetch_add(lines.len(), Ordering::Relaxed);
                let rel = path.strip_prefix(display_root).unwrap_or(path);
                let rel = rel.to_string_lossy();
                found.hits().extend(
                    lines
                        .into_iter()
                        .map(|(n, text)| (rel.to_string(), n, text)),
                );
            }
        }
    };
    if root.is_file() {
        visit(root);
        return;
    }
    let mut builder = walk.builder(root, None);
    builder.threads(crate::common::read_threads());
    builder.build_parallel().run(|| {
        Box::new(|entry| {
            if walk.stopped() || found.count.load(Ordering::Relaxed) >= STOP_AFTER {
                return ignore::WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            walk.visited(&entry);
            if !entry.file_type().is_none_or(|ft| ft.is_dir()) {
                visit(entry.path());
            }
            ignore::WalkState::Continue
        })
    });
}

fn truncate_line(line: &str) -> String {
    let mut s: String = line.chars().take(MAX_LINE_CHARS).collect();
    if line.chars().count() > MAX_LINE_CHARS {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn run(pattern: &str, path: Option<&str>, dir: &tempfile::TempDir) -> ToolOutcome {
        let ctx = ToolCtx {
            engine: None,
            sandbox: teumi_core::SandboxPolicy::Off,
            working_dir: dir.path().to_path_buf(),
            session_id: None,
        };
        let mut args = json!({"pattern": pattern});
        if let Some(p) = path {
            args["path"] = json!(p);
        }
        GrepTool.execute(args, &ctx).await.expect("execute")
    }

    async fn fixture() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        std::fs::write(dir.path().join("f1.txt"), "hello world\nRUST ROCKS\nbye\n").unwrap();
        std::fs::write(dir.path().join("sub/f3.txt"), "hello again\n").unwrap();
        std::fs::write(dir.path().join(".hidden/x.txt"), "hello hidden\n").unwrap();
        std::fs::write(dir.path().join("f2.txt"), "nothing here\n").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"hello\x00binary").unwrap();
        dir
    }

    #[tokio::test]
    async fn finds_matches_case_insensitively() {
        let dir = fixture().await;
        let out = run("rust", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("f1.txt:2: RUST ROCKS"), "{out:?}");
    }

    #[tokio::test]
    async fn searches_recursively_and_skips_hidden_and_binary() {
        let dir = fixture().await;
        let out = run("hello", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("f1.txt:1: hello world"), "{out:?}");
        assert!(out.content.contains("sub/f3.txt:1: hello again"), "{out:?}");
        assert!(!out.content.contains(".hidden"), "hidden leaked: {out:?}");
        assert!(!out.content.contains("bin.dat"), "binary leaked: {out:?}");
    }

    #[tokio::test]
    async fn scoped_path_search() {
        let dir = fixture().await;
        let out = run("hello", Some("sub"), &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("sub/f3.txt:1"), "{out:?}");
        assert!(!out.content.contains("f1.txt"), "{out:?}");
    }

    #[tokio::test]
    async fn no_matches_is_error_outcome() {
        let dir = fixture().await;
        let out = run("zzz-not-there", None, &dir).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("no matches"), "{out:?}");
    }

    #[tokio::test]
    async fn invalid_regex_is_error_outcome() {
        let dir = fixture().await;
        let out = run("(unclosed", None, &dir).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("invalid regex"), "{out:?}");
    }

    #[tokio::test]
    async fn caps_at_50_matches_with_marker() {
        let dir = tempdir().unwrap();
        let body: String = (0..120).map(|i| format!("needle {i}\n")).collect();
        std::fs::write(dir.path().join("many.txt"), body).unwrap();
        let out = run("needle", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        let lines: usize = out.content.lines().count();
        assert_eq!(lines, 51, "50 matches + 1 marker line: {out:?}");
        assert!(out.content.contains("more matches elided"), "{out:?}");
        assert!(out.content.contains("many.txt:50:"), "{out:?}");
    }

    #[tokio::test]
    async fn long_lines_are_truncated() {
        let dir = tempdir().unwrap();
        let long = format!("needle {}\n", "y".repeat(500));
        std::fs::write(dir.path().join("long.txt"), long).unwrap();
        let out = run("needle", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        let line = out.content.lines().next().unwrap_or_default();
        // "long.txt:1: " prefix + 240 content chars + ellipsis.
        let expected = "long.txt:1: ".chars().count() + MAX_LINE_CHARS + 1;
        assert_eq!(line.chars().count(), expected, "{line}");
        assert!(line.ends_with('…'), "{line}");
    }

    #[tokio::test]
    async fn skips_oversize_file_and_reports_the_skip() {
        let dir = tempdir().unwrap();
        // 11 MiB file that would match: it must be skipped, not read.
        let big = "needle\n".repeat(11 * 1024 * 1024 / 7 + 1);
        std::fs::write(dir.path().join("big.log"), big).unwrap();
        std::fs::write(dir.path().join("small.txt"), "needle here\n").unwrap();
        let out = run("needle", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("small.txt:1: needle here"), "{out:?}");
        assert!(!out.content.contains("big.log"), "{out:?}");
        assert!(
            out.content
                .contains("1 files skipped (too large or not regular)"),
            "{out:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skips_device_symlink_inside_tree() {
        let dir = tempdir().unwrap();
        // A committed link to an endless device must not stall the walk.
        std::os::unix::fs::symlink("/dev/zero", dir.path().join("zero")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let out = run("needle", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("a.txt:1: needle"), "{out:?}");
        assert!(
            out.content
                .contains("1 files skipped (too large or not regular)"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn line_anchors_and_crlf_endings_survive_the_whole_file_prefilter() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "skip\nstart here\nend\n").unwrap();
        std::fs::write(dir.path().join("crlf.txt"), "alpha\r\nneedle\r\nomega\r\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "no match\n").unwrap();
        let out = run("^start", None, &dir).await;
        assert!(out.content.contains("a.txt:2: start here"), "{out:?}");
        let out = run("needle$", None, &dir).await;
        assert!(out.content.contains("crlf.txt:2: needle"), "{out:?}");
        let out = run("\\Aneedle", None, &dir).await;
        assert!(
            out.content.contains("crlf.txt:2: needle"),
            "\\A anchors the line (no whole-file prefilter): {out:?}"
        );
        let out = run("^needle", None, &dir).await;
        assert!(out.content.contains("crlf.txt:2:"), "{out:?}");
        assert!(!out.content.contains("b.txt"), "{out:?}");
    }

    #[tokio::test]
    async fn results_are_sorted_by_path_then_line() {
        let dir = tempdir().unwrap();
        for name in ["c.txt", "a.txt", "b.txt"] {
            std::fs::write(dir.path().join(name), "needle one\nx\nneedle two\n").unwrap();
        }
        let out = run("needle", None, &dir).await;
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(
            lines.iter().map(|l| &l[..7]).collect::<Vec<_>>(),
            ["a.txt:1", "a.txt:3", "b.txt:1", "b.txt:3", "c.txt:1", "c.txt:3"]
        );
    }

    #[tokio::test]
    async fn a_pattern_that_matches_everywhere_stops_the_walk_early_and_still_caps() {
        let dir = tempdir().unwrap();
        for i in 0..400 {
            std::fs::write(dir.path().join(format!("f{i:03}.txt")), "needle\n").unwrap();
        }
        let out = run("needle", None, &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content.lines().count(), 51, "{out:?}");
        assert!(out.content.contains("more matches elided"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_device_path_is_an_error() {
        let dir = tempdir().unwrap();
        let out = run("x", Some("/dev/zero"), &dir).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("not a regular file"), "{out:?}");
    }
}
