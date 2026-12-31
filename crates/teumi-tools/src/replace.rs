//! `replace` tool: search and replace across files in one call.
//!
//! The model otherwise writes `sed -i` dialect retries or a Python `sub()`
//! script for a sweep. This tool walks the tree with the `ignore` crate
//! (parallel, `.gitignore`-aware), replaces with a regex (capture groups
//! `$1`, `${name}`) or a literal, guards the count with `expected`, previews
//! with `dry_run`, and reports a per-file `-`/`+` diff.
//!
//! The core is pure: [`replace_text`] maps text to new text plus hunks,
//! [`check_expected`] judges the count guards, [`render_report`] formats the
//! result. The tool wraps them with the walk, the write and the engine's
//! gates (approval, checkpoint, read gate), which treat it like `edit`.

use crate::common::{
    arg_str, check_write_path, opt_bool, opt_usize, resolve_path, tool_err, MAX_INPUT_BYTES,
};
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use crate::walk::{self, Walk};
use async_trait::async_trait;
use ignore::WalkState;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use teumi_core::{Result, Tool, ToolCtx, ToolOutcome, ToolSpec};

const MAX_BYTES: usize = 24 * 1024;
/// Hunks kept per file for the report; the rest are only counted.
const MAX_HUNKS_PER_FILE: usize = 6;
/// Files whose diff is shown; the rest are listed with counts.
const MAX_DIFF_FILES: usize = 30;
/// Files a single call may change.
const MAX_FILES: usize = 2000;

/// A compiled search: a regex, or a literal escaped into one.
#[derive(Clone)]
pub struct Matcher {
    re: Regex,
    literal: bool,
}

impl Matcher {
    /// `literal` escapes `pattern`; otherwise it is a Rust regex.
    pub fn new(
        pattern: &str,
        literal: bool,
        ignore_case: bool,
    ) -> std::result::Result<Self, String> {
        if pattern.is_empty() {
            return Err("`pattern` must not be empty".into());
        }
        let source = if literal {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        let re = RegexBuilder::new(&source)
            .case_insensitive(ignore_case)
            .size_limit(1 << 20)
            .build()
            .map_err(|e| format!("invalid pattern `{pattern}`: {e}"))?;
        Ok(Self { re, literal })
    }
}

/// One changed region: the old lines and what replaced them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// 1-based line the region starts on.
    pub line: usize,
    pub old: String,
    pub new: String,
}

/// The result of replacing in one text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub new_text: String,
    /// Occurrences replaced.
    pub count: usize,
    /// The first [`MAX_HUNKS_PER_FILE`] changed regions.
    pub hunks: Vec<Hunk>,
}

/// Replaces every match of `matcher` in `text` with `replacement` (capture
/// groups expand in regex mode, never in literal mode). `None` when nothing
/// matches or the replacement changes nothing.
pub fn replace_text(text: &str, matcher: &Matcher, replacement: &str) -> Option<TextEdit> {
    struct Change {
        start: usize,
        end: usize,
        with: String,
    }
    let mut changes: Vec<Change> = Vec::new();
    for caps in matcher.re.captures_iter(text) {
        let Some(m) = caps.get(0) else { continue };
        let mut with = String::new();
        if matcher.literal {
            with.push_str(replacement);
        } else {
            caps.expand(replacement, &mut with);
        }
        if with == m.as_str() {
            continue;
        }
        changes.push(Change {
            start: m.start(),
            end: m.end(),
            with,
        });
    }
    if changes.is_empty() {
        return None;
    }
    let mut new_text = String::with_capacity(text.len());
    let mut last = 0usize;
    for c in &changes {
        new_text.push_str(&text[last..c.start]);
        new_text.push_str(&c.with);
        last = c.end;
    }
    new_text.push_str(&text[last..]);

    // Hunks: matches that touch the same lines merge into one region.
    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut cursor, mut cursor_line) = (0usize, 1usize);
    let mut i = 0usize;
    while i < changes.len() && hunks.len() < MAX_HUNKS_PER_FILE {
        let line_start = text[..changes[i].start].rfind('\n').map_or(0, |p| p + 1);
        let line_end_of = |end: usize| text[end..].find('\n').map_or(text.len(), |p| end + p);
        let mut block_end = line_end_of(changes[i].end);
        let mut j = i + 1;
        while j < changes.len() && changes[j].start <= block_end {
            block_end = line_end_of(changes[j].end).max(block_end);
            j += 1;
        }
        cursor_line += text[cursor..line_start].matches('\n').count();
        cursor = line_start;
        let mut new_block = String::new();
        let mut at = line_start;
        for c in &changes[i..j] {
            new_block.push_str(&text[at..c.start]);
            new_block.push_str(&c.with);
            at = c.end;
        }
        new_block.push_str(&text[at..block_end]);
        hunks.push(Hunk {
            line: cursor_line,
            old: text[line_start..block_end].to_string(),
            new: new_block,
        });
        i = j;
    }
    Some(TextEdit {
        new_text,
        count: changes.len(),
        hunks,
    })
}

