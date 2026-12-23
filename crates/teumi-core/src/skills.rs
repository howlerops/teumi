//! Skills: `SKILL.md` folders (the open standard) plus the methodology
//! skills that ship with the binary. One list serves three readers: the
//! index in the system prompt, the `skill` tool that loads a body, and the
//! `/skill-name` command a user types.
//!
//! Lookup, first match wins: the project's `.teumi/skills`, the pre-rename
//! `.modron/skills` and `.claude/skills`; the user's own `~/.teumi/skills`
//! and `~/.claude/skills`; then the built-ins.
//!
//! A project's skill file is only followed inside the project (a cloned
//! repo cannot point one at `~/.aws/credentials`). The user's own skills
//! may be symlinks to anywhere: those folders are theirs.

use crate::{brand, builtin_skills};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Most bytes of one SKILL.md read (index and body alike).
pub const MAX_SKILL_BYTES: usize = 256 * 1024;
/// Appended to a body cut at [`MAX_SKILL_BYTES`].
pub const SKILL_TRUNCATED_MARKER: &str = "\n[skill truncated]";
/// The whole index in the system prompt, at most.
pub const MAX_INDEX_BYTES: usize = 3072;
/// One description in the index, at most (chars). Shorter when many skills
/// have to share [`MAX_INDEX_BYTES`].
const MAX_DESCRIPTION_CHARS: usize = 250;
/// Skill folders read from one root, at most.
const MAX_SKILLS_PER_ROOT: usize = 1024;

/// Where a skill comes from (shown by `/skills`).
pub const SOURCE_BUILTIN: &str = "built-in";
pub const SOURCE_PERSONAL_TEUMI: &str = "~/.teumi/skills";
pub const SOURCE_PERSONAL_CLAUDE: &str = "~/.claude/skills";

pub use teumi_types::{typed_task, SKILL_BLOCK_CLOSE, SKILL_BLOCK_OPEN};

/// One folder skills are read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRoot {
    pub dir: PathBuf,
    /// The words `/skills` shows for it.
    pub label: String,
    /// Files must resolve inside this directory; `None` = follow symlinks
    /// anywhere (the user's own folders).
    inside: Option<PathBuf>,
}

/// The user's skill settings, shared by every session of a process: a
/// change applies to the next run of each.
#[derive(Clone, Debug, Default)]
pub struct SkillSettings {
    home: Option<PathBuf>,
    personal: Vec<SkillRoot>,
    hidden: Arc<RwLock<BTreeSet<String>>>,
}

impl SkillSettings {
    /// Settings with the personal folders of `home` and the names the user
    /// hid from the model.
    pub fn new(home: Option<&Path>, hidden: impl IntoIterator<Item = String>) -> Self {
        let personal = home
            .map(|home| {
                vec![
                    SkillRoot {
                        dir: brand::data_dir(home).join("skills"),
                        label: SOURCE_PERSONAL_TEUMI.to_string(),
                        inside: None,
                    },
                    SkillRoot {
                        dir: home.join(".claude").join("skills"),
                        label: SOURCE_PERSONAL_CLAUDE.to_string(),
                        inside: None,
                    },
                ]
            })
            .unwrap_or_default();
        Self {
            home: home.map(Path::to_path_buf),
            personal,
            hidden: Arc::new(RwLock::new(hidden.into_iter().collect())),
        }
    }

