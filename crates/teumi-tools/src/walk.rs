//! The directory walk behind `glob`, `grep` and `replace`: bounded in time,
//! and kept off drives that may not answer.
//!
//! - A network drive mounted below the folder being searched is not entered:
//!   a search of a project should not read (or wait for) someone else's
//!   server because it is mounted inside it. The result says so, and naming
//!   the drive in the call searches it. A search that starts on a network
//!   drive works as usual.
//! - A walk that hears nothing for [`QUIET`], or runs longer than [`TOTAL`],
//!   ends with what it has found, and says what is missing. The stuck thread
//!   is left behind (see [`teumi_core::fsguard`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use teumi_core::fsguard;

/// No entry read for this long: something in the tree does not answer.
const QUIET: Duration = Duration::from_secs(10);
/// The longest a walk may take.
const TOTAL: Duration = Duration::from_secs(60);
/// How often the waiting side looks.
const LOOK_EVERY: Duration = Duration::from_millis(100);
/// Paths named in one note.
const NAMED: usize = 3;

/// How long a walk may be quiet, and how long it may take.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) quiet: Duration,
    pub(crate) total: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            quiet: QUIET,
            total: TOTAL,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// More than the threads of one walk.
const FILE_SLOTS: usize = 16;

/// This thread's place in [`Walk::files`]. The threads of a walk start one
/// after the other, so theirs differ.
fn file_slot() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SLOT: usize = NEXT.fetch_add(1, Ordering::Relaxed) % FILE_SLOTS;
    }
    SLOT.with(|slot| *slot)
}

/// Why an entry was not entered.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Why {
    NetworkDrive,
    Stuck,
}

/// What the walking threads share with the side that waits for them.
#[derive(Default)]
pub(crate) struct Walk {
    stop: AtomicBool,
    beats: AtomicU64,
    /// Folders found but not read yet.
    open: Mutex<BTreeSet<PathBuf>>,
    /// The file each walking thread reads, empty between files. One slot per
    /// thread: a search opens every file, so this must not be fought over.
    files: [Mutex<PathBuf>; FILE_SLOTS],
    left_out: Mutex<BTreeMap<PathBuf, Why>>,
}

/// A file being read; see [`Walk::reading`].
pub(crate) struct Reading<'a>(&'a Mutex<PathBuf>);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        lock(self.0).clear();
    }
}

impl Walk {
    fn beat(&self) {
        self.beats.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether nobody waits for this walk any more.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The first call for each visited entry: the walk is alive, and the
    /// folder has been read.
    pub(crate) fn visited(&self, entry: &ignore::DirEntry) {
        self.beat();
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            lock(&self.open).remove(entry.path());
        }
    }

    /// Names the file the calling thread is about to read, until the value
    /// drops.
    pub(crate) fn reading(&self, path: &Path) -> Reading<'_> {
        let slot = &self.files[file_slot()];
        // Keeps the buffer: an absolute path replaces what it holds.
        let mut file = lock(slot);
        file.clear();
        file.push(path);
        Reading(slot)
    }

    /// What the walk waits for: the files being read and the folders not
    /// read yet.
    fn waiting_for(&self) -> Vec<PathBuf> {
        let files = self.files.iter().map(|slot| lock(slot).clone());
        files
            .filter(|file| !file.as_os_str().is_empty())
            .chain(lock(&self.open).iter().cloned())
            .collect()
    }

    /// [`crate::common::walk_builder`] that stays off network drives below
    /// `root`, except the one `named` is on. Blocking.
    pub(crate) fn builder(
        self: &Arc<Self>,
        root: &Path,
        named: Option<&Path>,
    ) -> ignore::WalkBuilder {
        let mut avoid: BTreeMap<PathBuf, Why> = BTreeMap::new();
        for path in fsguard::stalled_paths() {
            avoid.insert(path, Why::Stuck);
        }
        // The mount table has canonical paths; the walk names entries the way
        // `root` was given.
        if let Ok(canonical) = std::fs::canonicalize(root) {
            for (mount, why) in std::mem::take(&mut avoid) {
                let seen = mount.strip_prefix(&canonical).map(|rel| root.join(rel));
                avoid.insert(seen.unwrap_or(mount), why);
            }
            for mount in fsguard::network_mounts_below(&canonical) {
                let Ok(rel) = mount.strip_prefix(&canonical) else {
                    continue;
                };
                let seen = root.join(rel);
                if !named.is_some_and(|n| n.starts_with(&seen)) {
                    avoid.entry(seen).or_insert(Why::NetworkDrive);
                }
            }
        }
        let walk = Arc::clone(self);
        crate::common::walk_builder_with(root, move |entry| {
            walk.beat();
            if !avoid.is_empty() {
                if let Some(why) = avoid.get(entry.path()) {
                    lock(&walk.left_out).insert(entry.path().to_path_buf(), *why);
                    return false;
                }
            }
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                lock(&walk.open).insert(entry.path().to_path_buf());
            }
            true
        })
    }
}

