//! Mistakes that come back from chat to chat (`lessons`): a command that
//! cannot work in this project, and the one that does.
//!
//! An agent that starts a chat with `npm test` where only `pnpm test` works
//! finds that out again in every chat. [`Watch`] looks at each command of a run
//! for one that could not work here, whatever the code says: a program, a
//! script or a target that does not exist, or the wrong folder ([`Why`]). The
//! next command of the same chat that does the same job is the fix. Both are
//! kept beside the project's memory (`lessons.json`), and once a mistake has
//! come up in [`CHATS`] chats the user is asked whether the fix becomes a
//! remembered fact. Nothing here calls a model, and the running chat hears
//! nothing of it, so its prompt cache stays as it is.
//!
//! What a lesson can hold:
//! - only the first words of commands that the agent ran ([`Way`]), in a
//!   sentence of Teumi's own. No output, no arguments, nothing with a character
//!   that a command name does not have. So a page or a file cannot put its words
//!   into the next chat's prompt, and a key in an argument cannot get there;
//! - only what the user said yes to. Without anybody to ask nothing is saved.
//!
//! A lesson that stops being true goes by itself: when the command that could
//! not work does, or the fix turns into one that cannot.

use crate::bash_preflight::{lex, Tok};
use crate::memory::MemoryStore;
use crate::review::{program, segment_runs_build, segment_runs_tests, verification_passed};
use crate::secrets::SessionSecrets;
use crate::SessionId;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use teumi_types::remember;

/// So many chats make a mistake one that comes back.
pub const CHATS: usize = 3;
/// In so many of them the same fix has to have worked.
const SAME_FIX: usize = 2;
/// Nobody answered this often: not asked again.
const UNANSWERED: usize = 2;
/// Mistakes that are kept, and for how many days a chat counts.
const MOST: usize = 60;
const DAYS: i64 = 60;
/// The longest command and word that a lesson may hold.
const COMMAND_CHARS: usize = 100;
const WORD_CHARS: usize = 48;
/// How much of an output is looked at, from its end: the shell's own words
/// stand there, and a long log is no place for them.
const OUTPUT_BYTES: usize = 16 * 1024;
/// The name of the file, beside the project's `MEMORY.md`.
const FILE: &str = "lessons.json";

/// The call that stands for the question whether a lesson is saved. No tool has
/// this name, so the model cannot ask it.
pub const ASK: &str = "save_lesson";

/// How long a finished run waits for the answer. Without one it is asked again
/// when the mistake comes back.
pub const WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// What a run does about mistakes that come back (`EngineConfig::lessons`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lessons {
    /// The memory root, as `EngineConfig::memory_root`, which a sub-agent is
    /// not given.
    pub memory: PathBuf,
    /// Ask the user at the end of the run. Without it the run only counts: a
    /// sub-agent, or one without a person.
    pub ask: bool,
    /// The chat that a sub-agent works for, and counts as.
    pub chat: Option<SessionId>,
}

impl Lessons {
    pub fn new(memory: &Path) -> Self {
        Self {
            memory: memory.to_path_buf(),
            ask: true,
            chat: None,
        }
    }

    /// For a sub-agent of `lead`, which asks for both.
    pub(crate) fn of_child(&self, lead: Option<SessionId>) -> Self {
        Self {
            ask: false,
            chat: self.chat.or(lead),
            ..self.clone()
        }
    }
}

// ---- commands -------------------------------------------------------------

/// A command by its first words, and what it ran with. Shown as one line that
/// does the same when it is typed into a shell in the project's folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Way {
    /// The folder below the project's, "" for that one.
    dir: String,
    /// `source .venv/bin/activate`, or "".
    setup: String,
    /// `NODE_ENV=test`, or the name alone where the value may be a secret.
    env: Vec<String>,
    /// What starts the program: `uv run`, `npx`, `python3 -m`.
    lead: Vec<String>,
    /// The program with what it runs: `npm run lint`, `pytest`.
    core: Vec<String>,
    /// A helper in front that changes nothing of what runs: `timeout`.
    helper: Option<String>,
    /// The arguments behind it, without options. Never kept.
    rest: Vec<String>,
    /// The line ended well only if this did.
    sure: bool,
}

/// In front of a command, and the command does the same without them.
const HELPERS: [&str; 7] = [
    "time", "timeout", "gtimeout", "nohup", "nice", "env", "command",
];

/// Two words that start another program.
const STARTERS: [(&str, &str); 13] = [
    ("uv", "run"),
    ("poetry", "run"),
    ("pdm", "run"),
    ("pipenv", "run"),
    ("pipx", "run"),
    ("rye", "run"),
    ("hatch", "run"),
    ("bundle", "exec"),
    ("npm", "exec"),
    ("pnpm", "exec"),
    ("yarn", "exec"),
    ("bun", "x"),
    ("mise", "exec"),
];

/// Options whose value is the next word.
const WITH_VALUE: [&str; 16] = [
    "-C",
    "-F",
    "-f",
    "-n",
    "-p",
    "--cwd",
    "--dir",
    "--directory",
    "--extra",
    "--file",
    "--filter",
    "--group",
    "--manifest-path",
    "--prefix",
    "--project",
    "--with",
];

