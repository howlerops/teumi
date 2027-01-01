//! What still runs while a session only plans ([`teumi_types::Phase::Plan`]):
//! calls that look and change nothing. Reading files was never gated; this
//! adds the web, sub-agents that can only look, and shell commands of which
//! every part is known to only read.
//!
//! A wrong yes changes a project that the user was told is safe, so a command
//! passes only when each of its words is understood: programs from a list, no
//! variables set, nothing substituted, no output into a file. A wrong no costs
//! one turn, and its reason says what does run.

use crate::bash_preflight::{lex, Tok};
use crate::{EngineConfig, PersonaSpec};
use serde_json::Value;

/// Gated tools that only look, whatever their arguments are.
const LOOKS: [&str; 2] = ["webfetch", "web_search"];

/// The refusal for the rest.
pub(crate) const REFUSAL: &str =
    "plan phase: read-only. Look around with read/grep/glob, the web, the explore agent and \
     commands that only read; then record the plan with the plan tool and stop.";

/// Whether the gated call may run while the session only plans. `gated` tells
/// which tools need an approval at all.
pub(crate) fn may_run(
    config: &EngineConfig,
    name: &str,
    args: &Value,
    gated: fn(&str) -> bool,
) -> Result<(), String> {
    let refused = || Err(REFUSAL.to_string());
    match name {
        _ if LOOKS.contains(&name) => Ok(()),
        "bash" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            only_looks(command).map_err(|why| {
                format!(
                    "plan phase: read-only, and {why}. Commands run here when every part only \
                     reads (ls, cat, rg, find, wc, git log, git diff ...), joined by && ; or |."
                )
            })
        }
        "delegate" => {
            let looks = |tool: &String| !gated(tool) || LOOKS.contains(&tool.as_str());
            match delegate_only_looks(config, args, &looks) {
                true => Ok(()),
                false => refused(),
            }
        }
        _ => refused(),
    }
}

/// Every agent the call starts has a list of tools, and all of them look.
fn delegate_only_looks(
    config: &EngineConfig,
    args: &Value,
    looks: &dyn Fn(&String) -> bool,
) -> bool {
    let has = |key: &str| {
        args.get(key)
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
    };
    if has("isolate") || has("continue") {
        return false;
    }
    let starts = match args.get("tasks").and_then(Value::as_array) {
        Some(tasks) if !tasks.is_empty() => tasks.iter().collect(),
        _ => vec![args],
    };
    starts.into_iter().all(|start| {
        let agent = start.get("agent").and_then(Value::as_str);
        let of_agent: Option<&PersonaSpec> = agent.and_then(|name| config.personas.get(name));
        let of_call: Option<Vec<String>> = start
            .get("tools")
            .and_then(|tools| serde_json::from_value(tools.clone()).ok());
        let lists = [of_agent.and_then(|spec| spec.tools.clone()), of_call];
        let mut lists = lists.into_iter().flatten().peekable();
        lists.peek().is_some() && lists.all(|tools| tools.iter().all(looks))
    })
}

/// Whether every part of `command` only reads; `Err` says what does not.
pub(crate) fn only_looks(command: &str) -> Result<(), String> {
    let unclear = || "the command could not be read word by word".to_string();
    let mut tokens = lex(command).ok_or_else(unclear)?.into_iter().peekable();
    let mut parts: Vec<Vec<Word>> = vec![Vec::new()];
    while let Some(token) = tokens.next() {
        match token {
            Tok::Word { text, dynamic, .. } => {
                if text.contains("$(") || text.contains('`') || text.contains("${") {
                    return Err("what `$(...)` runs is not checked".into());
                }
                if let Some(part) = parts.last_mut() {
                    part.push(Word { text, dynamic });
                }
            }
            Tok::Op(op) => match op.as_str() {
                "&&" | "||" | "|" | ";" | "\n" => parts.push(Vec::new()),
                // Between descriptors, away, or from a file.
                ">&" | ">" | "&>" | ">>" | "<" => {
                    let target = match tokens.next() {
                        Some(Tok::Word { text, .. }) => text,
                        _ => return Err(unclear()),
                    };
                    let fine = match op.as_str() {
                        ">&" => matches!(target.as_str(), "1" | "2" | "/dev/null"),
                        "<" => !target.starts_with("/dev/"),
                        _ => target == "/dev/null",
                    };
                    if !fine {
                        return Err(format!("`{op} {target}` writes"));
                    }
                }
                _ => return Err(format!("`{op}` is not one of && ; |")),
            },
        }
    }
    parts.retain(|part| !part.is_empty());
    if parts.is_empty() {
        return Err("the command is empty".into());
    }
    parts.iter().try_for_each(|part| part_looks(part))
}

