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

/// Programs that get something ready for a later command and are done soon.
const PREPARES: [&str; 28] = [
    "cat",
    "echo",
    "printf",
    "mkdir",
    "rmdir",
    "cp",
    "mv",
    "rm",
    "touch",
    "chmod",
    "ln",
    "install",
    "mktemp",
    "tar",
    "unzip",
    "patch",
    "tee",
    "sed",
    "awk",
    "perl",
    "gofmt",
    "goimports",
    "rustfmt",
    "prettier",
    "black",
    "source",
    ".",
    "git",
];

/// Words that make a package manager change what is installed.
const INSTALLS: [&str; 12] = [
    "install",
    "i",
    "ci",
    "add",
    "remove",
    "uninstall",
    "update",
    "upgrade",
    "sync",
    "mod",
    "get",
    "download",
];

/// The class of `command`. `side_by_side`: the user lets commands that may
/// write overlap too (`[tools] parallel_commands`).
pub fn shell_class(command: &str, side_by_side: bool) -> CallClass {
    let seen = seen(command);
    if !side_by_side {
        return seen.unwrap_or(CallClass::Barrier);
    }
    match seen {
        Some(CallClass::Tests) => CallClass::Command,
        Some(class) => class,
        None if stands_alone(command) => CallClass::Barrier,
        None => CallClass::Command,
    }
}

/// The class of a command that only looks, checks or tests.
fn seen(command: &str) -> Option<CallClass> {
    // What runs inside `$(...)` is not judged.
    if ["$(", "`", "<(", ">("]
        .iter()
        .any(|open| command.contains(open))
    {
        return None;
    }
    let command = &without_stream_plumbing(command);
    let segments = command_segments(command);
    if segments.is_empty() {
        return None;
    }
    let (mut tests, mut checks) = (false, false);
    for words in &segments {
        if segment_runs_tests(words) {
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

/// A linter or type check that rewrites nothing and builds nothing a later
/// command would start.
fn only_checks(words: &[&str]) -> bool {
    let rewrites = |word: &&str| {
        matches!(*word, "-w" | "format" | "fmt") || word.starts_with("--fix") || {
            word.starts_with("--write") || word.starts_with("--apply")
        }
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
    let prints_to_file = |word: &&str| word.starts_with("-fprint") || word.starts_with("-fls");
    if first == "find" && words.iter().any(prints_to_file) {
        return false;
    }
    if matches!(first, "sort" | "tree") && words.iter().any(|word| word.starts_with("-o")) {
        return false;
    }
    // Builds and tests count as no change there.
    !segment_runs_build(words) && !segment_runs_tests(words) && !bash_may_mutate(&words.join(" "))
}

/// A command that others wait for even where commands overlap: it gets
/// something ready (files, a build, a package), or is about processes.
fn stands_alone(command: &str) -> bool {
    let text = without_heredocs(&without_stream_plumbing(command));
    let segments = command_segments(&text);
    let quick = |words: &Vec<&str>| {
        let first = program(words[0]);
        PREPARES.contains(&first)
            || ABOUT_PROCESSES.contains(&first)
            || inline_script(words)
            || segment_runs_build(words)
            || only_looks(words)
    };
    segments.iter().any(|words| touches_everything(words)) || segments.iter().all(quick)
}

/// Git commands that move the work tree, package managers that change what is
/// installed, and signals.
fn touches_everything(words: &[&str]) -> bool {
    let first = program(words[0]);
    let second = words.get(1).copied().unwrap_or("");
    match first {
        "git" => !only_looks(words),
        "npm" | "pnpm" | "yarn" | "bun" | "pip" | "pip3" | "uv" | "poetry" | "cargo" | "go"
        | "apt" | "apt-get" | "apk" | "brew" => INSTALLS.contains(&second),
        _ => matches!(first, "kill" | "pkill" | "killall" | "wait"),
    }
}

/// `python3 - <<EOF`, `node -e '...'`: most often an edit by script.
fn inline_script(words: &[&str]) -> bool {
    let interpreter = matches!(
        program(words[0]),
        "python" | "python3" | "node" | "ruby" | "bun" | "deno"
    );
    let inline = |word: &&str| matches!(*word, "-" | "-c" | "-e") || word.starts_with("<<");
    interpreter && words.get(1).is_some_and(inline)
}

/// The command without the text of its heredocs, which is no command.
fn without_heredocs(command: &str) -> String {
    let mut kept = Vec::new();
    let mut lines = command.lines();
    while let Some(line) = lines.next() {
        kept.push(line);
        let mut ends = Vec::new();
        for part in line.split("<<").skip(1) {
            // `<<<` is a here-string: its text is on the line.
            let part = part.trim_start_matches('-').trim_start();
            let end: String = part
                .trim_start_matches(['\'', '"', '\\'])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !end.is_empty() && !line.contains("<<<") {
                ends.push(end);
            }
        }
        for end in ends {
            lines.by_ref().find(|line| line.trim() == end);
        }
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(command: &str) -> CallClass {
        shell_class(command, false)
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
            "npm run lint",
            "npx tsc",
            "eslint --fix src",
            "ruff format .",
            "git branch -D old",
            "git remote add up ../up",
            "git checkout main",
            "sort -o a a",
            "find . -fprint out",
            "sleep 30; cat log",
            "kill 123",
            "wait bg1",
            "python gen.py",
            "find . -name '*.o' -delete",
        ] {
            assert_eq!(class(command), CallClass::Barrier, "{command}");
        }
    }

    #[test]
    fn side_by_side_lets_long_work_overlap() {
        for command in [
            "go test ./...",
            "go build -o $TMPDIR/scc . && cat > $TMPDIR/v.sh <<'EOF'\nrm -rf x\nEOF\nsh $TMPDIR/v.sh",
            "./run_corpus.sh a b",
            "python3 compare.py --all",
            "npm run bench > bench.txt",
        ] {
            assert_eq!(shell_class(command, true), CallClass::Command, "{command}");
        }
    }

    #[test]
    fn side_by_side_still_waits_for_what_gets_things_ready() {
        for command in [
            "mkdir -p a && cp x a/",
            "go build -o /tmp/scc .",
            "cat > run.sh <<'EOF'\n./run_corpus.sh\nEOF",
            "python3 - <<'EOF'\nopen('a').read()\nEOF",
            "sed -i s/a/b/ f",
            "git stash",
            "npm install && npm test",
            "go test ./... & wait",
            "pkill -f scc; ./scc .",
            "wait bg1",
            "sleep 20",
        ] {
            assert_eq!(shell_class(command, true), CallClass::Barrier, "{command}");
        }
    }
}
