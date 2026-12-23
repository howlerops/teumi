//! Rules the agent hears of only when it breaks them: `.teumi/rules/*.md` of
//! the project and `~/.teumi/rules/*.md` of the user. AGENTS.md is read with
//! every request; a rule here costs nothing until its `match` turns up in a
//! command, in the text of an edit or in the answer. The call is then refused
//! once with the rule's words, and the same call made again goes through:
//! a rule teaches, a deny under `[permissions]` forbids.
//!
//! ```text
//! ---
//! match: \.unwrap\(\)
//! on: edit
//! files: src/**/*.rs
//! ---
//! No unwrap outside tests: return the error with `?`.
//! ```

use crate::{brand, Engine, SessionId, ToolCall};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_FILES: usize = 100;
const MAX_FILE_BYTES: usize = 8 * 1024;
/// Memory a compiled pattern may take.
const MAX_PATTERN_BYTES: usize = 1 << 20;
/// Room for a drafted rule (and for thinking about it).
const DRAFT_MAX_OUTPUT_TOKENS: u32 = 2_000;
/// The user's own rules, as shown.
pub const PERSONAL: &str = "~/.teumi/rules";

/// A rule's file name, at most.
const MAX_NAME_CHARS: usize = 40;
/// Files looked through for what a rule would catch today, and their size.
const MAX_LOOKED_AT: usize = 5_000;
const MAX_LOOKED_AT_BYTES: u64 = 512 * 1024;
/// Places named of those found.
const PLACES: usize = 3;

/// What makes a rule's file out of the user's words (`/rules <words>`).
const DRAFT_ASK: &str = "You turn a rule in a developer's words into a rule file for the coding \
     agent Teumi. The agent hears the rule only when a regular expression finds that it broke \
     it, so the expression decides. Reply with the file and nothing else:\n\
     name: two to four words in kebab-case\n\
     on: edit | command | answer\n\
     files: globs with commas between them, such as src/**/*.rs, *.ts\n\
     match: the regular expression\n\
     breaks: one line that breaks the rule\n\
     keeps: one line, close to it, that keeps the rule\n\
     ---\n\
     The rule in one or two sentences, in the developer's own words where they fit, with what \
     to do instead.\n\n\
     `on: edit` looks at the text an edit adds to a file, `command` at a shell command, \
     `answer` at what the agent says at the end. `files` is for `edit` only; leave the line out \
     when the rule is about every file, and use the kinds of files this project has. The \
     expression is one line of Rust's regex syntax: no look-around, no back-references, no \
     quotes around it. `^` and `$` are line ends. Make it catch what breaks the rule and as \
     little else as you can. When no expression can tell, reply with one line instead:\n\
     cannot: why, in a few words";

/// What a rule looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    /// The text an edit puts into a file (the default).
    Edit,
    /// A bash command.
    Command,
    /// The agent's answer.
    Answer,
}

impl On {
    pub fn label(self) -> &'static str {
        match self {
            On::Edit => "edit",
            On::Command => "command",
            On::Answer => "answer",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Rule {
    /// Where it is, as shown: `.teumi/rules/unwrap.md`.
    pub source: String,
    pub on: On,
    pattern: Regex,
    /// The files an edit rule is about; `None` = all of them.
    pub files: Option<String>,
    pub text: String,
}

/// A rule that is not saved yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    /// Its file's name, without `.md`.
    pub name: String,
    /// `edit`, `command` or `answer`.
    pub on: String,
    pub pattern: String,
    pub files: Option<String>,
    pub text: String,
    /// A line that breaks it.
    pub breaks: String,
}

impl Draft {
    /// The file as it is saved.
    fn file(&self) -> String {
        let pattern = &self.pattern;
        // A file's value loses the space and the quotes around it.
        let bare = pattern.trim() == pattern && !pattern.starts_with(['"', '\'']);
        let quote = if bare { "" } else { "\"" };
        let mut out = format!("---\nmatch: {quote}{pattern}{quote}\non: {}\n", self.on);
        if let Some(files) = &self.files {
            out.push_str(&format!("files: {files}\n"));
        }
        out.push_str(&format!("---\n{}\n", self.text.trim()));
        out
    }

