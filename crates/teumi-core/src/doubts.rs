//! A look by Teumi itself at finished work (`[verify] recheck = "auto"`): what
//! in it gives reason to doubt. No model call. The finish of a small job asks
//! the model to look again only when this finds something, and names it,
//! where it used to ask "is all well?" after nearly every answer.
//!
//! Each check is one that can be wrong on the safe side only: a doubt too
//! many costs one short answer.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use crate::corners::{self, Corner};
use crate::review::{self, RunFacts};

/// Most doubts named in one message.
const MOST: usize = 8;
/// How many lines away from a cited one its text is looked for.
const NEAR: usize = 3;
/// Most characters between a place and a text that belongs to it.
const BESIDE: usize = 12;
/// Bytes of the request that are read for names; a pasted log comes later.
const REQUEST_BYTES: usize = 4_000;
/// A job is small up to this many files and added lines of code.
const SMALL_FILES: usize = 6;
const SMALL_LINES: usize = 150;
/// Added lines of code from which on a file whose comment states rules gets
/// the spec check, though the request names no spec.
pub(crate) const RULES_LINES: usize = 10;

/// Programs that show, move or format files, and so try nothing out.
const LOOKS: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "egrep", "fgrep", "rg", "wc", "pwd", "which", "file",
    "stat", "du", "df", "tree", "echo", "printf", "true", "false", "test", "[", "date", "env",
    "sort", "uniq", "cut", "tr", "diff", "less", "more", "nl", "cd", "export", "set", "type",
    "sleep", "wait", "kill", "pkill", "git", "find", "sed", "awk", "perl", "rm", "mv", "cp",
    "mkdir", "rmdir", "touch", "chmod", "ln", "tee", "xargs", "gofmt", "prettier", "black",
    "rustfmt", "brew", "apt", "apt-get", "pip", "pip3",
];

/// Programs that run code: after a command changed a file, only one of these
/// with a file or a task of its own tries the change out.
const RUNS: &[&str] = &[
    "python", "python3", "node", "deno", "bun", "npm", "npx", "pnpm", "yarn", "tsx", "ruby", "php",
    "perl", "java", "go", "cargo", "make", "just", "bash", "sh", "zsh", "uv", "swift", "dotnet",
    "mvn", "gradle", "gradlew",
];

/// Programs that change a service, a database or the system.
const SETS_UP: &[&str] = &[
    "systemctl",
    "service",
    "launchctl",
    "apt",
    "apt-get",
    "dnf",
    "yum",
    "apk",
    "brew",
    "pip",
    "pip3",
    "crontab",
    "useradd",
    "usermod",
    "passwd",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "psql",
    "mysql",
    "sqlite3",
    "redis-cli",
    "ssh",
    "scp",
    "rsync",
    "nginx",
];
/// Where such things are kept.
const OUTSIDE: &[&str] = &[
    "/etc/",
    "/usr/",
    "/opt/",
    "/srv/",
    "/root/",
    "/home/",
    "/Users/",
    "/var/lib/",
    "/var/www/",
    "~/",
    "$HOME",
];

/// One file of the run: its path, what it held before and what it holds now
/// (`None`: it is gone).
pub(crate) type Changed = (String, String, Option<String>);

/// What a run did, as far as the look goes by it.
pub(crate) struct Work<'a> {
    /// What the user asked for.
    pub task: &'a str,
    pub answer: &'a str,
    pub dir: &'a Path,
    pub changed: &'a [Changed],
    pub facts: &'a RunFacts,
    /// A test, check or build passed after the last change, or need not.
    pub tried: bool,
    /// All the model wrote, ran and was shown since the request.
    pub seen: &'a str,
}

/// How large a change is, for what may be left to this look.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub files: usize,
    /// Added lines of code, without comments, blank ones and mere renames.
    pub code: usize,
}

