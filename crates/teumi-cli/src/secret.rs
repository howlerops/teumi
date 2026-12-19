//! Hidden entry of a secret on the terminal (`modron auth set`, `auth add`).
//!
//! On a terminal the key is read with the tty's echo off, so it never lands
//! in the scrollback. Piped stdin keeps the plain line read (a secret piped
//! in never touched the screen anyway). The choice between the two
//! ([`input_mode`]) and the byte handling of the hidden read ([`feed`]) are
//! pure so they are tested without a terminal; only [`read_hidden_tty`] talks
//! to termios.

use std::io::{self, BufRead, IsTerminal, Read, Write};

/// How a secret line is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputMode {
    /// Terminal: echo off while the line is typed.
    Hidden,
    /// Pipe or file: read one line as it is.
    Piped,
}

/// The read mode for a stdin that is (or is not) a terminal.
pub(crate) fn input_mode(stdin_is_terminal: bool) -> InputMode {
    if stdin_is_terminal {
        InputMode::Hidden
    } else {
        InputMode::Piped
    }
}

/// What one input byte did to the line being typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Feed {
    More,
    Done,
    Cancel,
}

/// Fold one byte into `line` (the bytes typed so far). Enter and Ctrl+D end
/// the line, Ctrl+C cancels, Backspace drops the last character, Ctrl+U
/// clears the line; other control bytes are ignored.
pub(crate) fn feed(line: &mut Vec<u8>, byte: u8) -> Feed {
    match byte {
        b'\r' | b'\n' | 0x04 => Feed::Done,
        0x03 => Feed::Cancel,
        0x7f | 0x08 => {
            // Drop one UTF-8 character: its continuation bytes, then its lead.
            while let Some(last) = line.pop() {
                if last & 0xC0 != 0x80 {
                    break;
                }
            }
            Feed::More
        }
        0x15 => {
            line.clear();
            Feed::More
        }
        b if b < 0x20 => Feed::More,
        b => {
            line.push(b);
            Feed::More
        }
    }
}

/// Read one secret line from `reader` as it is (the piped branch). The line
/// ending is stripped; surrounding spaces are trimmed.
pub(crate) fn read_piped<R: BufRead>(reader: &mut R) -> io::Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Print `prompt` and read one secret line from stdin: hidden on a terminal,
/// plain otherwise.
pub(crate) fn read_secret(prompt: &str) -> io::Result<String> {
    let stdin = io::stdin();
    match input_mode(stdin.is_terminal()) {
        InputMode::Piped => read_piped(&mut stdin.lock()),
        InputMode::Hidden => {
            let mut err = io::stderr();
            write!(err, "{prompt}")?;
            err.flush()?;
            let line = read_hidden_tty();
            // Enter was not echoed: end the prompt's line.
            writeln!(err)?;
            line
        }
    }
}

/// Restores the terminal attributes when dropped, on every exit path.
struct Restore {
    fd: libc::c_int,
    saved: libc::termios,
}

impl Drop for Restore {
    fn drop(&mut self) {
        // SAFETY: `saved` came from tcgetattr on this fd.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.saved);
        }
    }
}

/// Read a line from the terminal with echo and line buffering off. Falls back
/// to a plain read when the terminal attributes cannot be changed.
fn read_hidden_tty() -> io::Result<String> {
    let fd = libc::STDIN_FILENO;
    // SAFETY: termios is plain data; tcgetattr fills it on success.
    let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `attrs` is a valid out-pointer for the duration of the call.
    if unsafe { libc::tcgetattr(fd, &mut attrs) } != 0 {
        return read_piped(&mut io::stdin().lock());
    }
    let guard = Restore { fd, saved: attrs };
    attrs.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
    attrs.c_cc[libc::VMIN] = 1;
    attrs.c_cc[libc::VTIME] = 0;
    // SAFETY: `attrs` is a valid termios derived from the current one.
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &attrs) } != 0 {
        drop(guard);
        return read_piped(&mut io::stdin().lock());
    }
    let mut line = Vec::new();
    let mut stdin = io::stdin().lock();
    let mut byte = [0u8; 1];
    let outcome = loop {
        match stdin.read(&mut byte) {
            Ok(0) => break Feed::Done,
            Ok(_) => match feed(&mut line, byte[0]) {
                Feed::More => {}
                done => break done,
            },
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    };
    drop(guard);
    if outcome == Feed::Cancel {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    Ok(String::from_utf8_lossy(&line).trim().to_string())
}

/// A confirmation form of a saved key that shows enough to recognise it and
/// nothing usable: `sk-ant-...AbCd`. Keys of twelve characters or fewer show
/// only an ellipsis.
pub(crate) fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "...".to_string();
    }
    let head: String = chars[..7].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(bytes: &[u8]) -> (Vec<u8>, Feed) {
        let mut line = Vec::new();
        for &b in bytes {
            match feed(&mut line, b) {
                Feed::More => {}
                done => return (line, done),
            }
        }
        (line, Feed::More)
    }

    #[test]
    fn a_terminal_reads_hidden_and_a_pipe_reads_plain() {
        assert_eq!(input_mode(true), InputMode::Hidden);
        assert_eq!(input_mode(false), InputMode::Piped);
    }

    #[test]
    fn the_pipe_branch_reads_one_trimmed_line() {
        let mut input = io::Cursor::new(b"  sk-ant-secret \nsecond line\n".to_vec());
        assert_eq!(read_piped(&mut input).unwrap(), "sk-ant-secret");
        assert_eq!(read_piped(&mut input).unwrap(), "second line");
        assert_eq!(read_piped(&mut input).unwrap(), "", "end of input is empty");
    }

    #[test]
    fn enter_ends_the_line_and_the_bytes_before_it_are_kept() {
        let (line, end) = typed(b"abc\r");
        assert_eq!((line.as_slice(), end), (&b"abc"[..], Feed::Done));
        let (line, end) = typed(b"abc\n");
        assert_eq!((line.as_slice(), end), (&b"abc"[..], Feed::Done));
    }

    #[test]
    fn ctrl_c_cancels_and_ctrl_u_clears() {
        assert_eq!(typed(b"abc\x03").1, Feed::Cancel);
        let (line, end) = typed(b"abc\x15xy\r");
        assert_eq!((line.as_slice(), end), (&b"xy"[..], Feed::Done));
    }

    #[test]
    fn backspace_drops_one_character_even_a_multibyte_one() {
        let (line, _) = typed(b"ab\x7f\r");
        assert_eq!(line, b"a");
        let mut bytes = "a\u{e9}".as_bytes().to_vec();
        bytes.extend([0x7f, b'\r']);
        let (line, _) = typed(&bytes);
        assert_eq!(line, b"a");
        let (line, _) = typed(b"\x7f\x7f\r");
        assert!(line.is_empty(), "backspace on an empty line is harmless");
    }

    #[test]
    fn other_control_bytes_are_ignored() {
        let (line, _) = typed(b"a\x1b\x00b\r");
        assert_eq!(line, b"ab");
    }

    #[test]
    fn the_confirmation_shows_head_and_tail_only() {
        assert_eq!(mask("sk-ant-api03-XXXXXXXXXXXXAbCd"), "sk-ant-...AbCd");
        assert_eq!(mask("short-key"), "...");
        assert_eq!(mask("123456789012"), "...");
        assert_eq!(mask("1234567890123"), "1234567...0123");
    }
}
