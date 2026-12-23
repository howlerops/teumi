//! Workflows: scripts that drive many agents (`/workflow`).
//!
//! A workflow is any script in the project's `.teumi/workflows/` or the user's
//! `~/.teumi/workflows/`, in any language (or any script, by its path). It runs as a background command of
//! the session and starts agents with `teumi agent "<task>"`, which prints
//! what the agent answers: loops, pipes and `&` do the rest.
//!
//! `teumi agent` reaches the session through a private folder that lives as
//! long as the workflow: it leaves an [`Ask`] there and waits for the
//! [`Answer`]. The folder's name is the only key to it.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Names the running workflow's folder to `teumi agent`.
pub const FOLDER_VAR: &str = "TEUMI_WORKFLOW";
/// Agents of one workflow that work at the same time; the others wait.
pub const AT_ONCE: usize = 8;
/// Agents one workflow may start.
pub const MOST_AGENTS: usize = 200;

const ASK: &str = "ask";
const ANSWER: &str = "answer";
const HERE: &str = "here";

/// The workflows that come with Teumi: name and script.
const BUILT_IN: [(&str, &str); 1] = [("research", include_str!("workflows/research.sh"))];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workflow {
    pub name: String,
    /// The first comment line of the script.
    pub about: String,
    /// `None` for one that comes with Teumi.
    pub path: Option<PathBuf>,
}

/// What `teumi agent` asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub task: String,
    /// What the agent's row is called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A configured agent (`explore`, `[agents.<name>]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The only tools it gets; empty for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub ok: bool,
    pub text: String,
}

/// Every workflow that can run in `dir`: the project's, then the user's, then
/// Teumi's own. The first of a name counts.
pub fn list(dir: &Path, home: Option<&Path>) -> Vec<Workflow> {
    let mut found: Vec<Workflow> = Vec::new();
    let folders = [Some(dir), home]
        .into_iter()
        .flatten()
        .map(|base| base.join(crate::brand::PROJECT_DIR_NAME).join("workflows"));
    let mut add = |workflow: Workflow| {
        if !found.iter().any(|known| known.name == workflow.name) {
            found.push(workflow);
        }
    };
    for folder in folders {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with('.') || interpreter(&path).is_none() {
                continue;
            }
            let script = std::fs::read(&path).unwrap_or_default();
            add(Workflow {
                name: name.to_string(),
                about: about(&String::from_utf8_lossy(&script)),
                path: Some(path),
            });
        }
    }
    for (name, script) in BUILT_IN {
        add(Workflow {
            name: name.to_string(),
            about: about(script),
            path: None,
        });
    }
    found
}

/// The workflow the user names: one of [`list`], or any script by its path
/// (with a `/` in it, from `dir`).
pub fn find(dir: &Path, home: Option<&Path>, name: &str) -> Result<Workflow, String> {
    if name.contains('/') {
        let path = dir.join(name);
        if !path.is_file() || interpreter(&path).is_none() {
            return Err(format!("{name} is no script here"));
        }
        return Ok(Workflow {
            name: name.to_string(),
            about: String::new(),
            path: Some(path),
        });
    }
    let mut known = list(dir, home);
    if let Some(at) = known.iter().position(|found| found.name == name) {
        return Ok(known.swap_remove(at));
    }
    let names: Vec<&str> = known.iter().map(|found| found.name.as_str()).collect();
    Err(format!(
        "no workflow `{name}`; there is {}",
        names.join(", ")
    ))
}

/// The first comment of a script that says something.
fn about(script: &str) -> String {
    script
        .lines()
        .take(20)
        .filter(|line| !line.starts_with("#!"))
        .filter_map(|line| line.strip_prefix('#').or_else(|| line.strip_prefix("//")))
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect()
}

/// What runs the script: itself when it is executable, else the program for
/// its ending. `None` for a file that is no script.
pub fn interpreter(path: &Path) -> Option<Option<&'static str>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode();
        if mode & 0o111 != 0 {
            return Some(None);
        }
    }
    Some(Some(match path.extension()?.to_str()? {
        "sh" => "sh",
        "bash" => "bash",
        "py" => "python3",
        "js" | "mjs" => "node",
        "ts" => "bun",
        "rb" => "ruby",
        _ => return None,
    }))
}