impl Size {
    pub(crate) fn of(changed: &[Changed]) -> Self {
        Self {
            files: changed.len(),
            code: changed.iter().map(code_added).sum(),
        }
    }

    /// More code than a look without a model can judge.
    pub(crate) fn is_large(&self) -> bool {
        self.code > SMALL_LINES
    }

    pub(crate) fn is_small(&self) -> bool {
        self.files <= SMALL_FILES && self.code <= SMALL_LINES
    }
}

fn code_added((path, before, after): &Changed) -> usize {
    match after {
        Some(after) if corners::is_code(path) => added(before, after).len(),
        _ => 0,
    }
}

/// The lines of code in `after` that `before` does not have. A line that only
/// has other names in the place of old ones is none.
fn added<'a>(before: &str, after: &'a str) -> Vec<&'a str> {
    let mut old: HashMap<String, usize> = HashMap::new();
    let mut shapes: HashMap<String, usize> = HashMap::new();
    for line in before.lines().map(str::trim) {
        *old.entry(line.to_string()).or_default() += 1;
    }
    let mut take = |line: &str| match old.get_mut(line).filter(|left| **left > 0) {
        Some(left) => {
            *left -= 1;
            true
        }
        None => false,
    };
    let new: Vec<&str> = after
        .lines()
        .filter(|line| !take(line.trim()))
        .filter(|line| is_code_line(line.trim()))
        .collect();
    for (line, left) in &old {
        *shapes.entry(shape(line)).or_default() += left;
    }
    // Only when names are all that is new: one line put in the place of
    // another of the same form is a change.
    let gone: usize = old.values().sum();
    let mut named = 0;
    for line in &new {
        if let Some(left) = shapes.get_mut(&shape(line.trim())).filter(|n| **n > 0) {
            *left -= 1;
            named += 1;
        }
    }
    match named == new.len() && gone >= new.len() && one_name(before, after) {
        true => Vec::new(),
        false => new,
    }
}

fn is_code_line(line: &str) -> bool {
    line.chars().any(char::is_alphanumeric)
        && !["//", "#!", "# ", "/*", "* ", "<!--", "-- "]
            .iter()
            .any(|start| line.starts_with(start))
}

/// A line with every name in it as `a`: numbers and signs stay.
fn shape(line: &str) -> String {
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name = NAME.get_or_init(|| Regex::new(r"[A-Za-z_]\w*").expect("a valid pattern"));
    name.replace_all(line, "a").into_owned()
}

/// Whether `after` is `before` with words exchanged, each for the same one
/// everywhere.
fn one_name(before: &str, after: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        let split = text.split(|c: char| !c.is_alphanumeric() && c != '_');
        split
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (a, b) = (words(before), words(after));
    let mut to: HashMap<&str, &str> = HashMap::new();
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(old, new)| *to.entry(old).or_insert(new) == new)
}

/// What there is to doubt, in the words the model is told.
pub(crate) fn find(work: &Work) -> Vec<String> {
    let mut found = Vec::new();
    found.extend(not_tried(work));
    found.extend(wrong_places(work.answer, work.dir));
    found.extend(names_left_out(work));
    let claims = review::claim_findings(work.answer, work.facts);
    found.extend(
        claims
            .into_iter()
            .map(|claim| format!("Your answer {}.", claim.text)),
    );
    found.truncate(MOST);
    found
}

/// Code that changed, with nothing run since, or with a check that failed.
fn not_tried(work: &Work) -> Option<String> {
    let mut code = work.changed.iter().filter(|file| code_added(file) > 0);
    let first = &code.next()?.0;
    if work.tried {
        return None;
    }
    let since = || work.facts.ran.iter().filter(|ran| ran.code_same);
    let failed = since().rfind(|ran| !ran.ok && review::is_verification_command(&ran.command));
    if let Some(ran) = failed {
        let command = corners::shown(&ran.command);
        return Some(format!("`{command}` did not pass, and no check has since."));
    }
    if since().any(tries) {
        return None;
    }
    let more = match code.count() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    Some(format!(
        "Nothing was run since `{first}`{more} changed. Try the change out."
    ))
}