const INTERPRETERS: [&str; 7] = ["python", "node", "ruby", "bash", "sh", "php", "tsx"];

/// Programs that only look, or whose work is not the project's: what comes
/// after a mistake with one of them teaches nothing.
const NO_JOB: [&str; 30] = [
    "cat", "chmod", "cp", "curl", "diff", "echo", "exit", "export", "false", "find", "git", "grep",
    "head", "jq", "kill", "ls", "mkdir", "mv", "printf", "pwd", "rg", "rm", "sed", "set", "sleep",
    "sudo", "tail", "touch", "true", "wget",
];

struct Word {
    text: String,
    dynamic: bool,
}

impl Word {
    /// Made only of what names of programs, scripts and folders have.
    fn plain(&self) -> bool {
        let allowed = |c: char| c.is_ascii_alphanumeric() || "-_:./@+=".contains(c);
        !self.dynamic
            && !self.text.is_empty()
            && self.text.len() <= WORD_CHARS
            && !self.text.contains("//")
            && self.text.chars().all(allowed)
    }
}

/// `python3.12` is `python`.
fn family(name: &str) -> &str {
    let name = program(name);
    match name.starts_with("python") {
        true => "python",
        false => name,
    }
}

/// `to` seen from `dir`, both below the project; `None` outside of it.
fn enter(project: &Path, dir: &str, to: &str) -> Option<String> {
    let path = project.join(dir).join(to);
    let mut names: Vec<&str> = Vec::new();
    for part in path.strip_prefix(project).ok()?.components() {
        match part {
            Component::Normal(name) => names.push(name.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => drop(names.pop()?),
            _ => return None,
        }
    }
    Some(names.join("/"))
}

/// The commands of a line that can teach something. Empty when anything about
/// the line is not understood.
fn ways(line: &str, project: &Path) -> Vec<Way> {
    read_ways(line, project).unwrap_or_default()
}

fn read_ways(line: &str, project: &Path) -> Option<Vec<Way>> {
    const COMPOUND: [&str; 12] = [
        "if", "then", "else", "for", "while", "until", "do", "done", "case", "function", "{", "!",
    ];
    let mut out: Vec<Way> = Vec::new();
    let mut place = Way::default();
    let mut outer: Vec<Way> = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let (mut piped, mut skip) = (false, false);
    // Where the last `a && b && c` begins: its code is that of the line.
    let (mut chain, mut fallback, mut last_chain) = (0, false, (0, false));
    let mut tokens = lex(line)?;
    tokens.push(Tok::Op("\n".into()));
    for token in tokens {
        let op = match token {
            Tok::Word { text, dynamic, .. } => {
                if words.is_empty() && COMPOUND.contains(&text.as_str()) {
                    return None;
                }
                if !std::mem::take(&mut skip) {
                    words.push(Word { text, dynamic });
                }
                continue;
            }
            Tok::Op(op) => op,
        };
        // The word behind a redirect is its file.
        if op.contains(['<', '>']) {
            skip = true;
            continue;
        }
        if op == "(" {
            outer.push(place.clone());
            continue;
        }
        let ran = !words.is_empty();
        if ran && !piped && !read_place(&words, &mut place, project)? {
            let way = read_command(&words, &place, project);
            out.extend(way.map(|way| Way {
                // Its own code is lost behind a pipe.
                sure: op != "|",
                ..way
            }));
        }
        words.clear();
        if op == ")" {
            place = outer.pop()?;
            continue;
        }
        if ran {
            piped = op == "|";
            if matches!(op.as_str(), ";" | "||" | "&" | "\n") {
                (last_chain, chain) = ((chain, fallback), out.len());
                fallback = op == "||";
            }
        }
    }
    let (from, fallback) = last_chain;
    for (at, way) in out.iter_mut().enumerate() {
        way.sure &= at >= from && !fallback;
    }
    Some(out)
}

/// Takes in `cd`, `source` and `export`, which count for what follows.
/// `None`: nobody can tell any more where the rest runs.
fn read_place(words: &[Word], place: &mut Way, project: &Path) -> Option<bool> {
    let Some(first) = words.first() else {
        return Some(true);
    };
    match first.text.as_str() {
        "cd" => {
            let to = words.get(1).filter(|to| to.plain())?;
            place.dir = enter(project, &place.dir, &to.text)?;
        }
        "source" | "." => {
            let file = words.get(1).filter(|file| file.plain())?;
            place.setup = format!("source {}", file.text);
        }
        "export" => {
            for word in &words[1..] {
                place.env.extend(assignment(word)?);
            }
        }
        _ => return Some(false),
    }
    Some(true)
}

/// `NAME=value` as a lesson may show it: `None` when it is none or cannot be
/// kept, and nothing for a variable that only changes how a program prints.
fn assignment(word: &Word) -> Option<Option<String>> {
    let (name, value) = word.text.split_once('=')?;
    let fits = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) || !name.chars().all(fits)
    {
        return None;
    }
    if remember::only_prints(name) {
        return Some(None);
    }
    let words = [
        "KEY", "TOKEN", "SECRET", "PASS", "AUTH", "CRED", "URL", "DSN",
    ];
    let secret = words.iter().any(|part| name.to_uppercase().contains(part));
    Some(Some(match word.plain() && !secret && !value.is_empty() {
        true => word.text.clone(),
        false => format!("{name}=..."),
    }))
}

