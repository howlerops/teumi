//! `teumi workflow` runs a workflow's script for a session, and `teumi agent`
//! has that session run one agent for the script (`teumi_core::workflow`).

use anyhow::{anyhow, bail, Context as _, Result};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use teumi_core::workflow::{self, Ask};

/// How often the answer is looked for.
const LOOK: Duration = Duration::from_millis(100);
/// Looks without a sign of the session after which it counts as gone. Counted
/// in looks, so a machine that slept does not count.
const GONE_AFTER: u32 = 600;
/// Bytes of one `--with` file an agent reads.
const WITH_BYTES: usize = 200 * 1024;

/// Runs the script and returns its exit code; without a name, lists what
/// there is.
pub fn run(dir: &Path, folder: Option<&Path>, words: &[String]) -> Result<i32> {
    let home = dirs::home_dir();
    let Some((name, args)) = words.split_first() else {
        for found in workflow::list(dir, home.as_deref()) {
            println!("{:<20} {}", found.name, found.about);
        }
        return Ok(0);
    };
    let Some(folder) = folder else {
        bail!("a workflow needs a session for its agents: type /workflow {name} in the app");
    };
    let found = workflow::find(dir, home.as_deref(), name).map_err(|e| anyhow!(e))?;
    let path = match found.path {
        Some(path) => path,
        None => {
            let script = workflow::built_in(name).unwrap_or_default();
            let path = folder.join(format!("{name}.sh"));
            std::fs::write(&path, script)?;
            path
        }
    };
    let mut command = match workflow::interpreter(&path).flatten() {
        Some(program) => {
            let mut command = std::process::Command::new(program);
            command.arg(&path);
            command
        }
        None => std::process::Command::new(&path),
    };
    command
        .args(args)
        .current_dir(dir)
        .env(workflow::FOLDER_VAR, folder);
    // The `teumi` the script calls is this one.
    if let Some(bin) = std::env::current_exe()?.parent() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path));
        command.env("PATH", std::env::join_paths(paths)?);
    }
    let status = command
        .status()
        .with_context(|| format!("cannot run {}", path.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// What the command line says of an agent.
#[derive(Clone, Debug, clap::Args)]
pub struct AgentArgs {
    /// What it is to do; `-` reads it from the standard input.
    task: String,
    /// Which agent works: explore, plan, or one of your own (`/agent`).
    #[arg(long, value_name = "NAME")]
    agent: Option<String>,
    /// What its row in the app is called.
    #[arg(long, value_name = "LABEL")]
    name: Option<String>,
    /// The only tools it gets, with commas between; empty for none.
    #[arg(long, value_name = "TOOLS")]
    tools: Option<String>,
    /// The most tokens it may use.
    #[arg(long, value_name = "TOKENS")]
    budget: Option<u64>,
    /// A file it gets to read ahead of the task (`-`: the standard input);
    /// may be given more than once.
    #[arg(long, value_name = "FILE")]
    with: Vec<PathBuf>,
}

/// Has the session run the agent and prints what it answers.
pub fn agent(args: AgentArgs) -> Result<()> {
    let folder = std::env::var_os(workflow::FOLDER_VAR)
        .map(PathBuf::from)
        .ok_or_else(|| {
            anyhow!("`teumi agent` works inside a workflow; start one with /workflow in the app")
        })?;
    let id = workflow::ask(&folder, &ask(args)?).context("the workflow is over")?;
    let (mut seen, mut quiet) = (None, 0);
    loop {
        if let Some(answer) = workflow::answer_to(&folder, &id) {
            if !answer.ok {
                bail!("{}", answer.text);
            }
            println!("{}", answer.text.trim_end());
            return Ok(());
        }
        let here = workflow::last_here(&folder);
        quiet = if here == seen { quiet + 1 } else { 0 };
        seen = here;
        if !folder.exists() || quiet > GONE_AFTER {
            bail!("the session is gone");
        }
        std::thread::sleep(LOOK);
    }
}

fn ask(args: AgentArgs) -> Result<Ask> {
    let mut parts = Vec::new();
    for file in &args.with {
        let text = if file.as_os_str() == "-" {
            stdin()?
        } else {
            let bytes =
                std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let end = (0..=WITH_BYTES.min(text.len()))
            .rev()
            .find(|at| text.is_char_boundary(*at))
            .unwrap_or(0);
        let shown = &text[..end];
        let cut = if shown.len() < text.len() {
            "\n[cut here]"
        } else {
            ""
        };
        parts.push(format!("## {}\n{}{cut}", file.display(), shown.trim_end()));
    }
    let task = if args.task == "-" {
        stdin()?
    } else {
        args.task
    };
    if task.trim().is_empty() {
        bail!("say what the agent is to do");
    }
    if parts.is_empty() {
        parts.push(task);
    } else {
        parts.push(format!("## Your task\n{task}"));
    }
    let list = |tools: String| {
        tools
            .split(',')
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .map(str::to_string)
            .collect()
    };
    Ok(Ask {
        task: parts.join("\n\n"),
        name: args.name,
        agent: args.agent,
        tools: args.tools.map(list),
        budget_tokens: args.budget,
    })
}

fn stdin() -> Result<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_come_ahead_of_the_task_and_empty_tools_mean_none() {
        let file = std::env::temp_dir().join(format!("teumi-with-{}", uuid::Uuid::new_v4()));
        std::fs::write(&file, "one fact\n").unwrap();
        let args = AgentArgs {
            task: "sum up".into(),
            agent: None,
            name: Some("write".into()),
            tools: Some(String::new()),
            budget: None,
            with: vec![file.clone()],
        };
        let asked = ask(args).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(asked.task.ends_with("one fact\n\n## Your task\nsum up"));
        assert_eq!(asked.tools, Some(vec![]));
    }

    #[cfg(unix)]
    #[test]
    fn a_script_gets_its_words_and_its_exit_code_counts() {
        let root = std::env::temp_dir().join(format!("teumi-run-{}", uuid::Uuid::new_v4()));
        let scripts = root.join(".teumi/workflows");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(
            scripts.join("two.sh"),
            "printf '%s|%s|%s' \"$1\" \"$2\" \"$TEUMI_WORKFLOW\" > out\nexit 3\n",
        )
        .unwrap();
        let words = ["two", "a b", "c"].map(String::from);
        assert_eq!(run(&root, Some(&root), &words).unwrap(), 3);
        let out = std::fs::read_to_string(root.join("out")).unwrap();
        assert_eq!(out, format!("a b|c|{}", root.display()));
        let error = run(&root, None, &words).unwrap_err().to_string();
        assert!(error.contains("/workflow two"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
