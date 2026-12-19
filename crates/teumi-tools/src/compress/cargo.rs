//! cargo: build noise (`Compiling`, `Downloaded`, ...) dropped, passing test
//! binaries folded into one summed `test result:` line, failures kept whole.

use super::{is_signal, keep_unless, tidy_blanks};

/// Status verbs cargo prints right-aligned while it works.
const BUILD_VERBS: [&str; 13] = [
    "Compiling",
    "Checking",
    "Downloaded",
    "Downloading",
    "Updating",
    "Locking",
    "Adding",
    "Fresh",
    "Documenting",
    "Blocking",
    "Unpacking",
    "Packaging",
    "Verifying",
];

fn is_build_noise(line: &str) -> bool {
    let trimmed = line.trim_start();
    // Cargo right-aligns its verbs, so the line starts with spaces or the
    // verb itself.
    BUILD_VERBS.iter().any(|verb| {
        trimmed
            .strip_prefix(verb)
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

pub(super) fn build(lines: &[String]) -> Vec<String> {
    tidy_blanks(keep_unless(lines, is_build_noise))
}

pub(super) fn nextest(lines: &[String]) -> Vec<String> {
    let kept = keep_unless(lines, |line| {
        let t = line.trim_start();
        is_build_noise(line)
            || t.starts_with("PASS [")
            || t.starts_with("SKIP [")
            || t.starts_with("START ")
            || t.starts_with("Starting ")
    });
    tidy_blanks(kept)
}

/// Counts from one `test result:` line.
#[derive(Default)]
struct Counts {
    passed: u64,
    failed: u64,
    ignored: u64,
    measured: u64,
    filtered: u64,
}

impl Counts {
    fn parse(line: &str) -> Option<Self> {
        let rest = line.trim().strip_prefix("test result:")?;
        let mut c = Counts::default();
        for part in rest.split([';', '.']) {
            let mut words = part.split_whitespace();
            let (Some(n), Some(what)) = (words.next(), words.next()) else {
                continue;
            };
            let Ok(n) = n.parse::<u64>() else { continue };
            match what {
                "passed" => c.passed += n,
                "failed" => c.failed += n,
                "ignored" => c.ignored += n,
                "measured" => c.measured += n,
                "filtered" => c.filtered += n,
                _ => {}
            }
        }
        Some(c)
    }

    fn add(&mut self, other: &Counts) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.ignored += other.ignored;
        self.measured += other.measured;
        self.filtered += other.filtered;
    }
}

fn is_suite_header(line: &str) -> bool {
    let t = line.trim_start();
    (t.starts_with("Running ") && t.contains('(')) || t.starts_with("Doc-tests ")
}

/// `test name ... ok` / `... ignored` (the name may contain any word, so
/// this check runs before the signal check).
fn is_passing_test_line(line: &str) -> bool {
    line.starts_with("test ")
        && (line.ends_with(" ... ok")
            || line.ends_with(" ... ignored")
            || line.contains(" ... ignored, "))
}

fn is_running_count(line: &str) -> bool {
    (line.starts_with("running ") && line.ends_with(" tests")) || line == "running 1 test"
}

pub(super) fn test(lines: &[String]) -> Vec<String> {
    // Split into the prelude (build output) and one block per test binary.
    let mut prelude: Vec<String> = Vec::new();
    let mut suites: Vec<Vec<String>> = Vec::new();
    for line in lines {
        if is_suite_header(line) {
            suites.push(vec![line.clone()]);
        } else if let Some(suite) = suites.last_mut() {
            suite.push(line.clone());
        } else {
            prelude.push(line.clone());
        }
    }

    let mut out = build(&prelude);
    let mut passed_suites = 0usize;
    let mut total = Counts::default();
    for suite in suites {
        let result = suite.iter().find_map(|l| Counts::parse(l));
        let passed = suite
            .iter()
            .any(|l| l.trim_start().starts_with("test result: ok"));
        if passed {
            passed_suites += 1;
            if let Some(c) = &result {
                total.add(c);
            }
            // Keep anything unexpected; drop the per-test lines and the
            // result line the summary below sums up.
            for line in suite.iter().skip(1) {
                if line.trim().is_empty()
                    || is_passing_test_line(line)
                    || is_running_count(line)
                    || line.trim_start().starts_with("test result:")
                {
                    continue;
                }
                out.push(line.clone());
            }
        } else {
            for line in suite {
                if is_passing_test_line(&line) || is_running_count(&line) {
                    continue;
                }
                if is_build_noise(&line) && !is_signal(&line) {
                    continue;
                }
                out.push(line);
            }
        }
    }
    if passed_suites > 0 {
        out.push(format!(
            "test result: ok. {} passed; {} failed; {} ignored; {} measured; {} filtered out ({} test binar{} passed)",
            total.passed,
            total.failed,
            total.ignored,
            total.measured,
            total.filtered,
            passed_suites,
            if passed_suites == 1 { "y" } else { "ies" }
        ));
    }
    tidy_blanks(out)
}

#[cfg(test)]
mod tests {
    use super::super::compress;

    fn suite(name: &str, tests: &[&str]) -> String {
        let mut s = format!(
            "     Running {name} (target/debug/deps/x-0123456789abcdef)\n\nrunning {} tests\n",
            tests.len()
        );
        for t in tests {
            s.push_str(&format!("test {t} ... ok\n"));
        }
        s.push_str(&format!(
            "\ntest result: ok. {} passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n",
            tests.len()
        ));
        s
    }

    fn prelude() -> String {
        let mut s = String::new();
        for i in 0..30 {
            s.push_str(&format!("   Compiling dep-{i} v1.0.{i}\n"));
        }
        s.push_str("warning: unused variable: `x`\n  --> src/lib.rs:3:9\n");
        s.push_str("    Finished `test` profile [unoptimized + debuginfo] target(s) in 4.21s\n");
        s
    }

    #[test]
    fn passing_run_folds_to_one_summed_line() {
        let raw = format!(
            "{}{}{}",
            prelude(),
            suite(
                "unittests src/lib.rs",
                &["parse_error_is_reported", "a", "b", "c"]
            ),
            suite("tests/it.rs", &["x", "y"])
        );
        let c = compress("cargo test", &raw, Some(0)).expect("trimmed");
        assert_eq!(
            c.text,
            "warning: unused variable: `x`\n  --> src/lib.rs:3:9\n\
             \x20   Finished `test` profile [unoptimized + debuginfo] target(s) in 4.21s\n\
             test result: ok. 6 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out (2 test binaries passed)"
        );
    }

    #[test]
    fn failing_binary_keeps_its_failure_whole() {
        let failing = "     Running tests/it.rs (target/debug/deps/it-0123456789abcdef)\n\
                       \n\
                       running 3 tests\n\
                       test fine ... ok\n\
                       test fail_on_error_path ... ok\n\
                       test broken ... FAILED\n\
                       \n\
                       failures:\n\
                       \n\
                       ---- broken stdout ----\n\
                       \n\
                       thread 'broken' panicked at tests/it.rs:5:5:\n\
                       assertion `left == right` failed\n\
                       \x20 left: 1\n\
                       \x20right: 2\n\
                       note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\
                       \n\
                       \n\
                       failures:\n\
                       \x20   broken\n\
                       \n\
                       test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\
                       \n\
                       error: test failed, to rerun pass `--test it`\n";
        let raw = format!(
            "{}{}{}",
            prelude(),
            suite("unittests src/lib.rs", &["a", "b", "c", "d", "e"]),
            failing
        );
        let c = compress("cargo test", &raw, Some(101)).expect("trimmed");
        for must in [
            "Running tests/it.rs",
            "test broken ... FAILED",
            "---- broken stdout ----",
            "thread 'broken' panicked at tests/it.rs:5:5:",
            "  left: 1",
            " right: 2",
            "failures:\n    broken",
            "test result: FAILED. 2 passed; 1 failed",
            "error: test failed, to rerun pass `--test it`",
            "test result: ok. 5 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out (1 test binary passed)",
        ] {
            assert!(c.text.contains(must), "missing {must:?} in:\n{}", c.text);
        }
        assert!(!c.text.contains("test fine ... ok"));
        assert!(!c.text.contains("Compiling"));
        assert!(!c.text.contains("running 3 tests"));
    }

    #[test]
    fn build_keeps_errors_and_drops_compile_lines() {
        let mut raw = String::new();
        for i in 0..40 {
            raw.push_str(&format!("   Compiling dep-{i} v1.0.{i}\n"));
        }
        raw.push_str(
            "error[E0308]: mismatched types\n\
             \x20--> src/main.rs:4:18\n\
             \x20 |\n\
             4 |     let x: u8 = \"a\";\n\
             \x20 |            --   ^^^ expected `u8`, found `&str`\n\
             \n\
             error: could not compile `app` (bin \"app\") due to 1 previous error\n",
        );
        let c = compress("cargo build", &raw, Some(101)).expect("trimmed");
        assert!(c.text.starts_with("error[E0308]: mismatched types"));
        assert!(c.text.contains("4 |     let x: u8 = \"a\";"));
        assert!(c.text.ends_with("due to 1 previous error"));
        assert!(!c.text.contains("Compiling"));
    }

    #[test]
    fn nextest_drops_pass_lines() {
        let mut raw = String::from("    Starting 50 tests across 2 binaries\n");
        for i in 0..50 {
            raw.push_str(&format!("        PASS [   0.004s] app tests::case_{i}\n"));
        }
        raw.push_str("        FAIL [   0.010s] app tests::bad\n");
        raw.push_str(
            "------------\n     Summary [   0.2s] 51 tests run: 50 passed, 1 failed, 0 skipped\n",
        );
        let c = compress("cargo nextest run", &raw, Some(100)).expect("trimmed");
        assert_eq!(
            c.text,
            "        FAIL [   0.010s] app tests::bad\n------------\n     Summary [   0.2s] 51 tests run: 50 passed, 1 failed, 0 skipped"
        );
    }
}
