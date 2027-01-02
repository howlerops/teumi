//! Shared helpers for the built-in tools: path resolution, argument
//! extraction, walking configuration, and the standard error-outcome shape.

use crate::reduce::reduce_output;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use teumi_core::instances::FileLock;
use teumi_core::{Error, ToolCtx, ToolOutcome};

/// Directories never descended into by `glob`/`grep` (on top of `.gitignore`
/// and hidden entries).
pub(crate) const SKIPPED_DIRS: &[&str] = &["target", "node_modules", "vendor"];

/// Hard cap on bytes read from one model-supplied file by `read`,
/// `read_minified` and `grep` (grep skips larger files instead of reading them).
pub(crate) const MAX_INPUT_BYTES: u64 = 10 * 1024 * 1024;

/// Opens `path` for a bounded read. `metadata` follows symlinks and must report
/// a regular file; devices (`/dev/zero`), FIFOs, sockets and directories are
/// refused before anything is opened, so they can never hang the tool or grow
/// its memory without bound.
pub(crate) fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    std::fs::File::open(path)
}

/// Resolves `raw` against `working_dir` unless it is already absolute.
pub(crate) fn resolve_path(working_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        working_dir.join(p)
    }
}

/// A tool path resolved the way the filesystem will resolve it.
pub(crate) struct ToolPath {
    /// Absolute path: every existing ancestor is canonicalized (symlinks and
    /// `..` resolved by the kernel), the not-yet-existing tail re-appended.
    pub(crate) path: PathBuf,
    /// True when some component of the raw path (below the working dir's own
    /// location) is a symlink.
    pub(crate) via_symlink: bool,
}

/// Resolves `raw` against `working_dir` as the filesystem will see it. The
/// longest existing prefix is canonicalized; a `..` in the non-existing tail
/// is an error because it cannot be resolved safely.
pub(crate) fn resolve_tool_path(working_dir: &Path, raw: &str) -> std::io::Result<ToolPath> {
    use std::path::Component;
    let joined = resolve_path(working_dir, raw);
    let comps: Vec<Component<'_>> = joined.components().collect();
    let prefix = |n: usize| -> PathBuf { comps[..n].iter().collect() };

    // lstat-based existence: a dangling symlink still counts as existing, so
    // it is never silently treated as a plain missing name.
    let mut k = comps.len();
    while k > 0 && std::fs::symlink_metadata(prefix(k)).is_err() {
        k -= 1;
    }
    if k == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no existing ancestor",
        ));
    }
    let mut resolved = std::fs::canonicalize(prefix(k))?;
    for comp in &comps[k..] {
        match comp {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "`..` in a path whose parent does not exist",
                ))
            }
        }
    }

    let mut via_symlink = false;
    for j in 1..=k {
        let p = prefix(j);
        if working_dir.starts_with(&p) {
            continue;
        }
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            via_symlink = true;
            break;
        }
    }
    Ok(ToolPath {
        path: resolved,
        via_symlink,
    })
}

/// Whether `raw`, as a tool of a run in `working_dir` takes it, is in that
/// folder, with links followed.
pub fn is_inside(working_dir: &Path, raw: &str) -> bool {
    let folder = std::fs::canonicalize(working_dir);
    let path = resolve_tool_path(working_dir, raw);
    matches!((folder, path), (Ok(folder), Ok(path)) if path.path.starts_with(&folder))
}

/// True when a resolved path is write-protected: its file name is an
/// instruction source (`AGENTS.md`, `CLAUDE.md`), or a path component below
/// the working dir is `.teumi`, `.claude` or `.git`. ASCII case-insensitive.
pub(crate) fn is_protected_path(resolved: &Path, canonical_working_dir: &Path) -> bool {
    let name = resolved
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.eq_ignore_ascii_case("AGENTS.md") || name.eq_ignore_ascii_case("CLAUDE.md") {
        return true;
    }
    let rel = resolved
        .strip_prefix(canonical_working_dir)
        .unwrap_or(resolved);
    rel.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        [".teumi", ".modron", ".claude", ".git"]
            .iter()
            .any(|p| s.eq_ignore_ascii_case(p))
    })
}

/// G8 claims gate: a partner's write to `path` under `[pair] intercom =
/// "claims"` claims the file, or is refused with the holder's name when
/// another live partner holds it. The lead (no seat) and every other mode
/// pass.
pub(crate) fn claim_gate(ctx: &ToolCtx, path: &Path) -> std::result::Result<(), String> {
    let Some(intercom) = ctx.engine.as_ref().and_then(|e| e.config.intercom.as_ref()) else {
        return Ok(());
    };
    match (&intercom.seat, intercom.mode()) {
        (Some(seat), teumi_core::board::IntercomMode::Claims) => {
            seat.board.check_write(&seat.author, path)
        }
        _ => Ok(()),
    }
}

