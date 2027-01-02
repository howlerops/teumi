//! The questions a run stops for, as a person would put them: what it wants
//! to do, and each answer as a sentence. The short labels
//! (`Decision::label`) stay on buttons.

use serde_json::Value;
use teumi_protocol::Decision;

fn field<'a>(args: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| args.get(name)?.as_str())
        .filter(|text| !text.is_empty())
}

/// A tool from an app connected over MCP: `mcp__github__create_issue` as
/// `github: create issue`.
fn plain_tool(tool: &str) -> String {
    match tool
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        Some((server, name)) => format!("{server}: {}", name.replace('_', " ")),
        None => tool.replace('_', " "),
    }
}

/// What the call wants to do, as a question.
pub fn ask_title(tool: &str, args: &Value) -> String {
    let path = field(args, &["path", "file_path"]);
    match (tool, path) {
        ("bash", _) => "Run this command?".into(),
        ("edit" | "edit_lines", Some(path)) => {
            format!("Change {}?", teumi_view::sanitize_display(path))
        }
        ("write", Some(path)) => format!("Write {}?", teumi_view::sanitize_display(path)),
        ("replace", _) => "Change this text in every matching file?".into(),
        ("webfetch", _) => "Open this page?".into(),
        ("web_search", _) => "Search the web for this?".into(),
        ("remember", _) => "Remember this?".into(),
        (teumi_view::SAVE_LESSON, _) => "Remember this for your next chats?".into(),
        (teumi_view::USE_SCREEN, _) => "Let Teumi see and use this computer's screen?".into(),
        ("delegate" | "task", _) => "Hand this over to a helper?".into(),
        _ => format!("Use {}?", teumi_view::sanitize_display(&plain_tool(tool))),
    }
}

/// What a session's yes to `tool` covers: `commands`, `edits`.
fn covers(tool: &str) -> String {
    match tool {
        "bash" => "commands".into(),
        "edit" | "edit_lines" => "edits".into(),
        "write" => "new files".into(),
        "replace" => "changes across files".into(),
        "webfetch" => "pages".into(),
        "web_search" => "web searches".into(),
        other => plain_tool(other),
    }
}

/// An answer as a sentence. `label` is the option's short label, which
/// names the commands a lasting yes covers.
pub fn answer_text(decision: Decision, tool: &str, label: &str) -> String {
    match decision {
        Decision::AllowOnce if tool == teumi_view::USE_SCREEN => "Yes, for this run".into(),
        Decision::AllowOnce if tool == teumi_view::SAVE_LESSON => "Yes, remember it".into(),
        Decision::Deny if tool == teumi_view::SAVE_LESSON => "No, and don't ask again".into(),
        Decision::AllowOnce => "Yes, this once".into(),
        Decision::AllowAll => "Yes to everything for the rest of this run".into(),
        Decision::AllowTool => {
            format!(
                "Yes, and don't ask again about {} this session",
                covers(tool)
            )
        }
        Decision::AllowCommand => format!("Yes, and {label}"),
        Decision::Deny => "No".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_question_names_what_it_touches() {
        assert_eq!(
            ask_title("bash", &json!({"command": "ls"})),
            "Run this command?"
        );
        assert_eq!(
            ask_title("edit", &json!({"path": "src/a.js"})),
            "Change src/a.js?"
        );
        assert_eq!(
            ask_title("mcp__github__create_issue", &json!({})),
            "Use github: create issue?"
        );
        assert_eq!(ask_title("edit", &json!({})), "Use edit?");
        assert_eq!(
            ask_title("use_screen", &json!({"with": "deskdive"})),
            "Let Teumi see and use this computer's screen?"
        );
    }

    #[test]
    fn an_answer_is_a_sentence() {
        let answer = |decision, label| answer_text(decision, "bash", label);
        assert_eq!(
            answer(Decision::AllowTool, ""),
            "Yes, and don't ask again about commands this session"
        );
        assert_eq!(
            answer(
                Decision::AllowCommand,
                "always allow npm install in this project"
            ),
            "Yes, and always allow npm install in this project"
        );
        assert_eq!(answer(Decision::Deny, "deny"), "No");
        assert_eq!(
            answer_text(Decision::AllowOnce, "use_screen", ""),
            "Yes, for this run"
        );
        let lesson = |decision| answer_text(decision, "save_lesson", "");
        assert_eq!(lesson(Decision::AllowOnce), "Yes, remember it");
        assert_eq!(lesson(Decision::Deny), "No, and don't ask again");
    }
}
