//! `AGENTS.md` and `CLAUDE.md` where a program writes them, not a file tool.
//!
//! The file tools ask before they write such a file ([`crate::instructions`]).
//! A shell command, or a tool of an MCP server, writes what it likes, and its
//! text does not say what that is (`sed -i`, a script, `git apply`, a variable
//! with half of the name in it). So this looks at the files, not at the
//! command: it knows what each of them held before, and what differs
//! afterwards is put back at once and handed over as a [`Change`], which the
//! engine asks the user about. Only a yes writes it again.
//!
//! What was put back is never lost: a copy of what the file held stays in
//! `~/.teumi/held/`. A person may have saved the same file while the command
//! ran, and nobody can tell the two apart.
//!
//! What changes while nothing of the agent's runs is somebody else's, and is
//! taken as it is. A command that left a process behind counts as running until
//! that has ended, and a thread looks at the files meanwhile.
//!
//! Three things go through without a question:
//! - git moving to a commit whose version of the file was in the repository
//!   before the first command here (`git checkout` of an old branch, and back).
//!   What a pull, a fetch or a commit of the agent's brings is asked about;
//! - the files of a repository that the command brought as a whole (`git
//!   clone` into a folder), as they were committed there;
//! - a file that went with the whole folder it was in.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::fsguard;
use crate::git_head::{git_dir, Head};

/// Folders that are not looked into: what others install or build, and the
/// ones that hold git's and Teumi's own files.
const SKIPPED: &[&str] = &[
    ".git",
    ".teumi",
    ".modron",
    "node_modules",
    "target",
    "vendor",
    ".venv",
    "venv",
    "site-packages",
    ".tox",
    "__pycache__",
];
/// At most this many folders are watched, the ones near the top first.
const MAX_DIRS: usize = 50_000;
/// The first walk stops here.
const WALK_BUDGET: Duration = Duration::from_secs(3);
/// A longer file is no instruction file that anybody reads.
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// A folder that changed this shortly before it was read is read again: its
/// time may be too coarse to tell of the next change.
const COARSE: Duration = Duration::from_secs(2);
/// How long a look at the files may take.
const LOOK_LIMIT: Duration = Duration::from_secs(10);
const GIT_LIMIT: Duration = Duration::from_secs(3);
/// The watching thread waits at least this long, and [`REST`] times as long as
/// its last look took.
const TICK: Duration = Duration::from_millis(500);
const REST: u32 = 40;
const MAX_TICK: Duration = Duration::from_secs(10);
/// Copies of what was put back are kept this long.
const KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Changes the user said yes to that are remembered.
const MAX_APPROVED: usize = 64;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `name` is that of a file that steers the agent. A file system may
/// not tell letter case apart, so neither does this.
fn is_instructions(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case("AGENTS.md") || name.eq_ignore_ascii_case("CLAUDE.md")
}

/// What is at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    Nothing,
    File(Vec<u8>),
    /// A link, and where it leads to.
    Link(PathBuf),
    /// A folder, a pipe, a file that is too long.
    Odd,
}

impl Seen {
    fn at(path: &Path) -> Self {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return Self::Nothing;
        };
        if meta.file_type().is_symlink() {
            return std::fs::read_link(path).map_or(Self::Odd, Self::Link);
        }
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Self::Odd;
        }
        std::fs::read(path).map_or(Self::Odd, Self::File)
    }

    /// As git stores it: a link is the path it leads to.
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::File(bytes) => Some(bytes),
            #[cfg(unix)]
            Self::Link(to) => Some(std::os::unix::ffi::OsStrExt::as_bytes(to.as_os_str())),
            _ => None,
        }
    }
}

/// A change that was put back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The file, links resolved.
    pub path: PathBuf,
    /// What it held, and holds again.
    pub before: Seen,
    /// What it was changed to.
    pub after: Seen,
    /// A copy of `after`.
    pub kept: Option<PathBuf>,
    pub by: By,
}

/// Who changed a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// The command that has just ended.
    Command,
    /// Something that an earlier command left running, or one that ran beside
    /// it.
    LeftBehind,
    /// A command that was cut off with its run.
    CutOff,
}

