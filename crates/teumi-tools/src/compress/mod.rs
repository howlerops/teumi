//! Command-aware output compression for the `bash` tool.
//!
//! Many commands print far more than a model needs: progress bars, one line
//! per passing test, `Compiling foo v1.2.3` for every crate, git's push
//! progress. This module trims that noise before the output enters model
//! context, in the spirit of RTK (rtk-ai/rtk), with our own code and rules:
//!
//! - **Errors are never dropped.** A line that looks like an error, warning,
//!   panic, failure, traceback or a `file:line` location is always kept,
//!   whatever the filter (see [`is_signal`]).
//! - **Verbose flags win.** `-v`, `--verbose`, `--nocapture` and friends turn
//!   the filter off for that call: the model asked for the detail.
//! - **Never worse.** If trimming does not save a real share of the output
//!   (see [`worth_it`]), the raw text is used unchanged.
//! - **Nothing hidden.** The caller keeps the full output on disk and tells
//!   the model where it is; the `bash` tool's `raw: true` argument skips this
//!   module entirely.
//! - **Shaped like the real thing.** Output stays a shorter version of what
//!   the command printed, not a new format.
//!
//! Everything here is pure (no IO): [`compress`] takes the command line and
//! its captured output and returns the trimmed text, or `None` to send the
//! output as it is.

mod cargo;
mod git;
mod infra;
mod install;
mod runners;

use std::sync::atomic::{AtomicU8, Ordering};

/// Environment switch: `TEUMI_COMPRESS_OUTPUT=0` (or `false`/`off`/`no`)
/// turns compression off for the process.
pub const ENV_SWITCH: &str = "TEUMI_COMPRESS_OUTPUT";

/// 0 = not yet read from the environment, 1 = on, 2 = off.
static ENABLED: AtomicU8 = AtomicU8::new(0);

/// Whether compression is on for this process (default on).
pub fn enabled() -> bool {
    match ENABLED.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = teumi_core::brand::env_var(ENV_SWITCH)
                .map(|v| !is_off_word(&v))
                .unwrap_or(true);
            // A concurrent `set_enabled` wins over the environment default.
            let _ = ENABLED.compare_exchange(
                0,
                if on { 1 } else { 2 },
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            ENABLED.load(Ordering::Relaxed) == 1
        }
    }
}

/// Applies the config file's `[tools] compress_output` at startup. The
/// environment switch, when set, wins over the file (it is the quick way to
/// turn trimming off for one run); with neither, trimming is on. Only the
/// first call counts, so building another agent later in the same process
/// (a new session on a server) does not undo a `/trim` change.
pub fn configure(from_config: Option<bool>) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| set_enabled(startup_value(from_config)));
}

/// What [`configure`] sets: the environment switch if set, else the file,
/// else on.
fn startup_value(from_config: Option<bool>) -> bool {
    match teumi_core::brand::env_var(ENV_SWITCH) {
        Some(value) => !is_off_word(&value),
        None => from_config.unwrap_or(true),
    }
}

/// Turns compression on or off for the process (startup config, `/trim`).
pub fn set_enabled(on: bool) {
    ENABLED.store(if on { 1 } else { 2 }, Ordering::Relaxed);
}

fn is_off_word(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// The result of a successful compression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compressed {
    /// The trimmed output.
    pub text: String,
    /// Which filter ran, for the footer and savings stats (`"cargo test"`).
    pub filter: &'static str,
    /// Lines in the raw output.
    pub raw_lines: usize,
    /// Lines in the trimmed output.
    pub kept_lines: usize,
}

/// Trims `output` of `command`, or returns `None` when no filter applies or
/// trimming would not save enough to be worth it. `exit_code` is the
/// command's exit status (`None` for a signal).
pub fn compress(command: &str, output: &str, exit_code: Option<i32>) -> Option<Compressed> {
    if output.is_empty() {
        return None;
    }
    let kind = classify(command)?;
    // A filter must never take the command down with it: on a panic the raw
    // output is used.
    let filtered = std::panic::catch_unwind(|| run_filter(kind, output, exit_code)).ok()?;
    if !worth_it(output, &filtered) {
        return None;
    }
    Some(Compressed {
        raw_lines: output.lines().count(),
        kept_lines: filtered.lines().count(),
        text: filtered,
        filter: kind.label(),
    })
}

