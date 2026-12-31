//! Several Teumi processes on one machine (one per terminal window): how a
//! window learns about the servers and sessions of the others.
//!
//! - [`ServerRecord`]: a small JSON file next to a server's unix socket
//!   (`serve.sock` -> `serve.json`) that says which folder it serves and
//!   whether a window started it for itself.
//! - [`SessionLease`]: an advisory lock on `<sessions dir>/<id>.lock`, held
//!   by the server a session is live in. Two servers share the sessions
//!   directory, so the lease keeps them from writing one transcript at the
//!   same time. The system drops the lock when the process ends, however it
//!   ends.
//! - [`FileLock`]: the same lock for a read-modify-write of a shared file.
//!
//! Native only in practice: a browser build compiles it but never calls it.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// What a server process writes to its log before each part of its start, so
/// that the window waiting for it can say what holds it up. Windows share the
/// log: the process id tells whose line it is. `step` completes "It was still
/// ...".
pub fn start_step(pid: u32, step: &str) -> String {
    format!("{}{step}", step_mark(pid))
}

/// The last [`start_step`] of process `pid` in `log`.
pub fn last_start_step(log: &str, pid: u32) -> Option<&str> {
    let mark = step_mark(pid);
    let step = log
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(&mark))?;
    Some(step.trim())
}

fn step_mark(pid: u32) -> String {
    format!("teumi serve {pid} is ")
}

/// One running server, as other processes see it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRecord {
    pub pid: u32,
    /// Where it answers: `unix:<path>`.
    pub address: String,
    /// The folder its sessions run in.
    pub working_dir: PathBuf,
    /// Started by a terminal window for itself: it stops with that window,
    /// so another window never relies on it.
    #[serde(default)]
    pub for_app: bool,
}

impl ServerRecord {
    /// The record file of the server listening on `socket`.
    pub fn path_for(socket: &Path) -> PathBuf {
        socket.with_extension("json")
    }

    /// Writes the record next to `socket` (owner-only, temp file + rename).
    pub fn write(&self, socket: &Path) -> std::io::Result<()> {
        let path = Self::path_for(socket);
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let bytes = serde_json::to_vec(self)?;
        private_options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut file| file.write_all(&bytes))?;
        std::fs::rename(&tmp, &path)
    }

    /// The record next to `socket`; `None` when there is none or it cannot
    /// be read. A record outlives a killed server: probe the socket first.
    pub fn read(socket: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path_for(socket)).ok()?).ok()
    }

    /// Whether this server serves `folder` (compared after resolving links).
    pub fn serves(&self, folder: &Path) -> bool {
        let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        resolve(&self.working_dir) == resolve(folder)
    }
}

/// Owner-only (0600) open options.
fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Whether `file` is still the file at `path` (a lock taken on a file that
/// was removed meanwhile protects nothing).
fn is_current(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), std::fs::metadata(path)) {
            (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        path.exists()
    }
}

/// How often a taken lock is tried again before it counts as held. A process
/// that only looks (see [`lease_holder`]) holds it for a moment.
const CLAIM_TRIES: u32 = 5;
const CLAIM_PAUSE: Duration = Duration::from_millis(10);

/// The lock file of session `id`.
pub fn lease_path(sessions_dir: &Path, id: Uuid) -> PathBuf {
    sessions_dir.join(format!("{id}.lock"))
}

/// Why a session could not be claimed.
#[derive(Debug)]
pub enum ClaimError {
    /// Another process has it; its record, when readable.
    Held(Option<ServerRecord>),
    /// The lock file could not be used (a read-only or lock-less file system).
    Io(std::io::Error),
}

/// A session claimed by this process, until dropped.
#[derive(Debug)]
pub struct SessionLease {
    file: File,
    path: PathBuf,
}

impl SessionLease {
    /// Claims session `id` for `holder`.
    pub fn claim(sessions_dir: &Path, id: Uuid, holder: &ServerRecord) -> Result<Self, ClaimError> {
        let path = lease_path(sessions_dir, id);
        let mut tries = 0;
        loop {
            let mut file = private_options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .map_err(ClaimError::Io)?;
            match file.try_lock() {
                Ok(()) if is_current(&file, &path) => {
                    // The content only helps others find the holder.
                    let bytes = serde_json::to_vec(holder).unwrap_or_default();
                    let _ = file.set_len(0);
                    let _ = file.write_all(&bytes);
                    return Ok(Self { file, path });
                }
                // Removed between the open and the lock: open the new file.
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    tries += 1;
                    if tries >= CLAIM_TRIES {
                        return Err(ClaimError::Held(read_holder(&mut file)));
                    }
                    std::thread::sleep(CLAIM_PAUSE);
                }
                Err(TryLockError::Error(e)) => return Err(ClaimError::Io(e)),
            }
        }
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        // Remove while still locked: a process that opened this file sees it
        // is no longer the current one and opens the next.
        if is_current(&self.file, &self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

fn read_holder(file: &mut File) -> Option<ServerRecord> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

/// Who has session `id` open now. `None`: nobody. `Some(None)`: a process
/// whose record cannot be read.
pub fn lease_holder(sessions_dir: &Path, id: Uuid) -> Option<Option<ServerRecord>> {
    let mut file = File::open(lease_path(sessions_dir, id)).ok()?;
    match file.try_lock_shared() {
        Err(TryLockError::WouldBlock) => Some(read_holder(&mut file)),
        _ => None,
    }
}

/// Every session some process has open now, without those of the server
/// `mine`: it opens a session by itself when that one has a loop or a schedule.
pub fn held_sessions(sessions_dir: &Path, mine: Option<u32>) -> Vec<Uuid> {
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            Uuid::parse_str(name.to_str()?.strip_suffix(".lock")?).ok()
        })
        .filter(|id| match lease_holder(sessions_dir, *id) {
            Some(Some(holder)) => Some(holder.pid) != mine,
            Some(None) => true,
            None => false,
        })
        .collect()
}