    /// The rule it makes, or why it makes none.
    pub fn rule(&self) -> Result<Rule, String> {
        let one_line = |text: &str| !text.contains(['\n', '\r']);
        if !one_line(&self.pattern) || !self.files.as_deref().is_none_or(one_line) {
            return Err("`match` and `files` are one line each".into());
        }
        let rule = parse(format!("{}.md", self.name), &self.file())?;
        if rule.pattern.is_match("") {
            return Err("the expression matches everything".into());
        }
        Ok(rule)
    }
}

/// The draft in a model's reply, tried on its own examples.
fn read_draft(reply: &str) -> Result<Draft, String> {
    let fence = |line: &&str| !line.trim_start().starts_with("```");
    let reply: String = reply
        .lines()
        .filter(fence)
        .fold(String::new(), |mut all, l| {
            all.push_str(l);
            all.push('\n');
            all
        });
    let reply = reply.trim();
    let reply = reply.strip_prefix("---").unwrap_or(reply).trim_start();
    let (front, body) = crate::skills::split_frontmatter(&format!("---\n{reply}"));
    let field = |key: &str| crate::skills::frontmatter_field(&front, key);
    let need = |key: &str| field(key).ok_or(format!("there is no `{key}:` line"));
    let draft = Draft {
        name: file_name(&need("name")?),
        on: field("on").unwrap_or_else(|| On::Edit.label().into()),
        pattern: need("match")?,
        files: field("files").filter(|_| field("on").is_none_or(|on| on == "edit")),
        text: body.trim().to_string(),
        breaks: need("breaks")?,
    };
    let rule = draft.rule()?;
    let keeps = need("keeps")?;
    if !rule.pattern.is_match(&draft.breaks) {
        return Err(format!("the expression does not find `{}`", draft.breaks));
    }
    if rule.pattern.is_match(&keeps) {
        return Err(format!("the expression also finds `{keeps}`"));
    }
    Ok(draft)
}

/// `No Unwrap!` as `no-unwrap`.
fn file_name(name: &str) -> String {
    let words: Vec<String> = name
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect();
    let mut name = words.join("-");
    name.truncate(MAX_NAME_CHARS);
    match name.trim_end_matches('-') {
        "" => "rule".into(),
        name => name.into(),
    }
}

impl Engine {
    /// A rule out of the user's `words`, or a new form of `old`. It is tried
    /// on an example of the model's own first, and asked for once more when
    /// it fails that. The error is for the user.
    pub async fn draft_rule(
        &self,
        session: Option<SessionId>,
        words: &str,
        old: Option<&Rule>,
    ) -> Result<Draft, String> {
        let kinds = kinds_of_files(&self.config.working_dir).await;
        let mut ask = format!("The rule: {}\n", words.trim());
        if let Some(old) = old {
            ask.push_str(&format!(
                "\nIt replaces this one, `{}`:\non: {}\nfiles: {}\nmatch: {}\n---\n{}\n",
                old.name(),
                old.on.label(),
                old.files.as_deref().unwrap_or("every file"),
                old.pattern(),
                old.text
            ));
        }
        if !kinds.is_empty() {
            ask.push_str(&format!("\nFiles in this project: {kinds}\n"));
        }
        let mut wrong = String::new();
        for _ in 0..2 {
            let input = format!("{ask}{wrong}");
            let (reply, model, usage) = self
                .ask_once(DRAFT_ASK, &input, DRAFT_MAX_OUTPUT_TOKENS)
                .await
                .map_err(|e| e.to_string())?;
            if let Some(session) = session {
                let logged = self.log_side_usage(session, "rules", &model, usage).await;
                logged.map_err(|e| e.to_string())?;
            }
            if let Some(why) = reply.trim().strip_prefix("cannot:") {
                return Err(format!(
                    "no pattern can catch that ({}). A line in AGENTS.md is for such rules",
                    why.trim().trim_end_matches('.')
                ));
            }
            match read_draft(&reply) {
                Ok(draft) => return Ok(draft),
                Err(why) => wrong = format!("\nYour last reply was:\n{reply}\n\nWrong: {why}.\n"),
            }
        }
        let why = wrong.rsplit("Wrong: ").next().unwrap_or_default().trim();
        Err(format!("no working pattern came of that: {why}"))
    }
}

/// `.rs 40, .toml 6`: what `dir` has most of.
async fn kinds_of_files(dir: &Path) -> String {
    let mut kinds: HashMap<String, usize> = HashMap::new();
    for path in tracked(dir).await {
        if let Some(end) = path.extension() {
            *kinds.entry(end.to_string_lossy().to_string()).or_default() += 1;
        }
    }
    let mut kinds: Vec<(String, usize)> = kinds.into_iter().collect();
    kinds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let kinds = kinds.iter().take(6).map(|(end, n)| format!(".{end} {n}"));
    kinds.collect::<Vec<_>>().join(", ")
}

/// The files git knows in `dir`; none without git.
async fn tracked(dir: &Path) -> Vec<PathBuf> {
    let listed = tokio::process::Command::new("git")
        .args(["-c", "core.fsmonitor=false", "ls-files", "-z"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let Ok(out) = listed else { return Vec::new() };
    let names = out
        .stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty());
    names
        .map(|name| PathBuf::from(String::from_utf8_lossy(name).to_string()))
        .collect()
}

/// `14 places, such as src/a.rs:3 and src/b.rs:9`: where the code of `dir`
/// breaks an edit rule today. Empty for the other kinds and when none does.
pub async fn found(rule: &Rule, dir: &Path) -> String {
    if rule.on != On::Edit {
        return String::new();
    }
    let files = tracked(dir).await;
    let (rule, dir) = (rule.clone(), dir.to_path_buf());
    let looked = tokio::task::spawn_blocking(move || {
        let (mut count, mut places) = (0, Vec::new());
        for file in files.into_iter().take(MAX_LOOKED_AT) {
            let shown = file.to_string_lossy();
            let path = dir.join(&file);
            let plain = std::fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_LOOKED_AT_BYTES);
            if !plain || !rule.is_about(&shown, &dir) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for hit in rule.pattern.find_iter(&text) {
                count += 1;
                if places.len() < PLACES {
                    let line = text[..hit.start()].matches('\n').count() + 1;
                    places.push(format!("{shown}:{line}"));
                }
            }
        }
        (count, places)
    });
    let (count, places) = looked.await.unwrap_or_default();
    match count {
        0 => String::new(),
        1 => format!("1 place, {}", places[0]),
        n => format!("{n} places, such as {}", places.join(", ")),
    }
}

/// Write `draft` as a rule of the project in `dir` or, `personal`, of the
/// user, and give the source it has then. A rule it replaces keeps its file.
pub fn save(
    dir: &Path,
    home: Option<&Path>,
    draft: &Draft,
    personal: bool,
    replaces: Option<&str>,
) -> Result<String, String> {
    draft.rule()?;
    let roots = roots(dir, home);
    if let Some(source) = replaces {
        let path = path_of(&roots, source)?;
        std::fs::write(&path, draft.file()).map_err(|e| format!("{source}: {e}"))?;
        return Ok(source.to_string());
    }
    let label = if personal { PERSONAL } else { &roots[0].1 };
    let (root, label) = roots
        .iter()
        .find(|(_, known)| known == label)
        .ok_or("there is no home folder to keep it in")?;
    std::fs::create_dir_all(root).map_err(|e| format!("{label}: {e}"))?;
    // A cloned project's folder may be a link to somewhere else.
    if !personal && !inside(root, dir) {
        return Err(format!("{label} leads out of the project"));
    }
    let name = file_name(&draft.name);
    let names = (1..).map(|n| match n {
        1 => format!("{name}.md"),
        n => format!("{name}-{n}.md"),
    });
    for file in names.take(MAX_FILES) {
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join(&file));
        match made {
            Ok(mut made) => {
                use std::io::Write;
                made.write_all(draft.file().as_bytes())
                    .map_err(|e| format!("{label}/{file}: {e}"))?;
                return Ok(format!("{label}/{file}"));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{label}/{file}: {e}")),
        }
    }
    Err(format!("{label} is full"))
}

/// Delete the rule file `source` names.
pub fn remove(dir: &Path, home: Option<&Path>, source: &str) -> Result<(), String> {
    let path = path_of(&roots(dir, home), source)?;
    std::fs::remove_file(path).map_err(|e| format!("{source}: {e}"))
}

fn inside(path: &Path, dir: &Path) -> bool {
    match (std::fs::canonicalize(path), std::fs::canonicalize(dir)) {
        (Ok(path), Ok(dir)) => path.starts_with(dir),
        _ => false,
    }
}

/// The file of a source as [`list`] gives it, and of nothing else.
fn path_of(roots: &[(PathBuf, String)], source: &str) -> Result<PathBuf, String> {
    let known = source.rsplit_once('/').and_then(|(label, file)| {
        let (root, _) = roots.iter().find(|(_, known)| known == label)?;
        let path = root.join(file);
        let is = file.ends_with(".md") && path.is_file() && inside(&path, root);
        is.then_some(path)
    });
    known.ok_or_else(|| format!("there is no rule {source}"))
}
/// What was said in the current run of each session.
static SAID: Mutex<Option<HashMap<SessionId, HashSet<String>>>> = Mutex::new(None);

/// A run starts: every rule may speak again.
pub(crate) fn start(session: SessionId) {
    if let Ok(mut said) = SAID.lock() {
        said.get_or_insert_default().remove(&session);
    }
}

/// Whether `rule` has not spoken in this run yet; it has now.
fn first(session: SessionId, rule: &Rule) -> bool {
    SAID.lock().is_ok_and(|mut said| {
        let of_run = said.get_or_insert_default().entry(session).or_default();
        of_run.insert(rule.source.clone())
    })
}

/// The folders rules are in, and the words for them; the project's first.
fn roots(dir: &Path, home: Option<&Path>) -> Vec<(PathBuf, String)> {
    let project = brand::PROJECT_DIR_NAME;
    let mut roots: Vec<(PathBuf, String)> =
        vec![(dir.join(project).join("rules"), format!("{project}/rules"))];
    if let Some(home) = home {
        let personal = brand::data_dir(home).join("rules");
        if personal != roots[0].0 {
            roots.push((personal, PERSONAL.into()));
        }
    }
    roots
}

/// The rule files of `dir` and `home`, the project's first, and what is wrong
/// with those that cannot be used.
pub fn list(dir: &Path, home: Option<&Path>) -> (Vec<Rule>, Vec<String>) {
    let (mut rules, mut wrong) = (Vec::new(), Vec::new());
    for (root, label) in roots(dir, home) {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "md"))
            .collect();
        paths.sort();
        for path in paths.into_iter().take(MAX_FILES) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let source = format!("{label}/{name}");
            let Some(text) = crate::context::read_capped_file(&path, &root, MAX_FILE_BYTES) else {
                wrong.push(format!("{source}: cannot be read"));
                continue;
            };
            match parse(source.clone(), &text) {
                Ok(rule) => rules.push(rule),
                Err(why) => wrong.push(format!("{source}: {why}")),
            }
        }
    }
    (rules, wrong)
}

