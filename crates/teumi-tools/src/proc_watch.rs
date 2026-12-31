//! Whether a running command still does something: what it prints, and the
//! CPU time of its processes.
//!
//! A command that ends in `| tail` prints nothing until it is done, so
//! silence alone does not tell a slow test run from one that hangs. CPU time
//! says more: a command that uses some is at work. One that uses none may
//! hang (a deadlock, a watch mode), or its work goes on where it has no
//! process of its own: `docker exec`, `ssh`, the client of a build daemon. For
//! containers on this computer there is one more sign: the program that runs
//! them uses the CPU. Which container works it does not say, so it only
//! keeps a silent command from coming back early. Without it the two look
//! the same from here: such a command comes back sooner than a busy one, but
//! nobody is told that it hangs. The processes are read from the system
//! itself: `ps` is a setuid program on macOS, which a sandbox
//! refuses to start.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// When a silent command is given back.
#[derive(Clone, Copy)]
struct Limits {
    /// Nothing printed and no CPU used on this computer for this long.
    idle: Duration,
    /// Nothing printed for this long, however busy it is.
    silent: Duration,
    /// How often it is looked at.
    every: Duration,
}

const LIMITS: Limits = Limits {
    idle: Duration::from_secs(180),
    silent: Duration::from_secs(300),
    every: Duration::from_secs(5),
};
/// The same in this crate's tests, which wait for them.
#[cfg(test)]
const TEST_LIMITS: Limits = Limits {
    idle: Duration::from_millis(1500),
    silent: Duration::from_secs(4),
    every: Duration::from_millis(250),
};
/// CPU time per second of a command that does nothing but keep a timer or an
/// event loop alive.
const IDLE_MS_PER_SEC: u64 = 20;
/// The same of all containers together: a fifth of a core. A virtual machine
/// with nothing to do, or a database that nobody asks, stays below it.
const CONTAINERS_IDLE_MS_PER_SEC: u64 = 200;
/// What containers run in, by the start of its name (macOS keeps 15
/// characters): the virtual machine of OrbStack, of Docker Desktop, Colima or
/// Podman, and on Linux the parent of a container's processes.
#[cfg_attr(test, allow(dead_code))]
const CONTAINER_HOSTS: [&str; 6] = [
    "OrbStack Helper",
    "com.apple.Virtu",
    "com.docker.",
    "qemu-system-",
    "containerd-shim",
    "conmon",
];
/// Processes named in one message, and characters of each.
const NAMED: usize = 5;
const NAME_CHARS: usize = 200;

/// One process of a command.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Proc {
    pid: u32,
    parent: u32,
    group: u32,
    /// CPU time so far, user and system.
    cpu_ms: u64,
    /// How long it has been running.
    age: Duration,
    /// The program's name, without its arguments.
    name: String,
}

/// Why a command is given back before its time is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Still {
    /// Silent, and none of its processes here used the CPU: it hangs, or its
    /// work goes on elsewhere.
    Idle(Duration),
    /// Silent, but at work.
    Busy(Duration),
}

/// The processes of one look.
#[derive(Default)]
struct Seen {
    /// Those of the command.
    own: Vec<Proc>,
    /// Those that containers run in.
    containers: Vec<Proc>,
}

/// How long a command has been silent and idle, told by looks at it.
struct Watch {
    limits: Limits,
    printed: u64,
    cpu: HashMap<u32, u64>,
    containers_cpu: HashMap<u32, u64>,
    looked: Instant,
    silent_since: Instant,
    idle_since: Instant,
}

impl Watch {
    fn new(now: Instant, limits: Limits) -> Self {
        Self {
            limits,
            printed: 0,
            cpu: HashMap::new(),
            containers_cpu: HashMap::new(),
            looked: now,
            silent_since: now,
            idle_since: now,
        }
    }