/// Where the `-m` of `python3 -B -m pytest` stands.
fn module_at(words: &[Word]) -> Option<usize> {
    let python = family(&words[0].text) == "python";
    let behind = words.iter().skip(1);
    let flags = behind.take_while(|word| word.text.len() == 2 && word.text.starts_with('-'));
    let at = flags
        .map(|word| word.text.as_str())
        .position(|flag| flag == "-m");
    at.filter(|_| python).map(|at| at + 1)
}

fn read_command(words: &[Word], place: &Way, project: &Path) -> Option<Way> {
    let mut way = place.clone();
    let mut at = 0;
    while let Some(set) = words.get(at).and_then(assignment) {
        way.env.extend(set);
        at += 1;
    }
    // Options up to the next plain word; those with a value are kept.
    let options = |at: &mut usize, kept: &mut Vec<String>| {
        while let Some(word) = words.get(*at).filter(|word| word.text.starts_with('-')) {
            let has_value = WITH_VALUE.contains(&word.text.as_str());
            if has_value || word.text.contains('=') {
                kept.push(word.text.clone());
            }
            *at += 1;
            if let Some(value) = words.get(*at).filter(|_| has_value) {
                kept.push(value.text.clone());
                *at += 1;
            }
        }
    };
    loop {
        let name = program(&words.get(at)?.text);
        let next = words.get(at + 1).map_or("", |word| word.text.as_str());
        if HELPERS.contains(&name) {
            way.helper.get_or_insert(name.to_string());
            at += 1;
            options(&mut at, &mut Vec::new());
            at += usize::from(name.ends_with("timeout"));
            while let Some(set) = words.get(at).and_then(assignment) {
                way.env.extend(set);
                at += 1;
            }
            continue;
        }
        let taken = if STARTERS.contains(&(name, next)) {
            2
        } else if matches!(name, "npx" | "bunx" | "pnpx" | "uvx") {
            1
        } else if let Some(skip) = module_at(&words[at..]) {
            way.lead.extend([words[at].text.clone(), "-m".to_string()]);
            at += skip + 1;
            break;
        } else {
            break;
        };
        way.lead
            .extend(words[at..at + taken].iter().map(|word| word.text.clone()));
        at += taken;
        options(&mut at, &mut way.lead);
    }
    let first = words.get(at)?;
    let name = program(&first.text);
    if NO_JOB.contains(&name) {
        return None;
    }
    way.core.push(first.text.clone());
    at += 1;
    if way.lead.last().is_some_and(|word| word == "-m") {
        // The module is all there is to it.
    } else if INTERPRETERS.contains(&family(name)) {
        let what = words.get(at)?;
        if what.text.starts_with('-') && what.text != "--test" {
            return None;
        }
        way.core.push(what.text.clone());
        at += 1;
    } else if remember::leading_words(name, Some("")) > 1 {
        options(&mut at, &mut way.core);
        let second = words.get(at).map(|word| word.text.as_str());
        let more = remember::leading_words(name, second) - 1;
        for _ in 0..more {
            way.core.push(words.get(at)?.text.clone());
            at += 1;
            if more == 2 {
                options(&mut at, &mut way.core);
            }
        }
    }
    let inside = format!("{}/", project.display());
    for word in way.lead.iter_mut().chain(&mut way.core) {
        if let Some(short) = word.strip_prefix(&inside) {
            *word = format!("./{short}");
        }
        let text = word.clone();
        if !(Word {
            text,
            dynamic: false,
        })
        .plain()
        {
            return None;
        }
    }
    let rest = words[at..].iter().map(|word| word.text.clone());
    way.rest = rest.filter(|word| !word.starts_with('-')).collect();
    (way.to_string().len() <= COMMAND_CHARS).then_some(way)
}

impl std::fmt::Display for Way {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.dir.is_empty() {
            write!(f, "cd {} && ", self.dir)?;
        }
        if !self.setup.is_empty() {
            write!(f, "{} && ", self.setup)?;
        }
        let words: Vec<&str> = [&self.env, &self.lead, &self.core]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        f.write_str(&words.join(" "))
    }
}