    /// The home directory personal files come from; `None` = none are read.
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// Names hidden from the model, sorted.
    pub fn hidden(&self) -> Vec<String> {
        self.hidden
            .read()
            .map(|h| h.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Hide a skill from the model, or show it again.
    pub fn set_hidden(&self, name: &str, hide: bool) {
        if let Ok(mut hidden) = self.hidden.write() {
            if hide {
                hidden.insert(name.to_string());
            } else {
                hidden.remove(name);
            }
        }
    }

    fn roots(&self, working_dir: &Path) -> Vec<SkillRoot> {
        let project = |name: &str| SkillRoot {
            dir: working_dir.join(name).join("skills"),
            label: format!("{name}/skills"),
            inside: Some(working_dir.to_path_buf()),
        };
        let mut roots = vec![
            project(brand::PROJECT_DIR_NAME),
            project(brand::LEGACY_PROJECT_DIR_NAME),
            project(".claude"),
        ];
        // Working in the home directory: its project folders ARE the
        // personal ones, already listed under their project label.
        roots.extend(
            self.personal
                .iter()
                .filter(|p| !roots.iter().any(|r| r.dir == p.dir))
                .cloned()
                .collect::<Vec<_>>(),
        );
        roots
    }

    /// Every skill a session in `working_dir` has, in lookup order.
    pub fn list(&self, working_dir: &Path) -> Vec<Skill> {
        let hidden = self.hidden();
        let mut out: Vec<Skill> = Vec::new();
        for root in self.roots(working_dir) {
            for dir in skill_dirs(&root.dir) {
                let path = dir.join("SKILL.md");
                let Some(text) = read_skill_file(&path, root.inside.as_deref()) else {
                    continue;
                };
                let folder = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let skill = Skill::parse(&folder, &text, &root.label, Some(dir));
                if !out.iter().any(|s| s.name == skill.name) {
                    out.push(skill);
                }
            }
        }
        for (name, description, body) in builtin_skills::BUILTIN_SKILLS {
            if !out.iter().any(|s| s.name == *name) {
                let mut skill = Skill::parse(name, body, SOURCE_BUILTIN, None);
                skill.name = name.to_string();
                skill.description = description.to_string();
                out.push(skill);
            }
        }
        for skill in &mut out {
            skill.hidden = skill.hidden || hidden.contains(&skill.name);
        }
        out
    }

    /// The skill called `name` (its frontmatter name, or its folder's).
    pub fn find(&self, working_dir: &Path, name: &str) -> Option<Skill> {
        let skills = self.list(working_dir);
        skills
            .iter()
            .find(|s| s.name == name)
            .or_else(|| skills.iter().find(|s| s.folder == name))
            .cloned()
    }

    /// The index the system prompt carries: `- name: description` for every
    /// skill the model may use, at most [`MAX_INDEX_BYTES`].
    pub fn index(&self, working_dir: &Path) -> String {
        index_of(&self.list(working_dir))
    }

    /// Whether `name` is a skill, and Teumi's own.
    pub(crate) fn is_builtin(&self, working_dir: &Path, name: &str) -> bool {
        self.list(working_dir)
            .iter()
            .find(|s| s.name == name)
            .is_some_and(|s| s.dir.is_none())
    }

    /// Expand a task that starts with `/<skill>`: the line the user typed,
    /// then the skill's instructions. `None` when the task names no skill
    /// (or already carries one).
    ///
    /// `note` is what to add under instructions that were written for another
    /// agent ([`crate::other_agents::note`]).
    pub fn expand_command(
        &self,
        working_dir: &Path,
        task: &str,
        note: impl Fn(&str) -> String,
    ) -> Option<String> {
        let line = task.trim();
        let body = line.strip_prefix('/')?;
        if line.contains(SKILL_BLOCK_OPEN) {
            return None;
        }
        let (word, args) = match body.split_once(char::is_whitespace) {
            Some((word, args)) => (word, args.trim()),
            None => (body, ""),
        };
        if !crate::context::valid_command_name(word) {
            return None;
        }
        let skill = self
            .list(working_dir)
            .into_iter()
            .find(|s| s.name == word && s.is_command())?;
        let text = skill.body.replace("$ARGUMENTS", args);
        // Teumi's own are written for Teumi.
        let note = match skill.dir {
            Some(_) => note(&text),
            None => String::new(),
        };
        Some(format!(
            "{line}{SKILL_BLOCK_OPEN}{}\">\n{}{}{note}{SKILL_BLOCK_CLOSE}",
            skill.name,
            skill.base_dir_note(),
            text.trim()
        ))
    }
}

/// One skill, read whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// Its folder's name (often the same).
    pub folder: String,
    /// Empty when the file has none.
    pub description: String,
    /// The instructions, without the frontmatter.
    pub body: String,
    /// Where it was found (`.claude/skills`, `~/.teumi/skills`, `built-in`).
    pub source: String,
    /// The folder on disk; `None` for a built-in.
    pub dir: Option<PathBuf>,
    /// The model does not see it: the user hid it, or its file says
    /// `disable-model-invocation: true`. `/name` still works.
    pub hidden: bool,
    /// The file itself hides it (the user cannot switch it on in `/skills`).
    pub hidden_by_file: bool,
    /// Whether `/name` runs it (`user-invocable: false` turns that off).
    pub user_invocable: bool,
}

impl Skill {
    fn parse(folder: &str, text: &str, source: &str, dir: Option<PathBuf>) -> Self {
        let (front, body) = split_frontmatter(text);
        let field = |key: &str| frontmatter_field(&front, key);
        let hidden_by_file = field("disable-model-invocation").as_deref() == Some("true");
        let body = match &dir {
            Some(dir) => own_folder(body, dir),
            None => body,
        };
        Self {
            name: field("name").unwrap_or_else(|| folder.to_string()),
            folder: folder.to_string(),
            description: field("description").unwrap_or_default(),
            body,
            source: source.to_string(),
            dir,
            hidden: hidden_by_file,
            hidden_by_file,
            user_invocable: field("user-invocable").as_deref() != Some("false"),
        }
    }

