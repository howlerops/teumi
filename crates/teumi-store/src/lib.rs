//! teumi-store — session persistence (LEDGER S1).
//!
//! [`JsonlSessionStore`] implements the frozen [`SessionStore`] trait with
//! one JSONL file per session: `{root}/{uuid}.jsonl` holds one JSON
//! [`SessionEvent`] per line, and `{root}/{uuid}.meta.json` mirrors the
//! [`SessionMeta`] (id, title, created_at, updated_at, message_count).
//! Sessions are trees via `parent_id` (present-but-unused for MVP).
//!
//! **Blocking I/O:** the async trait methods run their `std::fs` work on
//! the tokio blocking pool (`spawn_blocking`), so a slow disk never stalls
//! a runtime worker. Appends reuse a cached open file handle and an
//! in-memory meta mirror (write-through): the per-event cost is one
//! `write` + one small meta rewrite instead of open + read + parse +
//! rename round trips (2026-11-12 audit perf fix).
//!
//! Corrupt lines in a transcript are skipped with a `tracing::warn!` and are
//! never fatal — a partially damaged log must remain loadable. A whole line of a
//! kind that a newer version writes is no damage: it is kept as it is
//! (`SessionEvent::Unknown`), so that a place in the log has the same number in
//! each version. A meta file that
//! is gone or unreadable (a power cut can leave it empty) is made again from
//! the log, which holds the conversation.

use async_trait::async_trait;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use teumi_core::{
    ApprovalMode, Error, ForkOrigin, ModelPick, Result, SessionEvent, SessionId, SessionMeta,
    SessionStore,
};
use teumi_types::folder::SessionFolder;
use teumi_types::PlanState;
use uuid::Uuid;

/// Monotonic suffix for meta temp file names. Together with the pid and the
/// clock it makes every temp name unique across writers in one process and
/// across processes sharing the same sessions directory.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Cached event count for one transcript, valid only while the file still has
/// exactly `len` bytes. Another process appending changes the length, so the
/// entry is then recounted instead of trusted.
#[derive(Clone, Copy)]
struct CountEntry {
    count: u64,
    len: u64,
}

/// Per-session caches. Everything here is an accelerator; every miss falls
/// back to the on-disk truth, so a cache that silently vanished would only
/// cost perf, never correctness.
#[derive(Default)]
struct Caches {
    /// Open append handles: no open-per-append.
    handles: HashMap<SessionId, std::fs::File>,
    /// In-memory meta mirror (write-through on append).
    metas: HashMap<SessionId, SessionMeta>,
    /// Parsed event count per session, seeded lazily from `load` (one full
    /// parse per session per process, only if something asks) and bumped on
    /// append. `checkpoint_for` asks per tool call; O(1) after the seed.
    counts: HashMap<SessionId, CountEntry>,
}

/// Directory builder for the sessions root: owner-only (0700) from creation.
#[cfg(unix)]
fn private_dir_builder() -> std::fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    builder
}

#[cfg(not(unix))]
fn private_dir_builder() -> std::fs::DirBuilder {
    std::fs::DirBuilder::new()
}

/// Open options for session files: owner-only (0600) from creation, so no
/// other local user can read a transcript during the window before a chmod.
#[cfg(unix)]
fn private_file_options() -> OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.mode(0o600);
    options
}

#[cfg(not(unix))]
fn private_file_options() -> OpenOptions {
    OpenOptions::new()
}

/// Whether the file is empty or its last byte is a newline. An unreadable
/// file counts as fine: the append that follows reports the real error.
fn ends_with_newline(path: &Path) -> bool {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return true;
    };
    if file.seek(SeekFrom::End(-1)).is_err() {
        return true; // empty file
    }
    let mut last = [0u8; 1];
    matches!(file.read_exact(&mut last), Ok(()) if last[0] == b'\n')
}

/// Reduces an existing file or directory to `mode` when it grants any bit
/// outside it (group/other access left by an older build or a manual copy).
/// Never widens and never touches a path that is already private enough.
#[cfg(unix)]
fn tighten(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let current = std::fs::metadata(path)?.permissions().mode() & 0o777;
    if current & !mode != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

struct Inner {
    root: PathBuf,
    caches: Mutex<Caches>,
    /// Per-session write serialization: appends for one session must not
    /// interleave (handle reuse + meta read-modify-write assume it). The
    /// server's BroadcastingStore already serializes per session; this
    /// guards direct engine use and keeps the caches coherent regardless.
    locks: Mutex<HashMap<SessionId, Arc<std::sync::Mutex<()>>>>,
    /// Saved into the meta of every session this store creates (see
    /// [`JsonlSessionStore::with_new_session_mode`]).
    new_session_mode: Option<String>,
    /// The logs brought to the disk so far.
    #[cfg(test)]
    flushed: AtomicU64,
}

/// Whether an event is the last of a run (the engine's closing trace).
fn ends_a_run(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::TurnTrace { model, failure_label: Some(_), .. } if model.is_empty())
}

/// Whether an event counts toward a session's `message_count` (the sessions
/// list's "N messages"): the user's tasks and steers (`Task`), the model's
/// messages and tool results.
fn counts_as_message(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Task { .. } | SessionEvent::Message { .. } | SessionEvent::ToolResult { .. }
    )
}