/// One file the replacement would change.
#[derive(Debug, Clone)]
pub struct FilePlan {
    /// Path relative to the working dir, for display and checkpoints.
    pub rel: String,
    pub path: PathBuf,
    pub edit: TextEdit,
}

/// What a search found.
#[derive(Debug, Default)]
pub struct Plan {
    pub files: Vec<FilePlan>,
    pub scanned: usize,
    /// Files left alone: not UTF-8, over the size cap, or write-protected.
    pub skipped: usize,
    /// More changed files than a call may touch.
    pub too_many: bool,
}

impl Plan {
    /// Total occurrences across files.
    pub fn total(&self) -> usize {
        self.files.iter().map(|f| f.edit.count).sum()
    }
}

/// The count guards. `expected` is the total across files, `per_file` the
/// count every changed file must have. `Err` explains what differed.
pub fn check_expected(
    counts: &[(String, usize)],
    expected: Option<usize>,
    per_file: Option<usize>,
) -> std::result::Result<(), String> {
    let total: usize = counts.iter().map(|(_, n)| n).sum();
    if let Some(want) = expected {
        if total != want {
            return Err(format!(
                "expected {want} replacement(s), found {total} in {} file(s): {}",
                counts.len(),
                list_counts(counts)
            ));
        }
    }
    if let Some(want) = per_file {
        let off: Vec<(String, usize)> =
            counts.iter().filter(|(_, n)| *n != want).cloned().collect();
        if !off.is_empty() {
            return Err(format!(
                "expected {want} replacement(s) per file; these differ: {}",
                list_counts(&off)
            ));
        }
    }
    Ok(())
}

fn list_counts(counts: &[(String, usize)]) -> String {
    let mut parts: Vec<String> = counts
        .iter()
        .take(20)
        .map(|(f, n)| format!("{f} ({n})"))
        .collect();
    if counts.len() > 20 {
        parts.push(format!("... and {} more files", counts.len() - 20));
    }
    if parts.is_empty() {
        "no matches".into()
    } else {
        parts.join(", ")
    }
}

fn clip_lines(text: &str, prefix: &str, out: &mut String) {
    let lines: Vec<&str> = text.lines().collect();
    for line in lines.iter().take(3) {
        let line: String = line.chars().take(200).collect();
        out.push_str(&format!("{prefix}{line}\n"));
    }
    if lines.len() > 3 {
        out.push_str(&format!("{prefix}... (+{} lines)\n", lines.len() - 3));
    }
    if lines.is_empty() {
        out.push_str(prefix.trim_end());
        out.push('\n');
    }
}