/// How a watched walk ended.
enum End {
    Finished,
    /// Nothing was heard for the time given; the paths it waits for.
    Quiet(Duration, Vec<PathBuf>),
    OutOfTime(Duration),
    /// It could not run.
    Failed(fsguard::Stalled),
}

/// The outcome of [`watch`].
pub(crate) struct Watched<T> {
    /// What the walk returned; `None` when it did not finish.
    pub(crate) result: Option<T>,
    end: End,
    walk: Arc<Walk>,
}

/// Runs `work`, a walk below `root` that reports to the [`Walk`] it is
/// given, on a thread that may be left behind. What `work` finds should also
/// go somewhere the caller can read while it still runs: a walk that is cut
/// short returns nothing.
pub(crate) async fn watch<T: Send + 'static>(
    root: &Path,
    limits: Limits,
    work: impl FnOnce(&Arc<Walk>) -> T + Send + 'static,
) -> Watched<T> {
    let walk = Arc::new(Walk::default());
    let returned = fsguard::Returned::default();
    let job = {
        let (walk, done) = (Arc::clone(&walk), returned.on_drop());
        fsguard::run_within(root, fsguard::SEARCH_LIMIT, move || {
            let _done = done;
            work(&walk)
        })
    };
    let mut job = std::pin::pin!(job);
    // Whatever ends the wait (an interrupt drops this future) also ends the
    // walk, at its next entry.
    struct StopOnDrop(Arc<Walk>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.stop.store(true, Ordering::Relaxed);
        }
    }
    let _stop = StopOnDrop(Arc::clone(&walk));

    let started = Instant::now();
    let (mut beats, mut heard) = (0, started);
    let end = loop {
        match tokio::time::timeout(LOOK_EVERY, &mut job).await {
            Ok(Ok(result)) => {
                return Watched {
                    result: Some(result),
                    end: End::Finished,
                    walk,
                }
            }
            Ok(Err(stalled)) => break End::Failed(stalled),
            Err(_) => {}
        }
        let now = walk.beats.load(Ordering::Relaxed);
        if now != beats {
            (beats, heard) = (now, Instant::now());
        }
        if heard.elapsed() >= limits.quiet {
            let mut stuck = walk.waiting_for();
            if stuck.is_empty() {
                stuck.push(root.to_path_buf());
            }
            // With every thread stuck, folders still in the queue are listed
            // too, and those may be fine.
            if stuck.len() <= crate::common::walk_threads() {
                for path in &stuck {
                    fsguard::mark_stuck(path, returned.clone());
                }
            }
            break End::Quiet(limits.quiet, stuck);
        }
        if started.elapsed() >= limits.total {
            break End::OutOfTime(limits.total);
        }
    };
    Watched {
        result: None,
        end,
        walk,
    }
}

impl<T> Watched<T> {
    /// Whether every part of the tree that was meant to be read was: a
    /// network drive is left out on purpose, a stuck folder is not.
    pub(crate) fn complete(&self) -> bool {
        matches!(self.end, End::Finished)
            && !lock(&self.walk.left_out).values().any(|w| *w == Why::Stuck)
    }

    /// Why the walk did not cover everything, one line per reason, with
    /// paths relative to `base`. Empty for a complete walk.
    pub(crate) fn gaps(&self, base: &Path) -> Vec<String> {
        let mut lines = Vec::new();
        let left_out = lock(&self.walk.left_out);
        let of = |why: Why| -> Vec<&Path> {
            left_out
                .iter()
                .filter(|(_, w)| **w == why)
                .map(|(p, _)| p.as_path())
                .collect()
        };
        let network = of(Why::NetworkDrive);
        if !network.is_empty() {
            lines.push(format!(
                "[not searched: network drive {}; name it in the call to search it]",
                names(&network, base)
            ));
        }
        let stuck = of(Why::Stuck);
        if !stuck.is_empty() {
            lines.push(format!(
                "[not searched: {} has stopped responding]",
                names(&stuck, base)
            ));
        }
        match &self.end {
            End::Finished => {}
            End::Quiet(waited, paths) => {
                let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
                lines.push(format!(
                    "[incomplete: {} did not answer within {} s and was left out]",
                    names(&paths, base),
                    waited.as_secs().max(1)
                ));
            }
            End::OutOfTime(total) => lines.push(format!(
                "[incomplete: stopped after {} s; search a smaller folder]",
                total.as_secs().max(1)
            )),
            End::Failed(stalled) => lines.push(format!("[not searched: {stalled}]")),
        }
        lines
    }
}