/// Gate for `write` and `edit`: returns the resolved path to write, or the
/// message to report. Refuses symlink-mediated escapes out of the workspace
/// and protected targets; plain absolute paths outside it are not refused.
pub(crate) fn check_write_path(ctx: &ToolCtx, raw: &str) -> std::result::Result<PathBuf, String> {
    let working_dir = &ctx.working_dir;
    let tool_path =
        resolve_tool_path(working_dir, raw).map_err(|e| format!("cannot resolve `{raw}`: {e}"))?;
    let canonical_wd =
        std::fs::canonicalize(working_dir).unwrap_or_else(|_| working_dir.to_path_buf());
    if tool_path.via_symlink && !tool_path.path.starts_with(&canonical_wd) {
        return Err(format!(
            "path resolves outside the workspace through a symlink: {raw}"
        ));
    }
    if is_protected_path(&tool_path.path, &canonical_wd)
        && teumi_core::instructions::may_write(ctx.session_id, raw).as_ref()
            != Some(&tool_path.path)
        && !teumi_core::instructions::is_asked_about(ctx.session_id, &tool_path.path)
    {
        let asks = |e: &std::sync::Arc<teumi_core::Engine>| e.config.ask_for_instructions;
        let steers = |name: &std::ffi::OsStr| name == "AGENTS.md" || name == "CLAUDE.md";
        if ctx.engine.as_ref().is_some_and(asks) && Path::new(raw).file_name().is_some_and(steers) {
            return Err(format!(
                "`{raw}` is write-protected (it steers the agent). The user is asked about a \
                 change to such a file, but only for `write`, `edit` and `edit_lines`, and only \
                 in the workspace, outside of hidden folders and not through a link"
            ));
        }
        return Err(format!(
            "`{raw}` is write-protected (it steers the agent). Only a run the user starts with \
             `/init` (AGENTS.md) or `/learn` (.teumi/skills) may write it; otherwise the user \
             edits it, so show them the text"
        ));
    }
    Ok(tool_path.path)
}

/// The gate of `write`, `edit` and `edit_lines` right before they write
/// `after` over `before`, with nothing done yet: a file that steers the agent
/// takes only what the user said yes to ([`teumi_core::instructions`]).
pub(crate) fn check_change(
    ctx: &ToolCtx,
    path: &Path,
    before: Option<&str>,
    after: &str,
) -> std::result::Result<(), String> {
    use teumi_core::instructions::{is_asked_about, may_write_now};
    if !is_asked_about(ctx.session_id, path) || before == Some(after) {
        return Ok(());
    }
    may_write_now(ctx.session_id, path, before, after)
}

/// Extracts an optional non-negative integer argument. Accepts integral
/// floats (`2000.0`) because some providers serialize integers that way.
/// The read-before-edit refusal, made actionable: names the file, its line
/// count (so the model can pick a `read` range) and what to do next. `why`
/// says what the tool was about to do.
pub(crate) fn read_gate_message(raw_path: &str, resolved: &Path, why: &str) -> String {
    let lines = std::fs::metadata(resolved)
        .ok()
        .filter(|m| m.len() <= 16 * 1024 * 1024)
        .and_then(|_| std::fs::read(resolved).ok())
        .map(|b| {
            b.iter().filter(|&&c| c == b'\n').count()
                + usize::from(!b.ends_with(b"\n") && !b.is_empty())
        });
    let size = lines.map(|n| format!(" ({n} lines)")).unwrap_or_default();
    format!(
        "read-before-edit gate: `{raw_path}`{size} has not been read this session and {why}; \
         call `read` on it (a line range is enough), then retry"
    )
}

/// Entries looked at, and time spent, to find a file that is gone.
const LOST_ENTRIES: usize = 5_000;
const LOST_TIME: Duration = Duration::from_secs(1);
/// A larger file is not read to see whether it is the one.
const LOST_MAX_BYTES: u64 = 1024 * 1024;

/// Why `path` could not be read. When it is not there, also where it went: the
/// user moves files between two messages, and the model would have to search.
pub(crate) fn cannot_read(ctx: &ToolCtx, path: &Path, error: &std::io::Error) -> String {
    let gone = (error.kind() == std::io::ErrorKind::NotFound).then(|| where_it_went(ctx, path));
    let gone = gone.flatten().unwrap_or_default();
    format!("cannot read {}: {error}{gone}", path.display())
}