impl Way {
    /// What it is for: two ways with the same job can stand in for each other.
    fn job(&self) -> String {
        const JOBS: [(&str, &[&str]); 5] = [
            (
                "lint",
                &["lint", "ruff", "flake8", "clippy", "biome", "golangci"],
            ),
            (
                "types",
                &["typecheck", "type-check", "tsc", "mypy", "pyright"],
            ),
            ("format", &["fmt", "format", "prettier", "black"]),
            ("build", &["build", "compile"]),
            ("check", &["check", "verify"]),
        ];
        let core: Vec<&str> = self.core.iter().map(String::as_str).collect();
        let last = core.iter().rev().find(|word| !word.starts_with('-'));
        let last = program(last.copied().unwrap_or_default());
        let last = last.split('.').next().unwrap_or(last).to_lowercase();
        let module = self.lead.last().is_some_and(|word| word == "-m");
        let tests = segment_runs_tests(&core)
            || module && matches!(last.as_str(), "pytest" | "unittest" | "nose2")
            || last.contains("test")
            || last == "spec";
        if tests {
            return "test".into();
        }
        let named = JOBS
            .iter()
            .find(|(_, words)| words.iter().any(|word| last.contains(word)));
        named.map_or(last, |(job, _)| job.to_string())
    }

    fn same_job(&self, other: &Way) -> bool {
        let (a, b) = (self.job(), other.job());
        let covers = |all: &str, part: &str| {
            all == "check" && matches!(part, "test" | "lint" | "types" | "build")
        };
        a == b || covers(&a, &b) || covers(&b, &a)
    }

    fn named(&self, name: &str) -> bool {
        let words = self.lead.iter().chain(&self.core);
        words.map(String::as_str).any(|word| word == name)
    }

    /// The same program with the same job, started in another way.
    fn same_core(&self, other: &Way) -> bool {
        let core = |way: &Way| {
            let words = way.core.iter().filter(|word| !word.starts_with('-'));
            words
                .map(|word| family(word).to_string())
                .collect::<Vec<_>>()
        };
        core(self) == core(other)
    }
}

// ---- what cannot work -----------------------------------------------------

/// Why a command could not work, whatever the code says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Why {
    /// There is no such program or module.
    Program,
    /// The project has no such script, target or command.
    Script,
    /// It ran where there is nothing for it.
    Folder,
    /// It failed, and the same program passed when it was started in another
    /// way, with no file changed in between.
    Start,
}

impl Why {
    fn words(self) -> &'static str {
        match self {
            Why::Program => "there is no such program here",
            Why::Script => "there is no such script or target",
            Why::Folder => "it is the wrong folder",
            Why::Start => "that fails when it is started like this",
        }
    }
}

struct Sign {
    why: Why,
    /// The program, script or file that is missing, else the program that
    /// looked for one.
    name: String,
}