/// One line for the end of trimmed output, telling the model what was cut
/// and where the full text is. `full` is the saved raw output's path, when
/// saving worked.
pub fn footer(c: &Compressed, full: Option<&std::path::Path>) -> String {
    let removed = c.raw_lines.saturating_sub(c.kept_lines);
    match full {
        Some(path) => format!(
            "[teumi trimmed {removed} of {} lines of {} output; full output: {} (or rerun with raw: true)]",
            c.raw_lines,
            c.filter,
            path.display()
        ),
        None => format!(
            "[teumi trimmed {removed} of {} lines of {} output; rerun with raw: true for all of it]",
            c.raw_lines, c.filter
        ),
    }
}

/// Never worse: the trimmed text must save at least 15% and at least 256
/// bytes, leaving room for the footer line.
fn worth_it(raw: &str, filtered: &str) -> bool {
    let saved = raw.len().saturating_sub(filtered.len());
    saved >= 256 && filtered.len() * 100 <= raw.len() * 85
}

/// What kind of command produced the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    GitStatus,
    GitLog,
    /// add / commit / push / pull / fetch / clone / checkout / switch / merge / rebase.
    GitTransfer,
    CargoBuild,
    CargoTest,
    CargoNextest,
    Pytest,
    Jest,
    GoTest,
    NodeInstall,
    PipInstall,
    Uv,
    Docker,
    Make,
    GoBuild,
    /// Anything else not piped or redirected: progress bars, `\r`
    /// overwrites and repeated lines only.
    Generic,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::GitStatus => "git status",
            Kind::GitLog => "git log",
            Kind::GitTransfer => "git",
            Kind::CargoBuild => "cargo build",
            Kind::CargoTest => "cargo test",
            Kind::CargoNextest => "cargo nextest",
            Kind::Pytest => "pytest",
            Kind::Jest => "jest/vitest",
            Kind::GoTest => "go test",
            Kind::NodeInstall => "package install",
            Kind::PipInstall => "pip install",
            Kind::Uv => "uv",
            Kind::Docker => "docker",
            Kind::Make => "make",
            Kind::GoBuild => "go build",
            Kind::Generic => "command",
        }
    }
}

fn run_filter(kind: Kind, output: &str, exit_code: Option<i32>) -> String {
    let lines = generic_lines(output);
    let kept = match kind {
        Kind::GitStatus => git::status(&lines),
        Kind::GitLog => git::log(&lines),
        Kind::GitTransfer => git::transfer(&lines),
        Kind::CargoBuild => cargo::build(&lines),
        Kind::CargoTest => cargo::test(&lines),
        Kind::CargoNextest => cargo::nextest(&lines),
        Kind::Pytest => runners::pytest(&lines),
        Kind::Jest => runners::jest(&lines),
        Kind::GoTest => runners::go_test(&lines, exit_code),
        Kind::NodeInstall => install::node(&lines),
        Kind::PipInstall => install::pip(&lines),
        Kind::Uv => infra::uv(&lines),
        Kind::Docker => infra::docker(&lines),
        Kind::Make => infra::make(&lines),
        Kind::GoBuild => infra::go_build(&lines),
        Kind::Generic => lines,
    };
    kept.join("\n")
}

// ---------------------------------------------------------------------------
// Command classification
// ---------------------------------------------------------------------------

/// Flags that mean "show me everything": the filter steps aside.
const VERBOSE_FLAGS: [&str; 8] = [
    "-v",
    "-vv",
    "-vvv",
    "--verbose",
    "--nocapture",
    "--show-output",
    "--no-capture",
    "--debug",
];

/// Commands run ahead of the real one that print nothing worth keeping.
const PRELUDE: [&str; 6] = ["cd", "export", "source", ".", "set", "pushd"];