fn parse(source: String, text: &str) -> Result<Rule, String> {
    let (front, body) = crate::skills::split_frontmatter(text);
    let field = |key: &str| crate::skills::frontmatter_field(&front, key);
    let pattern = field("match").ok_or("no `match:` with a regular expression")?;
    let pattern = regex::RegexBuilder::new(&pattern)
        .multi_line(true)
        .size_limit(MAX_PATTERN_BYTES)
        .build()
        .map_err(|e| {
            let said = e.to_string();
            format!("`match:` {}", said.lines().last().unwrap_or_default())
        })?;
    let on = match field("on").as_deref() {
        None | Some("edit") => On::Edit,
        Some("command") => On::Command,
        Some("answer") => On::Answer,
        Some(other) => return Err(format!("`on: {other}` is not edit, command or answer")),
    };
    let text = body.trim().to_string();
    if text.is_empty() {
        return Err("no words under the ---".into());
    }
    Ok(Rule {
        source,
        on,
        pattern,
        files: field("files"),
        text,
    })
}

impl Rule {
    /// Its file's name, without `.md`.
    pub fn name(&self) -> &str {
        let file = self.source.rsplit('/').next().unwrap_or_default();
        file.trim_end_matches(".md")
    }

    pub fn pattern(&self) -> &str {
        self.pattern.as_str()
    }

