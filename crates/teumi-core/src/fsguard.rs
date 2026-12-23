//! File-system calls that may never return.
//!
//! A network drive (NFS, SMB, a FUSE mount) that stops answering blocks
//! every `open`, `stat` and `readdir` on it in the kernel, for as long as the
//! server stays away. Such a call cannot be cancelled from user space: a
//! timer can only stop WAITING for it. So the call runs on a thread of its
//! own ([`run`], [`run_future`]), the caller waits a bounded time, and a
//! thread that never comes back is left behind.
//!
//! The threads are neither tokio's workers (a blocked worker takes the event
//! loop with it, and with it the interrupt) nor tokio's blocking pool (which
//! has a fixed size, and which the runtime waits for when it shuts down).
//!
//! While a call is stuck, later calls on the same mount fail at once instead
//! of queueing up behind it ([`stalled_at`]); the mark goes away as soon as
//! the stuck call returns, or after [`RETRY_AFTER`].

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// How long a check the engine makes around a tool call (resolving a path,
/// a checkpoint, the project's instruction files) may take.
pub const CHECK_LIMIT: Duration = Duration::from_secs(10);
/// How long one file read may take.
pub const READ_LIMIT: Duration = Duration::from_secs(20);
/// Backstop for a search. `glob` and `grep` stop well before it on their own
/// and return what they have.
pub const SEARCH_LIMIT: Duration = Duration::from_secs(90);
/// How long a file edit may take, a cold language server included.
pub const WRITE_LIMIT: Duration = Duration::from_secs(120);
/// How long a mount stays marked as stalled before it is tried again, when
/// the stuck call has not returned.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Threads that may exist at once. Each stuck call holds one.
const MAX_THREADS: usize = 256;
/// How long an idle thread waits for more work.
const IDLE_FOR: Duration = Duration::from_secs(10);

/// The time limit for a built-in tool that works on files, `None` for a tool
/// that has its own (`bash`, `verify`) or touches no files.
pub fn tool_limit(name: &str) -> Option<Duration> {
    match name {
        "read" | "read_minified" | "skill" | "memory_search" | "remember" => Some(READ_LIMIT),
        "glob" | "grep" => Some(SEARCH_LIMIT),
        "write" | "edit" | "edit_lines" | "replace" => Some(WRITE_LIMIT),
        _ => None,
    }
}

/// Why a guarded call has no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stalled {
    /// `path` did not answer within the limit.
    NoAnswer { path: PathBuf, waited: Duration },
    /// `path` is on `mount`, where an earlier call is still stuck.
    StillStuck { path: PathBuf, mount: PathBuf },
    /// [`MAX_THREADS`] calls are already waiting on the file system.
    TooMany { path: PathBuf },
    /// The call panicked.
    Failed { path: PathBuf },
}

impl std::fmt::Display for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAnswer { path, waited } => write!(
                f,
                "`{}` did not answer within {} s; it may be on a network drive or disk that has \
                 stopped responding",
                path.display(),
                waited.as_secs().max(1)
            ),
            Self::StillStuck { path, mount } => write!(
                f,
                "`{}` was not tried: `{}` has stopped responding",
                path.display(),
                mount.display()
            ),
            Self::TooMany { path } => write!(
                f,
                "`{}` was not tried: too many file operations are already waiting on drives that \
                 do not answer",
                path.display()
            ),
            Self::Failed { path } => write!(f, "the operation on `{}` crashed", path.display()),
        }
    }
}

impl std::error::Error for Stalled {}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

type Job = Box<dyn FnOnce() + Send>;

struct PoolState {
    queue: VecDeque<Job>,
    idle: usize,
    threads: usize,
}

static POOL: Mutex<PoolState> = Mutex::new(PoolState {
    queue: VecDeque::new(),
    idle: 0,
    threads: 0,
});
static WAKE: Condvar = Condvar::new();

/// Runs `job` on an idle thread, or on a new one. `false` when neither is to
/// be had.
fn submit(job: Job) -> bool {
    let mut pool = lock(&POOL);
    if pool.idle > pool.queue.len() {
        pool.queue.push_back(job);
        drop(pool);
        WAKE.notify_one();
        return true;
    }
    if pool.threads >= MAX_THREADS {
        return false;
    }
    pool.threads += 1;
    drop(pool);
    let spawned = std::thread::Builder::new()
        .name("teumi-fs".into())
        .spawn(move || worker(job))
        .is_ok();
    if !spawned {
        lock(&POOL).threads -= 1;
    }
    spawned
}