/// What a command did to the instruction files.
#[derive(Debug, Default)]
pub struct Held {
    pub changes: Vec<Change>,
    /// Files that could not be put back, and why.
    pub stuck: Vec<(PathBuf, String)>,
    /// The files could not be looked at.
    pub blind: Option<String>,
}

struct Folder {
    /// When its entries last changed, and when they were read.
    changed: Option<SystemTime>,
    read: SystemTime,
    folders: Vec<PathBuf>,
    files: Vec<PathBuf>,
    is_repo: bool,
}

#[derive(Default)]
struct State {
    /// What each file is meant to hold. `None` until the first look.
    files: Option<BTreeMap<PathBuf, Seen>>,
    folders: HashMap<PathBuf, Folder>,
    head: Option<Head>,
    /// The commits that git had a name for at the first look.
    known: Arc<Vec<String>>,
    /// Repositories below the root that a command brought.
    arrived: HashSet<PathBuf>,
    /// Commands that run now.
    running: usize,
    /// Nothing else of the agent's ran when the last command started.
    alone: bool,
    /// Process groups and tmux sessions of commands, which may outlive them.
    groups: Vec<u32>,
    terminals: Vec<String>,
    /// Something of the agent's was still running at the last look, or that
    /// is not known.
    left_behind: bool,
    watched: bool,
    /// Put back, and the user was not asked yet.
    waiting: Vec<Change>,
    stuck: Vec<(PathBuf, String)>,
    /// The files were looked at since the last command started, when nothing of
    /// it ran any more.
    settled: bool,
}

/// The guard of one project folder.
pub struct Guard {
    root: PathBuf,
    /// Where the copies go.
    keep: Option<PathBuf>,
    state: Mutex<State>,
    /// Looks that did not come back in time, and whether they have since: the
    /// drive does not answer.
    stuck: Mutex<Vec<Arc<AtomicBool>>>,
}

type Guards = BTreeMap<PathBuf, Arc<Guard>>;
/// By root: agents that share a folder share its guard.
static GUARDS: Mutex<Guards> = Mutex::new(BTreeMap::new());

/// What the user said yes to: the file as seen from the top of its work tree
/// (an agent may work in a copy of the project), and what it then held.
static APPROVED: Mutex<VecDeque<(PathBuf, Seen)>> = Mutex::new(VecDeque::new());

/// The commits that git had a name for when the first command ran, by where the
/// repository is: its work trees share them, one that is made later too.
static KNOWN: Mutex<BTreeMap<PathBuf, Arc<Vec<String>>>> = Mutex::new(BTreeMap::new());

fn root_of(dir: &Path) -> Option<PathBuf> {
    let dir = dir.canonicalize().ok()?;
    let top = dir.ancestors().find(|a| a.join(".git").exists());
    Some(top.unwrap_or(&dir).to_path_buf())
}

/// The user said yes to `path` holding `text`: a command that runs beside the
/// tool that writes it did not do it.
pub(crate) fn approve(path: &Path, after: Seen) {
    let Some(root) = path.parent().and_then(root_of) else {
        return;
    };
    approve_in(&root, path, after);
}

fn approve_in(root: &Path, path: &Path, after: Seen) {
    let file = path.strip_prefix(root).unwrap_or(path).to_path_buf();
    let mut approved = lock(&APPROVED);
    approved.push_back((file, after));
    if approved.len() > MAX_APPROVED {
        approved.pop_front();
    }
}

fn is_approved(root: &Path, path: &Path, after: &Seen) -> bool {
    let file = path.strip_prefix(root).unwrap_or(path);
    lock(&APPROVED).iter().any(|(f, a)| f == file && a == after)
}

/// One command, while it runs. If it is dropped before [`Watch::end`] (the
/// user stopped the run), a thread puts back what the command did.
pub struct Watch {
    guard: Arc<Guard>,
    /// Whether the command is counted as running.
    counted: Arc<AtomicBool>,
}