    /// Take in one look; `seen` is `None` where processes cannot be read.
    fn look(&mut self, now: Instant, printed: u64, seen: Option<&Seen>) -> Option<Still> {
        let span = now.duration_since(self.looked);
        self.looked = now;
        let allowed = |per_sec: u64| per_sec * span.as_millis() as u64 / 1000;
        let busy = match seen {
            // `sleep` in it: it waits on purpose, for as long as it says.
            Some(seen) if seen.own.iter().any(|p| p.name == "sleep") => {
                self.silent_since = now;
                true
            }
            Some(seen) => {
                // A process that was not there before is work too.
                let own = used(&mut self.cpu, &seen.own, |_| u64::MAX / 1024);
                // Not in containers: some look after themselves with a new
                // one every few seconds. That counts for what it used.
                let containers = used(&mut self.containers_cpu, &seen.containers, |p| {
                    if p.age <= span {
                        p.cpu_ms
                    } else {
                        0
                    }
                });
                own > allowed(IDLE_MS_PER_SEC) || containers > allowed(CONTAINERS_IDLE_MS_PER_SEC)
            }
            None => true,
        };
        if printed != self.printed {
            self.printed = printed;
            self.silent_since = now;
        }
        if busy {
            self.idle_since = now;
        }
        let silent = now.duration_since(self.silent_since);
        let idle = now.duration_since(self.idle_since).min(silent);
        if idle >= self.limits.idle {
            Some(Still::Idle(idle))
        } else if silent >= self.limits.silent {
            Some(Still::Busy(silent))
        } else {
            None
        }
    }
}

/// CPU time that `procs` used since the look that left `before`; `new` says
/// what counts for one that was not there then.
fn used(before: &mut HashMap<u32, u64>, procs: &[Proc], new: impl Fn(&Proc) -> u64) -> u64 {
    let since = |p: &Proc| match before.get(&p.pid) {
        Some(ms) => p.cpu_ms.saturating_sub(*ms),
        None => new(p),
    };
    let sum = procs.iter().map(since).fold(0, u64::saturating_add);
    *before = procs.iter().map(|p| (p.pid, p.cpu_ms)).collect();
    sum
}

/// Ends once the command led by `pid` has been silent for too long; never
/// while it prints. `printed` counts the bytes of its output.
pub async fn still(pid: u32, printed: impl Fn() -> u64) -> Still {
    #[cfg(not(test))]
    return watched(pid, printed, LIMITS, &CONTAINER_HOSTS).await;
    // Whatever containers do on the computer that runs the tests.
    #[cfg(test)]
    watched(pid, printed, TEST_LIMITS, &[]).await
}

async fn watched(
    pid: u32,
    printed: impl Fn() -> u64,
    limits: Limits,
    hosts: &'static [&'static str],
) -> Still {
    let mut watch = Watch::new(Instant::now(), limits);
    loop {
        tokio::time::sleep(limits.every).await;
        let seen = tokio::task::spawn_blocking(move || look_at(pid, hosts)).await;
        let found = watch.look(Instant::now(), printed(), seen.ok().flatten().as_ref());
        if let Some(still) = found {
            return still;
        }
    }
}

/// What runs in the command led by `pid`, one line each: the processes that
/// wait for no other. Empty where processes cannot be read.
pub fn running(pid: u32) -> String {
    let procs = look_at(pid, &[]).unwrap_or_default().own;
    let parents: HashSet<u32> = procs.iter().map(|p| p.parent).collect();
    let mut ends: Vec<&Proc> = procs.iter().filter(|p| !parents.contains(&p.pid)).collect();
    // What reads a pipe (`| tail`) says nothing about what is going on.
    let reader = |p: &&&Proc| matches!(p.name.as_str(), "tail" | "head" | "grep" | "tee" | "cat");
    if ends.iter().any(|p| !reader(&p)) {
        ends.retain(|p| !reader(&p));
    }
    ends.sort_by_key(|p| std::cmp::Reverse(p.cpu_ms));
    let mut lines: Vec<String> = ends
        .iter()
        .take(NAMED)
        .map(|p| {
            let line = system::command_line(p.pid).unwrap_or_else(|| p.name.clone());
            let mut shown: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
            if let Some((cut, _)) = shown.char_indices().nth(NAME_CHARS) {
                shown.truncate(cut);
                shown.push_str("...");
            }
            format!(
                "- pid {}, {}s, {:.1}s of CPU: {shown}",
                p.pid,
                p.age.as_secs(),
                p.cpu_ms as f64 / 1000.0
            )
        })
        .collect();
    if ends.len() > NAMED {
        lines.push(format!("- and {} more", ends.len() - NAMED));
    }
    lines.join("\n")
}

