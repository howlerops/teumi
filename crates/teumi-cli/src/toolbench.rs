//! `teumi bench tools`: how much time the harness itself spends per tool
//! call (G7). Builds (or takes) a source tree and times, in process, the
//! calls every coding turn makes: grep, glob, read, edit, replace (dry run),
//! the bash wrapper, bash change detection, the pre-edit checkpoint and the
//! preflight check, plus `teumi --version` as a process.
//!
//! The synthetic tree has mixed file sizes and ignored directories
//! (`node_modules`, a `.gitignore`d `build/`), and is a git repository so
//! change detection runs its real path. `--repo PATH` measures an existing
//! tree instead; the only thing written there is one scratch file, removed
//! at the end.
//!
//! `--check` compares every row that has a target against FIVE TIMES the
//! target (generous: it must not flake on a busy CI machine) and exits 1
//! when one is over.

use anyhow::{Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use teumi_core::{SandboxPolicy, Tool, ToolCtx};

/// Options of `teumi bench tools`.
pub struct Options {
    pub repo: Option<PathBuf>,
    pub files: usize,
    pub runs: usize,
    pub check: bool,
    pub json: Option<PathBuf>,
}

/// One timed operation.
#[derive(Debug, Clone)]
pub struct Row {
    pub name: &'static str,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub runs: usize,
    /// The p50 target, when the plan names one.
    pub target_ms: Option<f64>,
}

impl Row {
    fn from_samples(name: &'static str, samples: &mut [Duration], target_ms: Option<f64>) -> Self {
        samples.sort();
        let pick = |q: f64| -> f64 {
            let idx = ((samples.len() as f64 - 1.0) * q).round() as usize;
            samples[idx.min(samples.len() - 1)].as_secs_f64() * 1000.0
        };
        Self {
            name,
            p50_ms: pick(0.5),
            p95_ms: pick(0.95),
            runs: samples.len(),
            target_ms,
        }
    }

    /// Whether p50 is within `factor` times the target (rows without a
    /// target always pass).
    pub fn within(&self, factor: f64) -> bool {
        self.target_ms.is_none_or(|t| self.p50_ms <= t * factor)
    }
}

/// The CI guard's slack over the plan's targets: five times in a release
/// build. An unoptimised build runs these paths several times slower, so a
/// debug binary (what `cargo test` runs) gets four times more room; the
/// guard is for regressions of an order of magnitude, not for noise.
pub fn check_factor() -> f64 {
    if cfg!(debug_assertions) {
        20.0
    } else {
        5.0
    }
}

/// Files in the tree `--check` generates when `--files` is not given.
pub const CHECK_FILES: usize = 3000;

fn percentile_runs(runs: usize) -> usize {
    runs.max(3)
}

/// Deterministic xorshift, so every run builds the same tree.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Builds the synthetic tree under `root`: `files` files in total, mixed
/// sizes (mostly small), about one in ten of them under ignored
/// directories, and a rare `needle_marker` line in every 97th file. Returns
/// the number of files written.
pub fn generate_tree(root: &Path, files: usize) -> Result<usize> {
    std::fs::create_dir_all(root)?;
    std::fs::write(root.join(".gitignore"), "build/\n*.log\n")?;
    let ignored = files / 10;
    let tracked = files - ignored;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let exts = ["rs", "ts", "py", "md", "json", "txt", "go", "toml"];
    let line = |n: u64, i: usize| -> String {
        format!(
            "fn handler_{n}_{i}(input: &str) -> usize {{ input.len() + {i} }} // padding words here\n"
        )
    };
    let mut written = 0usize;
    let write_file = |dir: &Path, name: String, rng: &mut Rng, idx: usize| -> Result<()> {
        let roll = rng.next() % 100;
        let lines = match roll {
            0..=84 => 6,
            85..=96 => 48,
            _ => 280,
        };
        let mut text = String::new();
        for i in 0..lines {
            text.push_str(&line(rng.next() % 10_000, i));
        }
        if idx.is_multiple_of(97) {
            text.push_str("// needle_marker: rare token\n");
        }
        std::fs::write(dir.join(name), text)?;
        Ok(())
    };
    // ~25 files per leaf directory, 20 leaves per top directory.
    let per_leaf = 25usize;
    let per_top = per_leaf * 20;
    for t in 0..tracked.div_ceil(per_top) {
        for l in 0..20 {
            let dir = root.join(format!("pkg{t:03}")).join(format!("mod{l:02}"));
            let mut made = false;
            for f in 0..per_leaf {
                if written >= tracked {
                    break;
                }
                if !made {
                    std::fs::create_dir_all(&dir)?;
                    made = true;
                }
                let ext = exts[(rng.next() % exts.len() as u64) as usize];
                write_file(&dir, format!("file{f:02}.{ext}"), &mut rng, written)?;
                written += 1;
            }
        }
    }
    // Ignored: node_modules (always skipped by the walkers) and build/
    // (skipped by .gitignore).
    let mut extra = 0usize;
    for (name, share) in [
        ("node_modules/dep", ignored / 2),
        ("build/out", ignored - ignored / 2),
    ] {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir)?;
        for f in 0..share {
            write_file(&dir, format!("gen{f:05}.js"), &mut rng, extra + 1)?;
            extra += 1;
        }
    }
    Ok(written + extra)
}

