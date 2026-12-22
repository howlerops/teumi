//! Test runners: pytest, jest / vitest and `go test` with passing tests and
//! session banners dropped, failures and summaries kept.

use super::{keep_unless, tidy_blanks};

/// A pytest progress line with no failures in it:
/// `tests/test_a.py ....s...   [ 40%]` or a bare `......   [ 80%]`.
fn is_pytest_progress(line: &str) -> bool {
    let body = match line.rfind('[') {
        Some(i) if line.trim_end().ends_with("%]") => &line[..i],
        _ => line,
    };
    let mut words = body.split_whitespace();
    let (first, second) = (words.next(), words.next());
    if words.next().is_some() {
        return false;
    }
    let marks = match (first, second) {
        (Some(file), Some(marks)) if file.contains(".py") => marks,
        (Some(marks), None) => marks,
        _ => return false,
    };
    !marks.is_empty() && marks.chars().all(|c| matches!(c, '.' | 's' | 'x'))
}

pub(super) fn pytest(lines: &[String]) -> Vec<String> {
    const BANNER: [&str; 6] = [
        "platform ",
        "rootdir:",
        "configfile:",
        "plugins:",
        "cachedir:",
        "collecting ",
    ];
    let kept = keep_unless(lines, |line| {
        is_pytest_progress(line) || BANNER.iter().any(|b| line.starts_with(b))
    });
    tidy_blanks(kept)
}

pub(super) fn jest(lines: &[String]) -> Vec<String> {
    let kept = keep_unless(lines, |line| {
        let t = line.trim_start();
        t.starts_with("PASS ")
            || t.starts_with("✓ ")
            || t.starts_with("√ ")
            || t.starts_with("○ ")
            || t.starts_with("↓ ")
            || t.starts_with("Start at ")
    });
    tidy_blanks(kept)
}

/// Passing package lines fold into one count; failures stay whole.
pub(super) fn go_test(lines: &[String], _exit_code: Option<i32>) -> Vec<String> {
    let mut out = Vec::new();
    let mut ok_packages = 0usize;
    for line in lines {
        if line.starts_with("ok  ") || line.starts_with("ok\t") {
            ok_packages += 1;
            continue;
        }
        if line.starts_with('?') && line.ends_with("[no test files]") {
            continue;
        }
        if line.starts_with("go: downloading ") || line.starts_with("go: finding ") {
            continue;
        }
        out.push(line.clone());
    }
    if ok_packages > 0 {
        out.push(format!(
            "ok  \t{ok_packages} package{} passed",
            if ok_packages == 1 { "" } else { "s" }
        ));
    }
    tidy_blanks(out)
}

#[cfg(test)]
mod tests {
    use super::super::compress;

    #[test]
    fn pytest_keeps_failures_and_summary() {
        let mut raw = String::from(
            "============================= test session starts ==============================\n\
             platform linux -- Python 3.12.1, pytest-8.0.0, pluggy-1.4.0\n\
             rootdir: /repo\n\
             configfile: pyproject.toml\n\
             plugins: anyio-4.2.0, cov-4.1.0\n\
             collected 120 items\n\n",
        );
        for i in 0..11 {
            raw.push_str(&format!(
                "tests/test_mod_{i}.py ..........                                       [ {:>2}%]\n",
                i * 8
            ));
        }
        raw.push_str(
            "tests/test_b.py ......F...                                               [ 96%]\n\
             \n\
             =================================== FAILURES ===================================\n\
             ___________________________________ test_x ____________________________________\n\
             \n\
             \x20   def test_x():\n\
             >       assert 1 == 2\n\
             E       assert 1 == 2\n\
             \n\
             tests/test_b.py:7: AssertionError\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_b.py::test_x - assert 1 == 2\n\
             ========================= 1 failed, 119 passed in 0.52s =========================\n",
        );
        let c = compress("pytest", &raw, Some(1)).expect("trimmed");
        assert!(!c.text.contains("platform linux"));
        assert!(!c.text.contains("test_mod_3.py"));
        for must in [
            "collected 120 items",
            "tests/test_b.py ......F...",
            ">       assert 1 == 2",
            "E       assert 1 == 2",
            "tests/test_b.py:7: AssertionError",
            "FAILED tests/test_b.py::test_x - assert 1 == 2",
            "1 failed, 119 passed in 0.52s",
        ] {
            assert!(c.text.contains(must), "missing {must:?}:\n{}", c.text);
        }
    }

    #[test]
    fn jest_drops_passing_suites() {
        let mut raw = String::new();
        for i in 0..30 {
            raw.push_str(&format!(" PASS  src/feature-{i}.test.ts (1.2 s)\n"));
        }
        raw.push_str(
            " FAIL  src/c.test.ts\n\
             \x20 ● math › adds\n\
             \n\
             \x20   expect(received).toBe(expected)\n\
             \n\
             \x20     at Object.<anonymous> (src/c.test.ts:12:7)\n\
             \n\
             Test Suites: 1 failed, 30 passed, 31 total\n\
             Tests:       1 failed, 140 passed, 141 total\n\
             Time:        6.1 s\n",
        );
        let c = compress("npx jest", &raw, Some(1)).expect("trimmed");
        assert!(c.text.starts_with(" FAIL  src/c.test.ts"));
        assert!(c.text.contains("(src/c.test.ts:12:7)"));
        assert!(c
            .text
            .contains("Tests:       1 failed, 140 passed, 141 total"));
        assert!(!c.text.contains("PASS"));
    }

    #[test]
    fn vitest_drops_check_lines() {
        let mut raw = String::from(" RUN  v1.2.0 /repo\n\n");
        for i in 0..30 {
            raw.push_str(&format!(" ✓ src/f{i}.test.ts (3 tests) 5ms\n"));
        }
        raw.push_str(
            " ❯ src/c.test.ts (2 tests | 1 failed) 7ms\n\
             \x20  × c > fails 3ms\n\
             \x20    → expected 1 to be 2\n\
             \n\
             \x20Test Files  1 failed | 30 passed (31)\n\
             \x20     Tests  1 failed | 91 passed (92)\n\
             \x20  Start at  10:00:00\n\
             \x20  Duration  300ms\n",
        );
        let c = compress("vitest run", &raw, Some(1)).expect("trimmed");
        assert!(!c.text.contains('✓'));
        assert!(c.text.contains("× c > fails"));
        assert!(c.text.contains("→ expected 1 to be 2"));
        assert!(c.text.contains("Tests  1 failed | 91 passed (92)"));
    }

    #[test]
    fn go_test_folds_passing_packages() {
        let mut raw = String::new();
        for i in 0..20 {
            raw.push_str(&format!("ok  \tgithub.com/acme/app/pkg{i}\t0.0{i}s\n"));
            raw.push_str(&format!(
                "?   \tgithub.com/acme/app/cmd{i}\t[no test files]\n"
            ));
        }
        raw.push_str(
            "--- FAIL: TestX (0.00s)\n\
             \x20   x_test.go:12: want 1 got 2\n\
             FAIL\n\
             FAIL\tgithub.com/acme/app/broken\t0.010s\n",
        );
        let c = compress("go test ./...", &raw, Some(1)).expect("trimmed");
        assert_eq!(
            c.text,
            "--- FAIL: TestX (0.00s)\n    x_test.go:12: want 1 got 2\nFAIL\nFAIL\tgithub.com/acme/app/broken\t0.010s\nok  \t20 packages passed"
        );
    }
}
