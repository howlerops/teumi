//! What the app hands to the machine around it: text for the clipboard
//! (`/copy`), a saved file (`/export`), and an alert for a user who is
//! looking at another window. The terminal writes escape sequences from its
//! UI loop only ([`take_terminal`]), so they never land inside a frame. The
//! web's versions of copy and save live in `web.rs`.

#[cfg(not(target_arch = "wasm32"))]
pub use native::*;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Escape sequences waiting for the UI loop.
    static TERMINAL: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// Alert texts waiting for the UI loop, which knows whether the user is
    /// looking.
    static ALERTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn push(slot: &Mutex<Vec<String>>, text: String) {
        if let Ok(mut list) = slot.lock() {
            list.push(text);
        }
    }

    fn take(slot: &Mutex<Vec<String>>) -> Vec<String> {
        slot.lock().map(|mut list| std::mem::take(&mut *list)).unwrap_or_default()
    }

    /// The sequences to write to the terminal now, between two frames.
    pub fn take_terminal() -> Vec<String> {
        take(&TERMINAL)
    }

    pub fn push_alert(text: String) {
        push(&ALERTS, text);
    }

    pub fn take_alerts() -> Vec<String> {
        take(&ALERTS)
    }

    // ---- Clipboard ----

    /// The most text an OSC 52 copy carries (xterm's limit, in base64 bytes).
    const OSC52_MAX: usize = 100_000;
    /// How long a clipboard tool may take.
    const TOOL_TIMEOUT: Duration = Duration::from_secs(2);

    /// Puts `text` on the user's clipboard. On this machine a clipboard tool
    /// does it; over SSH, or with no tool, the terminal is asked to (OSC 52).
    pub fn copy(text: &str) -> Result<(), String> {
        let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if !(set("SSH_CONNECTION") || set("SSH_TTY")) {
            let tools: &[&[&str]] = if cfg!(target_os = "macos") {
                &[&["pbcopy"]]
            } else {
                &[
                    &["wl-copy"],
                    &["xclip", "-selection", "clipboard"],
                    &["xsel", "--clipboard", "--input"],
                ]
            };
            // Without a display the Linux tools fail, some of them slowly.
            let display = cfg!(target_os = "macos") || set("WAYLAND_DISPLAY") || set("DISPLAY");
            if display && tools.iter().any(|tool| run_tool(tool, text)) {
                return Ok(());
            }
        }
        let data = base64(text.as_bytes());
        if data.len() > OSC52_MAX {
            return Err("too long for this terminal's clipboard: use /export".to_string());
        }
        push(&TERMINAL, format!("\x1b]52;c;{data}\x07"));
        Ok(())
    }

    /// Runs one clipboard tool with `text` on its input. False when it is not
    /// installed, fails, or hangs. (`wl-copy` and `xclip` leave a child that
    /// serves the clipboard, so their output is not awaited.)
    fn run_tool(argv: &[&str], text: &str) -> bool {
        let child = Command::new(argv[0])
            .args(&argv[1..])
            // pbcopy reads its input in this charset; an app that was not
            // started from a login shell may have none set.
            .env("LC_CTYPE", "UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return false };
        let fed =
            child.stdin.take().is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
        let until = Instant::now() + TOOL_TIMEOUT;
        while Instant::now() < until {
            match child.try_wait() {
                Ok(Some(status)) => return fed && status.success(),
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => return false,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }

    /// Opens a web address in the user's browser. Over SSH there is none to
    /// open here: the address is copied. The error is what to tell the user.
    pub fn open(url: &str) -> Result<(), String> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err("only web addresses open from here".into());
        }
        let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let mac = cfg!(target_os = "macos");
        let far = set("SSH_CONNECTION") || set("SSH_TTY");
        if !far && (mac || set("WAYLAND_DISPLAY") || set("DISPLAY")) {
            let tool = if mac { "open" } else { "xdg-open" };
            let child = Command::new(tool)
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                // Reaped on the side: some browsers stay in the foreground.
                std::thread::spawn(move || child.wait());
                return Ok(());
            }
        }
        copy(url)?;
        Err("copied the address: open it in your browser".into())
    }

    fn base64(bytes: &[u8]) -> String {
        const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let word =
                chunk.iter().fold(0u32, |w, b| w << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ABC[(word >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    // ---- Export ----

    /// Saves an export under `dir`: to `target` when the user named one (a
    /// folder takes the suggested name), else to the suggested name, numbered
    /// when it is taken. A file the user named is never overwritten.
    pub fn save(
        dir: &Path,
        target: Option<&str>,
        suggested: &str,
        text: &str,
    ) -> Result<PathBuf, String> {
        // The name comes from the server: a bare file name, nothing else.
        let suggested = Path::new(suggested)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("teumi-session.md");
        let mut path = match target {
            None => dir.join(suggested),
            Some(name) => {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                match (name.strip_prefix("~/"), home) {
                    (Some(rest), Some(home)) => home.join(rest),
                    _ => dir.join(name),
                }
            }
        };
        let numbered = target.is_none() || path.is_dir();
        if path.is_dir() {
            path = path.join(suggested);
        }
        let first = path.clone();
        for n in 2..100 {
            let made = std::fs::OpenOptions::new().write(true).create_new(true).open(&path);
            match made {
                Ok(mut file) => {
                    file.write_all(text.as_bytes())
                        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
                    return Ok(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && numbered => {
                    let stem = first.file_stem().unwrap_or_default().to_string_lossy();
                    path = first.with_file_name(format!("{stem}-{n}.md"));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(format!("{} already exists: give another name", path.display()));
                }
                Err(e) => return Err(format!("could not write {}: {e}", path.display())),
            }
        }
        Err(format!("too many exports named {}", first.display()))
    }

    // ---- Alerts ----

    /// How long without a key counts as away, in a terminal that does not
    /// report its focus.
    const AWAY_AFTER: Duration = Duration::from_secs(30);

    /// Whether to alert now: the window is not focused, or the terminal never
    /// said and no key came for a while.
    pub fn away(focused: Option<bool>, since_key: Duration) -> bool {
        match focused {
            Some(focused) => !focused,
            None => since_key >= AWAY_AFTER,
        }
    }

    /// The bytes that alert the user: a desktop notification where the
    /// terminal shows one (OSC 9), else the bell. `env` reads a variable.
    pub fn alert_sequence(text: &str, env: impl Fn(&str) -> Option<String>) -> String {
        const BELL: &str = "\x07";
        let is = |name: &str, values: &[&str]| {
            env(name).is_some_and(|v| values.iter().any(|want| v == *want))
        };
        // A multiplexer keeps the sequence to itself; it passes the bell on.
        let multiplexed = env("TMUX").is_some() || env("STY").is_some();
        let shows = is("TERM_PROGRAM", &["iTerm.app", "ghostty", "WezTerm"])
            || is("TERM", &["xterm-kitty", "xterm-ghostty"]);
        if multiplexed || !shows {
            return BELL.to_string();
        }
        let text: String = text.chars().filter(|c| !c.is_control()).take(160).collect();
        format!("\x1b]9;Teumi: {text}{BELL}")
    }

    /// The `alerts` line of `app.toml`: on unless it says off.
    pub const ALERTS_KEY: &str = "alerts";

    /// Whether alerts are on.
    pub fn alerts_on(config: Option<&Path>) -> bool {
        config
            .and_then(|path| crate::prefs::get(path, ALERTS_KEY))
            .is_none_or(|value| value != "off")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn base64_matches_the_standard_vectors() {
            for (text, want) in
                [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")]
            {
                assert_eq!(base64(text.as_bytes()), want);
            }
            assert_eq!(base64(&[0xff, 0xfe, 0xfd, 0xfc]), "//79/A==");
        }

        #[test]
        fn an_export_never_overwrites_a_file() {
            let dir = std::env::temp_dir().join(format!("teumi-export-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let read = |path: &Path| std::fs::read_to_string(path).unwrap();
            let first = save(&dir, None, "teumi-a.md", "one").unwrap();
            assert_eq!(first, dir.join("teumi-a.md"));
            let second = save(&dir, None, "teumi-a.md", "two").unwrap();
            assert_eq!(second, dir.join("teumi-a-2.md"));
            assert_eq!((read(&first).as_str(), read(&second).as_str()), ("one", "two"));
            let named = save(&dir, Some("notes.md"), "teumi-a.md", "three").unwrap();
            assert_eq!(named, dir.join("notes.md"));
            let refused = save(&dir, Some("notes.md"), "teumi-a.md", "four").unwrap_err();
            assert!(refused.contains("already exists"), "{refused}");
            assert_eq!(read(&named), "three");
            // A server's name cannot leave the folder.
            let kept = save(&dir, None, "../../evil.md", "five").unwrap();
            assert_eq!(kept, dir.join("evil.md"));
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn alerts_only_reach_a_user_who_is_away() {
            assert!(!away(Some(true), Duration::from_secs(600)));
            assert!(away(Some(false), Duration::ZERO));
            assert!(!away(None, Duration::from_secs(3)));
            assert!(away(None, Duration::from_secs(31)));
        }

        #[test]
        fn alerts_use_a_notification_only_where_the_terminal_shows_one() {
            let env = |pairs: &'static [(&str, &str)]| {
                move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
            };
            assert_eq!(alert_sequence("done", env(&[("TERM_PROGRAM", "Apple_Terminal")])), "\x07");
            assert_eq!(
                alert_sequence("done: a\x1b]0;b\x07\nc", env(&[("TERM_PROGRAM", "ghostty")])),
                "\x1b]9;Teumi: done: a]0;bc\x07"
            );
            assert_eq!(
                alert_sequence("done", env(&[("TERM_PROGRAM", "ghostty"), ("TMUX", "x")])),
                "\x07"
            );
        }
    }
}