/// The script of a workflow that comes with Teumi.
pub fn built_in(name: &str) -> Option<&'static str> {
    BUILT_IN
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, script)| *script)
}

/// A private folder for one run of a workflow.
pub fn make_folder() -> std::io::Result<PathBuf> {
    let folder = std::env::temp_dir().join(format!("teumi-workflow-{}", uuid::Uuid::new_v4()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&folder)?;
    Ok(folder)
}

/// Writes under a name nobody looks for, then renames: a reader never sees
/// half a file.
fn put(folder: &Path, id: &str, kind: &str, value: &impl Serialize) -> std::io::Result<()> {
    let half = folder.join(format!("{id}.{kind}.part"));
    std::fs::write(&half, serde_json::to_vec(value)?)?;
    std::fs::rename(half, folder.join(format!("{id}.{kind}")))
}

/// Reads and removes.
fn take<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    std::fs::remove_file(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// `teumi agent`: leaves the ask and returns its id.
pub fn ask(folder: &Path, ask: &Ask) -> std::io::Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    put(folder, &id, ASK, ask)?;
    Ok(id)
}

/// The answer to the ask `id`, once it is there.
pub fn answer_to(folder: &Path, id: &str) -> Option<Answer> {
    take(&folder.join(format!("{id}.{ANSWER}")))
}

/// The asks nobody has taken yet, oldest first.
pub fn take_asks(folder: &Path) -> Vec<(String, Ask)> {
    let mut paths: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|kind| kind == ASK))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|(_, path)| {
            let id = path.file_stem()?.to_str()?.to_string();
            Some((id, take(&path)?))
        })
        .collect()
}

/// The session is there and looks at the folder: said on every look, so that
/// `teumi agent` does not wait for one that is gone.
pub fn still_here(folder: &Path) {
    let _ = std::fs::write(folder.join(HERE), b"");
}

/// When the session last said so.
pub fn last_here(folder: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(folder.join(HERE)).ok()?.modified().ok()
}

pub fn answer(folder: &Path, id: &str, answer: &Answer) -> std::io::Result<()> {
    put(folder, id, ANSWER, answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_projects_workflow_comes_before_the_users_and_teumis() {
        let root = std::env::temp_dir().join(format!("teumi-wf-{}", uuid::Uuid::new_v4()));
        let (dir, home) = (root.join("p"), root.join("h"));
        for (base, name, text) in [
            (
                &dir,
                "audit.py",
                "#!/usr/bin/env python3\n# Read every module\nprint()\n",
            ),
            (&home, "audit.sh", "# Mine\n"),
            (&home, "notes.txt", "no script\n"),
            (&home, "ship-all.sh", "echo\n"),
        ] {
            let folder = base.join(".teumi/workflows");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(name), text).unwrap();
        }
        let all = list(&dir, Some(&home));
        let names: Vec<&str> = all.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["audit", "ship-all", "research"]);
        assert_eq!(all[0].about, "Read every module");
        assert_eq!(
            interpreter(all[0].path.as_ref().unwrap()),
            Some(Some("python3"))
        );
        assert!(!all[2].about.is_empty() && built_in("research").is_some());
        std::fs::write(dir.join("one.sh"), "echo\n").unwrap();
        assert!(find(&dir, None, "./one.sh").is_ok());
        assert!(find(&dir, None, "./two.sh").is_err());
        let unknown = find(&dir, None, "one").unwrap_err();
        assert!(unknown.ends_with("there is audit, research"), "{unknown}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_ask_finds_its_answer() {
        let folder = make_folder().unwrap();
        let asked = Ask {
            task: "count".into(),
            tools: Some(vec![]),
            ..Ask::default()
        };
        let id = ask(&folder, &asked).unwrap();
        assert_eq!(answer_to(&folder, &id), None);
        assert_eq!(take_asks(&folder), [(id.clone(), asked)]);
        assert!(take_asks(&folder).is_empty(), "each is taken once");
        let said = Answer {
            ok: true,
            text: "3".into(),
        };
        answer(&folder, &id, &said).unwrap();
        assert_eq!(answer_to(&folder, &id), Some(said));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
