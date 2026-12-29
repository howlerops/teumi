//! Updates that arrive by themselves. While the terminal app is open it
//! starts `teumi upgrade --stage` now and then (`app/src/update.rs`), a
//! process of its own that looks for a newer release, at most once an hour.
//!
//! An install Teumi owns gets the release downloaded and checked like
//! `teumi upgrade` does it, next to the installed binaries. The next start, or
//! `/restart` in the app, installs it before the app opens. In a Homebrew
//! install `brew` puts the new version beside the old one (`crate::brew`), and
//! the next start is the new one. A binary built from source belongs to
//! whoever built it and is left alone.
//!
//! Nothing that runs is replaced under its feet: a swap is a rename, and it
//! happens in a new process.
//!
//! Off with `[update] auto = false`, `TEUMI_NO_UPDATE=1`, or in CI.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::anyhow;
use teumi_types::instances::FileLock;
use teumi_types::update::{
    is_newer, stage_dir, Install, Phase, StagedUpdate, UpdateStatus, UPDATED_FROM_ENV,
};

use crate::brew::{Brew, Outcome};
use crate::upgrade::{self, Files, Refused, Release};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// GitHub is asked at most this often, by all windows together.
const LOOK_EVERY: Duration = Duration::from_secs(3_600);
/// The longest one update may take.
const DEADLINE: Duration = Duration::from_secs(30 * 60);
/// How long a start waits for another window that is installing the update.
const INSTALL_WAIT: Duration = Duration::from_secs(5);

/// The install this process runs from.
pub fn installed() -> Install {
    std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map_or(Install::Foreign, |exe| Install::of(&exe))
}

fn data_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| teumi_core::brand::data_dir(&home))
}

fn enabled() -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if set("TEUMI_NO_UPDATE") || set("CI") {
        return false;
    }
    crate::config::load().update.and_then(|u| u.auto) != Some(false)
}

/// Before the terminal app starts: install what is waiting (and start over as
/// the new version). Returns what the app should know, as environment
/// variables.
pub fn before_app(argv: &[OsString]) -> Vec<(&'static str, OsString)> {
    let install = installed();
    if install == Install::Foreign || !enabled() {
        return Vec::new();
    }
    if let Install::Own(dir) = &install {
        match apply(dir) {
            Ok(Some(tag)) => {
                eprintln!("teumi: updated to {tag}");
                start_over(&dir.join("teumi"), argv);
            }
            Ok(None) => {}
            Err(e) => eprintln!("note: the downloaded update was not installed: {e}"),
        }
    }
    let from = data_dir().and_then(|data| last_started(&install.file(&data, "version")));
    from.map(|from| (UPDATED_FROM_ENV, from.into()))
        .into_iter()
        .collect()
}

/// The older version that started here last, when this start is the first of
/// the new one: somebody else (Homebrew, another window) installed it.
fn last_started(record: &Path) -> Option<String> {
    let last = std::fs::read_to_string(record).unwrap_or_default();
    if last != CURRENT {
        let _ = record.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(record, CURRENT);
    }
    is_newer(CURRENT, &last).then_some(last)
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
    let installed = if is_newer(&staged.tag, CURRENT) {
        let files = Files::in_dir(&staged.files(dir));
        files
            .check(&staged.tag)
            .and_then(|()| files.install(dir))
            .map(|()| Some(staged.tag.clone()))
    } else {
        Ok(None)
    };
    // Used, outdated or broken: none is worth keeping.
    clear(dir);
    installed
}

/// One process at a time downloads or installs.
fn lock(dir: &Path, wait: Duration) -> Option<FileLock> {
    FileLock::take(&stage_dir(dir).join("lock"), wait)
}

