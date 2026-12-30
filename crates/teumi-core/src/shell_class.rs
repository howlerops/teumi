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

/// The class of a command that the model called independent. Its word decides
/// where the words of the command do not, and never against them: what plainly
/// changes the project, installs something or is about processes runs alone.
pub fn independent(command: &str) -> CallClass {
    match known(command) {
        Some(CallClass::Tests) => CallClass::Independent,
        Some(class) => class,
        None if plainly_not(command) => CallClass::Barrier,
        None => CallClass::Independent,
    }
}

/// Whether some part of `command` moves the work tree, writes into it by
/// redirect, installs, or signals.
fn plainly_not(command: &str) -> bool {
    const INSTALLS: [&str; 10] = [
        "install",
        "i",
        "ci",
        "add",
        "remove",
        "uninstall",
        "update",
        "upgrade",
        "sync",
        "link",
    ];
    let command = &without_stream_plumbing(command);
    // What a script it writes does with its own processes is its affair.
    let outside = without_heredocs(command);
    let own_place = |target: &str| {
        let target = target.trim_start_matches([' ', '"', '\'', '>']);
        target.is_empty() || target.starts_with(['/', '$'])
    };
    if outside.replace("&&", "").contains('&') || !outside.split('>').skip(1).all(own_place) {
        return true;
    }
    let signals = |words: &Vec<&str>| {
        let first = program(words[0]);
        ABOUT_PROCESSES.contains(&first) && first != "sleep"
    };
    if command_segments(&outside).iter().any(signals) {
        return true;
    }
    command_segments(command).iter().any(|words| {
        let second = words.get(1).copied().unwrap_or("");
        match program(words[0]) {
            "git" => !only_looks(words),
            "npm" | "pnpm" | "yarn" | "bun" | "pip" | "pip3" | "uv" | "poetry" | "cargo"
            | "apt" | "apt-get" | "apk" | "brew" => INSTALLS.contains(&second),
            "go" => matches!(second, "get" | "mod" | "generate" | "fmt"),
            _ => false,
        }
    })
}

/// The command without the text of its heredocs.
fn without_heredocs(command: &str) -> String {
    let mut kept = Vec::new();
    let mut lines = command.lines();
    while let Some(line) = lines.next() {
        kept.push(line);
        // `<<<` is a here-string: its text is on the line.
        let starts = line.split("<<").skip(1).filter(|_| !line.contains("<<<"));
        for start in starts {
            let end: String = start
                .trim_start_matches(['-', ' ', '\'', '"', '\\'])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !end.is_empty() {
                lines.by_ref().find(|line| line.trim() == end);
            }
        }
    }
    kept.join("\n")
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
    fn the_word_of_the_model_counts_where_the_command_does_not_tell() {
        for command in [
            "go build -o $TMPDIR/scc . && sh $TMPDIR/compare.sh",
            "go test ./...",
            "npm test",
            "./run_corpus.sh a b",
            "sleep 5; curl -s localhost:8080",
            "cat > $TMPDIR/v.sh <<'EOF'\n./a > x & wait\nkill $!\nEOF\nsh $TMPDIR/v.sh > /tmp/out",
        ] {
            assert_eq!(independent(command), CallClass::Independent, "{command}");
        }
        assert_eq!(independent("git status"), CallClass::ReadOpaque);
        for command in [
            "git stash && go test ./... && git stash pop",
            "npm install && npm test",
            "go generate ./...",
            "cargo add serde",
            "pkill -f scc; ./scc .",
            "wait bg1",
            "./server & sleep 1; ./client",
            "./bench.sh > bench.txt",
            "cat > run.sh <<'EOF'\n./a\nEOF\nsh run.sh",
            "cat > /tmp/v.sh <<'EOF'\ngit checkout main\nEOF\nsh /tmp/v.sh",
        ] {
            assert_eq!(independent(command), CallClass::Barrier, "{command}");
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