fn worker(first: Job) {
    let mut job = first;
    loop {
        // A panic is the caller's to report (its channel closes).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        let mut pool = lock(&POOL);
        job = loop {
            if let Some(next) = pool.queue.pop_front() {
                break next;
            }
            pool.idle += 1;
            let (guard, wait) = WAKE
                .wait_timeout(pool, IDLE_FOR)
                .unwrap_or_else(PoisonError::into_inner);
            pool = guard;
            pool.idle -= 1;
            if wait.timed_out() && pool.queue.is_empty() {
                pool.threads -= 1;
                return;
            }
        };
    }
}

// ---------------------------------------------------------------------------
// What is stuck right now
// ---------------------------------------------------------------------------

/// Whether a call has returned, however it ended.
#[derive(Clone, Default)]
pub struct Returned(Arc<AtomicBool>);

impl Returned {
    /// Held by the call: it has returned once this drops.
    pub fn on_drop(&self) -> impl Drop + Send + 'static {
        SetOnDrop(self.clone())
    }
}

struct SetOnDrop(Returned);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Release);
    }
}

struct Stuck {
    path: PathBuf,
    /// `path` is a mount point: everything under it is stuck too.
    mount: bool,
    since: Instant,
    returned: Returned,
}

static STUCK: Mutex<Vec<Stuck>> = Mutex::new(Vec::new());

/// The mount (or the exact path) under `path` that an earlier call is still
/// stuck on.
pub fn stalled_at(path: &Path) -> Option<PathBuf> {
    let mut stuck = lock(&STUCK);
    if stuck.is_empty() {
        return None;
    }
    stuck.retain(|s| !s.returned.0.load(Ordering::Acquire) && s.since.elapsed() < RETRY_AFTER);
    stuck
        .iter()
        .find(|s| path == s.path || (s.mount && path.starts_with(&s.path)))
        .map(|s| s.path.clone())
}

/// Everything that is stuck right now, as [`stalled_at`] would report it.
pub fn stalled_paths() -> Vec<PathBuf> {
    let paths: Vec<PathBuf> = lock(&STUCK).iter().map(|s| s.path.clone()).collect();
    paths
        .into_iter()
        .filter(|p| stalled_at(p).is_some())
        .collect()
}

/// Records that a call is stuck on `path`, until it has `returned`. When the
/// path is on a network mount the whole mount counts as stuck.
pub fn mark_stuck(path: &Path, returned: Returned) {
    // The mount table says which drive a path is on without touching it.
    let mount = network_mounts()
        .into_iter()
        .filter(|m| path.starts_with(m))
        .max_by_key(|m| m.components().count());
    let mut stuck = lock(&STUCK);
    stuck.push(Stuck {
        mount: mount.is_some(),
        path: mount.unwrap_or_else(|| path.to_path_buf()),
        since: Instant::now(),
        returned,
    });
}

// ---------------------------------------------------------------------------
// Guarded calls
// ---------------------------------------------------------------------------

/// What a guarded call's path says about it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The call works on this path: when it gets stuck, so has the path.
    Exact,
    /// The call works somewhere below this folder or on what is linked from
    /// it: when it gets stuck, the folder itself may well be fine.
    Within,
}

/// Runs `job` on a guard thread and waits for what it sends, at most
/// `limit`.
async fn guarded<T: Send + 'static>(
    path: &Path,
    scope: Scope,
    limit: Duration,
    job: impl FnOnce(oneshot::Sender<T>) + Send + 'static,
) -> Result<T, Stalled> {
    let path = path.to_path_buf();
    if let Some(mount) = stalled_at(&path) {
        return Err(Stalled::StillStuck { path, mount });
    }
    let (send, receive) = oneshot::channel();
    let returned = Returned::default();
    let done = returned.on_drop();
    let started = submit(Box::new(move || {
        let _done = done;
        job(send);
    }));
    if !started {
        return Err(Stalled::TooMany { path });
    }
    match tokio::time::timeout(limit, receive).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(Stalled::Failed { path }),
        Err(_) => {
            tracing::warn!(path = %path.display(), ?limit, "file system call did not return in time");
            if scope == Scope::Exact {
                mark_stuck(&path, returned);
            }
            Err(Stalled::NoAnswer {
                path,
                waited: limit,
            })
        }
    }
}

