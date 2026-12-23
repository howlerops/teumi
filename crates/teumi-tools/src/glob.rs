//! `glob` tool (LEDGER T1) — gitignore-aware file listing.

use crate::common::{arg_str, gitignore_matcher, tool_err};
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use crate::walk::{self, Walk};
use async_trait::async_trait;
use ignore::gitignore::Gitignore;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use teumi_core::{Result, Tool, ToolCtx, ToolOutcome, ToolSpec};

/// Maximum number of paths returned per call.
pub const MAX_ENTRIES: usize = 100;
const MAX_BYTES: usize = 48 * 1024;

/// Lists file paths (relative to the working dir) matching a gitignore-style
/// glob pattern, e.g. `src/**/*.rs`. Honors `.gitignore` (even outside git
/// repositories), skips hidden entries and `target`/`node_modules`/`vendor`
/// directories. Results are capped at 100 paths with an elision marker.
pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "List files matching a gitignore-style glob (e.g. `src/**/*.rs`) under \
                          the working dir. Respects .gitignore; skips hidden and \
                          target/node_modules/vendor dirs. Capped at 100 paths."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern in gitignore syntax."}
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
        const NAME: &str = "glob";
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
        let root = ctx.working_dir.clone();
        if !root.exists() {
            return Ok(tool_err(NAME, "working dir does not exist", MAX_BYTES));
        }
        let matcher = match gitignore_matcher(&root, pattern) {
            Ok(matcher) => matcher,
            Err(message) => return Ok(tool_err(NAME, message, MAX_BYTES)),
        };

        // The walk blocks, and may block for good: see `walk`.
        let found: Found = Arc::default();
        let walked = {
            let (root, found) = (root.clone(), Arc::clone(&found));
            let named = walk::named_folder(&root, pattern);
            walk::watch(&ctx.working_dir, walk::Limits::default(), move |walk| {
                collect_matches(walk, &root, &named, &matcher, &found);
            })
            .await
        };
        let gaps = walked.gaps(&root).join("\n");
        let mut paths = std::mem::take(&mut *lock(&found));
        paths.sort();

        if paths.is_empty() {
            let mut message = format!("no files match `{pattern}`");
            if !gaps.is_empty() {
                message.push_str(&format!("\n{gaps}"));
            }
            return Ok(tool_err(NAME, message, MAX_BYTES));
        }
        let truncated = paths.len() > MAX_ENTRIES;
        paths.truncate(MAX_ENTRIES);
        let mut body = paths.join("\n");
        if truncated {
            body.push_str("\n… [more entries elided]");
        }
        if !gaps.is_empty() {
            body.push_str(&format!("\n{gaps}"));
        }
        Ok(ToolOutcome::ok(reduce_output(body, MAX_BYTES)))
    }
}

/// Matches gathered before the walk stops. Well past [`MAX_ENTRIES`], so the
/// sorted first 100 are stable for any realistic pattern; a pattern that
/// matches half the tree does not list all of it.
const STOP_AFTER: usize = 4000;

/// The matching paths so far, relative to the root. Shared, so that a walk
/// that is cut short still leaves what it found.
type Found = Arc<Mutex<Vec<String>>>;

fn lock(found: &Mutex<Vec<String>>) -> MutexGuard<'_, Vec<String>> {
    found.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Walks the tree in parallel and adds the matching paths (relative to
/// `root`) to `out`, in no particular order.
fn collect_matches(
    walk: &Arc<Walk>,
    root: &Path,
    named: &Path,
    matcher: &Gitignore,
    out: &Mutex<Vec<String>>,
) {
    let mut builder = walk.builder(root, Some(named));
    builder.threads(crate::common::walk_threads());
    builder.build_parallel().run(|| {
        Box::new(|entry| {
            if walk.stopped() {
                return ignore::WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            walk.visited(&entry);
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if !is_dir && matcher.matched(entry.path(), is_dir).is_ignore() {
                let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
                let rel = rel.to_string_lossy().into_owned();
                let mut out = lock(out);
                out.push(rel);
                if out.len() >= STOP_AFTER {
                    return ignore::WalkState::Quit;
                }
            }
            ignore::WalkState::Continue
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn run(pattern: &str, dir: &tempfile::TempDir) -> ToolOutcome {
        let ctx = ToolCtx {
            engine: None,
            sandbox: teumi_core::SandboxPolicy::Off,
            working_dir: dir.path().to_path_buf(),
            session_id: None,
        };
        GlobTool
            .execute(json!({"pattern": pattern}), &ctx)
            .await
            .expect("execute")
    }

    async fn fixture() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/deep/b.rs"), "").unwrap();
        std::fs::write(dir.path().join("README.md"), "").unwrap();
        std::fs::write(dir.path().join("ignored.rs"), "").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(dir.path().join(".hidden/x.rs"), "").unwrap();
        std::fs::write(dir.path().join("target/c.rs"), "").unwrap();
        dir
    }

    #[tokio::test]
    async fn matches_respecting_gitignore_and_hidden() {
        let dir = fixture().await;
        let out = run("*.rs", &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("src/a.rs"), "{out:?}");
        assert!(out.content.contains("src/deep/b.rs"), "{out:?}");
        assert!(
            !out.content.contains("ignored.rs"),
            "gitignored file leaked: {out:?}"
        );
        assert!(
            !out.content.contains(".hidden"),
            "hidden file leaked: {out:?}"
        );
        assert!(
            !out.content.contains("target/c.rs"),
            "vendored/build dir leaked: {out:?}"
        );
        assert!(!out.content.contains("README.md"));
    }

    #[tokio::test]
    async fn anchored_pattern_scopes_match() {
        let dir = fixture().await;
        let out = run("src/*.rs", &dir).await;
        assert!(!out.is_error, "{out:?}");
        assert!(out.content.contains("src/a.rs"), "{out:?}");
        assert!(!out.content.contains("src/deep/b.rs"), "{out:?}");
    }

    #[tokio::test]
    async fn no_matches_is_error_outcome() {
        let dir = fixture().await;
        let out = run("*.zig", &dir).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("no files match"), "{out:?}");
    }

    #[tokio::test]
    async fn malformed_pattern_is_literal_and_yields_error_outcome() {
        // Gitignore semantics: an unclosed `[` is a literal name, so this is
        // a valid-but-hopeless pattern; no matches is an error outcome.
        let dir = fixture().await;
        let out = run("[unclosed", &dir).await;
        assert!(out.is_error, "{out:?}");
        assert!(out.content.contains("no files match"), "{out:?}");
    }

    #[tokio::test]
    async fn caps_at_100_entries_with_marker() {
        let dir = tempdir().unwrap();
        for i in 0..250 {
            std::fs::write(dir.path().join(format!("f{i:04}.txt")), "").unwrap();
        }
        let out = run("*.txt", &dir).await;
        assert!(!out.is_error, "{out:?}");
        let lines: usize = out.content.lines().count();
        assert_eq!(lines, 101, "100 entries + 1 marker line: {out:?}");
        assert!(out.content.contains("more entries elided"), "{out:?}");
    }
}