impl Guard {
    /// The guard of the project that `dir` is in. `home` is where copies of
    /// what was put back are kept.
    pub fn of(dir: &Path, home: Option<&Path>) -> Option<Arc<Self>> {
        let root = root_of(dir)?;
        let mut guards = lock(&GUARDS);
        // Of a sub-agent's copy of the project that is gone.
        guards.retain(|root, guard| Arc::strong_count(guard) > 1 || root.is_dir());
        let made = guards.entry(root.clone()).or_insert_with(|| {
            Arc::new(Self {
                root,
                keep: home.map(|home| crate::brand::data_dir(home).join("held")),
                state: Mutex::default(),
                stuck: Mutex::default(),
            })
        });
        Some(Arc::clone(made))
    }

    /// The guard that already watches `dir`.
    fn watching(dir: &Path) -> Option<Arc<Self>> {
        lock(&GUARDS).get(&root_of(dir)?).cloned()
    }

    /// Runs `job` on a thread that may get stuck on a drive.
    async fn look<T: Send + 'static>(
        self: &Arc<Self>,
        job: impl FnOnce(&Arc<Self>) -> T + Send + 'static,
    ) -> Result<T, String> {
        let is_stuck = {
            let mut stuck = lock(&self.stuck);
            stuck.retain(|back| !back.load(Ordering::Acquire));
            !stuck.is_empty()
        };
        if is_stuck {
            return Err("the drive does not answer".to_string());
        }
        let back = Arc::new(AtomicBool::new(false));
        let (guard, returned) = (Arc::clone(self), Arc::clone(&back));
        let done = fsguard::run_within(&self.root, LOOK_LIMIT, move || {
            let out = job(&guard);
            returned.store(true, Ordering::Release);
            out
        });
        done.await.map_err(|stalled| {
            lock(&self.stuck).push(back);
            stalled.to_string()
        })
    }

    /// Call it before a command starts. `Err`: the files cannot be looked at.
    pub async fn begin(self: &Arc<Self>) -> Result<Watch, String> {
        let watch = Watch {
            guard: Arc::clone(self),
            counted: Arc::default(),
        };
        let counted = Arc::downgrade(&watch.counted);
        self.look(move |guard| {
            let mut state = lock(&guard.state);
            if state.running == 0 {
                match state.left_behind {
                    // Its own thread may be about to look.
                    true => guard.hold(&mut state, By::LeftBehind),
                    false => guard.take(&mut state),
                }
            }
            state.settled = false;
            state.alone = state.running == 0 && !state.left_behind;
            // Nobody waits for it any more, when this took too long.
            if let Some(counted) = counted.upgrade() {
                state.running += 1;
                counted.store(true, Ordering::Release);
            }
        })
        .await?;
        Ok(watch)
    }

    /// Takes the files as they are.
    fn take(&self, state: &mut State) {
        if state.files.is_none() {
            state.known = self.commits();
        }
        self.walk(state);
        state.arrived.clear();
        let mut files = BTreeMap::new();
        for path in state.folders.values().flat_map(|f| &f.files) {
            files.insert(path.clone(), Seen::at(path));
        }
        state.files = Some(files);
        state.head = Head::read(&self.root);
    }

    /// Reads the folders that changed since they were last read.
    fn walk(&self, state: &mut State) {
        let started = Instant::now();
        let first = state.folders.is_empty();
        let mut old = std::mem::take(&mut state.folders);
        let mounts = fsguard::network_mounts_below(&self.root);
        let mut queue = VecDeque::from([self.root.clone()]);
        while let Some(path) = queue.pop_front() {
            if state.folders.len() >= MAX_DIRS || (first && started.elapsed() > WALK_BUDGET) {
                tracing::warn!(root = %self.root.display(), "not all folders are watched for AGENTS.md");
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let changed = changed_at(&meta);
            let known = old.remove(&path);
            let folder = match known {
                Some(folder) if folder.is_current(changed) => folder,
                known => {
                    let folder = Folder::read(&path, changed, &mounts);
                    let was_repo = known.is_some_and(|k| k.is_repo);
                    if !first && folder.is_repo && !was_repo && path != self.root {
                        state.arrived.insert(path.clone());
                    }
                    folder
                }
            };
            queue.extend(folder.folders.iter().cloned());
            state.folders.insert(path, folder);
        }
    }

    /// Puts back what differs, unless it is one of the things that go through.
    fn hold(&self, state: &mut State, by: By) {
        self.walk(state);
        let Some(mut files) = state.files.take() else {
            return self.take(state);
        };
        let head = Head::read(&self.root);
        let found = state.folders.values().flat_map(|f| &f.files).cloned();
        let paths: HashSet<PathBuf> = found.chain(files.keys().cloned()).collect();
        let mut paths: Vec<PathBuf> = paths.into_iter().collect();
        paths.sort();
        let mut moved = Vec::new();
        for path in paths {
            let before = files.get(&path).cloned().unwrap_or(Seen::Nothing);
            let after = Seen::at(&path);
            if before == after {
                continue;
            }
            let fine = is_approved(&self.root, &path, &after)
                // What it held is not known, so there is nothing to put back.
                || before == Seen::Odd
                || (before == Seen::Nothing && after == Seen::Odd)
                || self.went_with_its_folder(&path, &after)
                || self.came_with_its_repo(state, &path, &before, &after)
                || self.is_git_moving(state, head.as_ref(), &path, &before, &after);
            if fine {
                moved.push((path, after));
                continue;
            }
            match self.put_back(&path, &before) {
                Ok((after, kept)) => {
                    // Nothing to ask about, when the last writer put it back.
                    if after != before {
                        state.waiting.retain(|c| c.path != path);
                        state.waiting.push(Change {
                            path,
                            before,
                            after,
                            kept,
                            by,
                        });
                    }
                }
                Err(why) => {
                    state.stuck.push((path.clone(), why));
                    moved.push((path, after));
                }
            }
        }
        for (path, now) in moved {
            state.waiting.retain(|c| c.path != path);
            match now {
                Seen::Nothing => files.remove(&path),
                now => files.insert(path, now),
            };
        }
        state.files = Some(files);
        state.head = head;
    }

    fn went_with_its_folder(&self, path: &Path, after: &Seen) -> bool {
        let gone = |dir: &Path| dir != self.root && !dir.is_dir();
        *after == Seen::Nothing && path.parent().is_some_and(gone)
    }

    /// A new file of a repository that a command brought, as it is committed
    /// there.
    fn came_with_its_repo(&self, state: &State, path: &Path, before: &Seen, after: &Seen) -> bool {
        if *before != Seen::Nothing || state.arrived.is_empty() {
            return false;
        }
        let of = path
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != self.root)
            .find(|dir| dir.join(".git").exists());
        let Some(repo) = of.filter(|repo| state.arrived.contains(*repo)) else {
            return false;
        };
        let committed = |file| blob(repo, "HEAD", file);
        let held = path.strip_prefix(repo).ok().and_then(committed);
        held.is_some() && held.as_deref() == after.bytes()
    }

    /// The command checked out another commit, which had this version of the
    /// file, and that version was in the repository all along.
    fn is_git_moving(
        &self,
        state: &State,
        now: Option<&Head>,
        path: &Path,
        before: &Seen,
        after: &Seen,
    ) -> bool {
        let old = state.head.as_ref().and_then(|h| h.commit.as_deref());
        let new = now.and_then(|h| h.commit.as_deref());
        let (Some(old), Some(new)) = (old, new) else {
            return false;
        };
        let Ok(file) = path.strip_prefix(&self.root) else {
            return false;
        };
        if old == new || state.known.is_empty() {
            return false;
        }
        let odd = |seen: &Seen| *seen == Seen::Odd;
        if odd(before) || odd(after) {
            return false;
        }
        // Not what somebody had changed and not committed.
        blob(&self.root, old, file).as_deref() == before.bytes()
            && blob(&self.root, new, file).as_deref() == after.bytes()
            && self.is_old(state, new, file)
    }

    /// Whether no commit that is new here had a hand in what `file` is in
    /// `commit`.
    fn is_old(&self, state: &State, commit: &str, file: &Path) -> bool {
        let Some(file) = file.to_str().filter(|file| !file.contains('\n')) else {
            return false;
        };
        let mut asked = format!("{commit}\n");
        for known in state.known.iter() {
            asked.push_str(&format!("^{known}\n"));
        }
        let path = format!(":(top,literal){file}");
        let args = ["rev-list", "-1", "--stdin", "--", &path];
        git(&self.root, &args, &asked).is_some_and(|out| out.is_empty())
    }

    /// The commits that git had a name for from the start.
    fn commits(&self) -> Arc<Vec<String>> {
        let shared = || {
            let dir = git_dir(&self.root)?;
            let common = std::fs::read_to_string(dir.join("commondir"));
            let common = common.map_or(dir.clone(), |common| dir.join(common.trim()));
            common.canonicalize().ok()
        };
        let Some(repository) = shared() else {
            return Arc::default();
        };
        let mut known = lock(&KNOWN);
        let all = known.entry(repository);
        Arc::clone(all.or_insert_with(|| Arc::new(self.named_commits())))
    }

    fn named_commits(&self) -> Vec<String> {
        let args = ["for-each-ref", "--format=%(objectname)"];
        let named = git(&self.root, &args, "").unwrap_or_default();
        let named = String::from_utf8_lossy(&named).into_owned();
        let head = Head::read(&self.root).and_then(|h| h.commit);
        let all = named.lines().map(str::to_string).chain(head);
        all.collect::<HashSet<_>>().into_iter().collect()
    }

    /// Makes `path` hold `before` again. What it held is moved away first and
    /// read then, so that a write at this very moment is not lost. The last of
    /// what it held, and where the copy is.
    fn put_back(&self, path: &Path, before: &Seen) -> Result<(Seen, Option<PathBuf>), String> {
        let (mut last, mut mode) = ((Seen::Nothing, None), None);
        // Somebody may write it again meanwhile.
        for _ in 0..5 {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                let aside = beside(path, "held");
                std::fs::rename(path, &aside).map_err(|e| e.to_string())?;
                mode = meta.is_file().then(|| meta.permissions());
                let held = Seen::at(&aside);
                last = (held.clone(), self.keep_copy(path, &aside));
            }
            match create(path, before, mode.as_ref()) {
                Ok(()) => return Ok(last),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    // As it was: better the change than no file.
                    if let Some(kept) = &last.1 {
                        let _ = std::fs::copy(kept, path);
                    }
                    return Err(e.to_string());
                }
            }
        }
        Err("something keeps writing it".to_string())
    }

    /// Moves `aside`, which was at `path`, to where copies are kept. It stays
    /// where it is when that does not work.
    fn keep_copy(&self, path: &Path, aside: &Path) -> Option<PathBuf> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let there = || {
            let keep = self.keep.as_ref()?;
            private_folder(keep).ok()?;
            forget_old(keep);
            let name = path.file_name()?.to_string_lossy().into_owned();
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            let now = now.map_or(0, |d| d.as_secs());
            let to = keep.join(format!("{now}-{}-{n}-{name}", std::process::id()));
            if std::fs::rename(aside, &to).is_ok() {
                return Some(to);
            }
            // Another drive.
            let meta = std::fs::symlink_metadata(aside).ok()?;
            if !meta.is_file() {
                return None;
            }
            std::fs::copy(aside, &to).ok()?;
            std::fs::remove_file(aside).ok()?;
            Some(to)
        };
        there().or_else(|| Some(aside.to_path_buf()))
    }

    /// Whether something that the agent started still runs.
    fn anything_left(&self, state: &mut State) -> bool {
        state.terminals.retain(|name| has_terminal(name));
        #[cfg(target_os = "linux")]
        let left = processes_left(&state.groups, &self.mark());
        #[cfg(not(target_os = "linux"))]
        let left = {
            state.groups.retain(|group| is_group_alive(*group));
            !state.groups.is_empty()
        };
        if !left {
            state.groups.clear();
        }
        left || !state.terminals.is_empty()
    }

    /// The value of [`MARK`] for commands here.
    fn mark(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.root.hash(&mut hash);
        format!("{}-{:x}", std::process::id(), hash.finish())
    }

    /// Puts back what the commands did so far, and finds out whether anything
    /// of theirs still runs. That first: what ends after it has written before
    /// the look.
    fn settle(&self, state: &mut State, by: By) {
        state.left_behind = self.anything_left(state);
        self.hold(state, by);
        state.settled = !state.left_behind;
    }

    fn settle_command(&self, state: &mut State) {
        let by = match state.alone {
            true => By::Command,
            false => By::LeftBehind,
        };
        self.settle(state, by);
    }

    /// Looks at the files for as long as something of the agent's runs that no
    /// command waits for.
    fn keep_watch(self: &Arc<Self>, state: &mut State) {
        if state.watched {
            return;
        }
        let guard = Arc::clone(self);
        let thread = std::thread::Builder::new().name("teumi-guard".into());
        let started = thread.spawn(move || {
            let mut wait = TICK;
            loop {
                std::thread::sleep(wait);
                let started = Instant::now();
                let mut state = lock(&guard.state);
                // The end of the command that runs now looks by itself.
                if state.running == 0 {
                    guard.settle(&mut state, By::LeftBehind);
                    if !state.left_behind || !guard.root.is_dir() {
                        state.watched = false;
                        return;
                    }
                }
                drop(state);
                wait = (started.elapsed() * REST).clamp(TICK, MAX_TICK);
            }
        });
        state.watched = started.is_ok();
    }

    /// The user said yes to `change`: the file holds it now. `Err` when that
    /// is not possible any more.
    pub async fn apply(self: &Arc<Self>, change: Change) -> Result<(), String> {
        self.look(move |guard| {
            let mut state = lock(&guard.state);
            let path = &change.path;
            if Seen::at(path) != change.before {
                return Err("it changed while the user was asked".to_string());
            }
            replace(path, &change.after).map_err(|e| e.to_string())?;
            approve_in(&guard.root, path, change.after.clone());
            if let Some(files) = &mut state.files {
                match &change.after {
                    Seen::Nothing => files.remove(path),
                    after => files.insert(path.clone(), after.clone()),
                };
            }
            if let Some(kept) = &change.kept {
                let _ = std::fs::remove_file(kept);
            }
            Ok(())
        })
        .await?
    }

    /// The commit that is checked out, when it has `change`.
    pub async fn commit_with(self: &Arc<Self>, change: &Change) -> Option<String> {
        let change = change.clone();
        let find = move |guard: &Arc<Self>| {
            let commit = Head::read(&guard.root)?.commit?;
            let file = change.path.strip_prefix(&guard.root).ok()?;
            let has = blob(&guard.root, &commit, file);
            (has.as_deref() == change.after.bytes()).then(|| commit.chars().take(8).collect())
        };
        self.look(find).await.ok()?
    }

    /// Whether a link at `path` to `to` leads to another instruction file of
    /// the project, which is guarded itself.
    pub fn leads_to_another(&self, path: &Path, to: &Path) -> bool {
        let there = path.parent().map(|dir| dir.join(to));
        let real = there.and_then(|there| there.canonicalize().ok());
        real.is_some_and(|real| {
            real.starts_with(&self.root)
                && real.is_file()
                && real.file_name().is_some_and(is_instructions)
                && !real.components().any(|c| {
                    let name = c.as_os_str();
                    SKIPPED.iter().any(|skipped| name == *skipped)
                })
        })
    }
}