/// Whether a look without a model can say that a changed file is well: code is
/// tried out, and a text is read. A setting that is off by a word shows only
/// where it is used.
pub(crate) fn can_judge(path: &str) -> bool {
    let name = Path::new(path).extension().and_then(|e| e.to_str());
    let text = [
        "md", "rst", "txt", "adoc", "html", "css", "svg", "csv", "tsv",
    ];
    corners::is_code(path) || name.is_some_and(|e| text.contains(&&*e.to_ascii_lowercase()))
}

/// Whether a command may change the computer around the project.
pub(crate) fn changes_system(command: &str, dir: &Path) -> bool {
    if !review::bash_may_mutate(command) {
        return false;
    }
    let sets_up = |words: &Vec<&str>| SETS_UP.contains(&review::program(words[0]));
    let its_own = dir.to_string_lossy();
    let others = command.replace(&*its_own, "").replace("/usr/bin/", "");
    review::command_segments(command).iter().any(sets_up)
        || OUTSIDE.iter().any(|place| others.contains(place))
}

/// Whether the request goes by a spec. A document that the job itself wrote,
/// such as a readme to bring up to date, is a result and none.
pub(crate) fn has_spec(task: &str, changed: &[Changed]) -> bool {
    let is_result = |doc: &str| {
        let name = review::program(doc).to_ascii_lowercase();
        name.starts_with("changelog") || changed.iter().any(|(path, _, _)| path.ends_with(doc))
    };
    let docs = review::referenced_spec_paths(task, "");
    let mut words = task.to_string();
    for doc in docs.iter().filter(|doc| is_result(doc)) {
        words = words.replace(doc.as_str(), "");
    }
    review::task_cites_spec(&words)
}

/// Whether a command runs something, more than it looks at files or writes
/// them.
fn tries(ran: &review::RanCommand) -> bool {
    let segments = review::command_segments(&ran.command);
    let looks = |words: &Vec<&str>| LOOKS.contains(&review::program(words[0]));
    // `python3 a.py; grep -n x a.py` ends as the look does.
    if !ran.ok && !segments.last().is_some_and(looks) {
        return false;
    }
    review::is_verification_command(&ran.command)
        || segments.iter().any(|words| {
            let program = review::program(words[0]);
            if !ran.wrote_code {
                return !looks(words);
            }
            // `python3 - <<E` and `node -e` may be what wrote.
            let its = words.get(1).copied().unwrap_or("-");
            let runs = RUNS.contains(&program) || words[0].starts_with("./");
            runs && !["-", "-c", "-e"].contains(&its) && !its.starts_with("<<")
        })
}