/// An exclusive lock on a file of its own, until dropped. The file stays on
/// disk (it is empty).
#[derive(Debug)]
pub struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    fn open(path: &Path) -> std::io::Result<File> {
        private_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }

    /// Takes the lock if nobody has it. On a file system without locks it is
    /// always free: there is nothing to wait for.
    pub fn try_take(path: &Path) -> Option<Self> {
        Self::lock(Self::open(path).ok()?)
    }

    fn lock(file: File) -> Option<Self> {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => None,
            _ => Some(Self(file)),
        }
    }

    /// The same with a folder that is there already, which gets no file for
    /// it. `Err` when a folder cannot be opened, as on Windows.
    pub fn try_take_folder(folder: &Path) -> std::io::Result<Option<Self>> {
        File::open(folder).map(Self::lock)
    }

    /// Takes the lock, waiting up to `wait` for another holder.
    pub fn take(path: &Path, wait: Duration) -> Option<Self> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(lock) = Self::try_take(path) {
                return Some(lock);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(CLAIM_PAUSE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("teumi-instances-{name}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_window_finds_the_last_step_of_its_own_server() {
        let log = [
            start_step(7, "reading its settings"),
            start_step(77, "opening its address"),
            start_step(7, "setting up the models"),
            "INFO something else".to_string(),
        ];
        let log = log.join("\n");
        assert_eq!(last_start_step(&log, 7), Some("setting up the models"));
        assert_eq!(last_start_step(&log, 77), Some("opening its address"));
        assert_eq!(last_start_step(&log, 8), None);
    }

    fn record(folder: &Path) -> ServerRecord {
        ServerRecord {
            pid: 7,
            address: "unix:/x.sock".into(),
            working_dir: folder.to_path_buf(),
            for_app: true,
        }
    }

    #[test]
    fn a_record_round_trips_next_to_its_socket() {
        let dir = dir("record");
        let socket = dir.join("serve.sock");
        assert_eq!(ServerRecord::read(&socket), None);
        record(&dir).write(&socket).unwrap();
        let read = ServerRecord::read(&socket).unwrap();
        assert_eq!(read, record(&dir));
        assert!(dir.join("serve.json").is_file());
        assert!(read.serves(&dir.join(".")));
        assert!(!read.serves(&std::env::temp_dir()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_has_one_holder_at_a_time_and_names_it() {
        let dir = dir("lease");
        let id = Uuid::new_v4();
        assert_eq!(lease_holder(&dir, id), None);
        let lease = SessionLease::claim(&dir, id, &record(&dir)).unwrap();
        assert_eq!(lease_holder(&dir, id), Some(Some(record(&dir))));
        assert_eq!(held_sessions(&dir, None), vec![id]);
        let holder = record(&dir).pid;
        assert_eq!(held_sessions(&dir, Some(holder + 1)), vec![id]);
        assert!(
            held_sessions(&dir, Some(holder)).is_empty(),
            "its own are not elsewhere"
        );
        match SessionLease::claim(&dir, id, &record(&dir)) {
            Err(ClaimError::Held(Some(holder))) => assert_eq!(holder, record(&dir)),
            other => panic!("expected a held session, got {other:?}"),
        }
        // Another session is free.
        SessionLease::claim(&dir, Uuid::new_v4(), &record(&dir)).unwrap();
        drop(lease);
        assert_eq!(lease_holder(&dir, id), None);
        assert!(
            !lease_path(&dir, id).exists(),
            "a released lease is removed"
        );
        SessionLease::claim(&dir, id, &record(&dir)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lock_file_left_by_a_killed_process_is_free() {
        let dir = dir("stale");
        let id = Uuid::new_v4();
        std::fs::write(lease_path(&dir, id), b"{}").unwrap();
        assert_eq!(lease_holder(&dir, id), None);
        SessionLease::claim(&dir, id, &record(&dir)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn claims_racing_for_one_session_have_one_winner() {
        let dir = dir("race");
        let id = Uuid::new_v4();
        let gate = std::sync::Barrier::new(8);
        let winners: Vec<SessionLease> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        SessionLease::claim(&dir, id, &record(&dir)).ok()
                    })
                })
                .collect();
            runs.into_iter().filter_map(|r| r.join().unwrap()).collect()
        });
        assert_eq!(winners.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_lock_excludes_and_releases() {
        let dir = dir("filelock");
        let path = dir.join("x.lock");
        let held = FileLock::try_take(&path).unwrap();
        assert!(FileLock::try_take(&path).is_none());
        assert!(FileLock::take(&path, Duration::from_millis(30)).is_none());
        drop(held);
        assert!(FileLock::take(&path, Duration::from_millis(30)).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