/// The report: a headline, then per file the count and `-`/`+` hunks.
pub fn render_report(plan: &Plan, applied: bool, scope_note: &str) -> String {
    let verb = if applied {
        "replaced"
    } else {
        "dry run: would replace"
    };
    let mut out = format!(
        "{verb} {} occurrence(s) in {} file(s){scope_note}\n",
        plan.total(),
        plan.files.len()
    );
    for (i, file) in plan.files.iter().enumerate() {
        if i >= MAX_DIFF_FILES {
            out.push_str(&format!(
                "{} more file(s): {}\n",
                plan.files.len() - MAX_DIFF_FILES,
                plan.files[MAX_DIFF_FILES..]
                    .iter()
                    .map(|f| format!("{} ({})", f.rel, f.edit.count))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            break;
        }
        out.push_str(&format!("{} ({})\n", file.rel, file.edit.count));
        for hunk in &file.edit.hunks {
            out.push_str(&format!("{}:{}\n", file.rel, hunk.line));
            clip_lines(&hunk.old, "- ", &mut out);
            clip_lines(&hunk.new, "+ ", &mut out);
        }
        if file.edit.count > file.edit.hunks.len() && !file.edit.hunks.is_empty() {
            out.push_str(&format!(
                "{}: ... ({} more occurrence(s) not shown)\n",
                file.rel,
                file.edit.count - file.edit.hunks.len()
            ));
        }
    }
    if plan.skipped > 0 {
        out.push_str(&format!(
            "{} file(s) skipped (binary, not UTF-8, over the size cap, or write-protected)\n",
            plan.skipped
        ));
    }
    out.trim_end().to_string()
}

/// Search options.
pub struct SearchSpec<'a> {
    pub root: &'a Path,
    pub working_dir: &'a Path,
    pub glob: Option<&'a str>,
    pub replacement: &'a str,
}

/// Walks `spec.root` (a file or a directory) in parallel and plans the
/// replacement in every matching text file. Nothing is written.
fn plan_replace(
    walk: &Arc<Walk>,
    spec: &SearchSpec<'_>,
    matcher: &Matcher,
) -> std::result::Result<Plan, String> {
    let meta = std::fs::metadata(spec.root)
        .map_err(|_| format!("path not found: {}", spec.root.display()))?;
    let canonical_wd =
        std::fs::canonicalize(spec.working_dir).unwrap_or_else(|_| spec.working_dir.to_path_buf());
    let plan = Mutex::new(Plan::default());
    let scanned = std::sync::atomic::AtomicUsize::new(0);
    let visit = |path: &Path| {
        scanned.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let outcome = {
            let _reading = walk.reading(path);
            plan_file(path, spec, matcher, &canonical_wd)
        };
        let mut plan = plan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match outcome {
            FileOutcome::Changed(file) => {
                if plan.files.len() >= MAX_FILES {
                    plan.too_many = true;
                } else {
                    plan.files.push(file);
                }
            }
            FileOutcome::Skipped => plan.skipped += 1,
            FileOutcome::Unchanged => {}
        }
    };
    if meta.is_file() {
        visit(spec.root);
    } else {
        let mut builder = walk.builder(spec.root, None);
        if let Some(glob) = spec.glob {
            let mut overrides = ignore::overrides::OverrideBuilder::new(spec.root);
            overrides
                .add(glob)
                .map_err(|e| format!("invalid glob `{glob}`: {e}"))?;
            builder.overrides(
                overrides
                    .build()
                    .map_err(|e| format!("invalid glob `{glob}`: {e}"))?,
            );
        }
        builder.threads(crate::common::read_threads());
        builder.build_parallel().run(|| {
            Box::new(|entry| {
                if walk.stopped() {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry else {
                    return WalkState::Continue;
                };
                walk.visited(&entry);
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    visit(entry.path());
                }
                WalkState::Continue
            })
        });
    }
    let mut plan = plan
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    plan.scanned = scanned.load(std::sync::atomic::Ordering::Relaxed);
    plan.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(plan)
}

enum FileOutcome {
    Changed(FilePlan),
    Unchanged,
    Skipped,
}

fn plan_file(
    path: &Path,
    spec: &SearchSpec<'_>,
    matcher: &Matcher,
    canonical_wd: &Path,
) -> FileOutcome {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(path) else {
        return FileOutcome::Skipped;
    };
    if !meta.is_file() || meta.len() > MAX_INPUT_BYTES {
        return FileOutcome::Skipped;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return FileOutcome::Skipped;
    };
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return FileOutcome::Skipped;
    }
    if bytes.contains(&0) {
        return FileOutcome::Unchanged;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return FileOutcome::Skipped;
    };
    let Some(edit) = replace_text(&text, matcher, spec.replacement) else {
        return FileOutcome::Unchanged;
    };
    // Protected sources (AGENTS.md, CLAUDE.md, .git, ...) are never edited.
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if crate::common::is_protected_path(&resolved, canonical_wd) {
        return FileOutcome::Skipped;
    }
    let rel = path
        .strip_prefix(spec.working_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    FileOutcome::Changed(FilePlan {
        rel,
        path: path.to_path_buf(),
        edit,
    })
}

/// Why there is no plan.
enum NoPlan {
    /// The call is wrong: a bad path or glob.
    Refused(String),
    /// Part of the tree did not answer. Half a sweep is worse than none.
    Incomplete(String),
}

/// [`plan_replace`] on a thread of its own, and the parts of the tree it left
/// out on purpose (network drives), one line each.
async fn plan_watched(
    root: &Path,
    working_dir: &Path,
    glob: Option<&str>,
    replacement: &str,
    matcher: Matcher,
) -> std::result::Result<(Plan, Vec<String>), NoPlan> {
    let (search_root, wd) = (root.to_path_buf(), working_dir.to_path_buf());
    let (glob, replacement) = (glob.map(str::to_string), replacement.to_string());
    let mut walked = walk::watch(root, walk::Limits::default(), move |walk| {
        plan_replace(
            walk,
            &SearchSpec {
                root: &search_root,
                working_dir: &wd,
                glob: glob.as_deref(),
                replacement: &replacement,
            },
            &matcher,
        )
    })
    .await;
    let gaps = walked.gaps(working_dir);
    let complete = walked.complete();
    match walked.result.take() {
        Some(plan) if complete => plan.map(|plan| (plan, gaps)).map_err(NoPlan::Refused),
        _ => Err(NoPlan::Incomplete(format!(
            "{}\nnothing was changed",
            gaps.join("\n")
        ))),
    }
}

/// Search and replace across files; see the module docs.
pub struct ReplaceTool;

impl ReplaceTool {
    fn parse<'a>(
        args: &'a Value,
        ctx: &ToolCtx,
    ) -> std::result::Result<(Matcher, &'a str, PathBuf, Option<&'a str>), String> {
        let pattern = arg_str(args, "pattern").ok_or("missing `pattern`")?;
        let replacement = arg_str(args, "replacement").ok_or("missing `replacement`")?;
        let matcher = Matcher::new(
            pattern,
            opt_bool(args, "literal").unwrap_or(false),
            opt_bool(args, "ignore_case").unwrap_or(false),
        )?;
        let root = resolve_path(&ctx.working_dir, arg_str(args, "path").unwrap_or("."));
        Ok((matcher, replacement, root, arg_str(args, "glob")))
    }
}