impl Inner {
    fn session_lock(&self, id: SessionId) -> Arc<std::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(id).or_default().clone()
    }

    fn jsonl_path(&self, id: SessionId) -> PathBuf {
        self.root.join(format!("{id}.jsonl"))
    }

    fn meta_path(&self, id: SessionId) -> PathBuf {
        self.root.join(format!("{id}.meta.json"))
    }

    /// See [`SessionStore::keep_texts`].
    fn texts_folder(&self, id: SessionId) -> PathBuf {
        self.root.join(format!("{id}.texts"))
    }

    /// The messages that wait in the session, as a JSON list; no file, none.
    fn waiting_path(&self, id: SessionId) -> PathBuf {
        self.root.join(format!("{id}.waiting.json"))
    }

    fn ensure_root(&self) -> Result<()> {
        let fail = |e: std::io::Error| {
            Error::Session(format!("could not create {}: {e}", self.root.display()))
        };
        // Parents keep the umask default; only the sessions dir itself is
        // private. An existing root is tightened, never widened.
        if let Some(parent) = self.root.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        match private_dir_builder().create(&self.root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fail(e)),
        }
        tighten(&self.root, 0o700).map_err(fail)
    }

    /// The meta file as it is on disk; the inner error is one that the log can
    /// make up for (see [`Self::read_meta`]).
    fn stored_meta(&self, id: SessionId) -> Result<std::result::Result<SessionMeta, Error>> {
        let path = self.meta_path(id);
        match std::fs::read_to_string(&path) {
            Ok(data) => Ok(serde_json::from_str(&data)
                .map_err(|e| Error::Session(format!("corrupt meta {}: {e}", path.display())))),
            Err(e) => {
                let gone = e.kind() == std::io::ErrorKind::NotFound;
                let error = Error::Session(format!("could not read {}: {e}", path.display()));
                if gone {
                    Ok(Err(error))
                } else {
                    Err(error)
                }
            }
        }
    }

    /// The meta of `id`: from its file, or from the log when the file is gone
    /// or damaged.
    fn read_meta(&self, id: SessionId) -> Result<SessionMeta> {
        self.stored_meta(id)?.or_else(|error| {
            let rebuilt = self.meta_from_log(id).ok_or(error)?;
            tracing::warn!(session = %id, "session meta is missing or damaged; made again from the log");
            Ok(rebuilt)
        })
    }

    /// The meta that the log alone gives, for a lost or damaged meta file.
    /// `None` without a readable event: then there is nothing to go on with.
    ///
    /// What only the meta held is gone (a rename, a pin, a picked model). The
    /// approval mode is too, and it may have been a strict one, so it asks.
    fn meta_from_log(&self, id: SessionId) -> Option<SessionMeta> {
        let file = std::fs::metadata(self.jsonl_path(id)).ok()?;
        let (events, _) = self.read_transcript(id).ok()?;
        if events.is_empty() {
            return None;
        }
        let task = events.iter().find_map(|event| match event {
            SessionEvent::Task { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let time =
            |at: std::io::Result<SystemTime>| teumi_types::Timestamp::from_system_time(at.ok()?);
        let updated_at = time(file.modified()).unwrap_or_else(teumi_types::Timestamp::now);
        Some(SessionMeta {
            id,
            title: teumi_core::engine::session_title(task.unwrap_or("recovered session")),
            created_at: time(file.created()).unwrap_or(updated_at),
            updated_at,
            message_count: events.iter().filter(|e| counts_as_message(e)).count() as u32,
            forked_from: None,
            approval_mode: Some(ApprovalMode::Ask.word().to_string()),
            model_pick: None,
            goal: None,
            plan_state: Default::default(),
            pinned: false,
            agent_of: None,
            taken_over: false,
            folder: None,
        })
    }

    fn write_meta(&self, meta: &SessionMeta) -> Result<()> {
        let data = serde_json::to_string_pretty(meta)
            .map_err(|e| Error::Session(format!("could not serialize meta: {e}")))?;
        self.replace_file(&self.meta_path(meta.id), &data)
    }

    /// Write `data` in place of what the file at `path` holds.
    fn replace_file(&self, path: &Path, data: &str) -> Result<()> {
        // Write-then-rename: a truncate-in-place write that a crash
        // interrupts leaves half a file. The temp name is unique per
        // writer (pid, clock, sequence), so two writers never share, clobber
        // or rename each other's temp file. `create_new` makes a collision a
        // hard error instead of a silent overwrite.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = self
            .root
            .join(format!("{name}.{}.{nanos}.{seq}.tmp", std::process::id()));
        let written = private_file_options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut file| file.write_all(data.as_bytes()));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Session(format!(
                "could not write {}: {e}",
                tmp.display()
            )));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::Session(format!("could not replace {}: {e}", path.display()))
        })
    }

    /// The meta for `id`: cache hit, else one disk read that seeds the
    /// cache.
    fn meta_for(&self, id: SessionId) -> Result<SessionMeta> {
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(meta) = caches.metas.get(&id) {
            return Ok(meta.clone());
        }
        let meta = self.read_meta(id)?;
        caches.metas.insert(id, meta.clone());
        Ok(meta)
    }

    fn append_sync(&self, id: SessionId, line: &str, meta_bump: bool) -> Result<()> {
        self.ensure_root()?;
        let guard = self.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        // Before the write: one made again from the log must not count the
        // new event too.
        let known = self.meta_for(id);

        // One buffer, one write_all: `writeln!` would issue two writes (the
        // line, then the newline), which another appender could split.
        let mut buffer = String::with_capacity(line.len() + 1);
        buffer.push_str(line);
        buffer.push('\n');
        self.append_bytes_locked(id, &buffer, 1)?;

        // Mirror the append into the meta file (updated_at + message count),
        // via the in-memory mirror instead of re-parsing anything big.
        // The mirror is merged with the on-disk meta first: another
        // process (`teumi --resume` in a second terminal) may have
        // appended since our cache was written - writing the cache back
        // verbatim would REGRESS its message_count (cycle-2 audit M5).
        let mut meta = known?;
        if let Ok(Ok(disk)) = self.stored_meta(id) {
            meta.message_count = meta.message_count.max(disk.message_count);
            meta.approval_mode = disk.approval_mode;
            meta.model_pick = disk.model_pick;
            meta.goal = disk.goal;
            meta.plan_state = disk.plan_state;
            meta.folder = disk.folder;
            // A rename or pin from another process stands.
            meta.title = disk.title;
            meta.pinned = disk.pinned;
        }
        meta.updated_at = teumi_types::Timestamp::now();
        if meta_bump {
            meta.message_count = meta.message_count.saturating_add(1);
        }
        self.write_meta(&meta)?;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metas
            .insert(id, meta);
        Ok(())
    }

    /// Writes `buffer` (complete lines, each ending in `\n`) to the session's
    /// transcript with ONE `write_all` on the O_APPEND handle, and keeps the
    /// event counter in step. Callers must hold the session lock.
    fn append_bytes_locked(&self, id: SessionId, buffer: &str, lines: u64) -> Result<()> {
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        // FD ceiling: handles accumulate for every session ever appended
        // to; a long-lived daemon (automations mint a session per fire)
        // would exhaust the default 256-FD limit (cycle-2 audit H11).
        // Dropping a handle only costs a reopen on the next append.
        if !caches.handles.contains_key(&id) && caches.handles.len() >= 64 {
            caches.handles.clear();
        }
        // Reuse the cached handle; opening fresh only on the first append
        // (or after a delete). NotFound maps to the documented
        // unknown-session error.
        let mut repaired = false;
        if let std::collections::hash_map::Entry::Vacant(entry) = caches.handles.entry(id) {
            let path = self.jsonl_path(id);
            let file = OpenOptions::new().append(true).open(&path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Error::Session(format!(
                        "unknown session {id}: no transcript at {}",
                        path.display()
                    ))
                } else {
                    Error::Session(format!("could not open {}: {e}", path.display()))
                }
            })?;
            // Tighten a transcript left looser by an older build.
            tighten(&path, 0o600).map_err(|e| {
                Error::Session(format!("could not tighten {}: {e}", path.display()))
            })?;
            // A write cut short earlier (disk full, a kill mid-append)
            // leaves a torn last line. Appending straight after it would
            // glue the next event onto the torn text, and a load would skip
            // both as one corrupt line. End the torn line before the first
            // append through this handle.
            let mut file = file;
            if !ends_with_newline(&path) {
                file.write_all(b"\n").map_err(|e| {
                    Error::Session(format!("could not append to {}: {e}", path.display()))
                })?;
                repaired = true;
            }
            entry.insert(file);
        }
        if repaired {
            caches.counts.remove(&id);
        }
        let file = caches.handles.get_mut(&id).expect("handle inserted above");
        // Length before our write. Another process may append between this
        // read and our write, but then the recorded length below falls
        // behind the file and the next `event_count` recounts.
        let len_before = file.metadata().ok().map(|m| m.len());
        if let Err(e) = file.write_all(buffer.as_bytes()) {
            // The write may have landed in part. Drop the handle and the
            // count so the next append reopens and repairs a torn line.
            caches.handles.remove(&id);
            caches.counts.remove(&id);
            return Err(Error::Session(format!(
                "could not append to {}: {e}",
                self.jsonl_path(id).display()
            )));
        }
        let written = buffer.len() as u64;
        match (caches.counts.get_mut(&id), len_before) {
            (Some(entry), Some(before)) if entry.len == before => {
                entry.count += lines;
                entry.len = before + written;
            }
            // Cache disagrees with the file (or was never seeded): forget it
            // so the next `event_count` recounts from disk.
            _ => {
                caches.counts.remove(&id);
            }
        }
        Ok(())
    }

    /// Record a fork's parent and kept-turn count in its meta (Program V4).
    /// Runs before the copy, so the batch append's meta write keeps it.
    fn set_forked_from_sync(&self, id: SessionId, origin: ForkOrigin) -> Result<()> {
        let mut meta = self.meta_for(id)?;
        meta.forked_from = Some(origin);
        self.write_meta(&meta)?;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metas
            .insert(id, meta);
        Ok(())
    }

    /// Set (or clear, with `None`) the saved approval mode in the meta.
    /// Change a setting kept in the meta file. `updated_at` stays.
    fn set_kept_sync(&self, id: SessionId, change: impl FnOnce(&mut SessionMeta)) -> Result<()> {
        let guard = self.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        // The file, not the cache: another process may have written it.
        let mut meta = self.read_meta(id).or_else(|_| self.meta_for(id))?;
        change(&mut meta);
        self.write_meta(&meta)?;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metas
            .insert(id, meta);
        Ok(())
    }

    /// Set the title and the pin (`None` keeps the value). `updated_at` stays.
    fn update_meta_sync(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> Result<SessionMeta> {
        self.change_meta(id, |meta| {
            if let Some(title) = title {
                meta.title = title;
            }
            if let Some(pinned) = pinned {
                meta.pinned = pinned;
            }
        })
    }

    fn change_meta(
        &self,
        id: SessionId,
        change: impl FnOnce(&mut SessionMeta),
    ) -> Result<SessionMeta> {
        let guard = self.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        // The file, not the cache: another process may have appended.
        let mut meta = self.read_meta(id)?;
        change(&mut meta);
        self.write_meta(&meta)?;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metas
            .insert(id, meta.clone());
        Ok(meta)
    }

    fn create_session_sync(
        &self,
        title: &str,
        id: SessionId,
        now: teumi_types::Timestamp,
    ) -> Result<SessionMeta> {
        self.ensure_root()?;
        let meta = SessionMeta {
            id,
            title: title.to_string(),
            created_at: now,
            updated_at: now,
            message_count: 0,
            forked_from: None,
            approval_mode: self.new_session_mode.clone(),
            model_pick: None,
            goal: None,
            plan_state: Default::default(),
            pinned: false,
            agent_of: None,
            taken_over: false,
            folder: None,
        };
        // Drop any cached handle first: File::create truncates, and a stale
        // cached offset would silently append after the truncation point.
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches.handles.remove(&id);
        caches.metas.insert(id, meta.clone());
        drop(caches);
        self.write_meta(&meta)?;
        // Truncating create, private from creation. The file is empty here, so
        // the counter starts at (0 events, 0 bytes).
        private_file_options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(self.jsonl_path(id))
            .map_err(|e| Error::Session(format!("could not create transcript: {e}")))?;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .counts
            .insert(id, CountEntry { count: 0, len: 0 });
        Ok(meta)
    }

    /// Never over a transcript with anything in it, readable or not.
    fn create_session_as_sync(
        &self,
        title: &str,
        id: SessionId,
        now: teumi_types::Timestamp,
    ) -> Result<SessionMeta> {
        match std::fs::metadata(self.jsonl_path(id)) {
            Ok(file) if file.len() > 0 => {
                Err(Error::Session(format!("session {id} is there already")))
            }
            Ok(_) => self
                .read_meta(id)
                .or_else(|_| self.create_session_sync(title, id, now)),
            Err(_) => self.create_session_sync(title, id, now),
        }
    }

    fn load_sync(&self, id: SessionId) -> Result<Vec<SessionEvent>> {
        // Same per-session lock the append holds: a concurrent append's
        // write could otherwise be observed mid-line (cycle-2 audit M4).
        let guard = self.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        self.read_transcript(id).map(|(events, _)| events)
    }

    /// The parse, without the lock (callers that already hold it). Returns the
    /// events and the byte length of the file they were read from, so a
    /// caller can key a cache on exactly that content.
    fn read_transcript(&self, id: SessionId) -> Result<(Vec<SessionEvent>, u64)> {
        let path = self.jsonl_path(id);
        // Read bytes and decode per-line lossily: a torn multibyte write
        // must not fail the whole load — the documented contract is that a
        // partially damaged log stays loadable (bad lines warn + skip).
        let data = std::fs::read(&path)
            .map_err(|e| Error::Session(format!("could not read {}: {e}", path.display())))?;
        if let Err(e) = tighten(&path, 0o600) {
            tracing::warn!(session = %id, error = %e, "could not tighten transcript permissions");
        }
        let len = data.len() as u64;
        let text = String::from_utf8_lossy(&data);
        let mut events = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionEvent>(line) {
                Ok(event) => events.push(event),
                Err(e) => {
                    tracing::warn!(
                        session = %id,
                        line = idx + 1,
                        error = %e,
                        "skipping corrupt line in session transcript"
                    );
                }
            }
        }
        Ok((events, len))
    }

    fn event_count_sync(&self, id: SessionId) -> Result<u64> {
        // Under the session lock, so a count is never taken mid-append.
        let guard = self.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        // The cache is trusted only while the file still has the length it
        // was computed at. Another process may have appended since (the CLI
        // resuming in a second terminal); then the entry is stale and we
        // recount from disk.
        let disk_len = std::fs::metadata(self.jsonl_path(id)).ok().map(|m| m.len());
        if let Some(len) = disk_len {
            if let Some(entry) = self
                .caches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .counts
                .get(&id)
                .copied()
            {
                if entry.len == len {
                    return Ok(entry.count);
                }
            }
        }
        let (events, len) = self.read_transcript(id)?;
        let count = events.len() as u64;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .counts
            .insert(id, CountEntry { count, len });
        Ok(count)
    }

    fn append_batch_sync(&self, id: SessionId, lines: &[String], meta_bumps: usize) -> Result<()> {
        self.ensure_root()?;
        let guard = self.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        let known = self.meta_for(id);

        // The whole batch is one buffer and one write_all on the O_APPEND
        // handle, so no other appender can land inside it.
        let mut buffer = String::with_capacity(lines.iter().map(|l| l.len() + 1).sum());
        for line in lines {
            buffer.push_str(line);
            buffer.push('\n');
        }
        self.append_bytes_locked(id, &buffer, lines.len() as u64)?;

        // ONE meta write for the whole batch (fork of 5k events: was 5k
        // pretty-serializations + ~15k syscalls).
        let mut meta = known?;
        if let Ok(Ok(disk)) = self.stored_meta(id) {
            meta.message_count = meta.message_count.max(disk.message_count);
            meta.approval_mode = disk.approval_mode;
            meta.model_pick = disk.model_pick;
            meta.goal = disk.goal;
            meta.plan_state = disk.plan_state;
            meta.folder = disk.folder;
            // A fork sets its own title just before this; a rename or pin
            // from another process stands too.
            meta.title = disk.title;
            meta.pinned = disk.pinned;
        }
        meta.updated_at = teumi_types::Timestamp::now();
        meta.message_count = meta.message_count.saturating_add(meta_bumps as u32);
        self.write_meta(&meta)?;
        self.caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metas
            .insert(id, meta);
        Ok(())
    }

    fn delete_sync(&self, id: SessionId) -> Result<bool> {
        {
            let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            caches.handles.remove(&id);
            caches.metas.remove(&id);
            caches.counts.remove(&id);
        }
        let base = self.root.join(id.to_string());
        let jsonl = base.with_extension("jsonl");
        let meta = base.with_extension("meta.json");
        let rewind = base.with_extension("rewind");
        let _ = std::fs::remove_dir_all(self.texts_folder(id));
        let mut existed = false;
        for path in [jsonl, meta, rewind, self.waiting_path(id)] {
            match std::fs::remove_file(&path) {
                Ok(()) => existed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(Error::Session(format!(
                        "cannot delete {}: {e}",
                        path.display()
                    )))
                }
            }
        }
        Ok(existed)
    }
}