/// Remove what is staged, apart from the lock.
fn clear(dir: &Path) {
    let stage = stage_dir(dir);
    let _ = std::fs::remove_file(stage.join("ready.json"));
    for entry in std::fs::read_dir(&stage).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `teumi upgrade --stage`: look for a newer release and have it ready.
pub async fn stage() -> anyhow::Result<()> {
    let install = installed();
    let Some(data) = data_dir().filter(|_| install != Install::Foreign) else {
        return Ok(());
    };
    let record = install.file(&data, "json");
    if !enabled() {
        // What it said before it was turned off.
        let _ = std::fs::remove_file(record);
        return Ok(());
    }
    if matches!(&install, Install::Homebrew(keg) if Brew::of(keg).pinned()) {
        return Ok(());
    }
    std::fs::create_dir_all(data.join("update"))?;
    // One at a time, whoever started it.
    let Some(_lock) = FileLock::try_take(&install.file(&data, "lock")) else {
        return Ok(());
    };
    let settled = |tag: &str| {
        waiting(&install).as_deref() == Some(tag)
            || UpdateStatus::read(&record).is_some_and(|last| on_hold(&last, tag))
    };
    match upgrade::cached_check(LOOK_EVERY) {
        Some(None) => return Ok(()),
        Some(Some(tag)) if settled(&tag) => return Ok(()),
        _ => {}
    }
    let Some(release) = upgrade::look_for_update().await? else {
        let _ = std::fs::remove_file(record);
        return Ok(());
    };
    if settled(&release.tag) {
        return Ok(());
    }
    let failures = UpdateStatus::read(&record)
        .filter(|last| last.tag == release.tag)
        .map_or(0, |last| last.failures);
    let status = |phase| UpdateStatus {
        failures,
        ..UpdateStatus::new(phase, &release.tag)
    };
    println!("teumi {CURRENT}: getting {}", release.tag);
    status(Phase::Working).write(&record)?;
    let outcome = tokio::time::timeout(DEADLINE, get(&install, &release, &data))
        .await
        .unwrap_or_else(|_| Err(anyhow!("it took too long")));
    match outcome {
        Ok(Outcome::Installed) => std::fs::remove_file(&record)?,
        Ok(Outcome::Behind) => status(Phase::Waiting).write(&record)?,
        Err(e) => {
            let phase = if e.is::<Refused>() {
                Phase::Refused
            } else {
                Phase::Failed
            };
            let failed = UpdateStatus {
                failures: failures + 1,
                error: Some(format!("{e:#}")),
                ..status(phase)
            };
            failed.write(&record)?;
            return Err(e);
        }
    }
    println!("teumi: {} is ready", release.tag);
    Ok(())
}

/// The release that is downloaded and waits for the next start.
fn waiting(install: &Install) -> Option<String> {
    match install {
        Install::Own(dir) => StagedUpdate::read(dir).map(|staged| staged.tag),
        _ => None,
    }
}

/// Whether it is too early to try release `tag` again.
fn on_hold(last: &UpdateStatus, tag: &str) -> bool {
    let minutes = match last.phase {
        Phase::Waiting => 30,
        // `Working` is one that was cut off: nobody works on it now.
        Phase::Failed | Phase::Refused | Phase::Working if last.failures < 2 => 60,
        Phase::Failed | Phase::Refused | Phase::Working => 6 * 60,
    };
    last.tag == tag && last.age() < minutes * 60
}

async fn get(install: &Install, release: &Release, data: &Path) -> anyhow::Result<Outcome> {
    match install {
        Install::Own(dir) => download(dir, release).await.map(|()| Outcome::Installed),
        Install::Homebrew(keg) => {
            let sums = upgrade::signed_sums(release).await?;
            let scratch = data.join("update/try");
            Brew::of(keg)
                .install(&release.tag, &release.archive_name, &sums, &scratch)
                .await
        }
        Install::Foreign => Err(anyhow!("this teumi was built from source")),
    }
}

/// Leave `release` next to the binaries in `dir`, checked, for the next start.
async fn download(dir: &Path, release: &Release) -> anyhow::Result<()> {
    std::fs::create_dir_all(stage_dir(dir))?;
    let _lock =
        lock(dir, Duration::ZERO).ok_or_else(|| anyhow!("another window is installing one"))?;
    clear(dir);
    let staged = StagedUpdate {
        tag: release.tag.clone(),
    };
    let folder = staged.files(dir);
    std::fs::create_dir_all(&folder)?;
    let ready = async {
        let files = upgrade::download(&folder, release).await?;
        files.check(&staged.tag).map_err(Refused::because)?;
        staged.write(dir)?;
        anyhow::Ok(())
    };
    let ready = ready.await;
    if ready.is_err() {
        clear(dir);
    }
    ready
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_that_failed_is_left_for_a_while_and_a_newer_one_is_not() {
        let last = |phase, failures, minutes: u64| {
            let mut last = UpdateStatus::new(phase, "v9.0.0");
            last.failures = failures;
            last.at -= minutes * 60;
            last
        };
        for (last, held) in [
            (last(Phase::Waiting, 0, 29), true),
            (last(Phase::Waiting, 0, 31), false),
            (last(Phase::Working, 0, 1), true),
            (last(Phase::Failed, 1, 59), true),
            (last(Phase::Failed, 1, 61), false),
            (last(Phase::Failed, 2, 61), true),
            (last(Phase::Failed, 2, 361), false),
            (last(Phase::Refused, 2, 359), true),
        ] {
            assert_eq!(on_hold(&last, "v9.0.0"), held, "{last:?}");
            assert!(!on_hold(&last, "v9.0.1"), "{last:?}");
        }
    }

    #[test]
    fn the_first_start_of_a_new_version_knows_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let record = root.path().join("update/own.version");
        assert_eq!(last_started(&record), None, "no record is no update");
        std::fs::write(&record, "0.0.9").unwrap();
        assert_eq!(last_started(&record).as_deref(), Some("0.0.9"));
        assert_eq!(last_started(&record), None, "said once");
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
