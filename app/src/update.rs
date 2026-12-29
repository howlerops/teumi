//! What the app does about updates while it is open: it has `teumi` look for
//! one now and then, in a process of its own, and says when a newer version is
//! there. It never installs anything itself. `/restart`, or the next window,
//! runs the newest one.
//!
//! The version on disk is what counts, whoever put it there: this window's
//! own look, another window, `teumi upgrade` or `brew upgrade` in a shell.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use teumi_types::brand;
use teumi_types::update::{is_newer, Install, Phase, StagedUpdate, UpdateStatus};

use crate::startup::version_of;

const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// How often the disk is looked at.
pub const EVERY: Duration = Duration::from_secs(10);
/// How often `teumi` is asked to look for a release. It asks GitHub at most
/// once an hour, and right away once a machine that slept or was offline is
/// back. By the clock on the wall: a sleeping machine stops the other one.
const LOOK_EVERY: Duration = Duration::from_secs(15 * 60);
/// A download that has not moved for this long was cut off.
const WORKING_SECS: u64 = 30 * 60;
/// Bytes of the updater's log that are kept.
const LOG_BYTES: u64 = 256 * 1024;

/// The `teumi` this window was started with, found once: an update can move
/// it away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Teumi {
    bin: PathBuf,
    install: Install,
}

impl Teumi {
    pub fn at(bin: PathBuf) -> Self {
        let install = Install::of(&bin.canonicalize().unwrap_or_else(|_| bin.clone()));
        Self { bin, install }
    }

    /// The one to start now: the newest version of the same install.
    pub fn newest(&self) -> PathBuf {
        self.install.teumi().filter(|teumi| teumi.is_file()).unwrap_or_else(|| self.bin.clone())
    }

    /// Starts the newest version, for `/restart`.
    pub fn command(&self) -> Command {
        let mut command = Command::new(self.newest());
        if matches!(self.install, Install::Homebrew(_)) {
            // It names the version this window runs, and the new `teumi` would
            // hand it on as the server to start.
            for name in brand::env_names("TEUMI_BIN") {
                command.env_remove(name);
            }
        }
        command
    }
}

/// Which file is at a path: another one after an update.
type FileId = (u64, u64, i64);

/// Looks after updates for one window.
pub struct Watch {
    teumi: Teumi,
    newest: PathBuf,
    status: PathBuf,
    log: PathBuf,
    /// The file last asked for its version, and that version.
    seen: Option<FileId>,
    installed: Option<String>,
    looked: Option<SystemTime>,
    look: Option<Child>,
}

impl Watch {
    /// `None` for a build from source: whoever built it updates it.
    pub fn new(teumi: Teumi, data_dir: &Path, log: PathBuf) -> Option<Self> {
        Some(Self {
            newest: teumi.install.teumi()?,
            status: teumi.install.file(data_dir, "json"),
            teumi,
            log,
            seen: None,
            installed: None,
            looked: None,
            look: None,
        })
    }

    /// One round: starts a look when it is time, and returns what to say.
    pub fn round(&mut self) -> Option<String> {
        self.look();
        self.notice()
    }

    /// What there is to say of updates now.
    pub fn notice(&mut self) -> Option<String> {
        let now = std::fs::metadata(&self.newest).ok().map(|m| (m.dev(), m.ino(), m.mtime()));
        if now.is_some() && now != self.seen {
            // No answer is one in the middle of a change: ask again.
            if let Some(version) = version_of(&self.newest) {
                (self.seen, self.installed) = (now, Some(version));
            }
        }
        let staged = match &self.teumi.install {
            Install::Own(dir) => StagedUpdate::read(dir).map(|staged| staged.tag),
            _ => None,
        };
        say(
            CURRENT,
            [self.installed.clone(), staged],
            UpdateStatus::read(&self.status),
            &self.teumi.install.command(),
        )
    }

    fn look(&mut self) {
        // Its end is taken note of, or it stays as a zombie.
        if let Some(child) = &mut self.look {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            self.look = None;
        }
        let early = |at: SystemTime| at.elapsed().is_ok_and(|since| since < LOOK_EVERY);
        if self.looked.is_some_and(early) {
            return;
        }
        self.looked = Some(SystemTime::now());
        let log = open_log(&self.log);
        let out = |log: Option<File>| log.map_or_else(Stdio::null, Stdio::from);
        // A group of its own: it goes on when the window closes.
        self.look = Command::new(self.teumi.newest())
            .args(["upgrade", "--stage"])
            .stdin(Stdio::null())
            .stdout(out(log.as_ref().and_then(|log| log.try_clone().ok())))
            .stderr(out(log))
            .process_group(0)
            .spawn()
            .ok();
    }
}