impl Watch {
    /// The command has ended: what it did to the files, which hold again what
    /// they held before.
    pub async fn end(self) -> Held {
        let counted = Arc::clone(&self.counted);
        let looked = self.guard.look(move |guard| {
            let mut state = lock(&guard.state);
            if state.running > 1 || !state.settled {
                guard.settle_command(&mut state);
            }
            if counted.swap(false, Ordering::AcqRel) {
                state.running = state.running.saturating_sub(1);
            }
            if state.left_behind {
                guard.keep_watch(&mut state);
            }
        });
        if let Err(why) = looked.await {
            return Held {
                blind: Some(why),
                ..Held::default()
            };
        }
        // Taken only now: a run that is stopped while it looks leaves them.
        let mut state = lock(&self.guard.state);
        Held {
            changes: std::mem::take(&mut state.waiting),
            stuck: std::mem::take(&mut state.stuck),
            blind: None,
        }
    }

    pub fn guard(&self) -> &Arc<Guard> {
        &self.guard
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if !self.counted.swap(false, Ordering::AcqRel) {
            return;
        }
        let guard = Arc::clone(&self.guard);
        // The command was cut off: what it started is being killed. The look
        // may take a while, so it is not made here.
        let cleanup = std::thread::Builder::new().name("teumi-guard".into());
        let _ = cleanup.spawn(move || {
            let mut state = lock(&guard.state);
            guard.settle(&mut state, By::CutOff);
            state.running = state.running.saturating_sub(1);
            // Looked at once more, for what was on its way.
            state.left_behind = true;
            guard.keep_watch(&mut state);
        });
    }
}