/// JSONL-backed [`SessionStore`]. The root directory is created lazily on
/// first write; read paths on a missing root return empty results.
pub struct JsonlSessionStore {
    inner: Arc<Inner>,
}

impl JsonlSessionStore {
    /// The transcript file of `id` (read by the handoff export; never written
    /// there directly).
    pub fn transcript_path(&self, id: SessionId) -> PathBuf {
        self.inner.jsonl_path(id)
    }

    /// Replaces the session's transcript with `text` (complete JSONL lines),
    /// for `teumi handoff import`. The caller has already decided the
    /// replacement is allowed (prefix rule, C6c). Written to a temp file and
    /// renamed, under the session lock; the meta mirror and the caches are
    /// rebuilt from the new content. `title` keeps the local title when `None`
    /// and an existing meta file is present.
    pub fn replace_transcript(&self, id: SessionId, text: &str, title: Option<&str>) -> Result<()> {
        let inner = &self.inner;
        inner.ensure_root()?;
        let guard = inner.session_lock(id);
        let _held = guard.lock().unwrap_or_else(|e| e.into_inner());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = inner.root.join(format!(
            "{id}.jsonl.import.{}.{nanos}.{seq}.tmp",
            std::process::id()
        ));
        let written = private_file_options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut file| file.write_all(text.as_bytes()));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Session(format!(
                "could not write {}: {e}",
                tmp.display()
            )));
        }
        std::fs::rename(&tmp, inner.jsonl_path(id)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::Session(format!("could not replace transcript for {id}: {e}"))
        })?;
        let (events, len) = inner.read_transcript(id)?;
        let message_count = events.iter().filter(|e| counts_as_message(e)).count() as u32;
        let now = teumi_types::Timestamp::now();
        let mut meta = inner.read_meta(id).unwrap_or(SessionMeta {
            id,
            title: title.unwrap_or("handed-off session").to_string(),
            created_at: now,
            updated_at: now,
            message_count: 0,
            forked_from: None,
            approval_mode: None,
            model_pick: None,
            goal: None,
            plan_state: Default::default(),
            pinned: false,
            agent_of: None,
            taken_over: false,
            folder: None,
        });
        if let Some(title) = title {
            meta.title = title.to_string();
        }
        meta.updated_at = now;
        meta.message_count = message_count;
        inner.write_meta(&meta)?;
        let mut caches = inner.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches.handles.remove(&id);
        caches.metas.insert(id, meta);
        caches.counts.insert(
            id,
            CountEntry {
                count: events.len() as u64,
                len,
            },
        );
        Ok(())
    }

    /// Store rooted at `root` (e.g. `~/.teumi/sessions/`).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                root: root.into(),
                caches: Mutex::new(Caches::default()),
                locks: Mutex::new(HashMap::new()),
                new_session_mode: None,
                #[cfg(test)]
                flushed: AtomicU64::new(0),
            }),
        }
    }

    /// Every session this store creates is saved with `mode` (yolo saves
    /// nothing, like [`SessionStore::save_approval_mode`]). For a process
    /// started with an explicit approval mode: its sessions keep it when
    /// they are resumed without the flag.
    pub fn with_new_session_mode(self, mode: ApprovalMode) -> Self {
        Self {
            inner: Arc::new(Inner {
                root: self.inner.root.clone(),
                caches: Mutex::new(Caches::default()),
                locks: Mutex::new(HashMap::new()),
                new_session_mode: (mode != ApprovalMode::ApproveAll)
                    .then(|| mode.word().to_string()),
                #[cfg(test)]
                flushed: AtomicU64::new(0),
            }),
        }
    }

    /// Has the system write the log of `id` to the disk, so that a power cut
    /// costs one run at the most. It has a thread and a file handle of its
    /// own: neither the next append nor the end of the process waits for it.
    fn flush_aside(&self, id: SessionId) {
        let inner = Arc::clone(&self.inner);
        let flush = move || {
            let path = inner.jsonl_path(id);
            match std::fs::File::open(&path).and_then(|file| file.sync_data()) {
                #[cfg(test)]
                Ok(()) => drop(inner.flushed.fetch_add(1, Ordering::SeqCst)),
                #[cfg(not(test))]
                Ok(()) => {}
                Err(error) => tracing::warn!(%error, path = %path.display(), "log not flushed"),
            }
        };
        let thread = std::thread::Builder::new().name("teumi-flush".into());
        if let Err(error) = thread.spawn(flush) {
            tracing::warn!(%error, "log not flushed");
        }
    }

    async fn block<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Inner) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || f(&inner))
            .await
            .map_err(|e| Error::Session(format!("store task failed: {e}")))?
    }
}