    fn is_about(&self, path: &str, dir: &Path) -> bool {
        let Some(files) = &self.files else {
            return true;
        };
        let path = Path::new(path);
        let path = path.strip_prefix(dir).unwrap_or(path).to_string_lossy();
        let path = path.trim_start_matches("./");
        let name = path.rsplit('/').next().unwrap_or_default();
        files.split([',', ' ']).filter(|f| !f.is_empty()).any(|f| {
            let path = if f.contains('/') { path } else { name };
            // `src/**/*.rs` is about `src/a.rs` too.
            crate::permissions::glob_match(f, path, true)
                || crate::permissions::glob_match(&f.replace("**/", ""), path, true)
        })
    }

    /// Whether `call` puts something there that the rule is about.
    fn is_broken_by(&self, call: &ToolCall, dir: &Path) -> bool {
        let arg = |key: &str| call.arguments.get(key).and_then(|v| v.as_str());
        match self.on {
            On::Answer => false,
            On::Command => {
                call.name == "bash" && arg("command").is_some_and(|c| self.pattern.is_match(c))
            }
            On::Edit => {
                let new = ["new_string", "content", "new_text", "replacement"];
                let Some(new) = new.into_iter().find_map(arg) else {
                    return false;
                };
                // What the edit found there is not its doing.
                let had = arg("old_string").map_or(0, |old| self.pattern.find_iter(old).count());
                self.pattern.find_iter(new).count() > had
                    && arg("path").is_none_or(|path| self.is_about(path, dir))
            }
        }
    }
}