/// In the environment of each command: a process that has it was started by
/// one, wherever it went.
const MARK: &str = "TEUMI_COMMAND_OF";

/// A command of the agent's is about to start in `dir`.
pub fn mark(command: &mut tokio::process::Command, dir: &Path) {
    if let Some(guard) = Guard::watching(dir) {
        command.env(MARK, guard.mark());
    }
}

/// The command leads the process group `group`, which may outlive it.
pub fn follow(dir: &Path, group: Option<u32>) {
    if let (Some(group), Some(guard)) = (group, Guard::watching(dir)) {
        lock(&guard.state).groups.push(group);
    }
}

/// The agent works in the tmux session `name`.
pub fn follow_terminal(dir: &Path, name: &str) {
    if let Some(guard) = Guard::watching(dir) {
        let mut state = lock(&guard.state);
        if !state.terminals.iter().any(|t| t == name) {
            state.terminals.push(name.to_string());
        }
    }
}

/// Puts back what the command in `dir` did, before anybody lists what it
/// changed. Its end then has nothing left to do. Blocking.
pub fn put_back_now(dir: &Path) {
    if let Some(guard) = Guard::watching(dir) {
        guard.settle_command(&mut lock(&guard.state));
    }
}

impl Folder {
    fn read(path: &Path, changed: Option<SystemTime>, mounts: &[PathBuf]) -> Self {
        let mut folder = Self {
            changed,
            read: SystemTime::now(),
            folders: Vec::new(),
            files: Vec::new(),
            is_repo: false,
        };
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let name = entry.file_name();
            folder.is_repo |= name == ".git";
            if is_instructions(&name) {
                folder.files.push(entry.path());
            } else if entry.file_type().is_ok_and(|t| t.is_dir())
                && !SKIPPED.iter().any(|skipped| name == *skipped)
                && !mounts.contains(&entry.path())
            {
                folder.folders.push(entry.path());
            }
        }
        folder
    }

    /// Whether nothing was added or removed since it was read.
    fn is_current(&self, changed: Option<SystemTime>) -> bool {
        let settled = |at: SystemTime| self.read.duration_since(at).is_ok_and(|d| d > COARSE);
        changed.is_some() && changed == self.changed && changed.is_some_and(settled)
    }
}