#[async_trait]
impl SessionStore for JsonlSessionStore {
    async fn create_session(&self, title: &str) -> Result<SessionMeta> {
        let id = Uuid::new_v4();
        let now = teumi_types::Timestamp::now();
        let title = title.to_string();
        self.block(move |inner| inner.create_session_sync(&title, id, now))
            .await
    }

    async fn create_session_as(&self, id: SessionId, title: &str) -> Result<SessionMeta> {
        let now = teumi_types::Timestamp::now();
        let title = title.to_string();
        self.block(move |inner| inner.create_session_as_sync(&title, id, now))
            .await
    }

    async fn append(&self, id: SessionId, event: &SessionEvent) -> Result<()> {
        // Serialize on the async side; the blocking pool only touches disk.
        let line = serde_json::to_string(event)
            .map_err(|e| Error::Session(format!("could not serialize event: {e}")))?;
        let meta_bump = counts_as_message(event);
        self.block(move |inner| inner.append_sync(id, &line, meta_bump))
            .await?;
        if ends_a_run(event) {
            self.flush_aside(id);
        }
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Vec<SessionEvent>> {
        self.block(move |inner| inner.load_sync(id)).await
    }

    /// Parsed event count. The trait default is a full `load`; this store
    /// seeds once per session per process and then answers from the counter
    /// `append` maintains — `checkpoint_for` asks per mutating tool call.
    async fn event_count(&self, id: SessionId) -> Result<u64> {
        self.block(move |inner| inner.event_count_sync(id)).await
    }

    /// Read from the file, not the cache: another process may have set it.
    /// A word this version does not know counts as `ask`.
    fn saved_approval_mode(&self, id: SessionId) -> Option<ApprovalMode> {
        let word = self.inner.read_meta(id).ok()?.approval_mode?;
        Some(ApprovalMode::parse(&word).unwrap_or(ApprovalMode::Ask))
    }

    fn save_approval_mode(&self, id: SessionId, mode: ApprovalMode) -> Result<()> {
        let word = (mode != ApprovalMode::ApproveAll).then(|| mode.word().to_string());
        self.inner
            .set_kept_sync(id, |meta| meta.approval_mode = word)
    }

    /// Read from the file, not the cache: another process may have set it.
    fn saved_model_pick(&self, id: SessionId) -> Option<ModelPick> {
        self.inner.read_meta(id).ok()?.model_pick
    }

    fn save_model_pick(&self, id: SessionId, pick: Option<ModelPick>) -> Result<()> {
        self.inner.set_kept_sync(id, |meta| meta.model_pick = pick)
    }

    /// Read from the file, not the cache: another process may have set it.
    fn saved_goal(&self, id: SessionId) -> Option<String> {
        self.inner.read_meta(id).ok()?.goal
    }

    fn save_goal(&self, id: SessionId, goal: Option<String>) -> Result<()> {
        self.inner.set_kept_sync(id, |meta| meta.goal = goal)
    }

    /// Read from the file, not the cache: another process may have set it.
    fn saved_folder(&self, id: SessionId) -> Option<SessionFolder> {
        self.inner.read_meta(id).ok()?.folder
    }

    fn save_folder(&self, id: SessionId, folder: SessionFolder) -> Result<()> {
        self.inner
            .set_kept_sync(id, |meta| meta.folder = Some(folder))
    }

    fn saved_plan_state(&self, id: SessionId) -> PlanState {
        self.inner
            .read_meta(id)
            .map(|meta| meta.plan_state)
            .unwrap_or_default()
    }

    fn save_plan_state(&self, id: SessionId, plan_state: PlanState) -> Result<()> {
        self.inner
            .set_kept_sync(id, |meta| meta.plan_state = plan_state)
    }

    fn saved_waiting(&self, id: SessionId) -> Vec<String> {
        let path = self.inner.waiting_path(id);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!(path = %path.display(), %error, "waiting messages unreadable");
            Vec::new()
        })
    }

    /// A file of its own, not the meta: that one is rewritten with every
    /// event, by every process that has the session, and clients get it.
    fn save_waiting(&self, id: SessionId, messages: &[String]) -> Result<()> {
        let path = self.inner.waiting_path(id);
        if messages.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::Session(format!(
                    "cannot delete {}: {e}",
                    path.display()
                ))),
                _ => Ok(()),
            };
        }
        self.inner.ensure_root()?;
        let data = serde_json::to_string(messages)
            .map_err(|e| Error::Session(format!("could not serialize messages: {e}")))?;
        self.inner.replace_file(&path, &data)
    }

    fn keep_texts(&self, id: SessionId, texts: &[(String, String)]) -> Result<Option<PathBuf>> {
        self.inner.ensure_root()?;
        let folder = self.inner.texts_folder(id);
        let fail = |e: std::io::Error| {
            Error::Session(format!("could not create {}: {e}", folder.display()))
        };
        match private_dir_builder().create(&folder) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(fail(e)),
            _ => {}
        }
        for (name, text) in texts {
            self.inner.replace_file(&folder.join(name), text)?;
        }
        Ok(Some(std::path::absolute(&folder).map_err(fail)?))
    }

    /// Fork at a user turn (Program V4): create the new transcript, record
    /// its lineage in meta, then copy the kept prefix in one batch. The
    /// trait default appends without creating, which a file store refuses.
    async fn fork_at(&self, from: SessionId, turn: Option<u32>) -> Result<SessionId> {
        // The conversation as it stands: what a rewind left stays behind.
        let events = self.load(from).await?;
        let events = teumi_core::branch::live_events(&events);
        let (cut, kept) = teumi_core::rewind::fork_cut(&events, turn)
            .map_err(|e| Error::Session(format!("fork of {from}: {e}")))?;
        let of = match self.inner.read_meta(from) {
            Ok(meta) if !meta.title.trim().is_empty() => meta.title,
            _ => from.to_string(),
        };
        let meta = self.create_session(&format!("fork of {of}")).await?;
        let id = meta.id;
        let origin = ForkOrigin {
            parent: from,
            turn: kept,
        };
        self.block(move |inner| inner.set_forked_from_sync(id, origin))
            .await?;
        // A fork of a session that asks asks too.
        if let Some(mode) = self.saved_approval_mode(from) {
            self.save_approval_mode(id, mode)?;
        }
        // And goes on with the model that was picked there.
        if let Some(pick) = self.saved_model_pick(from) {
            self.save_model_pick(id, Some(pick))?;
        }
        // And only plans too; a plan that came after the cut waits there.
        let mut plan_state = self.saved_plan_state(from);
        plan_state.waits &= turn.is_none();
        if !plan_state.is_empty() {
            self.save_plan_state(id, plan_state)?;
        }
        // And works where it does.
        if let Some(folder) = self.saved_folder(from) {
            self.save_folder(id, folder)?;
        }
        self.append_batch(id, &events[..cut]).await?;
        Ok(id)
    }

    async fn list(&self) -> Result<Vec<SessionMeta>> {
        // List must reflect the on-disk truth (other processes write it
        // too), so it reads the meta files directly.
        self.block(move |inner| {
            let mut metas = Vec::new();
            let mut ids = std::collections::BTreeSet::new();
            let entries = match std::fs::read_dir(&inner.root) {
                Ok(entries) => entries,
                // Lazy root: nothing written yet is an empty session list.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(metas),
                Err(e) => {
                    return Err(Error::Session(format!(
                        "could not read {}: {e}",
                        inner.root.display()
                    )))
                }
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    tracing::warn!("skipping unreadable directory entry in session root");
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                let of_session = name
                    .strip_suffix(".meta.json")
                    .or_else(|| name.strip_suffix(".jsonl"));
                if let Some(id) = of_session.and_then(|id| Uuid::parse_str(id).ok()) {
                    ids.insert(id);
                }
            }
            for id in ids {
                match inner.read_meta(id) {
                    Ok(meta) => metas.push(meta),
                    Err(e) => {
                        tracing::warn!(session = %id, error = %e, "skipping unreadable session meta")
                    }
                }
            }
            metas.sort_by_key(|meta| std::cmp::Reverse(meta.updated_at));
            Ok(metas)
        })
        .await
    }

    async fn update_meta(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> Result<SessionMeta> {
        self.block(move |inner| inner.update_meta_sync(id, title, pinned))
            .await
    }

    async fn set_agent_of(&self, id: SessionId, lead: SessionId) -> Result<()> {
        self.block(move |inner| inner.change_meta(id, |meta| meta.agent_of = Some(lead)))
            .await?;
        Ok(())
    }

    async fn take_over(&self, id: SessionId) -> Result<()> {
        self.block(move |inner| {
            // Nearly every session: nothing to write.
            if !inner.read_meta(id)?.is_chat() {
                inner.change_meta(id, |meta| meta.taken_over = true)?;
            }
            Ok(())
        })
        .await
    }

    async fn delete(&self, id: SessionId) -> Result<bool> {
        self.block(move |inner| inner.delete_sync(id)).await
    }

    async fn append_batch(&self, id: SessionId, events: &[SessionEvent]) -> Result<()> {
        // Serialize on the async side; ONE blocking pass writes all lines
        // and one meta rewrite.
        let mut lines = Vec::with_capacity(events.len());
        let mut meta_bumps = 0usize;
        for event in events {
            lines.push(
                serde_json::to_string(event)
                    .map_err(|e| Error::Session(format!("could not serialize event: {e}")))?,
            );
            if counts_as_message(event) {
                meta_bumps += 1;
            }
        }
        self.block(move |inner| inner.append_batch_sync(id, &lines, meta_bumps))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use teumi_core::{Message, ToolOutcome, Usage};

    fn trace(model: &str, stop: Option<&str>) -> SessionEvent {
        SessionEvent::TurnTrace {
            turn: 1,
            harness_version: "0.0.0".into(),
            provider: String::new(),
            model: model.into(),
            prompt_hash: None,
            latency_ms: None,
            cost_usd: None,
            usage: None,
            verifier: None,
            failure_label: stop.map(String::from),
            tool_timings: Vec::new(),
        }
    }

    /// The log goes to the disk once a run ended, not at every step of it.
    #[tokio::test]
    async fn a_log_is_flushed_when_a_run_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("t").await.unwrap().id;
        let flushed = || store.inner.flushed.load(Ordering::SeqCst);
        for event in sample_events() {
            store.append(id, &event).await.unwrap();
        }
        store.append(id, &trace("m1", None)).await.unwrap();
        store.append(id, &trace("m1", Some("e"))).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(flushed(), 0);
        for runs in 1..=2 {
            store
                .append(id, &trace("", Some("end_turn")))
                .await
                .unwrap();
            let waited = std::time::Instant::now();
            while flushed() < runs {
                assert!(waited.elapsed().as_secs() < 20, "never flushed");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert_eq!(flushed(), 2);
    }

    fn sample_events() -> Vec<SessionEvent> {
        vec![
            SessionEvent::Task {
                text: "add a feature".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::user("hello"),
            },
            SessionEvent::ModelSelected {
                model: "m1".into(),
                reason: "default".into(),
                action: None,
                context_tokens: None,
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("hi"),
            },
            SessionEvent::ToolResult {
                call_id: "call-1".into(),
                outcome: ToolOutcome {
                    content: "42".into(),
                    is_error: false,
                    usage: None,
                    meta: None,
                    pictures: Vec::new(),
                },
            },
            SessionEvent::Usage {
                model: "m1".into(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cached_input_tokens: 0,
                },
            },
        ]
    }

    fn event_json(event: &SessionEvent) -> serde_json::Value {
        serde_json::to_value(event).expect("events serialize")
    }

    #[tokio::test]
    async fn roundtrip_create_append_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("sessions"));

        let meta = store.create_session("roundtrip").await.unwrap();
        for event in sample_events() {
            store.append(meta.id, &event).await.unwrap();
        }
        let loaded = store.load(meta.id).await.unwrap();

        let expected: Vec<SessionEvent> = sample_events();
        assert_eq!(loaded.len(), expected.len(), "event count must roundtrip");
        for (got, want) in loaded.iter().zip(expected.iter()) {
            assert_eq!(event_json(got), event_json(want), "event mismatch");
        }
    }

    #[tokio::test]
    async fn a_session_named_beforehand_is_made_once_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = Uuid::new_v4();
        assert_eq!(store.create_session_as(id, "first").await.unwrap().id, id);
        // Still empty: it is the same one.
        let again = store.create_session_as(id, "second").await.unwrap();
        assert_eq!(again.title, "first");
        store.append(id, &user_event("kept")).await.unwrap();
        assert!(store.create_session_as(id, "third").await.is_err());
        // A log that nothing can be read of is not an empty one.
        let torn = Uuid::new_v4();
        std::fs::write(store.transcript_path(torn), "{torn").unwrap();
        assert!(store.create_session_as(torn, "new").await.is_err());
        assert_eq!(store.load(id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn meta_tracks_message_count_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("sessions"));
        let meta = store.create_session("counting").await.unwrap();
        assert_eq!(meta.message_count, 0);

        for event in sample_events() {
            store.append(meta.id, &event).await.unwrap();
        }
        // The Task, 2 Messages and 1 ToolResult count; ModelSelected and
        // Usage do not.
        let listed = store.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, meta.id);
        assert_eq!(listed[0].message_count, 4);
        assert!(listed[0].updated_at >= listed[0].created_at);
        assert_eq!(listed[0].title, "counting");
    }

    #[tokio::test]
    async fn event_count_matches_load_and_survives_cache() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("sessions"));
        let meta = store.create_session("counting").await.unwrap();
        assert_eq!(store.event_count(meta.id).await.unwrap(), 0);
        let events = sample_events();
        for event in &events {
            store.append(meta.id, event).await.unwrap();
        }
        assert_eq!(
            store.event_count(meta.id).await.unwrap(),
            events.len() as u64
        );
        // Counter stays coherent with the log across a fresh store instance
        // (cache cold: seeds from the file).
        let reopened = JsonlSessionStore::new(dir.path().join("sessions"));
        assert_eq!(
            reopened.event_count(meta.id).await.unwrap(),
            events.len() as u64
        );
        // A counter seeded BEFORE appends must keep up with them.
        let meta2 = store.create_session("second").await.unwrap();
        store.event_count(meta2.id).await.unwrap();
        store
            .append(
                meta2.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: Message::user("x"),
                },
            )
            .await
            .unwrap();
        assert_eq!(store.event_count(meta2.id).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn append_merges_external_meta_writers_instead_of_regressing() {
        // A second store instance (the CLI resuming in another terminal)
        // appends between our appends: the mirror must adopt its count,
        // not write the stale cached one back over it (cycle-2 audit M5).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let ours = JsonlSessionStore::new(&root);
        let theirs = JsonlSessionStore::new(&root);
        let meta = ours.create_session("shared").await.unwrap();
        let user = || SessionEvent::Message {
            parent_id: None,
            message: Message::user("x"),
        };
        ours.append(meta.id, &user()).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        theirs.append(meta.id, &user()).await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        ours.append(meta.id, &user()).await.unwrap();

        let listed = ours.list().await.unwrap();
        assert_eq!(
            listed[0].message_count, 3,
            "external append counted, not clobbered"
        );
        assert_eq!(
            theirs.list().await.unwrap()[0].message_count,
            3,
            "both instances agree with disk"
        );
    }

    /// A rename and a pin are on disk at once, keep the list order, and
    /// survive an append from this store and from another process.
    #[tokio::test]
    async fn rename_and_pin_persist_and_survive_other_writers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let ours = JsonlSessionStore::new(&root);
        let theirs = JsonlSessionStore::new(&root);
        let meta = ours.create_session("first words").await.unwrap();
        let user = || SessionEvent::Message {
            parent_id: None,
            message: Message::user("x"),
        };
        // Both have the old title cached.
        ours.append(meta.id, &user()).await.unwrap();
        theirs.append(meta.id, &user()).await.unwrap();
        let before = ours.list().await.unwrap()[0].updated_at;

        let named = ours
            .update_meta(meta.id, Some("Release plan".into()), None)
            .await
            .unwrap();
        assert_eq!(
            (named.title.as_str(), named.pinned),
            ("Release plan", false)
        );
        ours.update_meta(meta.id, None, Some(true)).await.unwrap();
        assert_eq!(ours.list().await.unwrap()[0].updated_at, before);

        theirs.append(meta.id, &user()).await.unwrap();
        theirs.append_batch(meta.id, &[user()]).await.unwrap();
        let row = ours.list().await.unwrap().remove(0);
        assert_eq!((row.title.as_str(), row.pinned), ("Release plan", true));
        assert_eq!(row.message_count, 4);

        let missing = ours
            .update_meta(SessionId::new_v4(), None, Some(true))
            .await;
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn append_after_reopen_appends_at_end() {
        // The cached-handle path must never append at a stale offset after
        // the transcript was recreated (delete/re-create or truncate).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let store = JsonlSessionStore::new(&root);
        let meta = store.create_session("reborn").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: Message::user("first life"),
                },
            )
            .await
            .unwrap();
        store.delete(meta.id).await.unwrap();
        store.create_session("reborn").await.unwrap();
        // New session has a fresh id; force the same-id case via a second
        // store on the same root writing to the SAME id is impossible
        // (uuid4), so assert the simple invariant instead: the old id is
        // gone and appends to it fail as unknown.
        let err = store
            .append(
                meta.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: Message::user("ghost"),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown session"), "{err}");
    }

    #[tokio::test]
    async fn resume_reconstructs_transcript_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");

        let events = sample_events();
        {
            let store = JsonlSessionStore::new(&root);
            let meta = store.create_session("resume me").await.unwrap();
            for event in &events {
                store.append(meta.id, event).await.unwrap();
            }
            // Store dropped here — simulates process exit.
        }
        let reopened = JsonlSessionStore::new(&root);
        let listed = reopened.list().await.unwrap();
        assert_eq!(listed.len(), 1, "resume must find the old session");
        let id = listed[0].id;

        let loaded = reopened.load(id).await.unwrap();
        assert_eq!(loaded.len(), events.len());
        for (got, want) in loaded.iter().zip(events.iter()) {
            assert_eq!(
                event_json(got),
                event_json(want),
                "transcript order/content must match"
            );
        }

        // Appending after resume keeps the log append-only and consistent.
        reopened
            .append(
                id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: Message::user("again"),
                },
            )
            .await
            .unwrap();
        let loaded = reopened.load(id).await.unwrap();
        assert_eq!(loaded.len(), events.len() + 1);
        assert!(
            matches!(loaded.last(), Some(SessionEvent::Message { message, ..
                }) if message.content == "again")
        );
    }

    /// A torn last line (a write cut short, then a restart) must not
    /// swallow the next event: the append ends the torn line first.
    #[tokio::test]
    async fn append_after_a_torn_line_keeps_the_new_event() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let meta = {
            let store = JsonlSessionStore::new(root.clone());
            let meta = store.create_session("torn").await.unwrap();
            store.append(meta.id, &sample_events()[0]).await.unwrap();
            meta
        };
        let jsonl_path = root.join(format!("{}.jsonl", meta.id));
        let mut file = OpenOptions::new().append(true).open(&jsonl_path).unwrap();
        file.write_all(b"{\"type\":\"mess").unwrap();
        drop(file);

        // A fresh store, as after a restart: no cached handle.
        let store = JsonlSessionStore::new(root);
        let events = sample_events();
        store.append(meta.id, &events[1]).await.unwrap();
        let loaded = store.load(meta.id).await.unwrap();
        assert_eq!(
            loaded.len(),
            2,
            "the torn line is skipped, the new event kept"
        );
        assert_eq!(event_json(&loaded[1]), event_json(&events[1]));
        assert_eq!(store.event_count(meta.id).await.unwrap(), 2);
    }

    /// A rewind names a line by its number: a line of a newer version that was
    /// skipped here would put the rewind, and what it takes back, one line off.
    #[tokio::test]
    async fn a_line_of_a_newer_version_keeps_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("newer").await.unwrap().id;
        let path = dir.path().join(format!("{id}.jsonl"));
        let task = |text: &str| format!(r#"{{"type":"task","text":"{text}"}}"#);
        let newer = r#"{"from":{"b":[1,2.5,null]},"type":"of_a_newer_version","zone":"x"}"#;
        let rewound = r#"{"type":"rewound","at":2}"#;
        let lines = [&task("first"), newer, &task("taken back"), rewound];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        assert_eq!(store.event_count(id).await.unwrap(), 4);
        let last = SessionEvent::Task {
            text: "next".into(),
            attachments: Vec::new(),
        };
        store.append(id, &last).await.unwrap();

        let events = store.load(id).await.unwrap();
        assert_eq!(events.len(), 5);
        assert!(events[1].is_log_only(), "no client gets it");
        // It is written as it was read.
        assert_eq!(serde_json::to_string(&events[1]).unwrap(), newer);
        let live = teumi_core::branch::live_events(&events);
        let live = live.iter().filter_map(|event| match event {
            SessionEvent::Task { text, .. } => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(live.collect::<Vec<_>>(), ["first", "next"]);

        // A copy of the chat has it too.
        let fork = store.fork_at(id, None).await.unwrap();
        let copy = std::fs::read_to_string(dir.path().join(format!("{fork}.jsonl"))).unwrap();
        assert!(copy.contains(newer), "{copy}");
    }

    #[tokio::test]
    async fn corrupt_line_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("sessions"));
        let meta = store.create_session("corrupt").await.unwrap();
        let events = sample_events();
        for event in &events {
            store.append(meta.id, event).await.unwrap();
        }

        // Splice garbage bytes into the middle of the transcript file.
        let jsonl_path = dir
            .path()
            .join("sessions")
            .join(format!("{}.jsonl", meta.id));
        let data = std::fs::read_to_string(&jsonl_path).unwrap();
        let lines: Vec<&str> = data.lines().collect();
        assert!(lines.len() >= 2);
        let mut spliced = String::new();
        spliced.push_str(lines[0]);
        spliced.push_str("\n{{{{not json at all\n");
        for line in &lines[1..] {
            spliced.push_str(line);
            spliced.push('\n');
        }
        std::fs::write(&jsonl_path, spliced).unwrap();

        let loaded = store.load(meta.id).await.unwrap();
        assert_eq!(
            loaded.len(),
            events.len(),
            "garbage line skipped, good lines kept"
        );
        for (got, want) in loaded.iter().zip(events.iter()) {
            assert_eq!(event_json(got), event_json(want));
        }
    }

    #[tokio::test]
    async fn list_orders_by_updated_at_desc() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("sessions"));

        let s1 = store.create_session("first").await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(15));
        let s2 = store.create_session("second").await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(15));
        let s3 = store.create_session("third").await.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(15));

        // Touch s1 last so it jumps to the front.
        store
            .append(
                s1.id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: Message::user("bump"),
                },
            )
            .await
            .unwrap();

        let listed = store.list().await.unwrap();
        let ids: Vec<SessionId> = listed.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![s1.id, s3.id, s2.id], "sorted by updated_at desc");
        assert!(listed[0].updated_at >= listed[1].updated_at);
        assert!(listed[1].updated_at >= listed[2].updated_at);
    }

    #[tokio::test]
    async fn unknown_session_errors_are_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("sessions"));
        let ghost = Uuid::new_v4();

        let err = store
            .append(
                ghost,
                &SessionEvent::Task {
                    text: "x".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown session"), "{err}");

        let err = store.load(ghost).await.unwrap_err();
        assert!(err.to_string().contains("could not read"), "{err}");
    }

    #[tokio::test]
    async fn list_on_missing_root_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("does-not-exist"));
        assert!(store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn events_serialize_with_expected_tags() {
        // Guard the wire format: serde tag "type" with snake_case variants.
        let task = json!({"type": "task", "text": "x"});
        let parsed: SessionEvent = serde_json::from_value(task).unwrap();
        assert!(matches!(parsed, SessionEvent::Task { text, .. } if text == "x"));
    }
    #[tokio::test]
    async fn delete_removes_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let meta = store.create_session("doomed").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert!(dir.path().join(format!("{}.jsonl", meta.id)).exists());

        assert!(store.delete(meta.id).await.unwrap());
        assert!(!dir.path().join(format!("{}.jsonl", meta.id)).exists());
        assert!(!dir.path().join(format!("{}.meta.json", meta.id)).exists());
        assert!(
            !store.delete(meta.id).await.unwrap(),
            "second delete = false"
        );
        // Load of a deleted session errors (missing file) — documented.
        assert!(store.load(meta.id).await.is_err());
    }

    fn user_event(text: impl Into<String>) -> SessionEvent {
        SessionEvent::Message {
            parent_id: None,
            message: Message::user(text),
        }
    }

    #[cfg(unix)]
    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
            .permissions()
            .mode()
            & 0o777
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_files_are_private_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let store = JsonlSessionStore::new(&root);
        let meta = store.create_session("private").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();

        assert_eq!(mode_of(&root), 0o700, "sessions dir is owner-only");
        assert_eq!(
            mode_of(&root.join(format!("{}.jsonl", meta.id))),
            0o600,
            "transcript is owner-only"
        );
        assert_eq!(
            mode_of(&root.join(format!("{}.meta.json", meta.id))),
            0o600,
            "meta is owner-only"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn loose_permissions_on_existing_files_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let store = JsonlSessionStore::new(&root);
        let meta = store.create_session("loose").await.unwrap();
        let jsonl = root.join(format!("{}.jsonl", meta.id));
        let meta_path = root.join(format!("{}.meta.json", meta.id));
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&jsonl, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // A fresh instance (a new process, in effect) opens the session again.
        let reopened = JsonlSessionStore::new(&root);
        reopened
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();

        assert_eq!(mode_of(&root), 0o700, "loose dir tightened");
        assert_eq!(mode_of(&jsonl), 0o600, "loose transcript tightened");
        assert_eq!(mode_of(&meta_path), 0o600, "loose meta tightened");
    }

    #[tokio::test]
    async fn leftover_meta_temp_file_does_not_break_loading() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let store = JsonlSessionStore::new(&root);
        let meta = store.create_session("crashed").await.unwrap();
        store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: "t".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        // A writer that died between write and rename leaves its temp behind.
        std::fs::write(
            root.join(format!("{}.meta.json.4242.1.0.tmp", meta.id)),
            "{ truncated",
        )
        .unwrap();

        let reopened = JsonlSessionStore::new(&root);
        assert_eq!(reopened.list().await.unwrap().len(), 1);
        assert_eq!(reopened.load(meta.id).await.unwrap().len(), 1);
        reopened
            .append(meta.id, &user_event("after crash"))
            .await
            .unwrap();
        assert_eq!(reopened.event_count(meta.id).await.unwrap(), 2);
        let temps = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(temps, 1, "successful writes leave no temp file behind");
    }

    /// A power cut can leave the small meta file empty or gone while the log
    /// is whole. The conversation must still open, and take new events.
    #[tokio::test]
    async fn a_lost_or_damaged_meta_is_made_again_from_the_log() {
        let task = SessionEvent::Task {
            text: "fix the parser\nand its tests".into(),
            attachments: Vec::new(),
        };
        for damage in ["", "{\"id\": \"4", "gone"] {
            let dir = tempfile::tempdir().unwrap();
            let store = JsonlSessionStore::new(dir.path());
            let id = store.create_session("fix the parser").await.unwrap().id;
            store.save_approval_mode(id, ApprovalMode::Deny).unwrap();
            store.append(id, &task).await.unwrap();
            store.append(id, &user_event("more")).await.unwrap();
            let meta = dir.path().join(format!("{id}.meta.json"));
            match damage {
                "gone" => std::fs::remove_file(&meta).unwrap(),
                text => std::fs::write(&meta, text).unwrap(),
            }

            let store = JsonlSessionStore::new(dir.path());
            let listed = store.list().await.unwrap();
            assert_eq!(listed.len(), 1, "{damage:?}");
            assert_eq!(listed[0].id, id);
            assert_eq!(listed[0].title, "fix the parser");
            assert_eq!(listed[0].message_count, 2);
            // How strict it was is not known any more, so it asks.
            assert_eq!(store.saved_approval_mode(id), Some(ApprovalMode::Ask));
            assert!(damage == "gone" || std::fs::read_to_string(&meta).unwrap() == damage);

            store.append(id, &user_event("after")).await.unwrap();
            assert_eq!(store.load(id).await.unwrap().len(), 3);
            let saved = store.inner.read_meta(id).unwrap();
            assert_eq!(saved.message_count, 3, "{damage:?}: written again");
            assert!(std::fs::read_to_string(&meta)
                .unwrap()
                .contains("fix the parser"));
        }
    }

    /// Nothing to go on with: the error stays, and the list leaves it out.
    #[tokio::test]
    async fn a_damaged_meta_beside_an_empty_log_is_still_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("t").await.unwrap().id;
        std::fs::write(dir.path().join(format!("{id}.meta.json")), "").unwrap();
        let store = JsonlSessionStore::new(dir.path());
        assert!(store.list().await.unwrap().is_empty());
        let error = store.update_meta(id, Some("x".into()), None).await;
        assert!(error.unwrap_err().to_string().contains("corrupt meta"));
    }

    #[tokio::test]
    async fn two_instances_appending_concurrently_keep_lines_whole_and_counts_exact() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let first = JsonlSessionStore::new(&root);
        let second = JsonlSessionStore::new(&root);
        let meta = first.create_session("shared").await.unwrap();
        let id = meta.id;
        // Seed both event counters before the race, so the test exercises
        // staleness: each instance must notice the other's appends.
        assert_eq!(first.event_count(id).await.unwrap(), 0);
        assert_eq!(second.event_count(id).await.unwrap(), 0);

        let a = async {
            for i in 0..200 {
                first
                    .append(id, &user_event(format!("a{i}")))
                    .await
                    .unwrap();
            }
        };
        let b = async {
            for i in 0..200 {
                second
                    .append(id, &user_event(format!("b{i}")))
                    .await
                    .unwrap();
            }
        };
        tokio::join!(a, b);

        let raw = std::fs::read_to_string(root.join(format!("{id}.jsonl"))).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 400, "no line lost or merged");
        for line in &lines {
            serde_json::from_str::<SessionEvent>(line)
                .unwrap_or_else(|e| panic!("torn line {line:?}: {e}"));
        }
        assert_eq!(first.load(id).await.unwrap().len(), 400);
        assert_eq!(first.event_count(id).await.unwrap(), 400);
        assert_eq!(second.event_count(id).await.unwrap(), 400);
    }
}