fn where_it_went(ctx: &ToolCtx, path: &Path) -> Option<String> {
    let engine = ctx.engine.as_ref();
    let same = engine.and_then(|e| e.tools.read_gate.held_by(ctx.session_id, path));
    let until = std::time::Instant::now() + LOST_TIME;
    let walk = walk_builder_with(&ctx.working_dir, |_| true).build();
    let walk = walk
        .flatten()
        .take(LOST_ENTRIES)
        .take_while(|_| std::time::Instant::now() < until);
    let shown = |file: &Path| {
        let file = file.strip_prefix(&ctx.working_dir).unwrap_or(file);
        format!("`{}`", file.display())
    };
    let mut named = Vec::new();
    for entry in walk {
        let size = entry
            .metadata()
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        let Some(size) = size else { continue };
        let file = entry.path();
        let is_it =
            || (1..=LOST_MAX_BYTES).contains(&size) && same.as_ref().is_some_and(|same| same(file));
        if is_it() {
            return Some(format!("; what it held is in {} now", shown(file)));
        }
        if named.len() < 3 && file.file_name() == path.file_name() {
            named.push(shown(file));
        }
    }
    (!named.is_empty()).then(|| format!("; there is {}", named.join(", ")))
}

pub(crate) fn opt_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(Value::as_f64)
        .filter(|f| *f >= 0.0 && f.fract() == 0.0)
        .map(|f| f as usize)
}

/// Like [`opt_usize`] but for `u64` arguments (e.g. `timeout_ms`).
pub(crate) fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key)
        .and_then(Value::as_f64)
        .filter(|f| *f >= 0.0 && f.fract() == 0.0)
        .map(|f| f as u64)
}

/// Extracts an optional boolean argument (e.g. `overwrite`, `replace_all`).
pub(crate) fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

/// Extracts a required string argument (validated upstream; `None` is handled
/// defensively, never panics).
pub(crate) fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// Standard tool-error outcome: prefixed with the tool name and passed
/// through the reduction choke point like every other output.
pub(crate) fn tool_err(
    tool: &str,
    message: impl std::fmt::Display,
    max_bytes: usize,
) -> ToolOutcome {
    ToolOutcome::err(reduce_output(format!("{tool}: {message}"), max_bytes))
}

/// A `WalkBuilder` used by `glob` and `grep`: skips hidden entries, honors
/// `.gitignore` even outside git repositories, and never descends into
/// build/vendor directories.
/// `enter` decides about each entry that is left (below the root).
pub(crate) fn walk_builder_with(
    root: &Path,
    enter: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static,
) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder.hidden(true).git_ignore(true).require_git(false);
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let skip = entry.file_type().is_some_and(|ft| ft.is_dir())
            && SKIPPED_DIRS
                .iter()
                .any(|d| entry.file_name().to_string_lossy() == *d);
        !skip && enter(entry)
    });
    builder
}

/// Worker threads for a parallel walk: the machine's cores, at most eight
/// (a walk is syscall-bound; more threads only contend).
pub(crate) fn walk_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
}

/// Worker threads for a walk that also reads every file: four. Opening and
/// reading small files contends on kernel locks, and measured on a 45k-file
/// tree a full read takes 0.7 s on four threads and 1.1 s on eight.
pub(crate) fn read_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2)
}

/// Builds a gitignore-syntax matcher for a user-supplied glob pattern.
/// Only positive patterns match; `Match::Whitelist` (negated globs) is not
/// treated as a match.
pub(crate) fn gitignore_matcher(
    root: &Path,
    pattern: &str,
) -> std::result::Result<ignore::gitignore::Gitignore, String> {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(root);
    builder
        .add_line(None, pattern)
        .map_err(|e| format!("invalid glob pattern `{pattern}`: {e}"))?;
    builder
        .build()
        .map_err(|e| format!("invalid glob pattern `{pattern}`: {e}"))
}

/// Maps an internal failure to the frozen tool error ("the tool could not
/// run"), as opposed to [`ToolOutcome::err`] which covers expected failures.
pub(crate) fn internal_tool_error(tool: &str, message: impl std::fmt::Display) -> Error {
    Error::Tool {
        tool: tool.to_string(),
        message: message.to_string(),
    }
}

/// Waits until no other tool, of this window or another, is between reading a
/// file in this folder and writing it back: the later one would undo what the
/// first one did. Hold it from the read to the write, and across no question
/// to the user. Whoever holds it is done in milliseconds; after two seconds the
/// change goes on without it.
pub(crate) async fn turn_to_change(path: &Path) -> Option<FileLock> {
    let folder = path.parent()?;
    for _ in 0..400 {
        match FileLock::try_take_folder(folder) {
            Ok(None) => tokio::time::sleep(Duration::from_millis(5)).await,
            Ok(turn) => return turn,
            Err(_) => return None,
        }
    }
    None
}