fn signs(output: &str) -> Vec<Sign> {
    /// Most outputs have none of these, and no pattern is tried on them.
    const HINTS: [&str; 12] = [
        "not found",
        "No module named",
        "issing script",
        "No rule to make",
        "no makefile",
        "find a script",
        "does not contain recipe",
        "does not exist",
        "no such command",
        "package.json",
        "could not find `Cargo.toml`",
        "can't open file",
    ];
    /// (why, pattern, the program when the pattern has no name)
    const PATTERNS: [(Why, &str, &str); 17] = [
        (
            Why::Program,
            r"^(?:refused before running \(preflight\): )?command not found: ([\w./+-]+)(?: \(.*\))?$",
            "",
        ),
        (
            Why::Program,
            r"^(?:\S+: )?(?:line )?\d*:? ?([\w./+-]+): (?:command )?not found$",
            "",
        ),
        (Why::Program, r"^\S+: command not found: ([\w./+-]+)$", ""),
        (
            Why::Program,
            r"^\S*python[\d.]*(?:\.exe)?: No module named ([\w.]+)$",
            "",
        ),
        (Why::Script, r#"[Mm]issing script: "?([\w:./-]+?)"?$"#, ""),
        (
            Why::Script,
            r#"^error Command "([\w:./-]+)" not found\.?$"#,
            "",
        ),
        (Why::Script, r#"find a script named "([\w:./-]+)""#, ""),
        (
            Why::Script,
            r#"^error: [Ss]cript not found "([\w:./-]+)"$"#,
            "",
        ),
        (
            Why::Script,
            r"No rule to make target [`'‘]([\w:./-]+)['’]\.(?:  Stop\.)?$",
            "",
        ),
        (Why::Script, r"does not contain recipe `([\w:./-]+)`", ""),
        (
            Why::Script,
            r#"^task: Task "([\w:./-]+)" does not exist"#,
            "",
        ),
        (Why::Script, r"^error: no such command: `([\w-]+)`", ""),
        (
            Why::Folder,
            r"^make: \*\*\* No targets specified and no makefile found",
            "make",
        ),
        (
            Why::Folder,
            r"^error: could not find `Cargo\.toml` in ",
            "cargo",
        ),
        (
            Why::Folder,
            r"^go: (?:go\.mod file not found|cannot find main module)",
            "go",
        ),
        (
            Why::Folder,
            r"^no configuration file provided: not found$",
            "docker",
        ),
        (
            Why::Folder,
            r"^\S*python[\d.]*: can't open file '(?:[^']*/)?([\w.-]+)'",
            "",
        ),
    ];
    const NO_PACKAGE: &str = r"(?:ENOENT|[Nn]o package\.json|NO_PKG_MANIFEST|open '[^']*package\.json'|find a package\.json)";
    static COMPILED: OnceLock<Vec<(Why, Regex, &str)>> = OnceLock::new();

    let mut from = output.len().saturating_sub(OUTPUT_BYTES);
    while !output.is_char_boundary(from) {
        from += 1;
    }
    let output = &output[from..];
    if !HINTS.iter().any(|hint| output.contains(hint)) {
        return Vec::new();
    }
    let compiled = COMPILED.get_or_init(|| {
        let new = |(why, text, name): (Why, &str, &'static str)| {
            (why, Regex::new(text).expect("a fixed pattern"), name)
        };
        let all = PATTERNS
            .into_iter()
            .chain([(Why::Folder, NO_PACKAGE, "npm")]);
        all.map(new).collect()
    });
    let mut out: Vec<Sign> = Vec::new();
    for line in output.lines().map(str::trim).filter(|l| l.len() < 400) {
        for (why, pattern, name) in compiled {
            let Some(found) = pattern.captures(line) else {
                continue;
            };
            let name = found.get(1).map_or(*name, |name| name.as_str());
            if !out.iter().any(|sign| sign.name == name) {
                out.push(Sign {
                    why: *why,
                    name: name.to_string(),
                });
            }
            break;
        }
    }
    out
}

impl Sign {
    /// Whether it speaks of this command, not of one that the command started.
    fn is_about(&self, way: &Way) -> bool {
        let first = || way.lead.iter().chain(&way.core).next();
        match self.why {
            Why::Program => {
                let module = way.lead.last().is_some_and(|word| word == "-m")
                    && way.core[0].split('.').next() == self.name.split('.').next();
                let program = first().is_some_and(|word| *word == self.name);
                module || program || way.helper.as_deref() == Some(&self.name)
            }
            Why::Script => way.named(&self.name),
            Why::Folder => match self.name.as_str() {
                "npm" => first().is_some_and(|word| {
                    matches!(program(word), "npm" | "pnpm" | "yarn" | "bun" | "npx")
                }),
                name => way.core.iter().any(|word| program(word) == name),
            },
            Why::Start => false,
        }
    }
}

// ---- the file -------------------------------------------------------------

/// A chat in which the mistake came up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    chat: SessionId,
    /// RFC 3339.
    at: String,
    /// The command that did the job then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
    /// The question was asked in it, and nobody answered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    asked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    #[default]
    Counting,
    /// The user said yes: remembered under this title, with this fix. In the
    /// chat of `doubt` it turned out not to be so; a second one settles it.
    Saved {
        title: String,
        fix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doubt: Option<SessionId>,
    },
    /// The user said no, or took the fact out again.
    Declined,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Lesson {
    /// The command that could not work.
    mistake: String,
    why: Why,
    seen: Vec<Seen>,
    #[serde(default)]
    state: State,
}

/// What the user is asked to save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub mistake: String,
    pub fix: String,
    pub chats: usize,
    pub title: String,
    pub body: String,
    /// The memory it would go to.
    store: PathBuf,
}

impl Offer {
    /// As the change that a yes makes to what steers the next chats.
    pub(crate) fn as_write(&self) -> crate::instructions::ProposedWrite {
        crate::instructions::ProposedWrite {
            path: self.store.join("entries").join(format!(
                "{}.md",
                crate::memory::slugify(&self.title, WORD_CHARS)
            )),
            file: "what Teumi remembers of this project".into(),
            before: None,
            after: Some(format!("{}\n", self.body)),
            by: None,
        }
    }

    /// As the arguments of [`ASK`], for the card.
    pub(crate) fn arguments(&self) -> serde_json::Value {
        serde_json::json!({
            "lesson": self.body, "title": self.title, "chats": self.chats,
        })
    }
}

/// What came of the question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// Nobody was there.
    None,
}

impl Lesson {
    /// The fix that the newest chat with one found, when as many chats as it
    /// takes agree on it.
    fn offer(&self, chat: SessionId, store: &Path) -> Option<Offer> {
        let unanswered = self.seen.iter().filter(|seen| seen.asked).count();
        if self.state != State::Counting || self.seen.len() < CHATS || unanswered >= UNANSWERED {
            return None;
        }
        let here = |seen: &&Seen| seen.chat == chat && !seen.asked;
        let fix = self.seen.iter().find(here)?.fix.as_ref()?;
        let times = |fix: &String| {
            let same = self
                .seen
                .iter()
                .filter(|seen| seen.fix.as_ref() == Some(fix));
            same.count()
        };
        let most = self.seen.iter().filter_map(|seen| seen.fix.as_ref());
        let most = most.map(times).max().unwrap_or(0);
        (times(fix) >= SAME_FIX && times(fix) == most).then(|| {
            let (title, body) = self.as_fact(fix);
            Offer {
                mistake: self.mistake.clone(),
                fix: fix.clone(),
                chats: self.seen.len(),
                title,
                body,
                store: store.to_path_buf(),
            }
        })
    }

