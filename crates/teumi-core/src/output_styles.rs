//! Output styles: how the agent talks while it works (`/style`). A style is
//! an agent file without the agent: markdown with a name and a description,
//! whose body is added to the system prompt of the session's own runs. The
//! tools, the model and the permissions stay as they are.
//!
//! Lookup, lowest to highest: the built-ins, the user's
//! `~/.claude/output-styles/*.md` and `~/.teumi/output-styles/*.md`, then
//! the project's `.claude/output-styles` and `.teumi/output-styles`. Claude
//! Code's files work unchanged.

use crate::brand;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
pub use teumi_types::style_name;

const MAX_STYLE_FILE_BYTES: usize = 16 * 1024;
const MAX_STYLE_FILES: usize = 64;

pub const SOURCE_BUILTIN: &str = "built-in";

/// The name that means "no style" (`/style default`).
pub const DEFAULT_STYLE: &str = "default";

/// One style.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputStyle {
    /// Trimmed, in lower case, with spaces as dashes: what `/style` takes.
    pub name: String,
    pub description: String,
    /// What the system prompt gains.
    pub instructions: String,
    pub source: String,
}

impl OutputStyle {
    /// The system prompt section.
    pub fn section(&self) -> String {
        format!(
            "## Output style: {}\n{}",
            self.name,
            self.instructions.trim()
        )
    }
}

/// The styles that ship with the binary.
pub fn builtin_styles() -> Vec<OutputStyle> {
    let style = |name: &str, description: &str, instructions: &str| OutputStyle {
        name: name.to_string(),
        description: description.to_string(),
        instructions: instructions.to_string(),
        source: SOURCE_BUILTIN.to_string(),
    };
    vec![
        style(
            "concise",
            "Result first, in as few words as possible.",
            "Say as little as the user needs. Lead with the result. No preamble, no recap of the \
             request, no list of steps already visible in the tool calls. Answer a question in \
             one or two sentences unless the user asks for more. Keep every warning, failure and \
             open question.",
        ),
        style(
            "explanatory",
            "Explains the choices and the codebase's patterns while working.",
            "While you work, teach. Before and after a change that involved a real choice, add a \
             short note headed `Insight:` with two or three points: why this approach over the \
             alternative, and which pattern of this codebase it follows. Prefer points specific \
             to this code over general programming advice. Keep the notes in the conversation, \
             never in the code.",
        ),
        style(
            "learning",
            "Leaves small, meaningful pieces for you to write.",
            "Work with the user as a pair who is learning this codebase. For a piece of 2 to 10 \
             lines that holds a real decision (business logic, an algorithm, error handling), \
             set up everything around it, leave a `TODO(human)` comment in the code, and then \
             stop and ask the user to write it: say what it must do, where it goes and what to \
             weigh. Leave at most one open at a time, and never for boilerplate. When it is \
             written, say one thing it shows about the design and go on.",
        ),
    ]
}

/// Every style of a working directory, sorted by name.
pub fn resolve_styles(working_dir: &Path, home: Option<&Path>) -> BTreeMap<String, OutputStyle> {
    let mut out: BTreeMap<String, OutputStyle> = builtin_styles()
        .into_iter()
        .map(|s| (s.name.clone(), s))
        .collect();
    if let Some(home) = home {
        load_dir(&home.join(".claude"), "~/.claude/output-styles", &mut out);
        load_dir(&brand::data_dir(home), "~/.teumi/output-styles", &mut out);
    }
    for name in [".claude", brand::PROJECT_DIR_NAME] {
        load_dir(
            &working_dir.join(name),
            &format!("{name}/output-styles"),
            &mut out,
        );
    }
    out
}

fn load_dir(parent: &Path, source: &str, out: &mut BTreeMap<String, OutputStyle>) {
    let dir = parent.join("output-styles");
    let Ok(read_dir) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    paths.sort();
    for path in paths.into_iter().take(MAX_STYLE_FILES) {
        let Some(text) = crate::context::read_capped_file(&path, &dir, MAX_STYLE_FILE_BYTES) else {
            continue;
        };
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let (front, body) = crate::skills::split_frontmatter(&text);
        let field = |key: &str| crate::skills::frontmatter_field(&front, key);
        let name = style_name(&field("name").unwrap_or(stem));
        if name.is_empty() || name == DEFAULT_STYLE || body.trim().is_empty() {
            tracing::warn!(path = %path.display(), "skipping output style: no usable name or no text");
            continue;
        }
        out.insert(
            name.clone(),
            OutputStyle {
                name,
                description: field("description").unwrap_or_default(),
                instructions: body.trim().to_string(),
                source: source.to_string(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_styles_replace_personal_ones_and_built_ins() {
        let (home, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let write = |root: &Path, dir: &str, file: &str, text: &str| {
            let dir = root.join(dir).join("output-styles");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), text).unwrap();
        };
        write(
            home.path(),
            ".claude",
            "pirate.md",
            "---\nname: Pirate Talk\ndescription: Arr.\nkeep-coding-instructions: true\n---\nTalk like a pirate.\n",
        );
        write(home.path(), ".teumi", "concise.md", "Mine: be brief.\n");
        write(repo.path(), ".teumi", "concise.md", "Ours: be brief.\n");
        write(
            repo.path(),
            ".claude",
            "empty.md",
            "---\nname: empty\n---\n",
        );
        write(repo.path(), ".claude", "default.md", "not allowed\n");
        let styles = resolve_styles(repo.path(), Some(home.path()));
        let names: Vec<&str> = styles.keys().map(String::as_str).collect();
        assert_eq!(names, ["concise", "explanatory", "learning", "pirate-talk"]);
        assert_eq!(styles["concise"].instructions, "Ours: be brief.");
        assert_eq!(styles["concise"].source, ".teumi/output-styles");
        assert_eq!(styles["pirate-talk"].description, "Arr.");
        assert_eq!(
            styles["pirate-talk"].section(),
            "## Output style: pirate-talk\nTalk like a pirate."
        );
    }
}
