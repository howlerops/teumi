//! Lock files shared by the memory store and the OAuth token refresh: a
//! file created exclusively, holding a token unique to its holder.
//!
//! The token is what makes a stale-lock takeover and the release safe. A
//! lock is only ever removed by name after checking that it is still the
//! lock that was looked at: `Drop` removes the file only while it holds this
//! holder's token, and a stale lock is first moved aside and then checked,
//! so two waiters that saw the same stale lock cannot both delete it (the
//! second would otherwise delete the lock the first one just took).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A string no other lock attempt (in this or another process) produces.
fn unique_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}.{nanos}.{seq}", std::process::id())
}

/// A held lock file. Dropping it removes the file, unless another holder
/// has taken the lock over in the meantime (this holder outlived the stale
/// bound): then the file is theirs and stays.
#[derive(Debug)]
pub(crate) struct LockFile {
    path: PathBuf,
    token: String,
}

impl Drop for LockFile {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).is_ok_and(|held| held == self.token) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// One attempt at a lock (see [`try_acquire`]).
#[derive(Debug)]
pub(crate) enum TryLock {
    Held(LockFile),
    /// A live holder has it; poll again.
    Busy,
    /// The lock file cannot be created at all (missing or unwritable
    /// directory): there is nothing to wait for.
    Unavailable,
}

/// Try once to take the lock at `path`. A lock file whose last write is
/// older than `stale_after` was left by a dead process and is taken over.
pub(crate) fn try_acquire(path: &Path, stale_after: Duration) -> TryLock {
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                let token = unique_token();
                // A lock whose token could not be written is still held,
                // but `Drop` could never recognise it: give it up instead.
                if std::io::Write::write_all(&mut file, token.as_bytes()).is_err() {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return TryLock::Unavailable;
                }
                return TryLock::Held(LockFile {
                    path: path.to_path_buf(),
                    token,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let cleared = observe(path).is_some_and(|seen| {
                    seen.stale(stale_after) && retire(path, &seen, stale_after)
                });
                if !cleared {
                    return TryLock::Busy;
                }
                tracing::warn!(lock = %path.display(), "took over a stale lock file");
            }
            Err(_) => return TryLock::Unavailable,
        }
    }
}

/// What a lock file looked like at one moment.
struct Observed {
    token: String,
    modified: Option<SystemTime>,
}

impl Observed {
    fn stale(&self, stale_after: Duration) -> bool {
        self.modified
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= stale_after)
    }
}

fn observe(path: &Path) -> Option<Observed> {
    let token = std::fs::read_to_string(path).ok()?;
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    Some(Observed { token, modified })
}

/// Remove the stale lock `seen` at `path`, and only that lock. Returns
/// whether the path is now free to be taken.
///
/// The file is moved aside first, under a name only this call uses, and
/// then compared with what was seen. Of several waiters that saw the same
/// stale lock, one moves it; any other moves nothing, or the lock the first
/// has just created, which does not match `seen` and is put back.
fn retire(path: &Path, seen: &Observed, stale_after: Duration) -> bool {
    let mut grave = path.as_os_str().to_os_string();
    grave.push(format!(".stale.{}", unique_token()));
    let grave = PathBuf::from(grave);
    match std::fs::rename(path, &grave) {
        Ok(()) => {}
        // Someone else cleared it already: the path may be free.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    let same = observe(&grave).is_some_and(|moved| {
        moved.token == seen.token && moved.modified == seen.modified && moved.stale(stale_after)
    });
    if !same {
        // A live lock, taken after `seen` was read: give it back. The link
        // never replaces a lock created in the gap; that holder keeps the
        // path and this one loses its file (it stays the rarer of two bad
        // outcomes, and neither holder's `Drop` removes the other's file).
        if let Err(err) = std::fs::hard_link(&grave, path) {
            tracing::warn!(lock = %path.display(), error = %err, "could not put back a live lock file");
        }
    }
    let _ = std::fs::remove_file(&grave);
    same
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEVER: Duration = Duration::from_secs(3600);

    fn held(outcome: TryLock) -> LockFile {
        match outcome {
            TryLock::Held(lock) => lock,
            other => panic!("expected the lock, got {other:?}"),
        }
    }

    #[test]
    fn a_fresh_lock_is_busy_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let lock = held(try_acquire(&path, NEVER));
        assert!(matches!(try_acquire(&path, NEVER), TryLock::Busy));
        drop(lock);
        assert!(!path.exists());
        drop(held(try_acquire(&path, NEVER)));
    }

    #[test]
    fn a_missing_directory_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent").join("x.lock");
        assert!(matches!(try_acquire(&path, NEVER), TryLock::Unavailable));
    }

    #[test]
    fn a_stale_lock_is_taken_over_and_leaves_no_grave() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        // A lock in the old format (empty file) from a process that died.
        std::fs::write(&path, "").unwrap();
        let lock = held(try_acquire(&path, Duration::ZERO));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), lock.token);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("x.lock")]);
    }

    /// C12: a holder that outlived the stale bound must not delete the lock
    /// of whoever took over.
    #[test]
    fn drop_leaves_a_lock_that_is_no_longer_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = held(try_acquire(&path, NEVER));
        // Another process judged the lock stale and took it.
        let second = held(try_acquire(&path, Duration::ZERO));
        drop(first);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            second.token,
            "the second holder's lock survives the first holder's drop"
        );
        drop(second);
        assert!(!path.exists());
    }

    /// C12: two waiters see the same stale lock; the first takes over, and
    /// the second, acting on what it saw earlier, must not remove the new
    /// lock.
    #[test]
    fn retiring_a_lock_that_changed_since_it_was_seen_puts_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        std::fs::write(&path, "dead-holder").unwrap();
        let seen = observe(&path).unwrap();
        // The first waiter wins: stale lock gone, its own lock in place.
        std::fs::remove_file(&path).unwrap();
        let winner = held(try_acquire(&path, NEVER));
        // The second waiter now acts on its stale observation.
        assert!(!retire(&path, &seen, Duration::ZERO));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), winner.token);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(winner);
        assert!(!path.exists());
    }
}