    fn as_fact(&self, fix: &str) -> (String, String) {
        let mistake = &self.mistake;
        if fix.is_empty() {
            return (
                format!("no {mistake} here"),
                format!("Run commands without `{mistake}`: it is not installed on this computer."),
            );
        }
        (
            format!("run {fix}, not {mistake}"),
            format!(
                "In this project run `{fix}`, not `{mistake}`: {}.",
                self.why.words()
            ),
        )
    }
}

/// The mistakes of one project, in its memory folder.
struct Book {
    memory: MemoryStore,
}

impl Book {
    fn of(root: &Path, dir: &Path) -> Option<Self> {
        let memory = MemoryStore::for_workspace(root, &crate::remembered::main_folder(dir));
        Some(Self {
            memory: memory.ok()?,
        })
    }

    fn file(&self) -> PathBuf {
        self.memory.root().join(FILE)
    }

    /// Unreadable reads as empty: a count starts again, and nothing else of the
    /// user's stands there. A fact that the user took out is a no.
    fn read(&self) -> Vec<Lesson> {
        let Ok(text) = std::fs::read_to_string(self.file()) else {
            return Vec::new();
        };
        let mut lessons: Vec<Lesson> = serde_json::from_str(&text).unwrap_or_default();
        for lesson in &mut lessons {
            if let State::Saved { title, .. } = &lesson.state {
                if matches!(self.memory.read_entry(title), Ok(None)) {
                    lesson.state = State::Declined;
                }
            }
        }
        lessons
    }

    /// Changes the file under the memory's lock. A count that cannot be kept
    /// costs the run nothing.
    fn change(&self, edit: impl FnOnce(&mut Vec<Lesson>)) -> Vec<Lesson> {
        let now = teumi_types::Timestamp::now();
        let changed = self.memory.locked(|| {
            let mut lessons = self.read();
            edit(&mut lessons);
            for lesson in &mut lessons {
                lesson.seen.retain(|seen| {
                    let at = teumi_types::Timestamp::parse_rfc3339(&seen.at);
                    at.is_some_and(|at| teumi_types::whole_days(now - at) <= DAYS)
                });
            }
            // An answer stays, or the same question would come back.
            lessons.retain(|lesson| !lesson.seen.is_empty() || lesson.state != State::Counting);
            let extra = lessons.len().saturating_sub(MOST);
            lessons.drain(..extra);
            let text = serde_json::to_string_pretty(&lessons)
                .map_err(|error| crate::Error::Session(error.to_string()))?;
            crate::memory::write_atomic(&self.file(), &(text + "\n"))?;
            Ok(lessons)
        });
        changed.unwrap_or_else(|error| {
            tracing::warn!(%error, "a repeated mistake was not counted");
            self.read()
        })
    }
}

/// The lessons that the user said yes to, for the prompt of a sub-agent, which
/// is given none of the other facts. "" without one.
pub(crate) fn for_child(lessons: &Lessons, dir: &Path) -> String {
    let Some(book) = Book::of(&lessons.memory, dir) else {
        return String::new();
    };
    let body = |lesson: &Lesson| match &lesson.state {
        State::Saved { title, .. } => book.memory.read_entry(title).ok().flatten(),
        _ => None,
    };
    let all = book.read();
    let lines: Vec<String> = all.iter().filter_map(body).collect();
    let line = |line: &String| format!("- {}\n", line.trim());
    match lines.is_empty() {
        true => String::new(),
        false => format!(
            "\n\nRemembered of this project from earlier sessions:\n{}",
            lines.iter().map(line).collect::<String>()
        ),
    }
}

/// A run of the tests alone. What it writes (caches, reports) does not explain
/// why the next one goes otherwise, unless it was told to write.
pub(crate) fn only_tests(command: &str) -> bool {
    let told = ["-u", "update", "fix", "write", "bless", "accept"];
    let own = match command.split_once("&&") {
        Some((first, rest)) if first.trim_start().starts_with("cd ") => rest,
        _ => command,
    };
    let own = own.replace(">&", ">");
    let one = !own.contains(['&', ';', '\n'])
        && matches!(ways(&own, Path::new("")).as_slice(), [way] if way.job() == "test");
    let own = own.to_lowercase();
    one && !own
        .split_whitespace()
        .any(|word| word == told[0] || told[1..].iter().any(|told| word.contains(told)))
}

/// What `/memory` and `teumi memory list` tell of mistakes that are counted
/// and not saved yet, one to a line.
pub fn waiting(root: &Path, dir: &Path) -> Vec<String> {
    let Some(book) = Book::of(root, dir) else {
        return Vec::new();
    };
    let counting = |lesson: &Lesson| {
        let fix = lesson.seen.iter().rev().find_map(|seen| seen.fix.clone())?;
        let instead = match fix.is_empty() {
            true => "it works without".to_string(),
            false => format!("{fix} works"),
        };
        let chats = lesson.seen.len();
        let times = if chats == 1 { "chat" } else { "chats" };
        (lesson.state == State::Counting)
            .then(|| format!("{}: failed in {chats} {times}, {instead}", lesson.mistake))
    };
    book.read().iter().filter_map(counting).collect()
}

