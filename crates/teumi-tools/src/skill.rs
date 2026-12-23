//! The `skill` tool (Phase 4): loads the full body of a SKILL.md skill on
//! demand. The system prompt carries only the index (name + description);
//! bodies enter context only when called. Lookup, personal folders and
//! hidden skills live in `teumi_core::skills`.

use crate::common::tool_err;
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use std::path::PathBuf;
use teumi_core::skills::{Skill, SkillSettings, SKILL_TRUNCATED_MARKER};
use teumi_core::{other_agents, Tool, ToolCtx, ToolOutcome, ToolSpec};

const NAME: &str = "skill";
const MAX_BYTES: usize = 8 * 1024;

pub struct SkillTool {
    /// The launch dir: its skills load when the session's own dir has none
    /// of that name.
    launch_dir: PathBuf,
    settings: SkillSettings,
}

impl SkillTool {
    /// The skills of a directory and the built-ins, with no personal ones.
    pub fn for_working_dir(working_dir: &std::path::Path) -> Self {
        Self::new(working_dir, SkillSettings::default())
    }

    /// The same settings the engine's index uses (`EngineConfig::skills`).
    pub fn new(working_dir: &std::path::Path, settings: SkillSettings) -> Self {
        Self {
            launch_dir: working_dir.to_path_buf(),
            settings,
        }
    }

    /// The skill index of the launch dir: `- name: description` per skill.
    pub fn index(&self) -> String {
        self.settings.index(&self.launch_dir)
    }

    fn find(&self, ctx: &ToolCtx, name: &str) -> Option<Skill> {
        // The session's dir first: the engine's system prompt lists skills
        // from there (per-session ACP cwd), which can differ from the
        // launch dir this tool was registered with.
        let session = self.settings.find(&ctx.working_dir, name);
        if session.as_ref().is_some_and(|s| s.dir.is_some()) {
            return session;
        }
        self.settings.find(&self.launch_dir, name).or(session)
    }
}

#[async_trait::async_trait]
impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.to_string(),
            description:
                "Load the full instructions of a skill (repo SKILL.md or built-in). The index of \
                          available skills is in your system prompt; call this before following \
                          a skill's workflow."
                    .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"name": {"type": "string", "description": "Skill directory name."}},
                "required": ["name"]
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> teumi_core::Result<ToolOutcome> {
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
            return Ok(tool_err(NAME, "missing `name`", MAX_BYTES));
        };
        // Path-traversal guard: skill names are directory names, nothing more.
        if name.contains('/') || name.contains("..") {
            return Ok(tool_err(NAME, "invalid skill name", MAX_BYTES));
        }
        match self.find(ctx, name) {
            Some(skill) if skill.hidden => Ok(tool_err(
                NAME,
                format!(
                    "the user keeps `{name}` to themselves: only they start it, with /{name}. \
                     Go on without it."
                ),
                MAX_BYTES,
            )),
            Some(skill) => {
                // Teumi's own are written for Teumi.
                let note = match (&skill.dir, &ctx.engine) {
                    (Some(_), Some(engine)) => other_agents::note(&skill.body, &engine.tools),
                    _ => String::new(),
                };
                let more = match &skill.dir {
                    Some(dir) if skill.body.len() > MAX_BYTES => format!(
                        "\n\n[This is not all of it: read {} for the rest.]",
                        dir.join("SKILL.md").display()
                    ),
                    _ => String::new(),
                };
                Ok(ToolOutcome::ok(format!(
                    "{}{}{more}{note}",
                    skill.base_dir_note(),
                    finish_body(skill.body)
                )))
            }
            None => Ok(tool_err(
                NAME,
                format!(
                    "no skill named `{name}`\navailable:\n{}",
                    self.settings.index(&ctx.working_dir)
                ),
                MAX_BYTES,
            )),
        }
    }
}