fn names(paths: &[&Path], base: &Path) -> String {
    let mut out: Vec<String> = paths
        .iter()
        .take(NAMED)
        .map(|p| {
            let rel = p.strip_prefix(base).unwrap_or(p);
            let shown = if rel.as_os_str().is_empty() { p } else { &rel };
            format!("`{}`", shown.display())
        })
        .collect();
    if paths.len() > NAMED {
        out.push(format!("{} more", paths.len() - NAMED));
    }
    out.join(", ")
}

/// The folder a glob pattern names before its first wildcard, below `root`:
/// `mnt/share/**/*.rs` names `mnt/share`.
pub(crate) fn named_folder(root: &Path, pattern: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for part in Path::new(pattern.trim_start_matches('/')).components() {
        match part {
            Component::Normal(name)
                if !name
                    .to_string_lossy()
                    .contains(['*', '?', '[', '{', '!', '\\']) =>
            {
                out.push(name);
            }
            Component::CurDir => {}
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn quick() -> Limits {
        Limits {
            quiet: Duration::from_millis(300),
            total: Duration::from_millis(900),
        }
    }

    #[test]
    fn a_pattern_names_the_folder_before_its_wildcard() {
        let root = Path::new("/r");
        for (pattern, named) in [
            ("mnt/share/**/*.rs", "/r/mnt/share"),
            ("/mnt/a.rs", "/r/mnt/a.rs"),
            ("./src/*.rs", "/r/src"),
            ("**/*.rs", "/r"),
            ("../x", "/r"),
        ] {
            assert_eq!(named_folder(root, pattern), Path::new(named), "{pattern}");
        }
    }

    #[tokio::test]
    async fn a_walk_stuck_on_a_folder_ends_and_names_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ok")).unwrap();
        std::fs::create_dir(dir.path().join("dead")).unwrap();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let found: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let (root, sink) = (dir.path().to_path_buf(), Arc::clone(&found));
        let started = Instant::now();
        let out = watch(dir.path(), quick(), move |walk| {
            walk.builder(&root, None).build().flatten().for_each(|e| {
                // Stands in for the kernel not answering for `dead`.
                if e.path().ends_with("dead") {
                    let _ = lock(&wait).recv();
                }
                walk.visited(&e);
                lock(&sink).push(e.path().to_path_buf());
            });
        })
        .await;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(out.result.is_none());
        let gaps = out.gaps(dir.path()).join("\n");
        assert!(gaps.contains("incomplete: `dead`"), "{gaps}");
        assert!(gaps.contains("did not answer"), "{gaps}");

        // The next walk stays off it while it is stuck.
        let root = dir.path().to_path_buf();
        let out = watch(dir.path(), quick(), move |walk| {
            walk.builder(&root, None).build().flatten().count()
        })
        .await;
        assert_eq!(out.result, Some(2), "the root and `ok`");
        assert!(!out.complete(), "it finished, but not over everything");
        let gaps = out.gaps(dir.path()).join("\n");
        assert_eq!(gaps, "[not searched: `dead` has stopped responding]");
        drop(release);
    }

    #[tokio::test]
    async fn a_file_that_does_not_answer_is_named_too() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dead.txt");
        let (release, wait) = mpsc::channel::<()>();
        let out = watch(dir.path(), quick(), move |walk| {
            let _reading = walk.reading(&file);
            let _ = wait.recv();
        })
        .await;
        let gaps = out.gaps(dir.path()).join("\n");
        assert!(gaps.contains("incomplete: `dead.txt`"), "{gaps}");
        drop(release);
    }

    #[tokio::test]
    async fn a_walk_that_never_ends_is_cut_at_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let out = watch(dir.path(), quick(), |walk| {
            while !walk.stopped() {
                walk.beat();
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .await;
        assert!(out.gaps(dir.path())[0].contains("search a smaller folder"));
    }

    #[tokio::test]
    async fn dropping_the_wait_stops_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let (sent, stopped) = mpsc::channel();
        let waiting = watch(dir.path(), Limits::default(), move |walk| {
            while !walk.stopped() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = sent.send(());
        });
        let _ = tokio::time::timeout(Duration::from_millis(50), waiting).await;
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