// ---- one run --------------------------------------------------------------

/// Looks at the commands of one run.
pub(crate) struct Watch {
    on: Option<On>,
}

struct On {
    book: Book,
    project: PathBuf,
    chat: SessionId,
    secrets: SessionSecrets,
    lessons: Vec<Lesson>,
    /// Commands that failed, and may only have been started in the wrong way.
    failed: Vec<Way>,
    /// Saved lessons whose fix was of use in this run.
    useful: Vec<String>,
    asked: bool,
}

impl Watch {
    pub(crate) fn off() -> Self {
        Self { on: None }
    }

    /// For a run of `session`. A sub-agent counts as the chat it works for.
    pub(crate) fn start(config: &crate::EngineConfig, session: SessionId) -> Self {
        let on = |lessons: &Lessons| {
            let book = Book::of(&lessons.memory, &config.working_dir)?;
            Some(On {
                lessons: book.read(),
                book,
                project: config.working_dir.clone(),
                chat: lessons.chat.unwrap_or(session),
                secrets: config.secrets.clone(),
                failed: Vec::new(),
                useful: Vec::new(),
                asked: false,
            })
        };
        Self {
            on: config.lessons.as_ref().and_then(on),
        }
    }

    /// A file of the project changed: what fails from now on may be the code.
    pub(crate) fn changed(&mut self) {
        if let Some(on) = &mut self.on {
            on.failed.clear();
        }
    }

    /// Takes in a command that came to its end, or was refused for a program
    /// that does not exist.
    pub(crate) fn saw(&mut self, command: &str, output: &str, is_error: bool, ran: bool) {
        if let Some(on) = &mut self.on {
            on.saw(command, output, is_error, ran);
        }
    }

    /// What to ask the user now: one question for a run.
    pub(crate) fn offer(&mut self) -> Option<Offer> {
        let on = self.on.as_mut().filter(|on| !on.asked)?;
        // Read again: a sub-agent of this chat counts too.
        on.lessons = on.book.read();
        let store = on.book.memory.root();
        let mut lessons = on.lessons.iter();
        let offer = lessons.find_map(|lesson| lesson.offer(on.chat, store))?;
        on.asked = true;
        Some(offer)
    }

    /// The user's answer. `Err` says why a yes could not be kept.
    pub(crate) fn answer(&mut self, offer: &Offer, answer: Answer) -> crate::Result<()> {
        let Some(on) = &mut self.on else {
            return Ok(());
        };
        if answer == Answer::Yes {
            on.book.memory.append(&offer.title, &offer.body)?;
        }
        let chat = on.chat;
        on.lessons = on.book.change(|lessons| {
            let it = lessons.iter_mut().find(|l| l.mistake == offer.mistake);
            let Some(lesson) = it else { return };
            match answer {
                Answer::Yes => {
                    lesson.state = State::Saved {
                        title: offer.title.clone(),
                        fix: offer.fix.clone(),
                        doubt: None,
                    }
                }
                Answer::No => lesson.state = State::Declined,
                Answer::None => {
                    let here = lesson.seen.iter_mut().filter(|seen| seen.chat == chat);
                    here.for_each(|seen| seen.asked = true);
                }
            }
        });
        Ok(())
    }
}

impl On {
    fn saw(&mut self, command: &str, output: &str, is_error: bool, ran: bool) {
        let ways = ways(command, &self.project);
        if ways.is_empty() {
            return;
        }
        let signs = signs(output);
        for sign in &signs {
            if let Some(way) = ways.iter().find(|way| sign.is_about(way)) {
                self.cannot_work(sign, way);
            }
        }
        if !signs.is_empty() || !ran {
            return;
        }
        let checks = |way: &Way| {
            let core: Vec<&str> = way.core.iter().map(String::as_str).collect();
            way.job() == "test" || segment_runs_build(&core)
        };
        // A test run behind a pipe or before a `;` is known by its summary.
        let summary = |code| verification_passed(command, output, code);
        let passed = match ways.iter().any(checks) {
            true => summary(is_error),
            false => !is_error,
        };
        if passed {
            let proven = summary(true);
            for way in &ways {
                if way.sure || proven && way.job() == "test" {
                    self.works(way);
                }
            }
        } else if let [way] = ways.as_slice() {
            if checks(way) && !self.failed.contains(way) && self.failed.len() < 8 {
                self.failed.push(way.clone());
            }
        }
    }

    /// Whether a command may stand in a lesson.
    fn is_clean(&self, text: &str) -> bool {
        self.secrets.clean_text(text).is_none() && crate::known_keys::hide_in_text(text).is_none()
    }

    fn cannot_work(&mut self, sign: &Sign, way: &Way) {
        let helper = way.helper.as_ref().filter(|helper| **helper == sign.name);
        let mistake = helper.cloned().unwrap_or_else(|| way.to_string());
        self.note(&mistake, sign.why, None);
        let fix_is =
            |lesson: &&Lesson| matches!(&lesson.state, State::Saved { fix, .. } if *fix == mistake);
        if let Some(lesson) = self.lessons.iter().find(fix_is) {
            self.not_so(lesson.mistake.clone());
        }
    }

