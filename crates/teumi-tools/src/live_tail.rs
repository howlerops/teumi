//! The end of what a command printed so far, shown while it runs.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use teumi_core::live_output::{call_id, OutputSink};
use teumi_core::secrets::SessionSecrets;
use teumi_core::ToolCtx;

/// Bytes kept, and lines told, of the end of the output.
const KEEP_BYTES: usize = 8 * 1024;
const LINES: usize = 12;
/// How often a change is told. A command that is done sooner tells nothing:
/// its result is there at once.
const EVERY: Duration = Duration::from_millis(400);

#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    /// Bytes printed in all.
    printed: u64,
}

/// Both of a command's streams in the order they came.
pub struct LiveTail {
    tail: Mutex<Tail>,
    call: String,
    sink: Arc<OutputSink>,
    secrets: SessionSecrets,
}

impl LiveTail {
    /// `None` when nobody watches the call.
    pub fn of(ctx: &ToolCtx) -> Option<Arc<Self>> {
        let config = &ctx.engine.as_ref()?.config;
        Some(Arc::new(Self {
            tail: Mutex::default(),
            call: call_id()?,
            sink: config.on_output.clone()?,
            secrets: config.secrets.clone(),
        }))
    }

    pub fn push(&self, chunk: &[u8]) {
        let mut tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.printed += chunk.len() as u64;
        tail.bytes.extend_from_slice(chunk);
        if tail.bytes.len() > 2 * KEEP_BYTES {
            let cut = tail.bytes.len() - KEEP_BYTES;
            tail.bytes.drain(..cut);
        }
    }

    /// Tells the sink what is new until it is dropped; it never ends.
    pub async fn tell(&self) -> std::convert::Infallible {
        let (mut seen, mut told) = (0, String::new());
        loop {
            tokio::time::sleep(EVERY).await;
            let (bytes, printed) = {
                let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
                (tail.bytes.clone(), tail.printed)
            };
            // A line that is not finished may be half of a secret, or grow on;
            // it is shown once nothing follows (a question, a progress bar).
            let quiet = printed == seen;
            seen = printed;
            let text = String::from_utf8_lossy(&bytes);
            let cut = printed > bytes.len() as u64;
            let text = last_lines(&text, cut, quiet, &self.secrets);
            if !text.is_empty() && text != told {
                (self.sink)(&self.call, &text);
                told = text;
            }
        }
    }
}

/// The last lines of `text` that say something, as a terminal would show
/// them. `cut`: its start is missing.
fn last_lines(text: &str, cut: bool, quiet: bool, secrets: &SessionSecrets) -> String {
    let whole = match (quiet, text.rfind(['\n', '\r'])) {
        (true, _) => text,
        (false, Some(end)) => &text[..=end],
        (false, None) => return String::new(),
    };
    // Before anything is cut off, so that no half of a secret is left.
    let clean = secrets.clean_text(whole);
    let mut text = clean.as_deref().unwrap_or(whole);
    if cut {
        text = text.split_once('\n').map_or("", |(_, rest)| rest);
    }
    let text = crate::reduce::strip_ansi(text);
    let lines: Vec<&str> = text
        .lines()
        // A progress bar redraws its line: only its last state counts.
        .filter_map(|line| line.rsplit('\r').find(|part| !part.trim().is_empty()))
        .map(str::trim_end)
        .collect();
    lines[lines.len().saturating_sub(LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_lines_are_what_a_terminal_would_show() {
        let none = SessionSecrets::default();
        let show = |text: &str, cut, quiet| last_lines(text, cut, quiet, &none);
        assert_eq!(show("a\n\n  b  \nhalf", false, false), "a\n  b");
        assert_eq!(show("a\nPassword: ", false, true), "a\nPassword:");
        assert_eq!(show("no line yet", false, false), "");
        assert_eq!(show("10%\r55%\r100%\r\n", false, false), "100%");
        assert_eq!(show("\u{1b}[31mred\u{1b}[0m\n", false, false), "red");
        assert_eq!(show("tial line\nnext\n", true, false), "next");
        let many: String = (0..40).map(|n| format!("{n}\n")).collect();
        let shown = show(&many, false, false);
        assert!(
            shown.starts_with("28\n") && shown.ends_with("\n39"),
            "{shown}"
        );
    }

    #[test]
    fn a_secret_is_hidden_and_no_half_of_one_is_left() {
        let secrets = SessionSecrets::default();
        secrets.set("TOKEN", "hunter2-hunter2").unwrap();
        let show = |text: &str, cut, quiet| last_lines(text, cut, quiet, &secrets);
        assert_eq!(
            show("a hunter2-hunter2\n", false, false),
            "a [secret TOKEN]"
        );
        // Its first half has been cut off, or its second is still to come.
        assert_eq!(show("ter2-hunter2 x\nok\n", true, false), "ok");
        assert_eq!(show("ok\na hunter2-hu", false, false), "ok");
    }
}