/// Runs blocking `call`, which works on `path`, waiting at most `limit`.
/// Dropping the returned future stops waiting at once; the call itself goes
/// on until the kernel answers, and its result is thrown away.
pub async fn run<T: Send + 'static>(
    path: &Path,
    limit: Duration,
    call: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Stalled> {
    guarded(path, Scope::Exact, limit, move |send| {
        let _ = send.send(call());
    })
    .await
}

/// [`run`] for a call that works on more than one path below `folder` (or
/// linked from it), so that a stuck one does not count against the folder.
pub async fn run_within<T: Send + 'static>(
    folder: &Path,
    limit: Duration,
    call: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Stalled> {
    guarded(folder, Scope::Within, limit, move |send| {
        let _ = send.send(call());
    })
    .await
}

/// [`run`] for async code that also makes blocking calls between its await
/// points, like the file tools. It is polled on the guard thread and dropped
/// at its next await point once nobody waits for it.
pub async fn run_future<T, F>(path: &Path, limit: Duration, future: F) -> Result<T, Stalled>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    future_on_thread(path, Scope::Exact, limit, future).await
}

async fn future_on_thread<T, F>(
    path: &Path,
    scope: Scope,
    limit: Duration,
    future: F,
) -> Result<T, Stalled>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let runtime = tokio::runtime::Handle::current();
    guarded(path, scope, limit, move |mut send| {
        let value = runtime.block_on(async {
            tokio::select! {
                biased;
                () = send.closed() => None,
                value = future => Some(value),
            }
        });
        if let Some(value) = value {
            let _ = send.send(value);
        }
    })
    .await
}

/// Runs a tool, under its time limit ([`tool_limit`]) when it is one that
/// works on files. A file system that does not answer is an error the model
/// can react to.
pub async fn execute_tool(
    tool: &Arc<dyn crate::Tool>,
    name: &str,
    arguments: serde_json::Value,
    ctx: &crate::ToolCtx,
) -> crate::Result<crate::ToolOutcome> {
    let Some(limit) = tool_limit(name) else {
        return tool.execute(arguments, ctx).await;
    };
    let (path, scope) = match arguments.get("path").and_then(|p| p.as_str()) {
        // A search names the folder it starts in, not what it got stuck on.
        Some(path) if matches!(name, "grep" | "replace") => {
            (ctx.working_dir.join(path), Scope::Within)
        }
        Some(path) => (ctx.working_dir.join(path), Scope::Exact),
        None => (ctx.working_dir.clone(), Scope::Within),
    };
    let (tool, ctx) = (Arc::clone(tool), ctx.clone());
    let writes = limit == WRITE_LIMIT;
    let run = future_on_thread(&path, scope, limit, async move {
        tool.execute(arguments, &ctx).await
    });
    match run.await {
        Ok(result) => result,
        Err(stalled) => {
            let may_land = if writes && matches!(stalled, Stalled::NoAnswer { .. }) {
                " The change may still land once it answers: read the file before trying again."
            } else {
                ""
            };
            Ok(crate::ToolOutcome::err(format!(
                "{name}: {stalled}. Carry on without it, or tell the user which drive to \
                 reconnect.{may_land}"
            )))
        }
    }
}

// ---------------------------------------------------------------------------
// The mount table
// ---------------------------------------------------------------------------

/// Mount points of the network and user-space file systems on this machine,
/// the ones that can stop answering. Read from the kernel's own table, so it
/// never waits for a drive. Empty where there is no such table.
pub fn network_mounts() -> Vec<PathBuf> {
    platform::network_mounts()
}

/// The [`network_mounts`] strictly below `root`. `root` must be canonical,
/// as the table is.
pub fn network_mounts_below(root: &Path) -> Vec<PathBuf> {
    network_mounts()
        .into_iter()
        .filter(|m| m != root && m.starts_with(root))
        .collect()
}