    fn works(&mut self, way: &Way) {
        let text = way.to_string();
        let mut fixes: Vec<(String, Why, String)> = Vec::new();
        for lesson in &self.lessons {
            let open = lesson.seen.iter().any(|seen| seen.chat == self.chat);
            if matches!(lesson.state, State::Counting) && open && lesson.why != Why::Start {
                let helper = HELPERS.contains(&lesson.mistake.as_str());
                let parsed = self::ways(&lesson.mistake, &self.project);
                let fits = match parsed.first() {
                    _ if helper => way.helper.is_none(),
                    Some(mistake) => mistake.same_job(way) && lesson.mistake != text,
                    None => false,
                };
                let found = lesson
                    .seen
                    .iter()
                    .any(|s| s.chat == self.chat && s.fix.is_some());
                if fits && !(helper && found) {
                    let fix = if helper { String::new() } else { text.clone() };
                    fixes.push((lesson.mistake.clone(), lesson.why, fix));
                }
            }
        }
        // The same program on the same files, started in another way.
        for failed in &self.failed {
            let as_much = way.rest.is_empty() || way.rest == failed.rest;
            if failed.same_core(way) && as_much && failed.to_string() != text {
                fixes.push((failed.to_string(), Why::Start, text.clone()));
            }
        }
        for (mistake, why, fix) in fixes {
            self.note(&mistake, why, Some(fix));
        }
        self.failed.retain(|failed| !failed.same_core(way));
        let mut not_so = Vec::new();
        for lesson in &self.lessons {
            if lesson.mistake == text || way.helper.as_ref() == Some(&lesson.mistake) {
                not_so.push(lesson.mistake.clone());
            } else if let State::Saved { title, fix, .. } = &lesson.state {
                if *fix == text && !self.useful.contains(title) {
                    self.useful.push(title.clone());
                    self.book.memory.record_success(title);
                }
            }
        }
        not_so.into_iter().for_each(|mistake| self.not_so(mistake));
    }

    /// Counts the mistake for this chat, and keeps the fix when there is one.
    fn note(&mut self, mistake: &str, why: Why, fix: Option<String>) {
        if !self.is_clean(mistake) || !fix.as_deref().is_none_or(|fix| self.is_clean(fix)) {
            return;
        }
        let known = self.lessons.iter().find(|lesson| lesson.mistake == mistake);
        if let Some(lesson) = known {
            let seen = lesson.seen.iter().find(|seen| seen.chat == self.chat);
            let same = seen.is_some_and(|seen| fix.is_none() || seen.fix == fix);
            if same || lesson.state != State::Counting {
                return;
            }
        }
        let (chat, mistake) = (self.chat, mistake.to_string());
        self.lessons = self.book.change(|lessons| {
            let at = lessons.iter().position(|lesson| lesson.mistake == mistake);
            // The newest last: the oldest go first.
            let mut lesson = at.map(|at| lessons.remove(at)).unwrap_or(Lesson {
                mistake,
                why,
                seen: Vec::new(),
                state: State::Counting,
            });
            match lesson.seen.iter_mut().find(|seen| seen.chat == chat) {
                Some(seen) => seen.fix = fix.or(seen.fix.take()),
                None => lesson.seen.push(Seen {
                    chat,
                    at: teumi_types::Timestamp::now().to_rfc3339(),
                    fix,
                    asked: false,
                }),
            }
            lessons.push(lesson);
        });
    }

    /// What was taken for a mistake works, or the fix of one cannot any more. A
    /// count ends there. A fact that the user said yes to goes when a second
    /// chat finds the same: one may have run in an odd place.
    fn not_so(&mut self, mistake: String) {
        let chat = self.chat;
        let it = self.lessons.iter().find(|lesson| lesson.mistake == mistake);
        match it.map(|lesson| &lesson.state) {
            Some(State::Counting) => {}
            Some(State::Saved { title, doubt, .. }) => match doubt {
                Some(before) if *before == chat => return,
                Some(_) => {
                    if let Err(error) = self.book.memory.forget(title) {
                        tracing::warn!(%error, "a remembered fix that is no longer true stays");
                        return;
                    }
                    tracing::info!(%title, "a remembered fix is no longer true: forgotten");
                }
                None => {
                    self.lessons = self.book.change(|lessons| {
                        let states = lessons.iter_mut().filter(|l| l.mistake == mistake);
                        for state in states.map(|lesson| &mut lesson.state) {
                            if let State::Saved { doubt, .. } = state {
                                *doubt = Some(chat);
                            }
                        }
                    });
                    return;
                }
            },
            Some(State::Declined) | None => return,
        }
        self.lessons = self
            .book
            .change(|lessons| lessons.retain(|lesson| lesson.mistake != mistake));
    }
}

#[cfg(test)]
#[path = "lessons_tests.rs"]
mod tests;