struct Word {
    text: String,
    /// The shell fills it in, so its value is not known here.
    dynamic: bool,
}

impl Word {
    /// A word that may turn out to be an option: `*` where a file is called
    /// `-delete`, `{-delete,x}`, `$X`.
    fn may_be_an_option(&self) -> bool {
        self.dynamic && self.text.starts_with(['*', '?', '[', '{', '$', '-'])
    }

    /// `-abc` with one of `letters` in it.
    fn has_letter(&self, letters: &str) -> bool {
        self.text.starts_with('-')
            && !self.text.starts_with("--")
            && self.text.contains(|c| letters.contains(c))
    }

    fn starts(&self, with: &[&str]) -> bool {
        with.iter().any(|start| self.text.starts_with(start))
    }

    fn is_option(&self) -> bool {
        self.text.starts_with('-')
    }
}

/// These write with no option there is, whatever else is on the line.
const READERS: [&str; 41] = [
    "ls",
    "cat",
    "tac",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "pwd",
    "which",
    "type",
    "stat",
    "du",
    "df",
    "echo",
    "printf",
    "true",
    "false",
    "test",
    "whoami",
    "uname",
    "id",
    "cut",
    "tr",
    "diff",
    "cmp",
    "comm",
    "nl",
    "column",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "cd",
    "nproc",
    "ps",
    "md5sum",
    "sha256sum",
    "shasum",
    "jq",
];

fn part_looks(words: &[Word]) -> Result<(), String> {
    let (first, rest) = words.split_first().ok_or("the command is empty")?;
    let name = first.text.as_str();
    let no = |what: &str| Err(format!("`{what}` may change something"));
    let any = |test: &dyn Fn(&Word) -> bool| rest.iter().any(test);
    if first.dynamic {
        return no(name);
    }
    if READERS.contains(&name) {
        return Ok(());
    }
    if name == "xargs" {
        return xargs_looks(rest);
    }
    // The others have options that write or start something.
    if any(&Word::may_be_an_option) {
        return no(name);
    }
    let writes = match name {
        "git" => return git_looks(rest),
        "find" => any(&|w| w.starts(&["-exec", "-ok", "-delete", "-fprint", "-fls"])),
        "rg" => any(&|w| w.text == "--pre" || w.starts(&["--pre=", "--hostname-bin"])),
        "sort" => any(&|w| w.has_letter("oT") || w.starts(&["--o", "--co", "--te"])),
        "tree" => any(&|w| w.has_letter("oR") || w.starts(&["--output"])),
        "uniq" => rest.iter().filter(|w| !w.is_option()).count() > 1,
        "file" => any(&|w| w.has_letter("C") || w.starts(&["--c"])),
        "date" => any(&|w| !(w.text.starts_with('+') || w.text == "-u" || w.text == "-R")),
        "hostname" => !rest.is_empty(),
        "command" => rest.first().is_none_or(|w| w.text != "-v"),
        // A range of lines, and then only files.
        "sed" => {
            let range = rest.get(1).is_some_and(|w| is_line_range(&w.text));
            let quiet = rest.first().is_some_and(|w| w.text == "-n");
            !(quiet && range) || rest[2..].iter().any(Word::is_option)
        }
        _ => true,
    };
    match writes {
        true => no(name),
        false => Ok(()),
    }
}

/// What `xargs` runs gets words that nobody knows here, and a file may be called
/// `-delete` or `--pre=x`. So it runs only [`READERS`], after options that do no
/// more than cut its input into calls.
fn xargs_looks(words: &[Word]) -> Result<(), String> {
    let count = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
    // Not any mark: with `-I cat cat` the input would name the program.
    let mark = |word: &str| matches!(word, "{}" | "%" | "@");
    let mut words = words.iter().map(|w| w.text.as_str());
    let refused = |what: &str| Err(format!("`xargs {what}` may change something"));
    while let Some(word) = words.next() {
        if matches!(word, "-0" | "-r" | "--null" | "--no-run-if-empty") {
            continue;
        }
        let takes: &dyn Fn(&str) -> bool = match word.get(..2) {
            Some("-n" | "-L" | "-P") => &count,
            Some("-I") => &mark,
            _ if READERS.contains(&word) => return Ok(()),
            _ => return refused(word),
        };
        let value = match &word[2..] {
            "" => words.next().unwrap_or_default(),
            joined => joined,
        };
        if !takes(value) {
            return refused(word);
        }
    }
    // With no program it is `echo`.
    Ok(())
}

/// `80p`, `1,80p`, `10,$p`.
fn is_line_range(script: &str) -> bool {
    script
        .strip_suffix('p')
        .is_some_and(|range| !range.is_empty() && range.chars().all(|c| "0123456789,$".contains(c)))
}

