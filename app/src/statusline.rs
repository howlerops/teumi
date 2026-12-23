//! A status line of the user's own: `statusline = "<command>"` in `app.toml`.
//! The command gets the session as JSON on its input and the first line it
//! prints shows above Teumi's status bar. The JSON has the field names Claude
//! Code gives its status line scripts, so such a script works here too.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use teumi_mobile_core::ViewModelSnapshot;
use teumi_view::TranscriptEntry;

pub const STATUSLINE_KEY: &str = "statusline";
/// The command runs again at most this often.
const EVERY: Duration = Duration::from_millis(500);
/// A command that takes longer is stopped.
const LIMIT: Duration = Duration::from_secs(5);
/// Bytes of its output that are read.
const OUTPUT: u64 = 4096;
/// Characters shown.
const SHOWN: usize = 300;

static LINE: Mutex<String> = Mutex::new(String::new());

/// The user changed the command while the app runs.
static CHANGED: AtomicBool = AtomicBool::new(false);

/// `/statusline`: shows, sets or (`off`) removes the command. What to tell the
/// user.
pub fn configure(config: Option<&Path>, command: &str) -> String {
    let Some(path) = config else {
        return "no home folder to save it in".into();
    };
    let value = match command {
        "" => {
            return match crate::prefs::get(path, STATUSLINE_KEY).filter(|c| !c.is_empty()) {
                Some(command) => format!("status line: {command}"),
                None => "/statusline <command>: its first line of output shows here, and it reads \
                         the session as JSON"
                    .into(),
            }
        }
        "off" => "",
        command => command,
    };
    match crate::prefs::set(path, STATUSLINE_KEY, value) {
        Ok(()) => {
            CHANGED.store(true, Ordering::SeqCst);
            if value.is_empty() { "status line off" } else { "status line set" }.into()
        }
        Err(why) => format!("could not save it: {why}"),
    }
}

/// The line to show; empty without one.
pub fn line() -> String {
    LINE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What the command reads on its input.
pub fn input(s: &ViewModelSnapshot, dir: &str) -> serde_json::Value {
    let cost: f64 = s
        .history
        .iter()
        .filter_map(|row| match &row.entry {
            TranscriptEntry::Usage { cost_usd, .. } => *cost_usd,
            _ => None,
        })
        .sum();
    let (used, window) = s.context_gauge.map_or((0, 0), |gauge| (gauge.used, gauge.window));
    serde_json::json!({
        "hook_event_name": "Status",
        "session_id": s.session_id,
        "cwd": dir,
        "version": env!("CARGO_PKG_VERSION"),
        "model": { "id": s.model, "display_name": s.model },
        "workspace": { "current_dir": dir, "project_dir": dir },
        "cost": { "total_cost_usd": cost },
        "context_window": {
            "total_input_tokens": s.cumulative_usage.input_tokens,
            "total_output_tokens": s.cumulative_usage.output_tokens,
            "context_window_size": window,
            "used_tokens": used,
            "used_percentage": (used * 100).checked_div(window),
        },
        "provider": s.provider,
        "effort": s.effort_label,
        "approval_mode": s.approval_mode_label,
        "goal": s.goal,
        "running": s.running,
        "background_commands": s.job_rows.iter().filter(|job| job.running).count(),
    })
}

/// The first line of the output, without colour codes or control characters.
fn shown(output: &str) -> String {
    let mut out = String::new();
    let mut chars = output.trim_start().lines().next().unwrap_or_default().chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // `ESC [ ... letter`; any other sequence is one more character.
            if chars.next() == Some('[') {
                let _ = chars.by_ref().find(|c| ('@'..='~').contains(c));
            }
        } else {
            out.push(c);
        }
    }
    teumi_view::short(teumi_view::sanitize_display(&out).trim_end(), SHOWN)
}