/// Pathspecs that keep a `git` run in `dir` off the network mounts inside its
/// work tree, for use after `--`. Without them `git status` and `git ls-files
/// --others` walk into such a mount looking for untracked files. Empty when
/// there is none, which leaves the command as it was. Blocking: call it from
/// inside a guarded call.
pub fn git_excludes(dir: &Path) -> Vec<String> {
    let mounts = network_mounts();
    if mounts.is_empty() {
        return Vec::new();
    }
    let Ok(dir) = std::fs::canonicalize(dir) else {
        return Vec::new();
    };
    let Some(root) = dir.ancestors().find(|a| a.join(".git").exists()) else {
        return Vec::new();
    };
    mounts
        .iter()
        .filter_map(|m| m.strip_prefix(root).ok())
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| format!(":(exclude,top,literal){}", rel.display()))
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod platform {
    use std::path::PathBuf;

    pub(super) fn network_mounts() -> Vec<PathBuf> {
        std::fs::read("/proc/self/mountinfo")
            .map(|table| parse(&table))
            .unwrap_or_default()
    }

    /// `36 35 98:0 /root /mount/point rw,noatime master:1 - ext3 /dev/x rw`
    pub(super) fn parse(table: &[u8]) -> Vec<PathBuf> {
        use std::os::unix::ffi::OsStringExt as _;
        table
            .split(|b| *b == b'\n')
            .filter_map(|line| {
                let mut fields = line.split(|b| *b == b' ');
                let point = fields.nth(4)?;
                let kind = fields.skip_while(|f| *f != b"-").nth(1)?;
                is_network(std::str::from_utf8(kind).ok()?)
                    .then(|| PathBuf::from(std::ffi::OsString::from_vec(unescape(point))))
            })
            .collect()
    }

    /// The table writes space, tab, newline and backslash as `\ooo`.
    fn unescape(field: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(field.len());
        let mut rest = field;
        while let Some((&byte, tail)) = rest.split_first() {
            let code = (byte == b'\\')
                .then(|| tail.get(..3))
                .flatten()
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            match code {
                Some(code) => {
                    out.push(code);
                    rest = &tail[3..];
                }
                None => {
                    out.push(byte);
                    rest = tail;
                }
            }
        }
        out
    }

    fn is_network(kind: &str) -> bool {
        // User-space file systems over local files.
        const LOCAL_FUSE: &[&str] = &[
            "fuse.fuse-overlayfs",
            "fuse.mergerfs",
            "fuse.bindfs",
            "fuse.gocryptfs",
            "fuse.encfs",
            "fuse.lxcfs",
            "fuse.ntfs-3g",
        ];
        matches!(
            kind,
            "nfs"
                | "nfs4"
                | "cifs"
                | "smb3"
                | "smbfs"
                | "ncpfs"
                | "9p"
                | "afs"
                | "ceph"
                | "coda"
                | "lustre"
                | "glusterfs"
                | "davfs"
                | "autofs"
                | "fuse"
        ) || (kind.starts_with("fuse.") && !LOCAL_FUSE.contains(&kind))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_table_gives_network_mounts_with_their_real_names() {
            let table = b"22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
                40 22 0:35 / /home/u/my\\040share rw,relatime shared:9 master:2 - nfs4 host:/x rw\n\
                41 22 0:36 / /home/u/ssh rw - fuse.sshfs u@h: rw\n\
                42 22 0:37 / /home/u/merged rw - fuse.mergerfs a:b rw\n\
                43 22 8:2 / /data rw - xfs /dev/sdb rw\n\
                garbage\n";
            assert_eq!(
                parse(table),
                [
                    PathBuf::from("/home/u/my share"),
                    PathBuf::from("/home/u/ssh")
                ]
            );
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::path::PathBuf;

    /// `getfsstat` with `MNT_NOWAIT` returns what the kernel already has and
    /// asks no file system. A mount without `MNT_LOCAL` is a remote one.
    pub(super) fn network_mounts() -> Vec<PathBuf> {
        use std::os::unix::ffi::OsStrExt as _;
        // SAFETY: a null buffer asks only for the number of mounts.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        let Ok(count) = usize::try_from(count) else {
            return Vec::new();
        };
        // Room for a few mounts added in between.
        let mut table: Vec<libc::statfs> = Vec::with_capacity(count + 8);
        let bytes = table.capacity() * std::mem::size_of::<libc::statfs>();
        let Ok(bytes) = libc::c_int::try_from(bytes) else {
            return Vec::new();
        };
        // SAFETY: the buffer holds `bytes` bytes; the kernel fills whole
        // entries and returns how many, never more than fit.
        let filled = unsafe { libc::getfsstat(table.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        let Ok(filled) = usize::try_from(filled) else {
            return Vec::new();
        };
        // SAFETY: the kernel initialised the first `filled` entries.
        unsafe { table.set_len(filled.min(table.capacity())) };
        table
            .iter()
            .filter(|fs| fs.f_flags & (libc::MNT_LOCAL as u32) == 0)
            .map(|fs| {
                // SAFETY: the kernel ends the name with a NUL.
                let name = unsafe { std::ffi::CStr::from_ptr(fs.f_mntonname.as_ptr()) };
                let path = PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()));
                // The data volume's paths are seen without this prefix.
                match path.strip_prefix("/System/Volumes/Data") {
                    Ok(rest) if !rest.as_os_str().is_empty() => PathBuf::from("/").join(rest),
                    _ => path,
                }
            })
            .collect()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
mod platform {
    pub(super) fn network_mounts() -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A call that blocks until the sender is dropped, like a drive that
    /// does not answer until it is reconnected.
    fn blocking() -> (mpsc::Sender<()>, impl FnOnce() + Send + 'static) {
        let (release, wait) = mpsc::channel::<()>();
        (release, move || {
            let _ = wait.recv();
        })
    }

    async fn until(what: &str, mut ready: impl FnMut() -> bool) {
        for _ in 0..500 {
            if ready() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never happened: {what}");
    }

    #[tokio::test]
    async fn a_call_that_answers_gives_its_result() {
        let path = Path::new("/fsguard/answers");
        assert_eq!(run(path, READ_LIMIT, || 7).await, Ok(7));
        let value = run_future(path, READ_LIMIT, async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            8
        });
        assert_eq!(value.await, Ok(8));
    }

    #[tokio::test]
    async fn a_stuck_call_is_given_up_and_not_repeated_until_it_returns() {
        let path = Path::new("/fsguard/stuck");
        let (release, call) = blocking();
        let limit = Duration::from_millis(50);
        let gave_up = run(path, limit, call).await.unwrap_err();
        assert!(matches!(gave_up, Stalled::NoAnswer { .. }), "{gave_up}");
        assert!(gave_up.to_string().contains("/fsguard/stuck"));

        // While it is stuck, the next call does not even start.
        let next = run(path, limit, || panic!("must not run")).await;
        assert!(matches!(next, Err(Stalled::StillStuck { .. })), "{next:?}");
        // Another path is not affected.
        assert_eq!(run(Path::new("/fsguard/other"), limit, || 1).await, Ok(1));

        drop(release);
        until("the mark goes away", || stalled_at(path).is_none()).await;
        assert_eq!(run(path, READ_LIMIT, || 2).await, Ok(2));
    }

    #[tokio::test]
    async fn a_call_stuck_somewhere_in_a_folder_does_not_condemn_the_folder() {
        let folder = Path::new("/fsguard/folder");
        let (release, call) = blocking();
        let out = run_within(folder, Duration::from_millis(50), call).await;
        assert!(matches!(out, Err(Stalled::NoAnswer { .. })), "{out:?}");
        assert_eq!(run_within(folder, READ_LIMIT, || 1).await, Ok(1));
        drop(release);
    }

    #[tokio::test]
    async fn a_panic_is_an_error_and_the_thread_goes_on() {
        let path = Path::new("/fsguard/panics");
        let out = run(path, READ_LIMIT, || -> u8 { panic!("boom") }).await;
        assert!(matches!(out, Err(Stalled::Failed { .. })), "{out:?}");
        assert_eq!(run(path, READ_LIMIT, || 3).await, Ok(3));
    }

    #[tokio::test]
    async fn dropping_the_wait_drops_the_future_at_its_next_await() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(Arc::clone(&dropped));
        let waiting = run_future(Path::new("/fsguard/dropped"), READ_LIMIT, async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        });
        assert!(tokio::time::timeout(Duration::from_millis(30), waiting)
            .await
            .is_err());
        until("the future is dropped", || dropped.load(Ordering::SeqCst)).await;
    }

    /// Many stuck calls at once leave the runtime's workers free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stuck_calls_do_not_hold_the_runtime() {
        let mut releases = Vec::new();
        let mut calls = tokio::task::JoinSet::new();
        for i in 0..20 {
            let (release, call) = blocking();
            releases.push(release);
            calls.spawn(async move {
                let path = PathBuf::from(format!("/fsguard/many/{i}"));
                run(&path, Duration::from_millis(300), call).await
            });
        }
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        tokio::spawn(async {}).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(250));
        while let Some(out) = calls.join_next().await {
            assert!(matches!(out.unwrap(), Err(Stalled::NoAnswer { .. })));
        }
    }

    #[test]
    fn a_mount_below_the_root_is_listed_and_the_root_itself_is_not() {
        // No network mount is guaranteed here: only the shape is checked.
        for mount in network_mounts() {
            assert!(mount.is_absolute(), "{mount:?}");
            assert!(!network_mounts_below(&mount).contains(&mount));
        }
    }
}
