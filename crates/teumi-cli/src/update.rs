//! Updates that arrive by themselves. Starting the terminal app also starts a
//! detached `teumi upgrade --stage`, which looks for a newer release (at most
//! once a day), downloads and checks it like `teumi upgrade` does, and leaves
//! it next to the installed binaries. The next start, or `/restart` in the
//! app, installs it before the app opens. Nothing that runs is replaced under
//! its feet: the swap is a rename, and it happens in a new process.
//!
//! Only an install Teumi owns updates this way. Homebrew's belongs to `brew`,
//! and a binary built from source to whoever built it.
//!
//! Off with `[update] auto = false`, `TEUMI_NO_UPDATE=1`, or in CI.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use teumi_types::instances::FileLock;
use teumi_types::update::{stage_dir, StagedUpdate, UPDATED_FROM_ENV, UPDATE_NOTICE_ENV};

use crate::upgrade::{self, Files};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// A failed download is not tried again before this many hours.
const RETRY_HOURS: u64 = 6;
/// How long a start waits for another window that is installing the update.
const INSTALL_WAIT: Duration = Duration::from_secs(5);

/// The Homebrew formula, by its full name: it is in a tap.
pub const FORMULA: &str = "howlerops/tap/teumi";

/// Who an installed binary belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Install {
    /// Teumi's own: install.sh, or a release archive. The folder.
    Own(PathBuf),
    Homebrew,
    /// Built from source, or in a folder this user cannot change.
    Foreign,
}

/// `exe` with its links resolved.
pub fn install_of(exe: &Path) -> Install {
    let parts: Vec<&str> = exe
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    if parts.contains(&"Cellar") {
        return Install::Homebrew;
    }
    let built = parts
        .windows(2)
        .any(|pair| matches!(pair, ["target", "debug" | "release"] | [".cargo", "bin"]));
    // A target triple can stand between them.
    let built =
        built || (parts.contains(&"target") && parts.iter().rev().nth(1) == Some(&"release"));
    match exe.parent() {
        Some(dir) if !built => Install::Own(dir.to_path_buf()),
        _ => Install::Foreign,
    }
}

/// The install this process runs from.
pub fn installed() -> Install {
    std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map_or(Install::Foreign, |exe| install_of(&exe))
}

fn enabled() -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if set("TEUMI_NO_UPDATE") || set("CI") {
        return false;
    }
    crate::config::load().update.and_then(|u| u.auto) != Some(false)
}

/// Before the terminal app starts: install what is waiting (and start over as
/// the new version), then look for the next one in the background. Returns
/// what the app should know, as environment variables.
pub fn before_app(argv: &[OsString]) -> Vec<(&'static str, OsString)> {
    if !enabled() {
        return Vec::new();
    }
    let install = installed();
    let mut env = Vec::new();
    match &install {
        Install::Foreign => return env,
        Install::Own(dir) => match apply(dir) {
            Ok(Some(tag)) => {
                eprintln!("teumi: updated to {tag}");
                start_over(&dir.join("teumi"), argv);
            }
            // Teumi could not get it by itself (a folder it may not change, a
            // download that failed): the user can.
            Ok(None) if !stage_dir(dir).is_dir() || stage_dir(dir).join("tried").exists() => {
                env.extend(notice("teumi upgrade"));
            }
            Ok(None) => {}
            Err(e) => eprintln!("note: the downloaded update was not installed: {e}"),
        },
        Install::Homebrew => {
            env.extend(notice(&format!("brew upgrade {FORMULA}")));
        }
    }
    look_in_the_background();
    env
}

/// That a newer release is out, when the last check found one.
fn notice(command: &str) -> Option<(&'static str, OsString)> {
    let tag = upgrade::cached_update()?;
    Some((
        UPDATE_NOTICE_ENV,
        format!("Teumi {tag} is out: `{command}`").into(),
    ))
}