/// Write-then-rename: rename(2) within a directory is atomic, so a crash
/// or error mid-write can never truncate the target file (the old content
/// survives until the rename lands).
pub(crate) async fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let target = write_atomic_target(path).await?;
    let (tmp, mut file) = create_unique_temp(&target).await?;
    let result = async {
        use tokio::io::AsyncWriteExt;
        file.write_all(contents).await?;
        file.flush().await?;
        drop(file);
        if let Ok(meta) = tokio::fs::metadata(&target).await {
            tokio::fs::set_permissions(&tmp, meta.permissions()).await?;
        }
        tokio::fs::rename(&tmp, &target).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// Follows a symlink chain so the write lands on the real file and the link
/// itself survives. A missing final component is returned as-is (new file).
async fn write_atomic_target(path: &Path) -> std::io::Result<PathBuf> {
    const MAX_LINKS: usize = 40;
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match tokio::fs::symlink_metadata(&current).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = tokio::fs::read_link(&current).await?;
                current = if link.is_absolute() {
                    link
                } else {
                    parent_dir(&current).join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

/// Parent directory for a path, using `.` when the path has no directory part.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Creates a temp file next to `target` with `create_new`, so an existing
/// path (planted symlink, stale temp file) is never opened or followed. The
/// name mixes pid and a nanosecond clock and retries on collision.
async fn create_unique_temp(target: &Path) -> std::io::Result<(PathBuf, tokio::fs::File)> {
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let dir = parent_dir(target);
    let pid = std::process::id();
    let mut attempt: u32 = 0;
    loop {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = dir.join(format!(".{file_name}.teumi-tmp-{pid}-{nanos}-{attempt}"));
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 32 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A tool context whose engine carries a real (empty) registry, so the
/// read gate is live. Tests only.
/// Keep what files held before the step this call just finished, for
/// `/rewind`. A failure costs only that, never the call.
pub(crate) async fn record_prior_files(
    ctx: &teumi_core::ToolCtx,
    files: Vec<teumi_core::rewind::PriorFile>,
) {
    let (Some(engine), Some(session)) = (&ctx.engine, ctx.session_id) else {
        return;
    };
    if let Err(e) = engine.record_prior_files(session, files).await {
        tracing::warn!(error = %e, "cannot record files for /rewind");
    }
}

#[cfg(test)]
pub(crate) fn gated_ctx(dir: &Path) -> teumi_core::ToolCtx {
    use std::collections::HashMap;
    use std::sync::Arc;
    use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
    use teumi_core::{Engine, EngineConfig, SessionStore, ToolRegistry};
    let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
    providers.insert("mock".into(), Arc::new(MockProvider::new()));
    let store: Arc<dyn SessionStore> = Arc::new(InMemoryStore::default());
    let engine = Engine {
        selector: Arc::new(StaticSelector::new("mock-model", "mock")),
        providers,
        tools: Arc::new(ToolRegistry::new()),
        store,
        config: EngineConfig::default(),
    };
    teumi_core::ToolCtx {
        engine: Some(Arc::new(engine)),
        sandbox: teumi_core::SandboxPolicy::Off,
        working_dir: dir.to_path_buf(),
        session_id: None,
    }
}

#[cfg(test)]
mod open_regular_tests {
    use super::open_regular_file;
    use tempfile::tempdir;

    #[test]
    fn accepts_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "hi").unwrap();
        assert!(open_regular_file(&file).is_ok());
    }

    #[test]
    fn refuses_directory() {
        let dir = tempdir().unwrap();
        let err = open_regular_file(dir.path()).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_device_without_opening_it() {
        let err = open_regular_file(std::path::Path::new("/dev/zero")).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }
}

#[cfg(test)]
mod write_atomic_tests {
    use super::write_atomic;
    use tempfile::tempdir;

    #[tokio::test]
    async fn write_atomic_does_not_follow_planted_tmp_symlink() {
        let dir = tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "precious").unwrap();
        let target = dir.path().join("x.rs");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, dir.path().join("x.teumi-tmp")).unwrap();

        write_atomic(&target, b"new").await.unwrap();

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_atomic_preserves_executable_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        write_atomic(&script, b"#!/bin/sh\necho hi\n")
            .await
            .unwrap();

        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_atomic_writes_through_symlink() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, "old").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink("real.txt", &link).unwrap();

        write_atomic(&link, b"new").await.unwrap();

        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink(), "link must stay a symlink");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
    }

    #[tokio::test]
    async fn write_atomic_leaves_no_temp_files_behind() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("a.txt");
        write_atomic(&target, b"one").await.unwrap();
        write_atomic(&target, b"two").await.unwrap();

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.txt".to_string()]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "two");
    }
}