/// Why `call` is not made: the rules it breaks that have not spoken yet.
pub(crate) fn refuse(
    session: SessionId,
    call: &ToolCall,
    dir: &Path,
    home: Option<&Path>,
) -> Option<String> {
    if !matches!(call.name.as_str(), "bash" | "write" | "replace") && !call.name.starts_with("edit")
    {
        return None;
    }
    let (rules, _) = list(dir, home);
    let broken: Vec<&Rule> = rules
        .iter()
        .filter(|rule| rule.is_broken_by(call, dir) && first(session, rule))
        .collect();
    (!broken.is_empty()).then(|| {
        format!(
            "Not done: it breaks a rule here.\n{}\nDo it in a way that keeps the rule. Where the \
             rule plainly does not fit, make the same call again and say why in your answer.",
            words(&broken)
        )
    })
}

/// What the agent gets to hear about an answer that breaks a rule.
pub(crate) fn answer(
    session: SessionId,
    answer: &str,
    dir: &Path,
    home: Option<&Path>,
) -> Option<String> {
    let (rules, _) = list(dir, home);
    let broken: Vec<&Rule> = rules
        .iter()
        .filter(|rule| rule.on == On::Answer && rule.pattern.is_match(answer))
        .filter(|rule| first(session, rule))
        .collect();
    (!broken.is_empty()).then(|| {
        format!(
            "[rule check] Your answer breaks a rule here.\n{}\nGive the whole answer again so that \
             it keeps the rule, without a word about this message.",
            words(&broken)
        )
    })
}

