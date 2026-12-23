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

use crate::{brand, SessionId, ToolCall};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_FILES: usize = 100;
const MAX_FILE_BYTES: usize = 8 * 1024;
/// Memory a compiled pattern may take.
const MAX_PATTERN_BYTES: usize = 1 << 20;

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
    files: Option<String>,
    text: String,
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

/// The rule files of `dir` and `home`, the project's first, and what is wrong
/// with those that cannot be used.
pub fn list(dir: &Path, home: Option<&Path>) -> (Vec<Rule>, Vec<String>) {
    let project = brand::PROJECT_DIR_NAME;
    let mut roots: Vec<(PathBuf, String)> =
        vec![(dir.join(project).join("rules"), format!("{project}/rules"))];
    if let Some(home) = home {
        let personal = brand::data_dir(home).join("rules");
        if personal != roots[0].0 {
            roots.push((personal, "~/.teumi/rules".into()));
        }
    }
    let (mut rules, mut wrong) = (Vec::new(), Vec::new());
    for (root, label) in roots {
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
            crate::permissions::glob_match(f, path, true)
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
}