/// The command led by `pid`: that process, all below it, and all in its
/// process group (one whose parent has ended is no longer below it). And what
/// containers run in (`hosts`), with all below that.
fn look_at(pid: u32, hosts: &[&str]) -> Option<Seen> {
    let mut left = system::processes()?;
    let own = take(&mut left, |p| p.pid == pid || p.group == pid);
    let containers = take(&mut left, |p| hosts.iter().any(|h| p.name.starts_with(h)));
    Some(Seen { own, containers })
}

/// Take those that `is` names out of `left`, and all processes below them.
fn take(left: &mut Vec<Proc>, is: impl Fn(&Proc) -> bool) -> Vec<Proc> {
    let mut taken: Vec<Proc> = Vec::new();
    let mut known = HashSet::new();
    loop {
        let (new, rest): (Vec<Proc>, Vec<Proc>) = std::mem::take(left)
            .into_iter()
            .partition(|p| is(p) || known.contains(&p.parent));
        *left = rest;
        if new.is_empty() {
            return taken;
        }
        known.extend(new.iter().map(|p| p.pid));
        taken.extend(new);
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::Proc;
    use std::time::Duration;

    pub fn processes() -> Option<Vec<Proc>> {
        // SAFETY: sysconf has no preconditions.
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let up = std::fs::read_to_string("/proc/uptime").ok()?;
        let up: f64 = up.split_whitespace().next()?.parse().ok()?;
        let all = std::fs::read_dir("/proc").ok()?;
        Some(
            all.flatten()
                .filter_map(|entry| {
                    let pid = entry.file_name().to_str()?.parse().ok()?;
                    let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
                    parse(pid, &stat, hz.max(1), up)
                })
                .collect(),
        )
    }

    /// `pid (name) state ppid pgrp ...`; the name may hold anything.
    fn parse(pid: u32, stat: &str, hz: u64, up: f64) -> Option<Proc> {
        let (head, rest) = stat.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
        // Dead, but not waited for yet.
        if fields.first() == Some(&"Z") {
            return None;
        }
        let started = number(19)? as f64 / hz as f64;
        Some(Proc {
            pid,
            parent: u32::try_from(number(1)?).ok()?,
            group: u32::try_from(number(2)?).ok()?,
            cpu_ms: (number(11)? + number(12)?) * 1000 / hz,
            age: Duration::try_from_secs_f64(up - started).unwrap_or_default(),
            name: head.split_once('(')?.1.to_string(),
        })
    }

    pub fn command_line(pid: u32) -> Option<String> {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let line = String::from_utf8_lossy(&bytes).replace('\0', " ");
        (!line.trim().is_empty()).then_some(line)
    }
}

#[cfg(target_os = "macos")]
mod system {
    use super::Proc;
    use std::ffi::{c_int, c_void};
    use std::time::Duration;

    pub fn processes() -> Option<Vec<Proc>> {
        // SAFETY: a null buffer asks for the number of processes only.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        // Room for those that start in between.
        let mut pids = vec![0 as c_int; usize::try_from(count).ok()? + 64];
        let bytes = c_int::try_from(std::mem::size_of_val(pids.as_slice())).ok()?;
        // SAFETY: the buffer is `bytes` long.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        pids.truncate(usize::try_from(count).ok().filter(|n| *n > 0)?);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        let tick = tick()?;
        Some(
            pids.into_iter()
                .filter_map(|pid| one(pid, now, tick))
                .collect(),
        )
    }

    /// Nanoseconds of one unit of CPU time, as a fraction.
    fn tick() -> Option<(u64, u64)> {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        extern "C" {
            fn mach_timebase_info(info: *mut Timebase) -> c_int;
        }
        let mut base = Timebase { numer: 0, denom: 0 };
        // SAFETY: fills the struct it is given.
        let ok = unsafe { mach_timebase_info(&mut base) } == 0 && base.denom != 0;
        ok.then_some((base.numer.into(), base.denom.into()))
    }

    /// `None` for another user's process, which cannot be read.
    fn one(pid: c_int, now: Duration, tick: (u64, u64)) -> Option<Proc> {
        // SAFETY: plain numbers and bytes, for which zero is a value.
        let mut info: libc::proc_taskallinfo = unsafe { std::mem::zeroed() };
        let size = c_int::try_from(std::mem::size_of_val(&info)).ok()?;
        let at: *mut c_void = std::ptr::addr_of_mut!(info).cast();
        // SAFETY: the buffer is `size` long.
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKALLINFO, 0, at, size) };
        if got != size {
            return None;
        }
        let ticks = info.ptinfo.pti_total_user + info.ptinfo.pti_total_system;
        let nanos = u128::from(ticks) * u128::from(tick.0) / u128::from(tick.1);
        let started = Duration::from_secs(info.pbsd.pbi_start_tvsec);
        let name = info.pbsd.pbi_comm.iter().take_while(|c| **c != 0);
        let name: Vec<u8> = name.map(|c| *c as u8).collect();
        Some(Proc {
            pid: info.pbsd.pbi_pid,
            parent: info.pbsd.pbi_ppid,
            group: info.pbsd.pbi_pgid,
            cpu_ms: u64::try_from(nanos / 1_000_000).unwrap_or(u64::MAX),
            age: now.saturating_sub(started),
            name: String::from_utf8_lossy(&name).into_owned(),
        })
    }

    pub fn command_line(pid: u32) -> Option<String> {
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROCARGS2,
            c_int::try_from(pid).ok()?,
        ];
        let mut bytes = vec![0u8; 256 * 1024];
        let mut len = bytes.len();
        // SAFETY: `mib` has three entries and the buffer is `len` long.
        let failed = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                bytes.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if failed != 0 {
            return None;
        }
        bytes.truncate(len);
        arguments(&bytes)
    }

    /// The number of arguments, the program's path, zeros, then the
    /// arguments. The environment comes after them and is left alone.
    fn arguments(bytes: &[u8]) -> Option<String> {
        let (count, rest) = bytes.split_at_checked(4)?;
        let count = usize::try_from(i32::from_ne_bytes(count.try_into().ok()?)).ok()?;
        let path = rest.iter().position(|b| *b == 0)?;
        let pad = rest[path..].iter().position(|b| *b != 0)?;
        let args = rest[path + pad..].split(|b| *b == 0).take(count);
        let args: Vec<_> = args.map(String::from_utf8_lossy).collect();
        (!args.is_empty()).then(|| args.join(" "))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod system {
    use super::Proc;

    pub fn processes() -> Option<Vec<Proc>> {
        None
    }

    pub fn command_line(_pid: u32) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, cpu_ms: u64, name: &str) -> Proc {
        Proc {
            pid,
            parent: 1,
            group: 1,
            cpu_ms,
            age: Duration::ZERO,
            name: name.into(),
        }
    }

    /// Looks every 5 s at a command; `at` gives its output and processes.
    fn run(secs: u64, at: impl Fn(u64) -> (u64, Option<Vec<Proc>>)) -> Option<(u64, Still)> {
        run_beside(secs, at, |_| Vec::new())
    }

    /// The same beside what `containers` run in.
    fn run_beside(
        secs: u64,
        at: impl Fn(u64) -> (u64, Option<Vec<Proc>>),
        containers: impl Fn(u64) -> Vec<Proc>,
    ) -> Option<(u64, Still)> {
        let start = Instant::now();
        let mut watch = Watch::new(start, LIMITS);
        (1..=secs / 5).map(|n| n * 5).find_map(|sec| {
            let (printed, own) = at(sec);
            let containers = containers(sec);
            let seen = own.map(|own| Seen { own, containers });
            let now = start + Duration::from_secs(sec);
            Some((sec, watch.look(now, printed, seen.as_ref())?))
        })
    }

    #[test]
    fn a_client_is_not_idle_while_containers_work() {
        let client = |_| (0, Some(vec![proc(7, 40, "python3")]));
        let old = |cpu_ms| Proc {
            age: Duration::from_secs(9_000),
            ..proc(1, 5_000_000 + cpu_ms, "OrbStack Helper")
        };
        // What scriggo's suite used, measured on 2026-12-31: three cores.
        let got = run_beside(900, client, |sec| vec![old(sec * 3_000)]);
        assert_eq!(got, Some((300, Still::Busy(LIMITS.silent))));
        // It ends after 100 s and the client hangs.
        let got = run_beside(900, client, |sec| vec![old(sec.min(100) * 3_000)]);
        assert_eq!(got, Some((280, Still::Idle(LIMITS.idle))));
        // Next to nothing to do, and a health check every few seconds.
        let check = |sec| Proc {
            age: Duration::from_millis(500),
            ..proc(100 + sec as u32, 150, "pg_isready")
        };
        let got = run_beside(900, client, |sec| vec![old(sec * 50), check(sec)]);
        assert_eq!(got, Some((185, Still::Idle(LIMITS.idle))));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn real_work_beside_a_silent_client_is_seen() {
        let start = |program: &str, args: &[&str]| {
            let mut command = tokio::process::Command::new(program);
            command.args(args).kill_on_drop(true);
            command.stdout(std::process::Stdio::null()).spawn().unwrap()
        };
        let client = start("tail", &["-f", "/dev/null"]);
        let host = start("yes", &[]);
        let pid = client.id().unwrap();
        let got = watched(pid, || 0, TEST_LIMITS, &["yes"]).await;
        assert!(matches!(got, Still::Busy(_)), "{got:?}");
        drop(host);
        let got = watched(pid, || 0, TEST_LIMITS, &["yes"]).await;
        assert!(matches!(got, Still::Idle(_)), "{got:?}");
    }

    #[test]
    fn silent_and_idle_has_three_minutes() {
        // It works for 20 s, then hangs; an event loop's timer still ticks.
        let got = run(600, |sec| {
            (0, Some(vec![proc(7, sec.min(20) * 900 + sec * 2, "go")]))
        });
        let (sec, Still::Idle(idle)) = got.unwrap() else {
            panic!("{got:?}");
        };
        assert_eq!((sec, idle), (200, LIMITS.idle));
    }

    #[test]
    fn a_silent_command_at_work_has_five_minutes() {
        let got = run(600, |sec| (0, Some(vec![proc(7, sec * 900, "cargo")])));
        assert_eq!(got, Some((300, Still::Busy(LIMITS.silent))));
        // Many short processes, none of which is seen twice.
        let got = run(600, |sec| (0, Some(vec![proc(sec as u32, 0, "compile")])));
        assert_eq!(got.unwrap().0, 300);
    }

    #[test]
    fn output_and_a_wait_on_purpose_are_left_alone() {
        assert_eq!(run(900, |s| (s, Some(vec![proc(7, 0, "server")]))), None);
        assert_eq!(run(900, |_| (0, Some(vec![proc(7, 0, "sleep")]))), None);
        // A word every minute and a half is enough.
        let got = run(900, |s| (s / 90, Some(vec![proc(7, 0, "client")])));
        assert_eq!(got, None);
    }

    #[test]
    fn without_processes_only_silence_counts() {
        assert_eq!(run(600, |_| (0, None)).unwrap().0, 300);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn it_sees_what_a_real_command_runs_and_how_busy_it_is() {
        use std::os::unix::process::CommandExt as _;
        let script = "(sleep 30; true) | tail -5 & while :; do :; done";
        let mut child = std::process::Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let find = |wanted: &dyn Fn(&[Proc]) -> bool| {
            (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(100));
                wanted(
                    &look_at(pid, &[])
                        .expect("this system's processes can be read")
                        .own,
                )
            })
        };
        let all = find(&|procs| {
            let has = |name: &str| procs.iter().any(|p| p.name == name);
            let shell = procs.iter().find(|p| p.pid == pid);
            has("sleep") && has("tail") && shell.is_some_and(|p| p.cpu_ms >= 300)
        });
        let (seen, shown) = (look_at(pid, &[]).unwrap().own, running(pid));
        // SAFETY: the child leads its own group and is not reaped yet.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        child.wait().unwrap();
        assert!(all, "{seen:?}");
        assert!(shown.contains(": sleep 30"), "{shown}");
        assert!(!shown.contains("tail -5"), "{shown}");
        let left = look_at(pid, &[]).unwrap().own;
        assert!(left.iter().all(|p| p.pid != pid));
    }
}