/// Runs the command once.
fn run(command: &str, dir: &str, input: &str) -> Result<String, String> {
    let mut child = Command::new("sh")
        .args(["-c", command])
        .current_dir(if Path::new(dir).is_dir() { dir } else { "/" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that does not read its input is fine.
        let _ = stdin.write_all(input.as_bytes());
    }
    // The pipe closes when the command ends, or when it is stopped below.
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(stdout) = stdout {
            let _ = stdout.take(OUTPUT).read_to_end(&mut out);
        }
        String::from_utf8_lossy(&out).into_owned()
    });
    let end = Instant::now() + LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return Ok(reader.join().unwrap_or_default());
            }
            Ok(Some(status)) => return Err(status.to_string()),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer in {} seconds", LIMIT.as_secs()));
            }
        }
    }
}

fn command_in(config: Option<&Path>) -> String {
    config.and_then(|path| crate::prefs::get(path, STATUSLINE_KEY)).unwrap_or_default()
}

/// Runs the user's command when what it is told has changed.
pub struct Runner {
    config: Option<PathBuf>,
    /// Empty when the user set none.
    command: String,
    dir: String,
    last: String,
    next: Instant,
    busy: Arc<AtomicBool>,
}

impl Runner {
    pub fn new(config: Option<&Path>, dir: &str) -> Self {
        Self {
            command: command_in(config),
            config: config.map(Path::to_path_buf),
            dir: dir.to_string(),
            last: String::new(),
            next: Instant::now(),
            busy: Arc::default(),
        }
    }

    /// Starts the command, beside the screen, when it is due. `done` is called
    /// once its line is there.
    pub fn tick(
        &mut self,
        snapshot: Option<&ViewModelSnapshot>,
        done: impl FnOnce() + Send + 'static,
    ) {
        if CHANGED.swap(false, Ordering::SeqCst) {
            self.command = command_in(self.config.as_deref());
            self.last.clear();
            if self.command.is_empty() {
                LINE.lock().unwrap_or_else(|e| e.into_inner()).clear();
                return done();
            }
        }
        if self.command.is_empty() {
            return;
        }
        let now = Instant::now();
        let Some(snapshot) = snapshot.filter(|_| now >= self.next) else {
            return;
        };
        self.next = now + EVERY;
        if self.busy.load(Ordering::SeqCst) {
            return;
        }
        let input = input(snapshot, &self.dir).to_string();
        if input == self.last {
            return;
        }
        self.last.clone_from(&input);
        self.busy.store(true, Ordering::SeqCst);
        let (busy, command, dir) = (self.busy.clone(), self.command.clone(), self.dir.clone());
        std::thread::spawn(move || {
            let line = match run(&command, &dir, &input) {
                Ok(output) => shown(&output),
                Err(why) => format!("statusline: {why}"),
            };
            *LINE.lock().unwrap_or_else(|e| e.into_inner()) = line;
            busy.store(false, Ordering::SeqCst);
            done();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_reads_the_session_and_its_first_line_shows() {
        let snapshot = ViewModelSnapshot {
            model: "claude-opus-5".into(),
            context_gauge: Some(teumi_protocol::ContextGaugeWire { used: 45_000, window: 180_000 }),
            ..Default::default()
        };
        let input = input(&snapshot, "/w");
        assert_eq!(input["model"]["display_name"], "claude-opus-5");
        assert_eq!(input["context_window"]["used_percentage"], 25);
        assert_eq!(input["workspace"]["current_dir"], "/w");

        let said = run("grep -o claude-opus-5 | head -1; echo two", "/", &input.to_string());
        assert_eq!(shown(&said.unwrap()), "claude-opus-5");
        assert_eq!(shown("\x1b[1;32mgreen\x1b[0m\x07 text  \nnext"), "green? text");
        assert!(run("exit 3", "/nowhere", "").unwrap_err().contains('3'));
        assert_eq!(run("true", "/", &"x".repeat(200_000)), Ok(String::new()));
    }

    #[test]
    fn the_command_is_saved_as_typed_and_off_removes_it() {
        let dir = std::env::temp_dir().join(format!("teumi-line-{}", uuid::Uuid::new_v4()));
        let file = dir.join("app.toml");
        assert!(configure(Some(&file), "").starts_with("/statusline <command>"));
        let command = r#"jq -r ".model.id + \" = me\"""#;
        assert_eq!(configure(Some(&file), command), "status line set");
        assert_eq!(command_in(Some(&file)), command);
        assert_eq!(configure(Some(&file), "off"), "status line off");
        assert_eq!(command_in(Some(&file)), "");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