#[async_trait]
impl Tool for ReplaceTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "replace".into(),
            description: "Search and replace across files in one call (regex with $1 captures, or \
                          literal). Respects .gitignore. Use `expected` to guard the count and \
                          `dry_run` to preview; returns a per-file -/+ diff. For sweeps and \
                          renames, instead of sed or scripts."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Rust regex (or literal text with literal: true)."},
                    "replacement": {"type": "string", "description": "Replacement; $1 / ${name} insert capture groups (not in literal mode)."},
                    "path": {"type": "string", "description": "File or directory to search (default `.`)."},
                    "glob": {"type": "string", "description": "File filter, e.g. `*.ts` or `src/**/*.rs`; `!pat` excludes."},
                    "literal": {"type": "boolean", "description": "Treat pattern and replacement as plain text."},
                    "ignore_case": {"type": "boolean", "description": "Case-insensitive match."},
                    "expected": {"type": "integer", "description": "Total replacements expected across all files; any other count changes nothing."},
                    "expected_per_file": {"type": "integer", "description": "Replacements expected in every changed file."},
                    "dry_run": {"type": "boolean", "description": "Report the diff without writing."}
                },
                "required": ["pattern", "replacement"]
            }),
        }
    }

    async fn checkpoint_paths(&self, args: &Value, ctx: &ToolCtx) -> Option<Vec<String>> {
        let spec = self.spec();
        validate_args(&spec, args).ok()?;
        let (matcher, replacement, root, glob) = Self::parse(args, ctx).ok()?;
        let planned = plan_watched(&root, &ctx.working_dir, glob, replacement, matcher).await;
        let plan = match planned {
            Ok((plan, _)) => plan,
            Err(NoPlan::Refused(_)) => return None,
            // The call itself may get further, if the drive is back by then.
            // The folder is recorded instead of the files: it cannot be
            // captured, so a rewind refuses rather than miss a change.
            Err(NoPlan::Incomplete(_)) => {
                return Some(vec![arg_str(args, "path").unwrap_or(".").to_string()])
            }
        };
        Some(plan.files.into_iter().map(|f| f.rel).collect())
    }

    async fn execute(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        const NAME: &str = "replace";
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let (matcher, replacement, root, glob) = match Self::parse(&args, ctx) {
            Ok(parsed) => parsed,
            Err(message) => return Ok(tool_err(NAME, message, MAX_BYTES)),
        };
        let dry_run = opt_bool(&args, "dry_run").unwrap_or(false);
        let expected = opt_usize(&args, "expected");
        let per_file = opt_usize(&args, "expected_per_file");

        // A single named file goes through the same write-path gate as `edit`
        // (symlink escapes, protected sources) with its own message.
        if root.is_file() {
            if let Some(raw) = arg_str(&args, "path") {
                if let Err(message) = check_write_path(ctx, raw) {
                    return Ok(tool_err(NAME, message, MAX_BYTES));
                }
            }
        }

        let planned =
            plan_watched(&root, &ctx.working_dir, glob, replacement, matcher.clone()).await;
        let (plan, gaps) = match planned {
            Ok(planned) => planned,
            Err(NoPlan::Refused(message) | NoPlan::Incomplete(message)) => {
                return Ok(tool_err(NAME, message, MAX_BYTES))
            }
        };
        if plan.too_many {
            return Ok(tool_err(
                NAME,
                format!("more than {MAX_FILES} files would change; narrow `path` or `glob`"),
                MAX_BYTES,
            ));
        }
        let counts: Vec<(String, usize)> = plan
            .files
            .iter()
            .map(|f| (f.rel.clone(), f.edit.count))
            .collect();
        if let Err(message) = check_expected(&counts, expected, per_file) {
            return Ok(tool_err(
                NAME,
                format!("{message}; nothing was changed"),
                MAX_BYTES,
            ));
        }
        if plan.files.is_empty() {
            return Ok(tool_err(
                NAME,
                [format!("no matches (scanned {} files)", plan.scanned)]
                    .into_iter()
                    .chain(gaps)
                    .collect::<Vec<_>>()
                    .join("\n"),
                MAX_BYTES,
            ));
        }
        let scope = format!(" (scanned {} files)", plan.scanned);
        let gaps: String = gaps.iter().map(|gap| format!("\n{gap}")).collect();
        if dry_run {
            return Ok(ToolOutcome::ok(reduce_output(
                render_report(&plan, false, &scope) + &gaps,
                MAX_BYTES,
            )));
        }

        // G8: a partner may not rewrite a file another live partner holds;
        // refused before anything is written.
        for file in &plan.files {
            if let Err(message) = crate::common::claim_gate(ctx, &file.path) {
                return Ok(tool_err(
                    NAME,
                    format!("{message}; nothing was changed"),
                    MAX_BYTES,
                ));
            }
        }

        let gate = ctx.engine.as_ref().map(|engine| &engine.tools.read_gate);
        let mut failures: Vec<String> = Vec::new();
        for file in &plan.files {
            // Read gate: every changed file matched the pattern, which is an
            // exact-match edit of text the model named; count them as read.
            // Not one that somebody else changed since: the model does not
            // know of that yet.
            let _turn = crate::common::turn_to_change(&file.path).await;
            let known = gate.filter(|gate| !gate.stale_in(ctx.session_id, &file.path));
            // The search may have read it a while ago.
            let now = tokio::fs::read_to_string(&file.path).await;
            let now = now.map(|now| replace_text(&now, &matcher, replacement));
            let new_text = match now {
                Ok(Some(edit)) => edit.new_text,
                Ok(None) => {
                    failures.push(format!("{}: it was changed meanwhile", file.rel));
                    continue;
                }
                Err(e) => {
                    failures.push(format!("{}: {e}", file.rel));
                    continue;
                }
            };
            if let Err(e) = crate::common::write_atomic(&file.path, new_text.as_bytes()).await {
                failures.push(format!("{}: {e}", file.rel));
                continue;
            }
            if let Some(gate) = known {
                gate.saw_in(ctx.session_id, &file.path, new_text.as_bytes());
            }
            if matches!(ctx.sandbox, teumi_core::SandboxPolicy::Off) {
                crate::lsp::did_write(&file.path, &new_text, &ctx.working_dir);
            }
        }
        let mut report = render_report(&plan, true, &scope) + &gaps;
        if !failures.is_empty() {
            report.push_str(&format!(
                "\nwrite failed for {} file(s): {}",
                failures.len(),
                failures.join("; ")
            ));
            return Ok(ToolOutcome::err(reduce_output(report, MAX_BYTES)));
        }
        Ok(ToolOutcome::ok(reduce_output(report, MAX_BYTES)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn m(pattern: &str) -> Matcher {
        Matcher::new(pattern, false, false).unwrap()
    }

    #[test]
    fn regex_replacement_expands_capture_groups() {
        let edit = replace_text(
            "let a = foo(1);\nlet b = foo(2);\n",
            &m(r"foo\((\d)\)"),
            "bar($1, $1)",
        )
        .unwrap();
        assert_eq!(edit.new_text, "let a = bar(1, 1);\nlet b = bar(2, 2);\n");
        assert_eq!(edit.count, 2);
        assert_eq!(edit.hunks.len(), 2);
        assert_eq!(edit.hunks[0].line, 1);
        assert_eq!(edit.hunks[0].old, "let a = foo(1);");
        assert_eq!(edit.hunks[0].new, "let a = bar(1, 1);");
        assert_eq!(edit.hunks[1].line, 2);
    }

    #[test]
    fn named_groups_and_literal_dollars() {
        let edit = replace_text("k=v", &m(r"(?P<k>\w)=(?P<v>\w)"), "${v}=${k}").unwrap();
        assert_eq!(edit.new_text, "v=k");
        let literal = Matcher::new("a.b", true, false).unwrap();
        let edit = replace_text("a.b axb", &literal, "$1").unwrap();
        assert_eq!(edit.new_text, "$1 axb", "literal: no regex, no expansion");
    }

    #[test]
    fn matches_on_one_line_make_one_hunk() {
        let edit = replace_text("x x x\ny\nx\n", &m("x"), "z").unwrap();
        assert_eq!(edit.count, 4);
        assert_eq!(edit.hunks.len(), 2);
        assert_eq!(edit.hunks[0].old, "x x x");
        assert_eq!(edit.hunks[0].new, "z z z");
        assert_eq!(edit.hunks[1].line, 3);
    }

    #[test]
    fn no_match_and_no_op_replacements_yield_none() {
        assert!(replace_text("abc", &m("zzz"), "y").is_none());
        assert!(replace_text("abc", &m("b"), "b").is_none());
    }

    #[test]
    fn multi_line_matches_span_their_lines() {
        let edit = replace_text("a\nb\nc\n", &m(r"(?s)a\nb"), "ab").unwrap();
        assert_eq!(edit.new_text, "ab\nc\n");
        assert_eq!(edit.hunks[0].old, "a\nb");
        assert_eq!(edit.hunks[0].new, "ab");
    }

    #[test]
    fn hunks_are_capped_but_counts_are_not() {
        let text = "x\n".repeat(50);
        let edit = replace_text(&text, &m("x"), "y").unwrap();
        assert_eq!(edit.count, 50);
        assert_eq!(edit.hunks.len(), MAX_HUNKS_PER_FILE);
    }

    #[test]
    fn invalid_patterns_are_reported() {
        assert!(Matcher::new("(", false, false).is_err());
        assert!(Matcher::new("", false, false).is_err());
        assert!(Matcher::new("(", true, false).is_ok());
    }

    #[test]
    fn expected_guards_judge_counts() {
        let counts = vec![("a".to_string(), 2), ("b".to_string(), 3)];
        assert!(check_expected(&counts, Some(5), None).is_ok());
        assert!(check_expected(&counts, None, None).is_ok());
        let err = check_expected(&counts, Some(4), None).unwrap_err();
        assert!(
            err.contains("expected 4") && err.contains("found 5"),
            "{err}"
        );
        let err = check_expected(&counts, None, Some(2)).unwrap_err();
        assert!(err.contains("b (3)") && !err.contains("a (2)"), "{err}");
    }

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx {
            engine: None,
            sandbox: teumi_core::SandboxPolicy::Off,
            working_dir: dir.to_path_buf(),
            session_id: None,
        }
    }

    async fn run(args: Value, dir: &Path) -> ToolOutcome {
        ReplaceTool.execute(args, &ctx(dir)).await.unwrap()
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::create_dir_all(p.join("ignored")).unwrap();
        std::fs::write(p.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(p.join("src/a.ts"), "oldName(1);\noldName(2);\n").unwrap();
        std::fs::write(p.join("src/b.ts"), "keep\noldName(3);\n").unwrap();
        std::fs::write(p.join("src/c.rs"), "oldName(4);\n").unwrap();
        std::fs::write(p.join("ignored/d.ts"), "oldName(5);\n").unwrap();
        std::fs::write(p.join("src/bin.dat"), b"oldName\0\x01").unwrap();
        dir
    }

    #[tokio::test]
    async fn sweeps_matching_files_and_reports_a_diff() {
        let dir = tree();
        let out = run(
            json!({"pattern": r"oldName\((\d)\)", "replacement": "newName($1)", "glob": "*.ts"}),
            dir.path(),
        )
        .await;
        assert!(!out.is_error, "{out:?}");
        assert!(
            out.content
                .starts_with("replaced 3 occurrence(s) in 2 file(s)"),
            "{}",
            out.content
        );
        assert!(out.content.contains("- oldName(1);") && out.content.contains("+ newName(1);"));
        let a = std::fs::read_to_string(dir.path().join("src/a.ts")).unwrap();
        assert_eq!(a, "newName(1);\nnewName(2);\n");
        // Filtered out by glob, ignored by .gitignore, binary.
        assert!(std::fs::read_to_string(dir.path().join("src/c.rs"))
            .unwrap()
            .contains("oldName"));
        assert!(std::fs::read_to_string(dir.path().join("ignored/d.ts"))
            .unwrap()
            .contains("oldName"));
        assert_eq!(
            std::fs::read(dir.path().join("src/bin.dat")).unwrap(),
            b"oldName\0\x01"
        );
    }

    #[tokio::test]
    async fn dry_run_writes_nothing() {
        let dir = tree();
        let out = run(
            json!({"pattern": "oldName", "replacement": "n", "literal": true, "dry_run": true}),
            dir.path(),
        )
        .await;
        assert!(!out.is_error, "{out:?}");
        assert!(
            out.content
                .starts_with("dry run: would replace 4 occurrence(s) in 3 file(s)"),
            "{}",
            out.content
        );
        assert!(std::fs::read_to_string(dir.path().join("src/a.ts"))
            .unwrap()
            .contains("oldName"));
    }

    #[tokio::test]
    async fn a_wrong_expected_count_changes_nothing() {
        let dir = tree();
        let out = run(
            json!({"pattern": "oldName", "replacement": "n", "expected": 2}),
            dir.path(),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("expected 2") && out.content.contains("found 4"),
            "{}",
            out.content
        );
        assert!(out.content.contains("nothing was changed"));
        assert!(std::fs::read_to_string(dir.path().join("src/a.ts"))
            .unwrap()
            .contains("oldName"));
        let ok = run(
            json!({"pattern": "oldName", "replacement": "n", "expected": 4}),
            dir.path(),
        )
        .await;
        assert!(!ok.is_error, "{ok:?}");
        let per = run(
            json!({"pattern": "n\\(", "replacement": "m(", "expected_per_file": 2}),
            dir.path(),
        )
        .await;
        assert!(per.is_error && per.content.contains("per file"), "{per:?}");
    }

    #[tokio::test]
    async fn a_single_file_path_and_missing_matches() {
        let dir = tree();
        let out = run(
            json!({"pattern": "keep", "replacement": "kept", "path": "src/b.ts"}),
            dir.path(),
        )
        .await;
        assert!(!out.is_error, "{out:?}");
        assert!(std::fs::read_to_string(dir.path().join("src/b.ts"))
            .unwrap()
            .starts_with("kept"));
        let none = run(json!({"pattern": "zzz", "replacement": "y"}), dir.path()).await;
        assert!(
            none.is_error && none.content.contains("no matches"),
            "{none:?}"
        );
        let bad = run(json!({"pattern": "(", "replacement": "y"}), dir.path()).await;
        assert!(
            bad.is_error && bad.content.contains("invalid pattern"),
            "{bad:?}"
        );
    }

    #[tokio::test]
    async fn protected_files_are_left_alone() {
        let dir = tree();
        std::fs::write(dir.path().join("AGENTS.md"), "oldName rules\n").unwrap();
        let out = run(
            json!({"pattern": "oldName", "replacement": "n", "literal": true}),
            dir.path(),
        )
        .await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("skipped"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap(),
            "oldName rules\n"
        );
    }

    #[tokio::test]
    async fn replacing_marks_changed_files_as_read() {
        let dir = tree();
        let ctx = crate::common::gated_ctx(dir.path());
        let out = ReplaceTool
            .execute(json!({"pattern": "keep", "replacement": "kept"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{out:?}");
        let gate = &ctx.engine.as_ref().unwrap().tools.read_gate;
        assert!(gate.seen_in(None, &dir.path().join("src/b.ts")));
        assert!(!gate.seen_in(None, &dir.path().join("src/a.ts")));
    }

    #[tokio::test]
    async fn checkpoint_paths_list_the_files_that_would_change() {
        let dir = tree();
        let mut paths = ReplaceTool
            .checkpoint_paths(
                &json!({"pattern": "oldName", "replacement": "n", "glob": "*.ts"}),
                &ctx(dir.path()),
            )
            .await
            .unwrap();
        paths.sort();
        assert_eq!(paths, vec!["src/a.ts", "src/b.ts"]);
    }
}