/// The updater's log, begun anew when it got long.
fn open_log(path: &Path) -> Option<File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_BYTES) {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::create_dir_all(path.parent()?);
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// The line about updates for an app of version `mine`. `there` are the
/// versions that a restart would run.
fn say(
    mine: &str,
    there: [Option<String>; 2],
    status: Option<UpdateStatus>,
    command: &str,
) -> Option<String> {
    let newer = |tag: &String| is_newer(tag, mine);
    let ready =
        there.into_iter().flatten().filter(newer).reduce(
            |a, b| {
                if is_newer(&b, &a) {
                    b
                } else {
                    a
                }
            },
        );
    if let Some(version) = ready {
        let version = version.trim_start_matches('v');
        return Some(format!("Teumi v{version} is ready: /restart to switch"));
    }
    let status = status.filter(|status| newer(&status.tag))?;
    match status.phase {
        Phase::Working if status.age() < WORKING_SECS => {
            Some(format!("Getting Teumi {} in the background", status.tag))
        }
        Phase::Failed => Some(format!("Teumi {} is out: `{command}`", status.tag)),
        Phase::Refused => {
            Some(format!("Teumi {} is out, but failed its checks: not installed", status.tag))
        }
        Phase::Working | Phase::Waiting => None,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A folder that is removed at the end.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("teumi-update-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn program(path: &Path, version: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Another process writes it: one that a test beside this one starts
        // could inherit a file open for writing, and such a file cannot be run.
        let script = "printf '#!/bin/sh\necho teumi %s\n' \"$1\" > \"$2.new\" &&
            chmod 755 \"$2.new\" && mv \"$2.new\" \"$2\"";
        let made = Command::new("sh").args(["-c", script, "sh", version]).arg(path).status();
        assert!(made.unwrap().success());
    }

    const READY: &str = "Teumi v99.0.0 is ready: /restart to switch";

    #[test]
    fn what_is_there_counts_more_than_what_is_on_its_way() {
        let there = |a: &str, b: &str| {
            [a, b].map(|v| if v.is_empty() { None } else { Some(v.to_string()) })
        };
        let status = |phase| Some(UpdateStatus::new(phase, "v0.3.0"));
        let say = |there, status| say("0.1.0", there, status, "teumi upgrade");
        assert_eq!(say(there("0.1.0", ""), None), None);
        assert_eq!(say(there("0.0.9", "v0.1.0"), None), None);
        for (a, b) in [("0.2.0", ""), ("0.1.0", "v0.2.0"), ("0.2.0", "v0.1.5")] {
            let said = say(there(a, b), status(Phase::Failed)).unwrap();
            assert_eq!(said, "Teumi v0.2.0 is ready: /restart to switch");
        }
        let said = |phase| say(there("0.1.0", ""), status(phase));
        assert_eq!(said(Phase::Working).as_deref(), Some("Getting Teumi v0.3.0 in the background"));
        assert_eq!(said(Phase::Failed).as_deref(), Some("Teumi v0.3.0 is out: `teumi upgrade`"));
        // No command that would install it without the check.
        assert_eq!(
            said(Phase::Refused).as_deref(),
            Some("Teumi v0.3.0 is out, but failed its checks: not installed")
        );
        assert_eq!(said(Phase::Waiting), None);
        // The process that worked on it is long gone.
        let mut cut_off = UpdateStatus::new(Phase::Working, "v0.3.0");
        cut_off.at -= WORKING_SECS;
        assert_eq!(say(there("0.1.0", ""), Some(cut_off)), None);
    }

    #[test]
    fn a_version_that_somebody_else_installed_is_noticed() {
        let root = Folder::new();
        let teumi = root.0.join("bin/teumi");
        program(&teumi, CURRENT);
        let mut watch =
            Watch::new(Teumi::at(teumi.clone()), &root.0.join("data"), root.0.join("log")).unwrap();
        assert_eq!(watch.notice(), None);
        program(&teumi, "99.0.0");
        assert_eq!(watch.notice().as_deref(), Some(READY));
        assert_eq!(watch.teumi.newest(), teumi);
    }

    #[test]
    fn homebrews_new_version_is_noticed_and_is_the_one_a_restart_runs() {
        let root = Folder::new();
        let keg = |version: &str| root.0.join("Cellar/teumi").join(version);
        let link = |version: &str| {
            let _ = std::fs::remove_file(root.0.join("opt/teumi"));
            symlink(keg(version), root.0.join("opt/teumi")).unwrap();
        };
        std::fs::create_dir_all(root.0.join("opt")).unwrap();
        std::fs::create_dir_all(root.0.join("bin")).unwrap();
        program(&keg(CURRENT).join("bin/teumi"), CURRENT);
        link(CURRENT);
        symlink(keg(CURRENT).join("bin/teumi"), root.0.join("bin/teumi")).unwrap();

        // By the name a shell finds it under, as on a Mac.
        let teumi = Teumi::at(root.0.join("bin/teumi"));
        let mut watch =
            Watch::new(teumi.clone(), &root.0.join("data"), root.0.join("log")).unwrap();
        assert_eq!(watch.notice(), None);
        program(&keg("99.0.0").join("bin/teumi"), "99.0.0");
        link("99.0.0");
        assert_eq!(watch.notice().as_deref(), Some(READY));
        // Also when `brew upgrade` in a shell removed the version that runs.
        std::fs::remove_dir_all(keg(CURRENT)).unwrap();
        assert_eq!(teumi.newest(), root.0.join("opt/teumi/bin/teumi"));
        let command = teumi.command();
        let gone: Vec<_> = command.get_envs().filter(|(_, value)| value.is_none()).collect();
        assert_eq!(gone.len(), 2, "the old version is not handed on: {gone:?}");
    }

    #[test]
    fn a_build_from_source_is_left_alone() {
        let teumi = Teumi::at("/src/teumi/target/release/teumi".into());
        assert_eq!(teumi.newest(), Path::new("/src/teumi/target/release/teumi"));
        assert!(Watch::new(teumi, Path::new("/data"), "/log".into()).is_none());
    }
}