/// `src/pool.js:14` in the answer, held against line 14 of that file.
fn wrong_places(answer: &str, dir: &Path) -> Vec<String> {
    static PLACE: OnceLock<Regex> = OnceLock::new();
    let place = PLACE.get_or_init(|| {
        Regex::new(r"([\w@./-]*\w\.[A-Za-z]\w{0,5}):(\d{1,6})(?:-(\d{1,6}))?").expect("valid")
    });
    let mut files: HashMap<String, Option<String>> = HashMap::new();
    let mut found = Vec::new();
    for line in without_blocks(answer) {
        for cited in place.captures_iter(line) {
            let (path, first) = (&cited[1], cited[2].parse::<usize>().unwrap_or(0));
            let last = cited.get(3).and_then(|n| n.as_str().parse().ok());
            let last: usize = last.unwrap_or(first).max(first);
            let text = files.entry(path.to_string()).or_insert_with(|| {
                crate::engine::read_confined_text(dir, path, 512 * 1024).filter(|t| !t.is_empty())
            });
            let Some(text) = text else { continue };
            let lines: Vec<&str> = text.lines().collect();
            if first == 0 || first > lines.len() {
                found.push(format!(
                    "Your answer names `{path}:{first}`, and the file has {} lines.",
                    lines.len()
                ));
                continue;
            }
            let there = &lines[first - 1..last.min(lines.len())];
            if there.iter().all(|l| !l.chars().any(char::is_alphanumeric)) {
                found.push(format!(
                    "Your answer names `{path}:{first}`, and there is no text in that line."
                ));
                continue;
            }
            // Which text of a line with several places belongs to which one
            // is not certain.
            if place.find_iter(line).count() > 1 {
                continue;
            }
            let quotes = quoted(line, cited.get(0).expect("the match").range());
            if quotes
                .iter()
                .any(|q| there.iter().any(|l| l.contains(q.text)))
            {
                continue;
            }
            let near = first.saturating_sub(NEAR + 1)..(last + NEAR).min(lines.len());
            let meant = quotes
                .iter()
                .filter(|quote| quote.close || !quote.is_name());
            let elsewhere = meant.into_iter().find_map(|quote| {
                let mut at = (0..lines.len()).filter(|n| lines[*n].contains(quote.text));
                let (one, more) = (at.next()?, at.next().is_some());
                let at = match near.clone().find(|n| lines[*n].contains(quote.text)) {
                    Some(at) => at,
                    None if quote.close && !more => one,
                    None => return None,
                };
                let inside = quote.is_function() && holds(&lines, at, first - 1);
                (!inside).then_some((quote.text, at + 1))
            });
            if let Some((quote, at)) = elsewhere {
                found.push(format!(
                    "Your answer names `{path}:{first}`, and `{quote}` stands in line {at}."
                ));
            }
        }
    }
    found.dedup();
    found
}

/// The lines of a text outside its code blocks.
fn without_blocks(text: &str) -> impl Iterator<Item = &str> {
    let mut inside = false;
    text.lines().filter(move |line| {
        let fence = line.trim_start().starts_with("```");
        inside ^= fence;
        !inside && !fence
    })
}

/// Whether line `at` opens the block that line `inside` is in: a function is
/// named, and the place is where in it something happens.
fn holds(lines: &[&str], at: usize, inside: usize) -> bool {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let deeper = |line: &&str| {
        let text = line.trim_start();
        text.is_empty() || text.starts_with([')', ']', '}']) || indent(line) > indent(lines[at])
    };
    // Past the comment above it, whose lines stand as deep.
    let opens = (at..inside).find(|n| is_code_line(lines[*n].trim()));
    opens.is_some_and(|opens| lines[opens + 1..=inside].iter().all(deeper))
}

/// Something between backticks in a line of the answer.
struct Quote<'a> {
    text: &'a str,
    /// Right beside the place.
    close: bool,
}

impl Quote<'_> {
    fn is_name(&self) -> bool {
        self.text.chars().all(|c| c.is_alphanumeric() || c == '_')
    }

    /// `pool` or `pool(size)`: something that has a body.
    fn is_function(&self) -> bool {
        let name = self.text.split('(').next().unwrap_or_default();
        self.is_name() || (self.text.ends_with(')') && !name.contains([' ', '.', '=']))
    }
}

/// What stands between backticks in a line, but for the place itself. A call
/// without arguments (`pool()`) is its name.
fn quoted(line: &str, place: std::ops::Range<usize>) -> Vec<Quote<'_>> {
    let mut found = Vec::new();
    let mut from = 0;
    for (n, part) in line.split('`').enumerate() {
        let (start, end) = (from, from + part.len());
        from = end + 1;
        let text = part.trim().trim_end_matches("()");
        let is_place = start < place.end && place.start < end;
        if n % 2 == 0 || text.len() < 3 || is_place {
            continue;
        }
        let between = match end < place.start {
            true => &line[end + 1..place.start],
            false => line.get(place.end..start - 1).unwrap_or_default(),
        };
        let close = between.len() <= BESIDE && !between.contains(['.', ';']);
        found.push(Quote { text, close });
    }
    found
}