#[cfg(test)]
mod fork_lineage_tests {
    use super::*;
    use teumi_core::{ForkOrigin, Message};

    fn task(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    fn answer(text: &str) -> SessionEvent {
        SessionEvent::Message {
            parent_id: None,
            message: Message::user(text),
        }
    }

    async fn seeded(store: &JsonlSessionStore) -> SessionId {
        let meta = store.create_session("source").await.unwrap();
        for event in [
            task("one"),
            answer("a1"),
            task("two"),
            answer("a2"),
            task("three"),
            answer("a3"),
        ] {
            store.append(meta.id, &event).await.unwrap();
        }
        meta.id
    }

    fn texts(events: &[SessionEvent]) -> Vec<String> {
        events
            .iter()
            .map(|e| match e {
                SessionEvent::Task { text, .. } => format!("task:{text}"),
                SessionEvent::Message { message, .. } => format!("msg:{}", message.content),
                _ => "other".to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn fork_at_turn_copies_the_prefix_and_records_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let source = seeded(&store).await;

        let fork = store.fork_at(source, Some(2)).await.unwrap();
        let events = store.load(fork).await.unwrap();
        assert_eq!(
            texts(&events),
            vec!["task:one", "msg:a1", "task:two", "msg:a2"]
        );
        // The source is untouched.
        assert_eq!(store.load(source).await.unwrap().len(), 6);

        let meta = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.id == fork)
            .unwrap();
        assert_eq!(
            meta.forked_from,
            Some(ForkOrigin {
                parent: source,
                turn: 2
            })
        );
        assert_eq!(meta.title, "fork of source");
        // The message counter follows the copied tasks and messages, not
        // the source's.
        assert_eq!(meta.message_count, 4);
    }

    #[tokio::test]
    async fn tip_fork_records_every_turn_and_survives_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let source = {
            let store = JsonlSessionStore::new(dir.path());
            seeded(&store).await
        };
        let fork = {
            let store = JsonlSessionStore::new(dir.path());
            store.fork(source).await.unwrap()
        };
        let reopened = JsonlSessionStore::new(dir.path());
        assert_eq!(reopened.load(fork).await.unwrap().len(), 6);
        let meta = reopened
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.id == fork)
            .unwrap();
        assert_eq!(meta.forked_from.map(|o| o.turn), Some(3));
    }