    /// Whether `/name` runs it: its file allows it and the name can be typed.
    pub fn is_command(&self) -> bool {
        self.user_invocable && crate::context::valid_command_name(&self.name)
    }

    /// Its line in the prompt's index, as the budget allows it (at full
    /// length).
    pub fn index_line(&self) -> String {
        index_line(self, MAX_DESCRIPTION_CHARS)
    }

    /// Tells the model where the skill's other files are. Empty for a
    /// built-in.
    pub fn base_dir_note(&self) -> String {
        match &self.dir {
            Some(dir) => format!("Skill folder: {}\n\n", dir.display()),
            None => String::new(),
        }
    }
}

fn index_line(skill: &Skill, max_chars: usize) -> String {
    let description = skill
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if max_chars == 0 || description.is_empty() {
        return format!("- {}", skill.name);
    }
    if description.chars().count() <= max_chars {
        return format!("- {}: {description}", skill.name);
    }
    let cut: String = description.chars().take(max_chars).collect();
    format!("- {}: {}…", skill.name, cut.trim_end())
}

/// Every name stays in the index; when the descriptions do not fit, all of
/// them get shorter together. Only past that are skills left out, and the
/// last line says how many.
fn index_of(skills: &[Skill]) -> String {
    let shown: Vec<&Skill> = skills.iter().filter(|s| !s.hidden).collect();
    let mut lines = Vec::new();
    for cap in [MAX_DESCRIPTION_CHARS, 160, 100, 60, 30, 0] {
        lines = shown.iter().map(|s| index_line(s, cap)).collect();
        if lines.iter().map(|l| l.len() + 1).sum::<usize>() <= MAX_INDEX_BYTES {
            return lines.join("\n");
        }
    }
    // Room for the closing line.
    let budget = MAX_INDEX_BYTES - 64;
    let mut used = 0;
    let fit = lines
        .iter()
        .take_while(|line| {
            used += line.len() + 1;
            used <= budget
        })
        .count();
    let left = lines.len() - fit;
    lines.truncate(fit);
    lines.push(format!(
        "({left} more: call `skill` with a name to list them)"
    ));
    lines.join("\n")
}

/// The skill folders under `root`, sorted by name.
fn skill_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
    dirs.sort();
    dirs.truncate(MAX_SKILLS_PER_ROOT);
    dirs
}

/// One SKILL.md, at most [`MAX_SKILL_BYTES`] of it (a cut file carries
/// [`SKILL_TRUNCATED_MARKER`]). Devices, FIFOs and directories are refused
/// before opening.
fn read_skill_file(path: &Path, inside: Option<&Path>) -> Option<String> {
    let root = match inside {
        Some(dir) => dir.to_path_buf(),
        // The user's own folder: the file may resolve anywhere.
        None => std::fs::canonicalize(path).ok()?.parent()?.to_path_buf(),
    };
    let mut text = crate::context::read_context_file(path, &root, MAX_SKILL_BYTES)?;
    let cut = std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SKILL_BYTES as u64);
    if cut {
        text.push_str(SKILL_TRUNCATED_MARKER);
    }
    Some(text)
}

/// Claude Code's names for the folder a skill (or a command) lies in and for
/// the plugin around that, as the paths they stand for.
pub(crate) fn own_folder(text: String, dir: &Path) -> String {
    if !text.contains("${CLAUDE_") {
        return text;
    }
    let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    // `<plugin>/skills/<name>`, `<plugin>/commands`.
    let up = if real.join("SKILL.md").exists() { 2 } else { 1 };
    let plugin = real.ancestors().nth(up).unwrap_or(&real);
    text.replace("${CLAUDE_SKILL_DIR}", &real.to_string_lossy())
        .replace("${CLAUDE_PLUGIN_ROOT}", &plugin.to_string_lossy())
}