/// Wrappers that run the next word as the real program.
const WRAPPERS: [&str; 7] = ["sudo", "time", "env", "nice", "command", "exec", "nohup"];

fn classify(command: &str) -> Option<Kind> {
    let command = command.trim();
    // The model shaped this output itself (pipe, redirect, substitution,
    // here-doc): leave it alone.
    let shaped = command
        .replace("2>&1", "")
        .replace("||", "")
        .replace(">&2", "");
    if shaped.contains('|')
        || shaped.contains('>')
        || shaped.contains('<')
        || shaped.contains("$(")
        || shaped.contains('`')
    {
        return None;
    }
    // Keep the one segment that does the work: `cd x && cargo test` is
    // cargo test; `cargo build && cargo test` mixes two outputs, so only the
    // generic pass applies.
    let segments: Vec<&str> = command
        .split("&&")
        .flat_map(|s| s.split(';'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| {
            let first = s.split_whitespace().next().unwrap_or("");
            !PRELUDE.contains(&first) && !is_assignment(s)
        })
        .collect();
    if segments.len() != 1 {
        return Some(Kind::Generic);
    }
    let words = program_words(segments[0]);
    if words.iter().any(|w| VERBOSE_FLAGS.contains(&w.as_str())) {
        return None;
    }
    Some(classify_words(&words))
}

/// `A=1 B=2` with no command after it.
fn is_assignment(segment: &str) -> bool {
    segment
        .split_whitespace()
        .all(|w| w.contains('=') && !w.starts_with('-'))
}

/// The segment's words with env assignments, wrappers and runner prefixes
/// (`npx`, `uv run`, `python -m`) removed, and the program reduced to its
/// file name.
fn program_words(segment: &str) -> Vec<String> {
    let mut words: Vec<String> = segment
        .split_whitespace()
        .map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect();
    while let Some(first) = words.first() {
        let base = first.rsplit('/').next().unwrap_or(first).to_string();
        let second = words.get(1).map(String::as_str);
        let assignment = first.contains('=') && !first.starts_with('-');
        let wrapper = WRAPPERS.contains(&base.as_str()) || base == "npx" || base == "bunx";
        let runner = (matches!(base.as_str(), "uv" | "poetry" | "pdm" | "hatch" | "pipenv")
            && second == Some("run"))
            || (base.starts_with("python") && second == Some("-m"))
            || (matches!(base.as_str(), "pnpm" | "yarn" | "bun")
                && matches!(second, Some("exec" | "dlx")));
        let strip = if assignment || wrapper {
            1
        } else if runner {
            2
        } else {
            0
        };
        if strip == 0 || strip >= words.len() {
            if let Some(first) = words.first_mut() {
                *first = first.rsplit('/').next().unwrap_or(first).to_string();
            }
            break;
        }
        words.drain(..strip);
    }
    words
}

fn classify_words(words: &[String]) -> Kind {
    let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
    let has = |flag: &str| words.iter().any(|x| x == flag || x.starts_with(flag));
    match w(0) {
        "git" => {
            // Skip `-C dir` and `-c k=v` before the subcommand.
            let mut i = 1;
            while matches!(w(i), "-C" | "-c") {
                i += 2;
            }
            match w(i) {
                "status" if !has("--porcelain") && !has("-s") && !has("--short") => Kind::GitStatus,
                "log"
                    if !has("--format")
                        && !has("--pretty")
                        && !has("--oneline")
                        && !has("-p")
                        && !has("--patch")
                        && !has("--stat")
                        && !has("--graph") =>
                {
                    Kind::GitLog
                }
                "add" | "commit" | "push" | "pull" | "fetch" | "clone" | "checkout" | "switch"
                | "merge" | "rebase" => Kind::GitTransfer,
                _ => Kind::Generic,
            }
        }
        "cargo" => {
            let mut i = 1;
            if w(i).starts_with('+') {
                i += 1; // toolchain, e.g. `cargo +nightly test`
            }
            match w(i) {
                "build" | "b" | "check" | "c" | "clippy" | "install" | "run" | "r" | "doc" => {
                    Kind::CargoBuild
                }
                "test" | "t" => Kind::CargoTest,
                "nextest" => Kind::CargoNextest,
                _ => Kind::Generic,
            }
        }
        "pytest" | "py.test" => Kind::Pytest,
        "jest" | "vitest" => Kind::Jest,
        "go" => match w(1) {
            "test" => Kind::GoTest,
            "build" | "install" | "mod" | "get" | "vet" | "generate" => Kind::GoBuild,
            _ => Kind::Generic,
        },
        "docker" | "podman" => match (w(1), w(2)) {
            ("build" | "pull" | "push", _) => Kind::Docker,
            ("buildx", "build") => Kind::Docker,
            ("image", "build" | "pull" | "push") => Kind::Docker,
            ("compose", "build" | "pull" | "push" | "up") => Kind::Docker,
            _ => Kind::Generic,
        },
        "docker-compose" if matches!(w(1), "build" | "pull" | "push" | "up") => Kind::Docker,
        "make" | "gmake" => Kind::Make,
        "npm" | "pnpm" | "yarn" | "bun" => match w(1) {
            "install" | "i" | "ci" | "add" | "update" | "up" | "upgrade" => Kind::NodeInstall,
            // `yarn` alone installs.
            "" if w(0) == "yarn" => Kind::NodeInstall,
            "test" | "t" => Kind::Jest,
            "run" if matches!(w(2), "test" | "test:unit") => Kind::Jest,
            _ => Kind::Generic,
        },
        "pip" | "pip3" if w(1) == "install" => Kind::PipInstall,
        "uv" => match w(1) {
            "pip" if w(2) == "install" => Kind::PipInstall,
            "sync" | "add" | "remove" | "lock" => Kind::Uv,
            _ => Kind::Generic,
        },
        _ => Kind::Generic,
    }
}

// ---------------------------------------------------------------------------
// Shared line helpers
// ---------------------------------------------------------------------------

/// The pass every filter starts from: `\r` overwrites resolved to what the
/// terminal would show, progress-bar lines dropped, and runs of identical
/// lines folded to one plus a count.
fn generic_lines(output: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut repeat = 0usize;
    for raw in output.lines() {
        // A terminal shows only what follows the last carriage return.
        let line = raw.rsplit('\r').find(|s| !s.is_empty()).unwrap_or("");
        if is_progress_bar(line) && !is_signal(line) {
            continue;
        }
        if out.last().is_some_and(|prev| prev == line) && !line.trim().is_empty() {
            repeat += 1;
            continue;
        }
        flush_repeat(&mut out, &mut repeat);
        out.push(line.to_string());
    }
    flush_repeat(&mut out, &mut repeat);
    out
}

fn flush_repeat(out: &mut Vec<String>, repeat: &mut usize) {
    match *repeat {
        0 => {}
        1 => {
            if let Some(last) = out.last().cloned() {
                out.push(last);
            }
        }
        n => out.push(format!("  [previous line repeated {n} more times]")),
    }
    *repeat = 0;
}

/// A drawn progress bar: many bar glyphs and few words. Block glyphs
/// (`━`, `█`, ...) may carry a short rate or size (`62/62 kB 3.1 MB/s eta
/// 0:00:00`); ASCII `#`/`=` rows must be nearly wordless, so separators such
/// as `=== 3 passed in 0.1s ===` stay.
fn is_progress_bar(line: &str) -> bool {
    let blocks = line
        .chars()
        .filter(|c| {
            matches!(
                c,
                '━' | '█'
                    | '▉'
                    | '▊'
                    | '▋'
                    | '▌'
                    | '▍'
                    | '▎'
                    | '▏'
                    | '▓'
                    | '▒'
                    | '░'
                    | '■'
                    | '⣿'
                    | '⡀'
                    | '⠿'
            )
        })
        .count();
    let ascii = line.chars().filter(|c| matches!(c, '#' | '=')).count();
    let letters = line.chars().filter(|c| c.is_alphabetic()).count();
    (blocks >= 10 && letters < 16) || (ascii >= 10 && letters < 6)
}

/// Lines no filter may drop: errors, warnings, panics, failures, tracebacks
/// and source locations.
pub(crate) fn is_signal(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const WORDS: [&str; 16] = [
        "error",
        "warning",
        "panic",
        "fail",
        "traceback",
        "exception",
        "fatal",
        "denied",
        "not found",
        "assert",
        "conflict",
        "abort",
        "rejected",
        "segmentation fault",
        "timed out",
        "unresolved",
    ];
    WORDS.iter().any(|w| lower.contains(w)) || has_location(line)
}

/// `path/to/file.ext:12` or `file.rs:12:5`, as compilers and test runners
/// print them.
fn has_location(line: &str) -> bool {
    line.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
        .any(|token| {
            let mut parts = token.split(':');
            let Some(path) = parts.next() else {
                return false;
            };
            let Some(num) = parts.next() else {
                return false;
            };
            let file_like = path.contains('.')
                && path.rsplit('.').next().is_some_and(|ext| {
                    (1..=5).contains(&ext.len()) && ext.chars().all(char::is_alphanumeric)
                });
            file_like && !num.is_empty() && num.chars().all(|c| c.is_ascii_digit())
        })
}

/// Keeps every line unless `drop` says it is noise; signal lines are kept
/// whatever `drop` says.
fn keep_unless(lines: &[String], drop: impl Fn(&str) -> bool) -> Vec<String> {
    lines
        .iter()
        .filter(|l| is_signal(l) || !drop(l))
        .cloned()
        .collect()
}

/// Folds runs of blank lines to one and trims blank lines at both ends.
fn tidy_blanks(lines: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if line.trim().is_empty() && out.last().is_none_or(|l: &String| l.trim().is_empty()) {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(cmd: &str) -> Option<Kind> {
        classify(cmd)
    }

    #[test]
    fn classifies_common_commands() {
        assert_eq!(kind("git status"), Some(Kind::GitStatus));
        assert_eq!(kind("git -C repo status"), Some(Kind::GitStatus));
        assert_eq!(kind("git status --short"), Some(Kind::Generic));
        assert_eq!(kind("git log -5"), Some(Kind::GitLog));
        assert_eq!(kind("git log --oneline"), Some(Kind::Generic));
        assert_eq!(kind("git push -u origin main"), Some(Kind::GitTransfer));
        assert_eq!(kind("cargo test --workspace"), Some(Kind::CargoTest));
        assert_eq!(kind("cargo +nightly clippy"), Some(Kind::CargoBuild));
        assert_eq!(kind("cd crates/x && cargo test"), Some(Kind::CargoTest));
        assert_eq!(kind("RUST_LOG=info cargo build"), Some(Kind::CargoBuild));
        assert_eq!(kind("cargo test 2>&1"), Some(Kind::CargoTest));
        assert_eq!(kind("uv run pytest tests/"), Some(Kind::Pytest));
        assert_eq!(kind("python3 -m pytest"), Some(Kind::Pytest));
        assert_eq!(kind("npx vitest run"), Some(Kind::Jest));
        assert_eq!(kind("pnpm exec jest"), Some(Kind::Jest));
        assert_eq!(kind("npm test"), Some(Kind::Jest));
        assert_eq!(kind("go test ./..."), Some(Kind::GoTest));
        assert_eq!(kind("pnpm install"), Some(Kind::NodeInstall));
        assert_eq!(kind("yarn"), Some(Kind::NodeInstall));
        assert_eq!(
            kind("pip install -r requirements.txt"),
            Some(Kind::PipInstall)
        );
        assert_eq!(kind("./target/debug/cargo test"), Some(Kind::CargoTest));
        assert_eq!(kind("make"), Some(Kind::Make));
        assert_eq!(kind("docker build -t app ."), Some(Kind::Docker));
        assert_eq!(kind("docker buildx build ."), Some(Kind::Docker));
        assert_eq!(kind("docker compose up -d"), Some(Kind::Docker));
        assert_eq!(kind("docker ps"), Some(Kind::Generic));
        assert_eq!(kind("go build ./..."), Some(Kind::GoBuild));
        assert_eq!(kind("uv sync"), Some(Kind::Uv));
        assert_eq!(kind("uv pip install x"), Some(Kind::PipInstall));
    }

    #[test]
    fn shaped_or_verbose_commands_are_left_alone() {
        assert_eq!(kind("cargo test 2>&1 | tail -20"), None);
        assert_eq!(kind("git log > log.txt"), None);
        assert_eq!(kind("echo $(git status)"), None);
        assert_eq!(kind("cargo test -- --nocapture"), None);
        assert_eq!(kind("pytest -v"), None);
        assert_eq!(kind("go test -v ./..."), None);
        assert_eq!(kind("cargo test --verbose"), None);
    }

    #[test]
    fn chains_of_real_work_get_only_the_generic_pass() {
        assert_eq!(kind("cargo build && cargo test"), Some(Kind::Generic));
        assert_eq!(kind("export X=1; cargo test"), Some(Kind::CargoTest));
        assert_eq!(kind("true || cargo test"), Some(Kind::Generic));
    }

    #[test]
    fn signal_lines_are_recognized() {
        assert!(is_signal("error[E0308]: mismatched types"));
        assert!(is_signal("warning: unused variable `x`"));
        assert!(is_signal("thread 'main' panicked at src/lib.rs:4:5:"));
        assert!(is_signal("  --> src/main.rs:10:5"));
        assert!(is_signal("FAILED tests/test_a.py::test_b"));
        assert!(is_signal("Traceback (most recent call last):"));
        assert!(is_signal("    at Object.<anonymous> (src/a.test.ts:12:7)"));
        assert!(!is_signal("   Compiling serde v1.0.200"));
        assert!(!is_signal("test tests::adds ... ok"));
        assert!(!is_signal("version 1.2.3"));
    }

    #[test]
    fn carriage_returns_progress_bars_and_repeats_fold() {
        let raw = "start\n10%\r50%\r100% done\n━━━━━━━━━━━━━━━━━━━━ 1.2/1.2 MB\nretry\nretry\nretry\nretry\nend";
        assert_eq!(
            generic_lines(raw),
            vec![
                "start",
                "100% done",
                "retry",
                "  [previous line repeated 3 more times]",
                "end"
            ]
        );
    }

    #[test]
    fn two_identical_lines_stay_two() {
        assert_eq!(generic_lines("a\na\nb"), vec!["a", "a", "b"]);
    }

    #[test]
    fn small_savings_fall_back_to_raw() {
        let raw = "line\n".repeat(10);
        assert!(compress("git status", &raw, Some(0)).is_none());
        assert!(!worth_it(&"x".repeat(1000), &"x".repeat(900)));
        assert!(worth_it(&"x".repeat(1000), &"x".repeat(100)));
    }

    #[test]
    fn switch_reads_off_words() {
        assert!(is_off_word("0"));
        assert!(is_off_word(" OFF "));
        assert!(is_off_word("false"));
        assert!(!is_off_word("1"));
        assert!(!is_off_word("on"));
    }

    #[test]
    fn startup_value_follows_the_config_file_without_the_env_switch() {
        if teumi_core::brand::env_var(ENV_SWITCH).is_none() {
            assert!(startup_value(None), "on by default");
            assert!(!startup_value(Some(false)));
            assert!(startup_value(Some(true)));
        }
    }

    #[test]
    fn footer_names_the_filter_and_path() {
        let c = Compressed {
            text: String::new(),
            filter: "cargo test",
            raw_lines: 200,
            kept_lines: 12,
        };
        let with_path = footer(&c, Some(std::path::Path::new("/tmp/r/out.txt")));
        assert_eq!(
            with_path,
            "[teumi trimmed 188 of 200 lines of cargo test output; full output: /tmp/r/out.txt (or rerun with raw: true)]"
        );
        assert!(footer(&c, None).contains("rerun with raw: true"));
    }
}