/// Model-facing body: reduced to `MAX_BYTES`, but a body cut at the read cap
/// keeps its `[skill truncated]` marker visible (the reduction budget leaves
/// room for it).
fn finish_body(body: String) -> String {
    match body.strip_suffix(SKILL_TRUNCATED_MARKER) {
        Some(head) => format!(
            "{}{SKILL_TRUNCATED_MARKER}",
            reduce_output(head, MAX_BYTES - SKILL_TRUNCATED_MARKER.len())
        ),
        None => reduce_output(body, MAX_BYTES),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join(".claude").join("skills").join("release");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: release\ndescription: Cut a release: bump versions, tag, changelog.\n---\n1. cargo workspaces ...\n2. git tag ...\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn index_lists_name_and_description() {
        let dir = skill_dir();
        let tool = SkillTool::for_working_dir(dir.path());
        let index = tool.index();
        assert!(index.contains("- release: Cut a release"), "{index}");
    }

    #[tokio::test]
    async fn body_loads_without_frontmatter() {
        let dir = skill_dir();
        let tool = SkillTool::for_working_dir(dir.path());
        let outcome = tool
            .execute(serde_json::json!({"name": "release"}), &ToolCtx::new("."))
            .await
            .unwrap();
        assert!(!outcome.is_error);
        assert!(outcome.content.contains("git tag"));
        assert!(
            !outcome.content.contains("description:"),
            "frontmatter stripped"
        );
    }

    #[tokio::test]
    async fn body_loads_from_the_session_working_dir() {
        // ACP pins a per-session cwd: the tool was registered against the
        // launch dir, but the SESSION's repo skills must still load.
        let session = tempfile::tempdir().unwrap();
        let skill = session.path().join(".teumi").join("skills").join("local");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: local\ndescription: session-local\n---\nsession-local body\n",
        )
        .unwrap();
        let other = tempfile::tempdir().unwrap();
        let tool = SkillTool::for_working_dir(other.path());
        let outcome = tool
            .execute(
                serde_json::json!({"name": "local"}),
                &ToolCtx::new(session.path()),
            )
            .await
            .unwrap();
        assert!(!outcome.is_error);
        assert!(
            outcome.content.contains("session-local body"),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn unknown_name_lists_available_skills() {
        let dir = skill_dir();
        let tool = SkillTool::for_working_dir(dir.path());
        let outcome = tool
            .execute(
                serde_json::json!({"name": "nope"}),
                &ToolCtx::new(dir.path()),
            )
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("- release:"));
    }

    #[tokio::test]
    async fn a_hidden_skill_does_not_load_for_the_model() {
        let dir = skill_dir();
        let settings = SkillSettings::default();
        let tool = SkillTool::new(dir.path(), settings.clone());
        settings.set_hidden("release", true);
        let outcome = tool
            .execute(
                serde_json::json!({"name": "release"}),
                &ToolCtx::new(dir.path()),
            )
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("/release"), "{outcome:?}");
        assert!(!outcome.content.contains("git tag"), "{outcome:?}");
    }

    #[tokio::test]
    async fn traversal_is_rejected() {
        let dir = skill_dir();
        let tool = SkillTool::for_working_dir(dir.path());
        let outcome = tool
            .execute(serde_json::json!({"name": "../../etc"}), &ToolCtx::new("."))
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("invalid skill name"));
    }
}

/// A4 — gallery compatibility: real community skills carry extra
/// frontmatter (license, allowed-tools, nested metadata), come from
/// `.teumi/skills` too, and occasionally have no frontmatter at all. The
/// parser must tolerate all of it without inventing data.
#[cfg(test)]
mod gallery_compat_tests {
    use super::*;

    fn gallery_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        // Anthropic-style: extra top-level keys.
        let anthropic = dir.path().join(".claude").join("skills").join("pdf");
        std::fs::create_dir_all(&anthropic).unwrap();
        std::fs::write(
            anthropic.join("SKILL.md"),
            "---\nname: pdf\ndescription: Process PDFs: extraction, merging, generation.\nlicense: MIT\nallowed-tools: Read, Bash\nmetadata:\n  author: anthropic\n  version: 1.0\n---\nUse pypdf for extraction...\n",
        )
        .unwrap();
        // pre-rename .modron location is still read + nested YAML in frontmatter.
        let teumi = dir.path().join(".modron").join("skills").join("deploy");
        std::fs::create_dir_all(&teumi).unwrap();
        std::fs::write(
            teumi.join("SKILL.md"),
            "---\nname: deploy\ndescription: Ship safely.\nmetadata:\n  owner: platform\n  tier: 1\n---\nRun the checklist...\n",
        )
        .unwrap();
        // No frontmatter: filename becomes the name, whole text is the body.
        let bare = dir.path().join(".claude").join("skills").join("scratch");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::write(bare.join("SKILL.md"), "Just do the thing.\n").unwrap();
        dir
    }

    #[test]
    fn extra_and_nested_frontmatter_keys_are_tolerated() {
        let dir = gallery_dir();
        let tool = SkillTool::for_working_dir(dir.path());
        let index = tool.index();
        assert!(index.contains("- pdf: Process PDFs"), "{index}");
        assert!(index.contains("- deploy: Ship safely."), "{index}");
        assert!(
            index.contains("- scratch\n"),
            "no-frontmatter skill falls back to its folder name: {index}"
        );
        assert!(
            !index.contains("anthropic"),
            "metadata authors must not leak into the name: {index}"
        );
    }

    #[tokio::test]
    async fn bodies_load_from_both_roots_with_frontmatter_stripped() {
        let dir = gallery_dir();
        let tool = SkillTool::for_working_dir(dir.path());
        let pdf = tool
            .execute(serde_json::json!({"name": "pdf"}), &ToolCtx::new("."))
            .await
            .unwrap();
        assert!(pdf.content.contains("pypdf"));
        assert!(
            !pdf.content.contains("allowed-tools"),
            "frontmatter stripped"
        );

        let deploy = tool
            .execute(serde_json::json!({"name": "deploy"}), &ToolCtx::new("."))
            .await
            .unwrap();
        assert!(
            deploy.content.contains("checklist"),
            ".modron/skills root works"
        );
    }

    #[test]
    fn long_descriptions_are_capped_in_the_index() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..30 {
            let skill = dir
                .path()
                .join(".claude")
                .join("skills")
                .join(format!("skill{i}"));
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                format!(
                    "---\nname: skill{i}\ndescription: {}\n---\nbody",
                    "x".repeat(500)
                ),
            )
            .unwrap();
        }
        let tool = SkillTool::for_working_dir(dir.path());
        let index = tool.index();
        assert!(index.ends_with("…"), "index capped with an elision marker");
        assert!(
            index.len() < 3300,
            "index stays near the 3KB budget: {}",
            index.len()
        );
    }
}