/// Become the new `teumi`, with the same arguments. Returns only when that
/// fails; then this version goes on.
fn start_over(teumi: &Path, argv: &[OsString]) {
    let mut command = Command::new(teumi);
    command
        .args(argv.iter().skip(1))
        .env(UPDATED_FROM_ENV, CURRENT);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let error = command.exec();
        eprintln!("note: could not start the new version ({error}); it is used next time");
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// `teumi upgrade --stage`, on its own: it outlives this process and never
/// writes to its terminal.
fn look_in_the_background() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .args(["upgrade", "--stage"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let _ = command.spawn();
}

/// Install the update that waits in `dir`, if it is newer than this version.
/// Its tag when it was installed.
pub fn apply(dir: &Path) -> anyhow::Result<Option<String>> {
    if StagedUpdate::read(dir).is_none() {
        return Ok(None);
    }
    let Some(_lock) = lock(dir, INSTALL_WAIT) else {
        return Ok(None);
    };
    // Another window may have installed it while this one waited.
    let Some(staged) = StagedUpdate::read(dir) else {
        return Ok(None);
    };
    let installed = if upgrade::is_newer(&staged.tag, CURRENT) {
        let files = Files::in_dir(&staged.files(dir));
        files
            .check(&staged.tag)
            .and_then(|()| files.install(dir))
            .map(|()| Some(staged.tag.clone()))
    } else {
        Ok(None)
    };
    // Used, outdated or broken: none is worth keeping.
    clear(dir, None);
    installed
}

/// One process at a time downloads or installs.
fn lock(dir: &Path, wait: Duration) -> Option<FileLock> {
    FileLock::take(&stage_dir(dir).join("lock"), wait)
}

/// Remove what is staged, apart from the lock and the `keep` tag.
fn clear(dir: &Path, keep: Option<&str>) {
    let stage = stage_dir(dir);
    if keep.is_none() {
        let _ = std::fs::remove_file(stage.join("ready.json"));
    }
    for entry in std::fs::read_dir(&stage).into_iter().flatten().flatten() {
        if entry.path().is_dir() && entry.file_name().to_str() != keep {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `teumi upgrade --stage`: look for a newer release and have it ready.
pub async fn stage() -> anyhow::Result<()> {
    let install = installed();
    if install == Install::Foreign {
        return Ok(());
    }
    let known = upgrade::cached_check();
    let Install::Own(dir) = install else {
        // brew installs it: only the notice needs to know.
        if known.is_none() {
            upgrade::look_for_update().await?;
        }
        return Ok(());
    };
    let waiting = StagedUpdate::read(&dir).map(|staged| staged.tag);
    match &known {
        Some(None) => return Ok(()),
        Some(Some(tag)) if waiting.as_ref() == Some(tag) => return Ok(()),
        _ => {}
    }
    if let Err(e) = std::fs::create_dir_all(stage_dir(&dir)) {
        // Not a folder this user may change: enough to know what is out.
        upgrade::look_for_update().await?;
        return Err(e.into());
    }
    let Some(_lock) = lock(&dir, Duration::ZERO) else {
        return Ok(());
    };
    if tried_lately(&dir) {
        return Ok(());
    }
    let Some(release) = upgrade::look_for_update().await? else {
        return Ok(());
    };
    if waiting.as_ref() == Some(&release.tag) {
        return Ok(());
    }
    std::fs::write(stage_dir(&dir).join("tried"), &release.tag)?;
    clear(&dir, None);
    let staged = StagedUpdate {
        tag: release.tag.clone(),
    };
    let folder = staged.files(&dir);
    std::fs::create_dir_all(&folder)?;
    let ready = async {
        upgrade::download(&folder, &release)
            .await?
            .check(&staged.tag)?;
        staged.write(&dir)?;
        anyhow::Ok(())
    };
    let ready = ready.await;
    match ready {
        Ok(()) => {
            let _ = std::fs::remove_file(stage_dir(&dir).join("tried"));
        }
        Err(_) => clear(&dir, None),
    }
    ready
}

/// A download was started in the last hours and did not end well.
fn tried_lately(dir: &Path) -> bool {
    std::fs::metadata(stage_dir(dir).join("tried"))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age.as_secs() < RETRY_HOURS * 3_600)
}

/// `teumi upgrade` for a Homebrew install.
pub fn brew_upgrade() -> anyhow::Result<()> {
    println!("teumi {CURRENT} is a Homebrew install: running `brew upgrade {FORMULA}`");
    let status = Command::new("brew").args(["upgrade", FORMULA]).status();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => anyhow::bail!("brew ended with {status}"),
        Err(e) => anyhow::bail!("cannot run brew ({e}); run `brew upgrade {FORMULA}` yourself"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_teumis_own_install_updates_itself() {
        let of = |path: &str| install_of(Path::new(path));
        assert_eq!(
            of("/home/a/.local/bin/teumi"),
            Install::Own("/home/a/.local/bin".into())
        );
        assert_eq!(
            of("/opt/homebrew/Cellar/teumi/0.1.8/bin/teumi"),
            Install::Homebrew
        );
        for built in [
            "/src/teumi/target/debug/teumi",
            "/src/teumi/target/x86_64-unknown-linux-gnu/release/teumi",
            "/home/a/.cargo/bin/teumi",
        ] {
            assert_eq!(of(built), Install::Foreign, "{built}");
        }
    }

    #[cfg(unix)]
    fn staged_in(dir: &Path, tag: &str, says: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let staged = StagedUpdate { tag: tag.into() };
        let folder = staged.files(dir);
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["teumi", "teumi-app-tui"] {
            let path = folder.join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho '{says}'\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        staged.write(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_waiting_update_is_installed_once_and_a_bad_or_old_one_never() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for name in ["teumi", "teumi-app-tui"] {
            std::fs::write(dir.join(name), "the old one").unwrap();
        }
        let teumi = || std::fs::read_to_string(dir.join("teumi")).unwrap();
        assert_eq!(apply(dir).unwrap(), None);

        // It does not run as the version it claims to be.
        staged_in(dir, "v99.0.0", "teumi 98.0.0");
        assert!(apply(dir).is_err());
        staged_in(dir, "v0.0.1", "teumi 0.0.1");
        assert_eq!(apply(dir).unwrap(), None);
        assert_eq!(teumi(), "the old one");
        assert_eq!(StagedUpdate::read(dir), None, "neither is tried again");

        staged_in(dir, "v99.0.0", "teumi 99.0.0");
        assert_eq!(apply(dir).unwrap().as_deref(), Some("v99.0.0"));
        assert!(teumi().contains("99.0.0"));
        assert_eq!(
            std::fs::read_to_string(dir.join("teumi.bak")).unwrap(),
            "the old one"
        );
        assert_eq!(apply(dir).unwrap(), None);
    }
}