/// Exact names of the request that never came up in the work.
fn names_left_out(work: &Work) -> Vec<String> {
    if work.changed.is_empty() {
        return Vec::new();
    }
    let has = |name: &str| {
        work.seen.contains(name)
            || work.answer.contains(name)
            || work.changed.iter().any(|(path, before, after)| {
                let after = after.as_deref().unwrap_or_default();
                path.contains(name) || before.contains(name) || after.contains(name)
            })
    };
    let names = names(work.task).into_iter().filter(|name| !has(name));
    names
        .map(|name| format!("The request names `{name}`, which is in nothing you wrote or ran."))
        .collect()
}

/// Names that a request gives to the letter: `in backticks`, `snake_case`,
/// `camelCase`, `call()`, `--flag`, `file.ext`. Not in a sentence that says
/// what is not to be done.
fn names(task: &str) -> Vec<String> {
    static NAMES: OnceLock<Regex> = OnceLock::new();
    let pattern = NAMES.get_or_init(|| {
        Regex::new(concat!(
            r"`([^`\s]{2,40})`",
            r"|(?:^|[\s(\x22'])(--[a-z][a-z0-9-]+)",
            r"|\b([a-z][a-z0-9]*(?:_[a-z0-9]+)+)\b",
            r"|\b([a-z]+[a-z0-9]*[A-Z][A-Za-z0-9]*)\b",
            r"|\b([A-Za-z_]\w+)\(",
        ))
        .expect("a valid pattern")
    });
    static NOT: OnceLock<Regex> = OnceLock::new();
    let not = NOT.get_or_init(|| {
        Regex::new(r"(?i)\b(not|never|no|without|instead|rather|leave|nothing|except|don't|doesn't|isn't|can't)\b|n\u{2019}t\b")
            .expect("a valid pattern")
    });
    let task = review::cut_bytes(task, REQUEST_BYTES);
    let mut found: Vec<String> = Vec::new();
    for line in without_blocks(&task) {
        for sentence in line
            .split_inclusive([';', '?', '!'])
            .flat_map(|s| s.split(". "))
        {
            if not.is_match(sentence) {
                continue;
            }
            for name in pattern.captures_iter(sentence) {
                let Some(name) = name.iter().skip(1).flatten().next() else {
                    continue;
                };
                // `file(s)` is no call.
                let plural = sentence[name.end()..].starts_with("(s)");
                let name = name.as_str().trim_end_matches("()").to_string();
                let style = ["snake_case", "camelCase"].contains(&name.as_str());
                if name.len() > 2 && !plural && !style && !found.contains(&name) {
                    found.push(name);
                }
            }
        }
    }
    found
}

/// What the model is told. A shortcut that stays needs a word to the user;
/// everything else is between Teumi and the model when it proves right.
pub(crate) fn message(doubts: &[String], shortcuts: &[Corner]) -> String {
    let (prefix, reply) = match shortcuts.is_empty() {
        true => (
            teumi_types::closing::SELF_CHECK_PREFIX,
            "If all is right as it stands, reply with ONE short line (no list, no recap).",
        ),
        false => (
            teumi_types::closing::SHORTCUTS_PREFIX,
            "For a place that rightly stays as it is, reply with one sentence that tells the user \
             why, and no recap.",
        ),
    };
    let mut text = format!("{prefix} a look at your work found something to settle.\n");
    for line in doubts.iter().cloned().chain(corners::lines(shortcuts)) {
        text.push_str(&format!("- {line}\n"));
    }
    text.push_str(&format!(
        "Settle just that, with no more commands than it takes, and no suite that passed since \
         the last edit. {reply} If something was wrong, put it right and reply with your whole \
         summary again, that included."
    ));
    text
}