/// The skill in folder `dir` of another tool: its name and folder.
pub fn skill_in(dir: &Path) -> Option<Skill> {
    let text = read_skill_file(&dir.join("SKILL.md"), None)?;
    let folder = dir.file_name()?.to_string_lossy().to_string();
    Some(Skill::parse(&folder, &text, "", Some(dir.to_path_buf())))
}

/// Frontmatter lines and the body. No (closed) frontmatter: the whole text
/// is the body.
pub(crate) fn split_frontmatter(text: &str) -> (Vec<String>, String) {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) == Some("---") {
        let mut front = Vec::new();
        for line in lines.by_ref() {
            if line.trim_end() == "---" {
                return (front, lines.collect::<Vec<_>>().join("\n"));
            }
            front.push(line.to_string());
        }
    }
    (Vec::new(), text.to_string())
}

/// One `key: value` line of a frontmatter block, unquoted; `None` when it is
/// missing or empty.
pub(crate) fn frontmatter_field(front: &[String], key: &str) -> Option<String> {
    front.iter().find_map(|line| {
        line.strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(|v| unquote(v.trim()).to_string())
            .filter(|v| !v.is_empty())
    })
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|v| v.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, dir: &str, name: &str, text: &str) {
        let skill = root.join(dir).join("skills").join(name);
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), text).unwrap();
    }

    fn names(skills: &[Skill]) -> Vec<&str> {
        skills
            .iter()
            .filter(|s| s.source != SOURCE_BUILTIN)
            .map(|s| s.name.as_str())
            .collect()
    }

    #[test]
    fn project_skills_come_before_personal_ones_and_built_ins() {
        let (home, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write(
            home.path(),
            ".teumi",
            "mine",
            "---\ndescription: Mine.\n---\nm",
        );
        write(
            home.path(),
            ".claude",
            "both",
            "---\ndescription: Home.\n---\nh",
        );
        write(
            repo.path(),
            ".claude",
            "both",
            "---\ndescription: Repo.\n---\nr",
        );
        let settings = SkillSettings::new(Some(home.path()), []);
        let list = settings.list(repo.path());
        assert_eq!(names(&list), ["both", "mine"]);
        assert_eq!(list[0].description, "Repo.");
        assert_eq!(list[0].source, ".claude/skills");
        assert_eq!(list[1].source, SOURCE_PERSONAL_TEUMI);
        assert!(list.iter().any(|s| s.source == SOURCE_BUILTIN));
        // Without a home directory only the project and the built-ins show.
        assert_eq!(names(&SkillSettings::default().list(repo.path())), ["both"]);
    }

    #[test]
    fn working_in_the_home_directory_lists_its_folders_once() {
        let home = tempfile::tempdir().unwrap();
        write(home.path(), ".teumi", "mine", "do it");
        let settings = SkillSettings::new(Some(home.path()), []);
        assert_eq!(names(&settings.list(home.path())), ["mine"]);
    }

    #[test]
    fn a_hidden_skill_leaves_the_index_but_still_runs_as_a_command() {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            ".teumi",
            "ship",
            "---\ndescription: Ships.\n---\nStep one.",
        );
        write(
            repo.path(),
            ".teumi",
            "quiet",
            "---\ndescription: Q.\ndisable-model-invocation: true\n---\nshh",
        );
        let settings = SkillSettings::default();
        assert!(settings.index(repo.path()).contains("- ship: Ships."));
        assert!(!settings.index(repo.path()).contains("quiet"));
        settings.clone().set_hidden("ship", true);
        assert!(!settings.index(repo.path()).contains("ship"));
        assert_eq!(settings.hidden(), ["ship"]);
        assert!(settings
            .expand_command(repo.path(), "/ship now", |_| String::new())
            .is_some());
        assert!(settings
            .expand_command(repo.path(), "/quiet", |_| String::new())
            .is_some());
        settings.set_hidden("ship", false);
        assert!(settings.index(repo.path()).contains("- ship"));
    }

    #[test]
    fn a_command_expands_to_the_typed_line_and_the_instructions() {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            ".claude",
            "triage",
            "---\nname: triage\n---\nLook at $ARGUMENTS.\n",
        );
        let settings = SkillSettings::default();
        let text = settings
            .expand_command(repo.path(), " /triage issue 12 ", |_| String::new())
            .unwrap();
        assert!(
            text.starts_with("/triage issue 12\n\n<skill name=\"triage\">\n"),
            "{text}"
        );
        assert!(text.contains("Skill folder: "), "{text}");
        assert!(text.contains("Look at issue 12."), "{text}");
        assert!(text.ends_with("\n</skill>"), "{text}");
        assert_eq!(typed_task(&text), "/triage issue 12");
        // An expanded task (a retry, a resume) is not expanded again.
        assert_eq!(
            settings.expand_command(repo.path(), &text, |_| String::new()),
            None
        );
        for other in ["/missing", "triage", "/", "/../etc", "fix /triage"] {
            assert_eq!(
                settings.expand_command(repo.path(), other, |_| String::new()),
                None,
                "{other}"
            );
        }
        // A built-in runs by name too, and names no folder.
        let text = settings
            .expand_command(repo.path(), "/brainstorming", |_| String::new())
            .unwrap();
        assert!(!text.contains("Skill folder"), "{text}");
        assert_eq!(typed_task("plain text"), "plain text");
        assert_eq!(
            typed_task("/x\n\n<skill name=\"a\"> no close"),
            "/x\n\n<skill name=\"a\"> no close"
        );
    }

    #[test]
    fn a_skill_that_is_not_for_users_has_no_command() {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            ".claude",
            "bg",
            "---\nuser-invocable: false\n---\nx",
        );
        let settings = SkillSettings::default();
        assert_eq!(
            settings.expand_command(repo.path(), "/bg", |_| String::new()),
            None
        );
        assert!(settings.index(repo.path()).contains("- bg"));
    }

    #[test]
    fn many_long_descriptions_shrink_and_every_name_stays() {
        let repo = tempfile::tempdir().unwrap();
        for i in 0..40 {
            write(
                repo.path(),
                ".claude",
                &format!("skill{i:02}"),
                &format!("---\ndescription: {}\n---\nbody", "word ".repeat(100)),
            );
        }
        let index = SkillSettings::default().index(repo.path());
        assert!(index.len() <= MAX_INDEX_BYTES, "{}", index.len());
        assert!(index.contains("- skill39: word"), "{index}");
        assert!(index.contains("- brainstorming"), "{index}");
        // Past the point where even the names do not fit, it says so.
        for i in 40..256 {
            write(
                repo.path(),
                ".claude",
                &format!("another-long-name-{i}"),
                "b",
            );
        }
        let index = SkillSettings::default().index(repo.path());
        assert!(index.len() <= MAX_INDEX_BYTES, "{}", index.len());
        assert!(index.contains("more: call `skill`"), "{index}");
    }

    #[test]
    fn quoted_values_and_windows_line_ends_parse() {
        let skill = Skill::parse(
            "f",
            "---\r\nname: \"a b\"\r\ndescription: 'It is: fine'\r\n---\r\nbody",
            "s",
            None,
        );
        assert_eq!(
            (skill.name.as_str(), skill.description.as_str()),
            ("a b", "It is: fine")
        );
        assert_eq!(skill.body, "body");
        // An unclosed block is not frontmatter.
        assert_eq!(Skill::parse("f", "---\nname: x\n", "s", None).name, "f");
    }

    #[cfg(unix)]
    #[test]
    fn a_project_skill_cannot_leave_the_project_but_a_personal_one_may() {
        let (home, repo, out) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        std::fs::create_dir_all(out.path().join("shared")).unwrap();
        std::fs::write(out.path().join("shared/SKILL.md"), "outside text").unwrap();
        for root in [home.path(), repo.path()] {
            std::fs::create_dir_all(root.join(".claude/skills")).unwrap();
        }
        std::os::unix::fs::symlink(
            out.path().join("shared"),
            repo.path().join(".claude/skills/leak"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            out.path().join("shared"),
            home.path().join(".claude/skills/linked"),
        )
        .unwrap();
        // A link that stays in the project is fine.
        std::fs::create_dir_all(repo.path().join("tools/s")).unwrap();
        std::fs::write(repo.path().join("tools/s/SKILL.md"), "in repo").unwrap();
        std::os::unix::fs::symlink("../../tools/s", repo.path().join(".claude/skills/inner"))
            .unwrap();
        let settings = SkillSettings::new(Some(home.path()), []);
        assert_eq!(names(&settings.list(repo.path())), ["inner", "linked"]);
    }
}