/// When the entries of a folder changed. Not the time that `touch` can set.
fn changed_at(meta: &std::fs::Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let seconds = Duration::from_secs(u64::try_from(meta.ctime()).ok()?);
        let nanos = Duration::from_nanos(u64::try_from(meta.ctime_nsec()).ok()?);
        SystemTime::UNIX_EPOCH.checked_add(seconds + nanos)
    }
    #[cfg(not(unix))]
    meta.modified().ok()
}

/// A name next to `path` that nobody else takes.
fn beside(path: &Path, what: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.teumi-{what}-{}-{n}", std::process::id()))
}

/// Writes `what` to a new file next to `path`.
fn write_beside(path: &Path, what: &[u8]) -> std::io::Result<PathBuf> {
    let new = beside(path, "new");
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.write(true).create_new(true).open(&new)?;
    match file.write_all(what) {
        Ok(()) => Ok(new),
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            Err(e)
        }
    }
}

#[cfg(unix)]
fn link_to(to: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, path)
}
#[cfg(not(unix))]
fn link_to(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Puts `what` at `path`, where nothing may be.
fn create(path: &Path, what: &Seen, mode: Option<&std::fs::Permissions>) -> std::io::Result<()> {
    match what {
        Seen::Nothing => match std::fs::symlink_metadata(path) {
            Ok(_) => Err(std::io::ErrorKind::AlreadyExists.into()),
            Err(_) => Ok(()),
        },
        Seen::Link(to) => link_to(to, path),
        Seen::File(bytes) => {
            let new = write_beside(path, bytes)?;
            if let Some(mode) = mode {
                let _ = std::fs::set_permissions(&new, mode.clone());
            }
            // A link fails where a file is; a rename would write over it.
            let linked = std::fs::hard_link(&new, path);
            let made = match linked {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists && !path.exists() => {
                    return std::fs::rename(&new, path);
                }
                other => other,
            };
            let _ = std::fs::remove_file(&new);
            made
        }
        Seen::Odd => Err(std::io::ErrorKind::Unsupported.into()),
    }
}

/// Puts `what` at `path` in place of what is there.
fn replace(path: &Path, what: &Seen) -> std::io::Result<()> {
    if let (Some(dir), false) = (path.parent(), *what == Seen::Nothing) {
        std::fs::create_dir_all(dir)?;
    }
    if let Seen::File(bytes) = what {
        let new = write_beside(path, bytes)?;
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&new, meta.permissions());
        }
        return std::fs::rename(&new, path);
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    create(path, what, None)
}