fn words(rules: &[&Rule]) -> String {
    let one = |rule: &&Rule| format!("\n{}:\n{}\n", rule.source, rule.text);
    rules.iter().map(one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments,
        }
    }

    fn write(root: &Path, file: &str, text: &str) {
        let dir = root.join(".teumi/rules");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), text).unwrap();
    }

    #[test]
    fn a_broken_rule_speaks_once_a_run() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (dir, home) = (repo.path(), home.path());
        write(
            dir,
            "unwrap.md",
            "---\nmatch: \\.unwrap\\(\\)\nfiles: src/**/*.rs, *.txt\n---\nReturn the error.\n",
        );
        write(
            home,
            "force.md",
            "---\nmatch: \"push .*--force\\b\"\non: command\n---\nNever force.\n",
        );
        let session = uuid::Uuid::new_v4();
        let ask = |call: ToolCall| refuse(session, &call, dir, Some(home));
        let edit = |path: &str, old: &str, new: &str| {
            let arguments = json!({"path": path, "old_string": old, "new_string": new});
            call("edit", arguments)
        };
        assert_eq!(ask(edit("tests/a.rs", "x", "x.unwrap()")), None);
        assert_eq!(
            ask(edit("src/a/b.rs", "x.unwrap()", "y.unwrap()")),
            None,
            "it was there before"
        );
        let absolute = dir.join("src/a/b.rs").to_string_lossy().to_string();
        let said = ask(edit(&absolute, "x", "x.unwrap()")).unwrap();
        assert!(said.contains(".teumi/rules/unwrap.md:\nReturn the error."));
        assert_eq!(ask(edit("src/a/b.rs", "x", "x.unwrap()")), None, "again");
        start(session);
        let text = json!({"path": "docs/notes.txt", "content": "a.unwrap()"});
        assert!(ask(call("write", text)).is_some());

        let push = || {
            call(
                "bash",
                json!({"command": "git push -f || git push --force"}),
            )
        };
        assert!(ask(push()).unwrap().contains("~/.teumi/rules/force.md"));
        assert_eq!(ask(push()), None);
        assert_eq!(
            ask(call("read", json!({"path": "git push --force"}))),
            None,
            "it changes nothing"
        );
    }

    #[test]
    fn a_rule_that_cannot_be_used_says_why() {
        let repo = tempfile::tempdir().unwrap();
        write(repo.path(), "a.md", "no frontmatter");
        write(repo.path(), "b.md", "---\nmatch: (\n---\nx");
        write(repo.path(), "c.md", "---\nmatch: x\non: reply\n---\nx");
        write(repo.path(), "d.md", "---\nmatch: x\n---\n");
        let (rules, wrong) = list(repo.path(), None);
        assert!(rules.is_empty());
        assert_eq!(wrong.len(), 4, "{wrong:?}");
        assert!(wrong[0].contains("a.md: no `match:`"));
        assert!(wrong[1].contains("unclosed group"), "{wrong:?}");
        assert!(wrong[2].contains("on: reply"));
    }

    const REPLY: &str = "```\nname: No Unwrap\non: edit\nfiles: src/**/*.rs\n\
         match: \\.unwrap\\(\\)\nbreaks: let a = b.unwrap();\nkeeps: let a = b?;\n---\n\
         No unwrap: return the error.\n```";

    #[test]
    fn a_draft_is_tried_on_its_own_examples() {
        let draft = read_draft(REPLY).unwrap();
        assert_eq!(draft.name, "no-unwrap");
        assert_eq!(draft.pattern, r"\.unwrap\(\)");
        assert_eq!(draft.files.as_deref(), Some("src/**/*.rs"));
        assert_eq!(draft.text, "No unwrap: return the error.");
        assert_eq!(read_draft(&REPLY.replace("```", "")).unwrap(), draft);
        for (from, to, why) in [
            ("b.unwrap()", "b.expect()", "does not find"),
            ("= b?;", "= c.unwrap();", "also finds"),
            ("match: ", "match: (", "unclosed"),
            (r"match: \.unwrap\(\)", "match: .*", "everything"),
            ("on: edit", "on: save", "on: save"),
            ("breaks:", "broken:", "no `breaks:`"),
        ] {
            let error = read_draft(&REPLY.replace(from, to)).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn rules_are_saved_changed_and_removed() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (dir, home) = (repo.path(), Some(home.path()));
        let mut draft = read_draft(REPLY).unwrap();
        // What a file would lose comes back the same.
        draft.pattern = "\"x\" ".into();
        let mine = save(dir, home, &draft, true, None).unwrap();
        assert_eq!(mine, "~/.teumi/rules/no-unwrap.md");
        let first = save(dir, home, &draft, false, None).unwrap();
        let second = save(dir, home, &draft, false, None).unwrap();
        assert_eq!(second, ".teumi/rules/no-unwrap-2.md");
        let (rules, wrong) = list(dir, home);
        assert_eq!((rules.len(), wrong.len()), (3, 0));
        assert!(rules.iter().all(|rule| rule.pattern() == "\"x\" "));
        draft.text = "Changed.".into();
        assert_eq!(save(dir, home, &draft, true, Some(&first)).unwrap(), first);
        let (rules, _) = list(dir, home);
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules.iter().filter(|rule| rule.text == "Changed.").count(),
            1
        );
        remove(dir, home, &mine).unwrap();
        assert_eq!(list(dir, home).0.len(), 2);
        std::fs::write(dir.join("README.md"), "x").unwrap();
        for other in [
            "README.md",
            ".teumi/rules/../../README.md",
            "/etc/passwd",
            &mine,
        ] {
            assert!(remove(dir, home, other).is_err(), "{other}");
        }
        assert!(dir.join("README.md").exists());
    }

    #[tokio::test]
    async fn what_a_rule_would_catch_today_is_counted() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "a\nb.unwrap();\nc.unwrap();\n").unwrap();
        std::fs::write(dir.join("b.rs"), "b.unwrap();\n").unwrap();
        let rule = read_draft(REPLY).unwrap().rule().unwrap();
        assert_eq!(found(&rule, dir).await, "", "no git");
        for args in [["init", "-q"], ["add", "."]] {
            let mut git = std::process::Command::new("git");
            assert!(git.args(args).current_dir(dir).status().unwrap().success());
        }
        assert_eq!(kinds_of_files(dir).await, ".rs 2");
        let said = found(&rule, dir).await;
        assert_eq!(said, "2 places, such as src/a.rs:2, src/a.rs:3");
    }
}