fn git_init(root: &Path) -> bool {
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.email=bench@example.com",
                "-c",
                "user.name=bench",
            ])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    run(&["init", "-q"]) && run(&["add", "-A"]) && run(&["commit", "-q", "-m", "bench"])
}

fn ctx(dir: &Path) -> ToolCtx {
    ToolCtx {
        engine: None,
        sandbox: SandboxPolicy::Off,
        working_dir: dir.to_path_buf(),
        session_id: None,
    }
}

/// Times `f` `runs` times after two warm-ups.
async fn time_async<F, Fut>(runs: usize, mut f: F) -> Vec<Duration>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    for _ in 0..2 {
        f().await;
    }
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        f().await;
        samples.push(started.elapsed());
    }
    samples
}

fn time_sync(runs: usize, mut f: impl FnMut()) -> Vec<Duration> {
    for _ in 0..2 {
        f();
    }
    (0..runs)
        .map(|_| {
            let started = Instant::now();
            f();
            started.elapsed()
        })
        .collect()
}

/// Runs every measurement against `root` and returns the rows.
pub async fn measure(root: &Path, runs: usize) -> Result<Vec<Row>> {
    let runs = percentile_runs(runs);
    let ctx = ctx(root);
    let mut rows = Vec::new();

    // Search and listing. A common pattern fills the 50-match cap after a
    // few files; a rare one reads a share of the tree; an absent one reads
    // all of it, which no in-process search can do in 50 ms on 50k files
    // (ripgrep needs the same ~1 s here: the cost is opening the files).
    let grep = teumi_tools::GrepTool;
    let mut s = time_async(runs, || async {
        let _ = grep.execute(json!({"pattern": "fn |function"}), &ctx).await;
    })
    .await;
    rows.push(Row::from_samples(
        "grep (common pattern, capped)",
        &mut s,
        Some(50.0),
    ));
    let mut s = time_async(runs, || async {
        let _ = grep
            .execute(json!({"pattern": "needle_marker"}), &ctx)
            .await;
    })
    .await;
    rows.push(Row::from_samples("grep (rare pattern)", &mut s, None));
    let mut s = time_async(runs.min(5), || async {
        let _ = grep
            .execute(json!({"pattern": "zzqq_absent_token"}), &ctx)
            .await;
    })
    .await;
    rows.push(Row::from_samples(
        "grep (absent, reads every file)",
        &mut s,
        None,
    ));
    let glob = teumi_tools::GlobTool;
    let mut s = time_async(runs, || async {
        let _ = glob.execute(json!({"pattern": "**/*.rs"}), &ctx).await;
    })
    .await;
    rows.push(Row::from_samples(
        "glob (**/*.rs, capped)",
        &mut s,
        Some(50.0),
    ));
    let mut s = time_async(runs, || async {
        let _ = glob.execute(json!({"pattern": "**/*.zzqq"}), &ctx).await;
    })
    .await;
    rows.push(Row::from_samples(
        "glob (no match, full walk)",
        &mut s,
        Some(50.0),
    ));

    // File tools on a scratch file.
    let scratch = root.join(".teumi-bench-scratch.txt");
    let body: String = (0..400).map(|i| format!("scratch line {i}\n")).collect();
    std::fs::write(&scratch, &body)?;
    let read = teumi_tools::ReadTool;
    let mut s = time_async(runs, || async {
        let _ = read
            .execute(json!({"path": ".teumi-bench-scratch.txt"}), &ctx)
            .await;
    })
    .await;
    rows.push(Row::from_samples("read (400 lines)", &mut s, None));
    let edit = teumi_tools::EditTool;
    let flip = std::sync::atomic::AtomicBool::new(false);
    let mut s = time_async(runs, || async {
        let on = flip.fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
        let (old, new) = if on {
            ("line 7\n", "LINE 7\n")
        } else {
            ("LINE 7\n", "line 7\n")
        };
        let _ = edit
            .execute(
                json!({"path": ".teumi-bench-scratch.txt", "old_string": old, "new_string": new}),
                &ctx,
            )
            .await;
    })
    .await;
    rows.push(Row::from_samples("edit (one file)", &mut s, None));
    let replace = teumi_tools::ReplaceTool;
    let mut s = time_async(runs, || async {
        let _ = replace
            .execute(
                json!({"pattern": "needle_marker", "replacement": "needle", "literal": true, "dry_run": true}),
                &ctx,
            )
            .await;
    })
    .await;
    rows.push(Row::from_samples(
        "replace (dry run, whole tree)",
        &mut s,
        Some(100.0),
    ));

    // The bash wrapper: spawn, capture, timing around `true`. Overhead is
    // the call minus the time spent waiting on the child.
    let bash = teumi_tools::BashTool;
    let mut samples = Vec::new();
    for i in 0..(runs + 2) {
        let started = Instant::now();
        let out = bash.execute(json!({"command": "true"}), &ctx).await?;
        let wall = started.elapsed();
        let wait = out
            .meta
            .as_ref()
            .and_then(|m| m.get("wait_us"))
            .and_then(|v| v.as_u64())
            .map(Duration::from_micros)
            .unwrap_or_default();
        if i >= 2 {
            samples.push(wall.saturating_sub(wait));
        }
    }
    rows.push(Row::from_samples(
        "bash wrapper overhead (true)",
        &mut samples,
        Some(20.0),
    ));

    // The wrapper around a command that may write: includes change
    // detection (the `sh` step makes it count as a possible writer).
    let mut samples = Vec::new();
    for i in 0..(runs.min(9) + 2) {
        let started = Instant::now();
        let out = bash.execute(json!({"command": "sh -c ':'"}), &ctx).await?;
        let wall = started.elapsed();
        let wait = out
            .meta
            .as_ref()
            .and_then(|m| m.get("wait_us"))
            .and_then(|v| v.as_u64())
            .map(Duration::from_micros)
            .unwrap_or_default();
        if i >= 2 {
            samples.push(wall.saturating_sub(wait));
        }
    }
    rows.push(Row::from_samples(
        "bash wrapper overhead (may write)",
        &mut samples,
        Some(100.0),
    ));

    // Change detection around a command that may write (nothing changes).
    let mut s = time_async(runs, || async {
        let snapshot = teumi_tools::file_changes::Snapshot::take("sh ./build.sh", root);
        let _ = snapshot.changes();
    })
    .await;
    rows.push(Row::from_samples(
        "bash change detection (before+after)",
        &mut s,
        Some(100.0),
    ));

    // Checkpoint before an edit.
    let engine = bench_engine(root);
    let session = teumi_core::SessionId::new_v4();
    let mut s = time_async(runs, || async {
        let _ = engine
            .bench_checkpoint(session, ".teumi-bench-scratch.txt")
            .await;
    })
    .await;
    rows.push(Row::from_samples("checkpoint (one file)", &mut s, None));

    // Preflight of a typical command.
    let mut s = time_sync(runs, || {
        let _ = teumi_core::bash_preflight::preflight("cargo test --quiet 2>&1 | tail -20", root);
    });
    rows.push(Row::from_samples("preflight check", &mut s, Some(5.0)));

    let _ = std::fs::remove_file(&scratch);

    // Startup: `teumi --version` as a process.
    if let Ok(exe) = std::env::current_exe() {
        let mut s = time_sync(runs.min(15), || {
            let _ = std::process::Command::new(&exe)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
        rows.push(Row::from_samples(
            "startup (teumi --version)",
            &mut s,
            Some(50.0),
        ));
    }
    Ok(rows)
}

fn bench_engine(root: &Path) -> teumi_core::Engine {
    use std::collections::HashMap;
    use teumi_core::testing::{InMemoryStore, StaticSelector};
    teumi_core::Engine {
        selector: Arc::new(StaticSelector::new("bench", "bench")),
        providers: HashMap::new(),
        tools: Arc::new(teumi_core::ToolRegistry::new()),
        store: Arc::new(InMemoryStore::default()),
        config: teumi_core::EngineConfig {
            working_dir: root.to_path_buf(),
            ..teumi_core::EngineConfig::default()
        },
    }
}

/// The table and the verdict lines.
pub fn render(rows: &[Row], tree: &str) -> String {
    let mut out = format!("teumi bench tools: {tree}\n");
    out.push_str(&format!(
        "{:<40} {:>9} {:>9} {:>9}  {}\n",
        "operation", "p50 ms", "p95 ms", "target", "runs"
    ));
    for row in rows {
        let target = row
            .target_ms
            .map(|t| format!("{t:.0}"))
            .unwrap_or_else(|| "-".into());
        let mark = match row.target_ms {
            Some(t) if row.p50_ms > t => " over",
            Some(_) => " ok",
            None => "",
        };
        out.push_str(&format!(
            "{:<40} {:>9.2} {:>9.2} {:>9}  {}{}\n",
            row.name, row.p50_ms, row.p95_ms, target, row.runs, mark
        ));
    }
    out
}

/// `teumi bench tools`. Returns the process exit code.
pub async fn run(opts: Options) -> Result<i32> {
    let owned;
    let (root, label): (PathBuf, String) = match &opts.repo {
        Some(path) => {
            let path = path
                .canonicalize()
                .with_context(|| format!("--repo {}", path.display()))?;
            let label = format!("existing tree {}", path.display());
            (path, label)
        }
        None => {
            let files = opts.files;
            owned = tempfile_dir("teumi-bench-tools")?;
            let started = Instant::now();
            let written = generate_tree(&owned, files)?;
            let git = git_init(&owned);
            let label = format!(
                "synthetic tree, {written} files ({} s to build, git {})",
                started.elapsed().as_secs(),
                if git { "on" } else { "unavailable" }
            );
            (owned.clone(), label)
        }
    };
    let rows = measure(&root, opts.runs).await;
    if opts.repo.is_none() {
        let _ = std::fs::remove_dir_all(&root);
    }
    let rows = rows?;
    print!("{}", render(&rows, &label));
    if let Some(path) = &opts.json {
        let value: Vec<_> = rows
            .iter()
            .map(|r| {
                json!({"name": r.name, "p50_ms": r.p50_ms, "p95_ms": r.p95_ms,
                       "runs": r.runs, "target_ms": r.target_ms})
            })
            .collect();
        std::fs::write(path, serde_json::to_string_pretty(&value)?)?;
    }
    if opts.check {
        let factor = check_factor();
        let over: Vec<&Row> = rows.iter().filter(|r| !r.within(factor)).collect();
        if over.is_empty() {
            println!("check: ok (every target within {factor}x)");
        } else {
            for row in &over {
                println!(
                    "check: FAIL {} p50 {:.2} ms > {factor}x target {:.0} ms",
                    row.name,
                    row.p50_ms,
                    row.target_ms.unwrap_or(0.0)
                );
            }
            return Ok(1);
        }
    }
    Ok(0)
}

fn tempfile_dir(prefix: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..100u32 {
        let dir = base.join(format!(
            "{prefix}-{}-{attempt}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        if std::fs::create_dir(&dir).is_ok() {
            return Ok(dir);
        }
    }
    anyhow::bail!("cannot create a temp directory under {}", base.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_synthetic_tree_has_the_requested_size_and_ignored_dirs() {
        let dir = tempfile_dir("teumi-bench-test").unwrap();
        let written = generate_tree(&dir, 400).unwrap();
        assert_eq!(written, 400);
        let count = ignore_free_count(&dir);
        assert_eq!(count, 400 + 1, "400 files plus .gitignore");
        assert!(dir.join("node_modules/dep").is_dir());
        assert!(dir.join("build/out").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ignore_free_count(root: &Path) -> usize {
        walkdir_count(root)
    }

    fn walkdir_count(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| {
                let p = e.path();
                if p.is_dir() {
                    walkdir_count(&p)
                } else {
                    1
                }
            })
            .sum()
    }

    #[test]
    fn rows_report_percentiles_and_judge_targets() {
        let mut samples: Vec<Duration> = (1..=20).map(Duration::from_millis).collect();
        let row = Row::from_samples("x", &mut samples, Some(5.0));
        assert!((row.p50_ms - 11.0).abs() < 1.5, "{}", row.p50_ms);
        assert!(row.p95_ms >= 19.0);
        assert!(!row.within(1.0));
        assert!(row.within(5.0));
        assert!(Row::from_samples("y", &mut [Duration::from_secs(9)], None).within(1.0));
    }
}
