//! What an ACP client is told of a tool call: a title, a kind, the arguments
//! and the file. The same for the step and for the question about it, so the
//! two never disagree.
//!
//! The client may keep what it gets, so it is cleaned as a saved step is
//! ([`SessionSecrets`]), and of keys that stand in a command as well
//! ([`known_keys`]): before anything is cut, since half a key is not known
//! as one any more.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use teumi_core::instruction_guard::By;
use teumi_core::instructions::ProposedWrite;
use teumi_core::known_keys;
use teumi_core::secrets::SessionSecrets;
use teumi_core::ToolCall;

/// The most characters of one text in the arguments. A file's content is
/// longer now and then; a command is not.
const TEXT_MAX: usize = 16 * 1024;
/// Arguments that are longer than this as JSON are left out.
const INPUT_MAX: usize = 128 * 1024;

/// One tool call, as the client is told of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    title: String,
    kind: &'static str,
    input: Option<Value>,
    path: Option<PathBuf>,
}

impl Step {
    /// A step with nothing to it but its title.
    pub fn plain(title: String, kind: &'static str) -> Self {
        Self {
            title,
            kind,
            input: None,
            path: None,
        }
    }

    /// The step as one of a sub-agent.
    pub fn by(mut self, agent: &str) -> Self {
        self.title = format!("[{agent}] {}", self.title);
        self
    }

    /// The step as one on `path`: a sub-agent may work in a copy.
    pub fn on(mut self, path: &Path) -> Self {
        self.path = Some(path.to_path_buf());
        self
    }

    /// Its fields of an ACP `ToolCall` or `ToolCallUpdate`.
    pub fn put_into(&self, call: &mut Value) {
        call["title"] = json!(self.title);
        call["kind"] = json!(self.kind);
        if let Some(input) = &self.input {
            call["rawInput"] = input.clone();
        }
        if let Some(path) = &self.path {
            call["locations"] = json!([{"path": path}]);
        }
    }
}

/// Makes the steps of one session.
#[derive(Clone, Default)]
pub struct Steps {
    pub secrets: SessionSecrets,
    pub cwd: PathBuf,
}

impl Steps {
    pub fn of(engine: &teumi_core::Engine) -> Self {
        Self {
            secrets: engine.config.secrets.clone(),
            cwd: engine.config.working_dir.clone(),
        }
    }

    /// `text` without a key.
    pub fn clean(&self, text: &str) -> String {
        let clean = self.secrets.clean_text(text);
        let known = known_keys::hide_in_text(clean.as_deref().unwrap_or(text));
        known.or(clean).unwrap_or_else(|| text.to_string())
    }

    /// The step for a change that `call` made to an instruction file without a
    /// file tool, and that waits for a yes.
    pub fn instruction_change(&self, write: &ProposedWrite, call: &ToolCall) -> Step {
        let (does, kind) = match (&write.before, &write.after) {
            (_, None) => ("Delete", "delete"),
            (None, _) => ("Write", "edit"),
            _ => ("Edit", "edit"),
        };
        // Of a call that has nothing to do with it, the arguments would mislead.
        let input = (write.by == Some(By::Command))
            .then(|| self.step(&call.name, Some(&call.arguments)).input)
            .flatten();
        Step {
            title: self.clean(&format!("{does} {}", write.file)),
            kind,
            input,
            path: Some(write.path.clone()),
        }
    }

    /// The step for a call of `name` that the model still writes: what it is
    /// about shows once it is written.
    pub fn being_written(&self, name: &str) -> Step {
        let title = match name {
            "bash" => "Write a command".into(),
            "write" => "Write a file".into(),
            "edit" | "edit_lines" | "replace" => "Change a file".into(),
            _ => teumi_view::steps::step_title(name, &json!({})),
        };
        Step::plain(title, kind(name))
    }

    /// The step for a call of `name`. Without arguments (an older peer) the
    /// name is all there is.
    pub fn step(&self, name: &str, args: Option<&Value>) -> Step {
        let kind = kind(name);
        let Some(args) = args else {
            return Step::plain(name.to_string(), kind);
        };
        let mut args = args.clone();
        self.secrets.clean_value(&mut args);
        known_keys::hide_in_value(&mut args);
        let title = teumi_view::steps::step_title(name, &args);
        let path = matches!(kind, "read" | "edit")
            .then(|| args.get("path").or_else(|| args.get("file_path")))
            .flatten()
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(|path| self.cwd.join(Path::new(path)));
        shorten(&mut args);
        let fits = args.is_object() && args.to_string().len() <= INPUT_MAX;
        Step {
            title,
            kind,
            input: fits.then_some(args),
            path,
        }
    }
}