/// The folder at `path`, which only its owner can read.
fn private_folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Removes copies older than [`KEPT_FOR`]. Their names start with the time.
fn forget_old(keep: &Path) {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = now.map_or(0, |d| d.as_secs());
    for entry in std::fs::read_dir(keep).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let at = name.split('-').next().and_then(|at| at.parse::<u64>().ok());
        if at.is_some_and(|at| now.saturating_sub(at) > KEPT_FOR.as_secs()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What git says, or `None` when it fails or takes too long. What the agent
/// could write into `.git` to make an old commit look like another is left out.
fn git(dir: &Path, args: &[&str], input: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut child = std::process::Command::new("git")
        .args(["-c", "core.commitGraph=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let input = input.to_string();
    std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let stdout = child.stdout.take()?;
    let read = std::thread::spawn(move || {
        let mut out = Vec::new();
        let done = stdout.take(MAX_BYTES + 1).read_to_end(&mut out);
        done.ok().map(|_| out)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if started.elapsed() > GIT_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    };
    let out = read.join().ok()??;
    status.success().then_some(out)
}

/// What `file` holds in `commit`, `None` when it is not in it.
fn blob(repo: &Path, commit: &str, file: &Path) -> Option<Vec<u8>> {
    let name = format!("{commit}:./{}", file.to_str()?);
    git(repo, &["cat-file", "blob", &name], "")
}

/// Whether the tmux session `name` is there.
fn has_terminal(name: &str) -> bool {
    std::process::Command::new("tmux")
        .args(["has-session", "-t", &format!("={name}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether a process of one of `groups`, or with `mark` in its environment,
/// still runs.
#[cfg(target_os = "linux")]
fn processes_left(groups: &[u32], mark: &str) -> bool {
    let me = std::process::id().to_string();
    let mark = format!("{MARK}={mark}");
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    for entry in entries {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|n| n.as_bytes()[0].is_ascii_digit()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let folder = entry.path();
        // `pid (name) state ppid pgrp ...`, and a name may hold anything.
        let stat = std::fs::read_to_string(folder.join("stat")).unwrap_or_default();
        let mut fields = stat
            .rsplit_once(')')
            .map_or("", |(_, rest)| rest)
            .split_whitespace();
        let state = fields.next();
        // Over, and only not collected by whoever started it.
        if matches!(state, None | Some("Z" | "X")) {
            continue;
        }
        let group = fields.nth(1).and_then(|g| g.parse::<u32>().ok());
        if group.is_some_and(|group| groups.contains(&group)) {
            return true;
        }
        let environment = std::fs::read(folder.join("environ")).unwrap_or_default();
        if environment.split(|b| *b == 0).any(|v| v == mark.as_bytes()) {
            return true;
        }
    }
    false
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_group_alive(group: u32) -> bool {
    let Ok(group) = i32::try_from(group) else {
        return false;
    };
    // SAFETY: plain syscall; signal 0 only asks whether the group is there.
    let sent = unsafe { libc::kill(-group, 0) };
    sent == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}
#[cfg(not(unix))]
fn is_group_alive(_: u32) -> bool {
    false
}