fn git_looks(words: &[Word]) -> Result<(), String> {
    let mut rest = words;
    // `-c` sets a program for git to run; `-C` only names a folder.
    loop {
        rest = match rest {
            [dir, _, rest @ ..] if dir.text == "-C" => rest,
            [pager, rest @ ..] if matches!(pager.text.as_str(), "--no-pager" | "-P") => rest,
            _ => break,
        };
    }
    let Some((sub, rest)) = rest.split_first() else {
        return Ok(());
    };
    let sub = sub.text.as_str();
    let no = || Err(format!("`git {sub}` may change something"));
    // `--output=f`, `--open-files-in-pager=cmd` and short forms of both; `-O`
    // is the second one for `grep`.
    const FINE: [&str; 6] = [
        "--oneline",
        "--others",
        "--only-matching",
        "--objects",
        "--or",
        "--ours",
    ];
    let writes = |w: &Word| {
        w.starts(&["--o"]) && !FINE.contains(&w.text.as_str())
            || w.starts(&["--ext-diff"])
            || sub == "grep" && w.has_letter("O")
    };
    if rest.iter().any(writes) {
        return no();
    }
    let lists = |options: &[&str]| rest.iter().any(|w| w.starts(options));
    let only = |options: &[&str]| rest.iter().all(|w| options.contains(&w.text.as_str()));
    let first = rest.first().map(|w| w.text.as_str());
    let looks = match sub {
        "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "blame"
        | "grep" | "describe" | "shortlog" | "cat-file" | "rev-list" | "merge-base"
        | "name-rev" | "for-each-ref" | "show-ref" | "diff-tree" | "count-objects"
        | "whatchanged" | "version" | "--version" => true,
        "branch" => {
            const LISTS: [&str; 8] = [
                "-a",
                "-r",
                "-v",
                "-vv",
                "--all",
                "--remotes",
                "--show-current",
                "--list",
            ];
            only(&LISTS) || first == Some("--list")
        }
        "tag" => rest.is_empty() || matches!(first, Some("-l" | "--list" | "-n")),
        "remote" => only(&["-v", "--verbose"]) || first == Some("get-url"),
        "stash" => matches!(first, Some("list" | "show")),
        "worktree" => first == Some("list"),
        "reflog" => first.is_none_or(|word| word == "show"),
        "config" => {
            lists(&["--get", "--list", "-l"]) && !lists(&["--unset", "--add", "--replace", "-e"])
        }
        _ => false,
    };
    match looks {
        true => Ok(()),
        false => no(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_only_reads_runs() {
        for command in [
            "ls -la src",
            "git log --oneline -20",
            "git log -p --since='2 weeks ago' -- src/a.rs | head -100",
            "git -C sub diff HEAD~1 --stat",
            "git show HEAD@{1}:src/a.rs",
            "git branch -a && git remote -v",
            "git branch --list 'claude/*'",
            "git stash list; git tag",
            "git config --get user.name",
            "cd app && rg -n 'fn main' src | wc -l",
            "rg --pretty foo; rg foo src/{a,b}*.rs",
            "find . -name '*.rs' -not -path './target/*' | sort -u",
            "grep -rn \"a > b\" src 2>/dev/null",
            "cat a.txt 2>&1 | tail -n 5",
            "sed -n '1,80p' src/a.rs",
            "wc -l *.rs\nls docs",
            "command -v node || echo none",
            "jq .version package.json",
            "du -sh * | sort -rh | head",
            "date +%Y; uname -a",
            "ls >/dev/null 2>&1",
            "find . -name '*.py' | xargs cat",
            "find . -type f -not -path './.git/*' -print0 | xargs -0 -r wc -l | sort -n",
            "git ls-files | xargs grep -n 'def '",
            "ls | xargs -n1 -P 4 head -5",
            "ls | xargs -I{} cat src/{}",
            "ls | xargs -I % echo % is here",
            "ls | xargs",
        ] {
            assert_eq!(only_looks(command), Ok(()), "{command}");
        }
    }

    #[test]
    fn what_may_change_something_does_not() {
        for command in [
            "",
            "rm -rf build",
            "/bin/ls",
            "./ls",
            "echo hi > a.txt",
            "echo hi >> a.txt",
            "echo hi >| a.txt",
            "ls &> out",
            "cat < /dev/tcp/host/80",
            "cat <<EOF\nx\nEOF",
            "echo $(rm x)",
            "echo \"$(rm x)\"",
            "echo `rm x`",
            "echo ${X:=1}",
            "cat <(rm x)",
            "(rm x)",
            "ls & rm x",
            "ls | xargs rm",
            "ls | xargs -0 rm",
            "ls | xargs -n1 rm cat",
            "ls | xargs sh -c 'rm x'",
            "ls | xargs -I{} sh -c 'cat {}'",
            "ls | xargs -I{} {} x",
            "ls | xargs -I cat cat x",
            "ls | xargs -Icat cat x",
            "ls | xargs -i cat x",
            "ls | xargs -n rm cat",
            "ls | xargs -n",
            "ls | xargs -0r cat",
            "ls | xargs -a f cat",
            "ls | xargs -J % cat %",
            "ls | xargs --replace=cat cat x",
            "ls | xargs $CMD x",
            "ls | xargs ${CMD} x",
            "ls | xargs {rm,x}",
            "ls | xargs xargs rm",
            "ls | xargs env rm",
            "ls | xargs find",
            "ls | xargs rg foo",
            "ls | xargs sort",
            "ls | xargs git log",
            "ls | xargs sed -n 1,5p",
            "ls | xargs cat > out",
            "ls | xargs cat | tee out",
            "ls | xargs \u{e9}\u{e9} x",
            "ls | tee out",
            "ls; sh x.sh",
            "$CMD x",
            "GIT_EXTERNAL_DIFF=./x git diff",
            "export PATH=.; ls",
            "env rm x",
            "find . -delete",
            "find . \"-delete\"",
            "find . -de\\lete",
            "find . -exec rm {} +",
            "find . -fprintf out x",
            "find . {-delete,-x}",
            "find *",
            "find . $X",
            "sort -o a a",
            "sort -uo a a",
            "sort --outp=a a",
            "sort --compress-program=./x a",
            "tree -o out",
            "uniq a b",
            "date -s 10:00",
            "date 010203",
            "hostname new",
            "rg --pre ./x foo",
            "rg --hostname-bin ./x foo",
            "file -C -m magic",
            "sed -i s/a/b/ f",
            "sed -n '1w out' f",
            "sed -n 1p -e 'w out' f",
            "sed s/a/b/w f",
            "awk '{print}' f",
            "git checkout main",
            "git commit -am x",
            "git -c alias.x='!rm x' x",
            "git -c core.pager=./x log",
            "git diff --output=f",
            "git diff --outpu=f",
            "git log --ext-diff",
            "git grep -O./x foo",
            "git grep --open=./x foo",
            "git branch new",
            "git branch -D old",
            "git branch -a new",
            "git tag v1",
            "git tag -d v1",
            "git remote add a b",
            "git stash",
            "git stash drop",
            "git worktree add ../x",
            "git reflog expire --all",
            "git config user.name x",
            "git config --unset user.name",
            "git fetch",
            "cargo test",
            "npm test",
            "python3 -c 1",
            "curl http://x",
            "if true; then rm x; fi",
            "ls 'unclosed",
        ] {
            assert!(only_looks(command).is_err(), "{command}");
        }
        let why = only_looks("ls && rm x").unwrap_err();
        assert!(why.contains("`rm` may change"), "{why}");
    }

    #[test]
    fn the_web_and_agents_that_can_only_look_run() {
        let config = EngineConfig {
            personas: crate::agents::builtin_agents(),
            ..EngineConfig::default()
        };
        let gated = |name: &str| !matches!(name, "read" | "glob" | "grep");
        let runs = |name: &str, args: Value| may_run(&config, name, &args, gated).is_ok();
        assert!(runs("webfetch", json!({"url": "https://example.com"})));
        assert!(runs("web_search", json!({"query": "x"})));
        assert!(runs("bash", json!({"command": "git log"})));
        assert!(!runs("bash", json!({"command": "git push"})) && !runs("bash", json!({})));
        for name in ["write", "edit", "verify", "interact", "mcp__a__b"] {
            assert!(!runs(name, json!({})), "{name}");
        }

        let explore = json!({"agent": "explore", "task": "where is it?"});
        assert!(runs("delegate", explore.clone()));
        assert!(runs(
            "delegate",
            json!({"tasks": [explore, {"agent": "plan", "task": "x"}]})
        ));
        assert!(runs("delegate", json!({"task": "x", "tools": ["read"]})));
        for args in [
            json!({"task": "x"}),
            json!({"agent": "general", "task": "x"}),
            json!({"agent": "reviewer", "task": "x"}),
            json!({"agent": "nobody", "task": "x"}),
            json!({"agent": "explore", "task": "x", "tools": ["write"]}),
            json!({"agent": "explore", "task": "x", "isolate": true}),
            json!({"continue": "a1", "agent": "explore"}),
            json!({"tasks": [{"agent": "explore", "task": "x"}, {"task": "y"}]}),
        ] {
            assert!(!runs("delegate", args.clone()), "{args}");
        }
    }
}