/// The ACP `ToolKind` of a tool.
fn kind(name: &str) -> &'static str {
    match name {
        "bash" | "verify" | "diagnostics" | "interact" => "execute",
        "read" | "read_minified" => "read",
        "edit" | "edit_lines" | "write" | "replace" => "edit",
        "grep" | "glob" | "explore" | "memory_search" | "tool_search" => "search",
        "webfetch" | "web_search" => "fetch",
        "plan" | "delegate" => "think",
        _ => "other",
    }
}

/// Every text in `value` at most [`TEXT_MAX`] long, with the number of
/// characters left out behind it, and with no character that would hide or
/// turn around a part of it on the screen.
fn shorten(value: &mut Value) {
    match value {
        Value::String(text) => {
            let odd = |c: char| c != '\n' && c != '\t' && c.is_control();
            if !text.is_ascii() || text.contains(odd) {
                let lines = text.split('\n').map(|line| {
                    let parts = line.split('\t').map(teumi_view::sanitize_display);
                    parts.collect::<Vec<_>>().join("\t")
                });
                *text = lines.collect::<Vec<_>>().join("\n");
            }
            if let Some((at, _)) = text.char_indices().nth(TEXT_MAX) {
                let more = text[at..].chars().count();
                text.truncate(at);
                text.push_str(&format!(" [+{more} chars]"));
            }
        }
        Value::Array(items) => items.iter_mut().for_each(shorten),
        Value::Object(map) => map.values_mut().for_each(shorten),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(steps: &Steps, name: &str, args: Value) -> Value {
        let mut call = json!({});
        steps.step(name, Some(&args)).put_into(&mut call);
        call
    }

    #[test]
    fn a_call_is_told_with_its_command_or_its_file() {
        let steps = Steps {
            cwd: "/work/a".into(),
            ..Steps::default()
        };
        assert_eq!(
            shown(&steps, "bash", json!({"command": "cargo test"})),
            json!({"title": "cargo test", "kind": "execute", "rawInput": {"command": "cargo test"}})
        );
        let read = shown(&steps, "read", json!({"path": "src/a.rs"}));
        assert_eq!(read["title"], "Read src/a.rs");
        assert_eq!(read["locations"], json!([{"path": "/work/a/src/a.rs"}]));
        let write = shown(&steps, "write", json!({"path": "/b.md", "content": "x"}));
        assert_eq!(
            (&write["kind"], &write["locations"][0]["path"]),
            (&json!("edit"), &json!("/b.md"))
        );
        assert_eq!(shown(&steps, "mcp__notes__add", json!({}))["kind"], "other");
    }

    /// A key at the place where a title is cut: cut first, its start would
    /// be shown.
    #[test]
    fn a_key_is_gone_from_every_field_wherever_it_stands() {
        let steps = Steps::default();
        steps.secrets.set("DEPLOY", "hunter2-hunter2").unwrap();
        let key = format!("sk-ant-{}", "FAKE0fake1".repeat(4));
        for before in [0, 150, 180, 190, 195] {
            let command = format!("echo {} {key} hunter2-hunter2", "a".repeat(before));
            let call = shown(&steps, "bash", json!({"command": command})).to_string();
            for part in ["sk-ant", "FAKE", "hunter2"] {
                assert!(!call.contains(part), "{before}: {call}");
            }
            assert!(call.contains("[hidden key] [secret DEPLOY]"), "{call}");
        }
    }

    #[test]
    fn long_arguments_are_cut_and_say_so() {
        let long = "\u{e4}".repeat(TEXT_MAX + 7);
        let steps = Steps::default();
        let args = json!({"path": "a", "content": long});
        let content = shown(&steps, "write", args)["rawInput"]["content"].clone();
        assert!(content.as_str().unwrap().ends_with("\u{e4} [+7 chars]"));
        let many = json!({"items": vec!["a".repeat(TEXT_MAX); 9]});
        let call = shown(&steps, "mcp__a__b", many);
        assert!(call.get("rawInput").is_none());
        assert!(call["title"].as_str().unwrap().starts_with("a b {"));
        let lines = json!({"command": "a\n\tb\u{202e}\u{1b}[2K"});
        let call = shown(&steps, "bash", lines);
        assert_eq!(call["rawInput"]["command"], "a\n\tb??[2K");
    }
}
