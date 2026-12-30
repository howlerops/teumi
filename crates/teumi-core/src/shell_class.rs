//! What a shell command does to its neighbours in the same turn, told from
//! its words (see [`crate::parallel`]).
//!
//! Wrong guesses are not equal here. A command that waits for the one before
//! it costs time; one that starts too early may read a file that is not there
//! yet. So a command overlaps only where every part of it is known.

use crate::parallel::CallClass;
use crate::review::{
    bash_may_mutate, command_segments, program, segment_runs_build, segment_runs_tests,
    without_stream_plumbing,
};

/// What signals other processes, waits for them, or gives them time.
const ABOUT_PROCESSES: [&str; 5] = ["kill", "pkill", "killall", "wait", "sleep"];

/// The class of `command`; [`CallClass::Barrier`] unless it is known to only
/// look, check or test.
pub fn shell_class(command: &str) -> CallClass {
    known(command).unwrap_or(CallClass::Barrier)
}

fn known(command: &str) -> Option<CallClass> {
    // What runs inside `$(...)` is not judged.
    if ["$(", "`", "<(", ">("]
        .iter()
        .any(|open| command.contains(open))
    {
        return None;
    }
    let command = &without_stream_plumbing(command);
    // `cmd &` goes on after its call has returned.
    if command.replace("&&", "").contains('&') {
        return None;
    }
    let segments = command_segments(command);
    if segments.is_empty() {
        return None;
    }
    let (mut tests, mut checks) = (false, false);
    for words in &segments {
        if only_tests(words) {
            tests = true;
        } else if only_checks(words) {
            checks = true;
        } else if !only_looks(words) {
            return None;
        }
    }
    // Redirects into files.
    if bash_may_mutate(command) {
        return None;
    }
    Some(match (tests, checks) {
        (true, _) => CallClass::Tests,
        (false, true) => CallClass::Check,
        (false, false) => CallClass::ReadOpaque,
    })
}

/// A test runner started by its own name. What `make test` or `npm test` do
/// besides is written elsewhere, and so is not certain. Neither is one told to
/// write: snapshots, reports, a coverage file.
fn only_tests(words: &[&str]) -> bool {
    const WRITES: [&str; 7] = [
        "update", "cover", "report", "junit", "output", "profile", "snapshot",
    ];
    let writes = |word: &&str| {
        let flag = word.starts_with('-');
        flag && (matches!(*word, "-u" | "-o" | "-c") || WRITES.iter().any(|w| word.contains(w)))
    };
    let runner = matches!(
        program(words[0]),
        "go" | "cargo"
            | "pytest"
            | "py.test"
            | "python"
            | "python3"
            | "jest"
            | "vitest"
            | "mocha"
            | "npx"
            | "node"
    );
    runner && segment_runs_tests(words) && !words.iter().any(writes)
}

/// A linter or type check that rewrites nothing and builds nothing a later
/// command would start.
fn only_checks(words: &[&str]) -> bool {
    let rewrites = |word: &&str| {
        matches!(*word, "-w" | "format" | "fmt")
            || ["--fix", "--write", "--apply"]
                .iter()
                .any(|flag| word.starts_with(flag))
            || word.contains("output")
            || word.contains("install")
    };
    if words.iter().any(rewrites) {
        return false;
    }
    let second = words.get(1).copied().unwrap_or("");
    let has = |name: &str| words.contains(&name);
    match program(words[0]) {
        "cargo" => matches!(second, "check" | "c" | "clippy"),
        "go" => second == "vet",
        "tsc" => has("--noEmit"),
        "npx" => match second {
            "tsc" => has("--noEmit"),
            second => second == "eslint",
        },
        "eslint" | "ruff" | "mypy" | "pyright" | "flake8" | "pylint" => true,
        _ => false,
    }
}

/// A plain reader, sharper than [`bash_may_mutate`]: that one decides who
/// owes a check, this one what may run early.
fn only_looks(words: &[&str]) -> bool {
    let first = program(words[0]);
    if ABOUT_PROCESSES.contains(&first) {
        return false;
    }
    if first == "git" {
        // `git branch -D x` and `git remote add` are no looks.
        let mut rest = words[1..].iter().filter(|word| !word.starts_with('-'));
        let sub = rest.next().copied().unwrap_or("");
        if matches!(sub, "branch" | "remote") && rest.next().is_some() {
            return false;
        }
        if words.iter().any(|word| word.starts_with("--output")) {
            return false;
        }
    }
    let has = |start: &str| words.iter().any(|word| word.starts_with(start));
    let writes = match first {
        "find" => has("-fprint") || has("-fls") || has("-ok"),
        "sort" | "tree" => has("-o"),
        // `uniq in out`.
        "uniq" => words[1..].iter().filter(|w| !w.starts_with('-')).count() > 1,
        // Programs of their own that can write and start others; a range of
        // lines is the one thing told apart here.
        "awk" => true,
        "sed" => !(words.get(1) == Some(&"-n") && words.get(2).is_some_and(|w| is_line_range(w))),
        _ => false,
    };
    if writes {
        return false;
    }
    // Builds and tests count as no change there.
    !segment_runs_build(words) && !segment_runs_tests(words) && !bash_may_mutate(&words.join(" "))
}

/// `80p`, `1,80p`, `'10,$p'`.
fn is_line_range(script: &str) -> bool {
    let script = script.trim_matches(['\'', '"']);
    script
        .strip_suffix('p')
        .is_some_and(|range| !range.is_empty() && range.chars().all(|c| "0123456789,$".contains(c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(command: &str) -> CallClass {
        shell_class(command)
    }

    #[test]
    fn looks_checks_and_tests_are_told_apart() {
        for command in [
            "git status && git diff HEAD~1 -- src",
            "ls -la; wc -l src/*.go",
            "grep -rn foo src 2>/dev/null | head -20",
            "git branch -a",
            "sed -n 1,80p src/a.rs",
        ] {
            assert_eq!(class(command), CallClass::ReadOpaque, "{command}");
        }
        for command in [
            "go vet ./...",
            "cargo clippy --all-targets -- -D warnings 2>&1",
            "npx tsc --noEmit -p . | head -20",
            "cd packages/core && npx eslint src",
        ] {
            assert_eq!(class(command), CallClass::Check, "{command}");
        }
        for command in [
            "go test ./processor/ 2>&1",
            "cd sub && cargo test -p core",
            "go vet ./... && go test ./...",
        ] {
            assert_eq!(class(command), CallClass::Tests, "{command}");
        }
    }

    #[test]
    fn what_may_write_or_is_about_processes_waits_its_turn() {
        for command in [
            "",
            "echo $(rm -rf build)",
            "cat `make list`",
            "go test ./... > out.txt",
            "go build ./...",
            "npm run build",
            "npm test",
            "make test",
            "go test ./... -update",
            "npx vitest run -u",
            "npx jest --coverage",
            "go test -coverprofile=c.out ./...",
            "eslint -f json --output-file x src",
            "FOO=1 ./unknown",
            "go test ./... && ./deploy",
            "npm run lint",
            "npx tsc",
            "eslint --fix src",
            "ruff format .",
            "git branch -D old",
            "git remote add up ../up",
            "git checkout main",
            "sort -o a a",
            "find . -fprint out",
            "uniq a b",
            "awk '{system(\"rm x\")}' f",
            "sed -n '1w out' f",
            "go test ./... &",
            "mypy --install-types src",
            "sleep 30; cat log",
            "kill 123",
            "wait bg1",
            "python gen.py",
            "find . -name '*.o' -delete",
        ] {
            assert_eq!(class(command), CallClass::Barrier, "{command}");
        }
    }
}