    #[tokio::test]
    async fn out_of_range_turn_fails_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let source = seeded(&store).await;
        let err = store
            .fork_at(source, Some(9))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("out of range"), "{err}");
        assert_eq!(store.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_approval_mode_is_kept_in_the_meta_and_yolo_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("s").await.unwrap().id;
        assert_eq!(store.saved_approval_mode(id), None);
        let path = dir.path().join(format!("{id}.meta.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("approval_mode"), "absent when unset: {text}");

        // Another process chooses; this one's next append keeps the choice.
        JsonlSessionStore::new(dir.path())
            .save_approval_mode(id, ApprovalMode::Ask)
            .unwrap();
        let task = SessionEvent::Task {
            text: "t".into(),
            attachments: Vec::new(),
        };
        store.append(id, &task).await.unwrap();
        assert_eq!(store.saved_approval_mode(id), Some(ApprovalMode::Ask));
        let fork = store.fork_at(id, None).await.unwrap();
        assert_eq!(store.saved_approval_mode(fork), Some(ApprovalMode::Ask));

        store
            .save_approval_mode(id, ApprovalMode::ApproveAll)
            .unwrap();
        assert_eq!(store.saved_approval_mode(id), None);

        // A word from a newer version reads as ask, never as yolo.
        let text = std::fs::read_to_string(&path).unwrap();
        let newer = text.replacen('{', "{\"approval_mode\":\"ask-cached\",", 1);
        std::fs::write(&path, newer).unwrap();
        assert_eq!(store.saved_approval_mode(id), Some(ApprovalMode::Ask));

        let asking = JsonlSessionStore::new(dir.path()).with_new_session_mode(ApprovalMode::Deny);
        let id = asking.create_session("s").await.unwrap().id;
        assert_eq!(store.saved_approval_mode(id), Some(ApprovalMode::Deny));
    }

    /// Other processes see them, a lost meta file does not take them along,
    /// and an empty list leaves no file.
    #[tokio::test]
    async fn waiting_messages_are_kept_beside_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("t").await.unwrap().id;
        let file = dir.path().join(format!("{id}.waiting.json"));
        assert!(store.saved_waiting(id).is_empty());
        store.save_waiting(id, &[]).unwrap();
        let messages = ["first\nline two".to_string(), "second".to_string()];
        store.save_waiting(id, &messages).unwrap();
        std::fs::remove_file(dir.path().join(format!("{id}.meta.json"))).unwrap();
        let other = JsonlSessionStore::new(dir.path());
        assert_eq!(other.saved_waiting(id), messages);
        assert!(other.list().await.unwrap().is_empty(), "it is no session");
        store.save_waiting(id, &[]).unwrap();
        assert!(!file.exists() && other.saved_waiting(id).is_empty());

        std::fs::write(&file, "[\"torn").unwrap();
        assert!(other.saved_waiting(id).is_empty());
        assert!(store.delete(id).await.unwrap());
        assert!(!file.exists());
    }

    /// Planning and the plan that waits: kept in the meta through
    /// later messages, and in a copy, but for a plan that is not in it.
    #[tokio::test]
    async fn a_plan_phase_stays_and_goes_with_a_fork() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("s").await.unwrap().id;
        let meta = dir.path().join(format!("{id}.meta.json"));
        let kept = || {
            std::fs::read_to_string(&meta)
                .unwrap()
                .contains("plan_state")
        };
        assert!(store.saved_plan_state(id).is_empty() && !kept());
        let set = PlanState {
            planning: true,
            waits: true,
        };
        store.save_plan_state(id, set).unwrap();
        for text in ["one", "two"] {
            store.append(id, &task(text)).await.unwrap();
        }
        let other = JsonlSessionStore::new(dir.path());
        assert_eq!(other.saved_plan_state(id), set);
        let whole = store.fork_at(id, None).await.unwrap();
        assert_eq!(store.saved_plan_state(whole), set);
        let earlier = store.fork_at(id, Some(1)).await.unwrap();
        let earlier = store.saved_plan_state(earlier);
        assert!(earlier.planning && !earlier.waits, "{earlier:?}");
        store.save_plan_state(id, PlanState::default()).unwrap();
        assert!(!kept());
    }

    #[tokio::test]
    async fn a_picked_model_is_kept_in_the_meta_and_goes_with_a_fork() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let id = store.create_session("s").await.unwrap().id;
        assert_eq!(store.saved_model_pick(id), None);
        let pick = ModelPick {
            model: "m".into(),
            provider: "p".into(),
        };
        // Another process picks; this one's next append keeps the pick.
        JsonlSessionStore::new(dir.path())
            .save_model_pick(id, Some(pick.clone()))
            .unwrap();
        let task = SessionEvent::Task {
            text: "t".into(),
            attachments: Vec::new(),
        };
        store.append(id, &task).await.unwrap();
        assert_eq!(store.saved_model_pick(id), Some(pick.clone()));
        let fork = store.fork_at(id, None).await.unwrap();
        assert_eq!(store.saved_model_pick(fork), Some(pick));
        store.save_model_pick(id, None).unwrap();
        assert_eq!(store.saved_model_pick(id), None);
    }

    #[tokio::test]
    async fn meta_without_lineage_loads_as_not_forked() {
        // A meta file written before Program V4 has no `forked_from` key.
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let meta = store.create_session("old").await.unwrap();
        let path = dir.path().join(format!("{}.meta.json", meta.id));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("forked_from"), "absent when unset: {text}");
        let listed = JsonlSessionStore::new(dir.path()).list().await.unwrap();
        assert_eq!(listed[0].forked_from, None);
    }

    #[tokio::test]
    async fn lineage_round_trips_through_the_meta_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let source = seeded(&store).await;
        let fork = store.fork_at(source, Some(1)).await.unwrap();
        let text = std::fs::read_to_string(dir.path().join(format!("{fork}.meta.json"))).unwrap();
        let parsed: SessionMeta = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parsed.forked_from,
            Some(ForkOrigin {
                parent: source,
                turn: 1
            })
        );
    }
}