#[cfg(test)]
mod builtin_tests {
    use super::*;

    #[tokio::test]
    async fn builtin_skill_bodies_load_without_a_repo() {
        let dir = tempfile::tempdir().unwrap(); // no skills dirs at all
        let tool = SkillTool::for_working_dir(dir.path());
        let outcome = tool
            .execute(
                serde_json::json!({"name": "subagent-driven-development"}),
                &ToolCtx::new("."),
            )
            .await
            .unwrap();
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("leader"), "{}", outcome.content);
        assert!(
            !outcome.content.contains("description:"),
            "frontmatter stripped"
        );
        // The index lists the built-ins even with no repo skills.
        assert!(tool.index().contains("systematic-debugging"));
    }

    #[tokio::test]
    async fn repo_skill_overrides_the_builtin_body() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir
            .path()
            .join(".claude")
            .join("skills")
            .join("brainstorming");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: brainstorming\ndescription: Ours.\n---\nOUR PROCESS",
        )
        .unwrap();
        let tool = SkillTool::for_working_dir(dir.path());
        let outcome = tool
            .execute(
                serde_json::json!({"name": "brainstorming"}),
                &ToolCtx::new("."),
            )
            .await
            .unwrap();
        assert!(outcome.content.contains("OUR PROCESS"));
        assert!(
            !outcome.content.contains("superpowers"),
            "builtin body replaced"
        );
        assert_eq!(tool.index().matches("brainstorming").count(), 1);
    }
}

#[cfg(all(test, unix))]
mod bounded_read_tests {
    use super::*;
    use std::time::Duration;

    /// Runs `execute` on a worker thread so a hang fails the test instead of
    /// blocking the whole test binary.
    fn execute_or_hang(root: std::path::PathBuf, name: &'static str) -> ToolOutcome {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let tool = SkillTool::for_working_dir(&root);
            let outcome = rt
                .block_on(tool.execute(serde_json::json!({ "name": name }), &ToolCtx::new(&root)));
            let _ = tx.send(outcome.unwrap());
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("skill tool hung on a non-regular SKILL.md")
    }

    #[test]
    fn skill_md_symlinked_to_dev_zero_is_refused_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join(".claude").join("skills").join("devnull");
        std::fs::create_dir_all(&skill).unwrap();
        std::os::unix::fs::symlink("/dev/zero", skill.join("SKILL.md")).unwrap();
        let outcome = execute_or_hang(dir.path().to_path_buf(), "devnull");
        assert!(outcome.is_error, "{outcome:?}");
    }

    #[test]
    fn oversized_skill_body_is_truncated_on_a_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join(".claude").join("skills").join("big");
        std::fs::create_dir_all(&skill).unwrap();
        // 11 ASCII bytes then 2-byte chars: the 256 KiB cut lands mid-character.
        let body = format!("{}{}", "x".repeat(11), "é".repeat(200_000));
        std::fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: big\ndescription: big\n---\n{body}"),
        )
        .unwrap();
        let outcome = execute_or_hang(dir.path().to_path_buf(), "big");
        assert!(!outcome.is_error, "{outcome:?}");
        assert!(outcome.content.contains("SKILL.md for the rest"));
        assert!(
            outcome.content.contains("[skill truncated]"),
            "tail: {}",
            &outcome.content[outcome.content.len().saturating_sub(120)..]
        );
    }

    #[test]
    fn normal_skill_is_not_marked_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join(".claude").join("skills").join("small");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: small\ndescription: small\n---\nstep one\n",
        )
        .unwrap();
        let outcome = execute_or_hang(dir.path().to_path_buf(), "small");
        assert!(!outcome.is_error, "{outcome:?}");
        assert!(outcome.content.contains("step one"), "{outcome:?}");
        assert!(!outcome.content.contains("truncated"), "{outcome:?}");
    }
}
