//! Updates of a Homebrew install. `brew` does them, so that Homebrew still
//! knows what is installed; this decides when it may, and keeps what is open.
//!
//! A formula carries a digest, and nothing says who wrote it. So before
//! Homebrew installs a release by itself, the archive it fetched has to be the
//! one in the release's signed `SHA256SUMS`, and the new `teumi` has to run
//! here: the checks of an update that Teumi installs itself.
//!
//! Homebrew deletes the version it replaces, with windows still open on it.
//! `HOMEBREW_NO_INSTALL_CLEANUP` keeps it; the next update removes it, once
//! nothing runs from it.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{anyhow, ensure, Context as _};
use serde::Deserialize;
use teumi_types::update::{Keg, FORMULA};
use tokio::process::Command;

use crate::upgrade::{self, Files};

/// For every call: no second `brew update`, no questions, no hints, and none
/// of the user's other packages touched.
const QUIET: [(&str, &str); 6] = [
    ("HOMEBREW_NO_AUTO_UPDATE", "1"),
    ("HOMEBREW_NO_INSTALL_CLEANUP", "1"),
    ("HOMEBREW_NO_AUTOREMOVE", "1"),
    ("HOMEBREW_NO_ASK", "1"),
    ("HOMEBREW_NO_ENV_HINTS", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// How an update that did not fail ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    /// The tap does not have the release yet.
    Behind,
}

/// What `brew info --json=v2` says of a formula.
#[derive(Debug, Deserialize)]
struct Formula {
    versions: Versions,
}

#[derive(Debug, Deserialize)]
struct Versions {
    stable: Option<String>,
}

pub struct Brew<'a> {
    keg: &'a Keg,
    program: PathBuf,
    /// The user has Homebrew keep the versions it replaces.
    keeps_old: bool,
}

impl<'a> Brew<'a> {
    /// The `brew` that installed `keg`: a machine can have two, and the PATH
    /// of a program started from the desktop has none.
    pub fn of(keg: &'a Keg) -> Self {
        let program = keg.prefix.join("bin/brew");
        let program = if program.is_file() {
            program
        } else {
            "brew".into()
        };
        Self {
            keg,
            program,
            keeps_old: std::env::var_os("HOMEBREW_NO_INSTALL_CLEANUP").is_some(),
        }
    }

    /// Whether the user holds this version (`brew pin`).
    pub fn pinned(&self) -> bool {
        let pins = self.keg.prefix.join("var/homebrew/pinned");
        std::fs::symlink_metadata(pins.join(&self.keg.formula)).is_ok()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .envs(QUIET)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Its output goes where ours goes.
    async fn run(&self, args: &[&str]) -> anyhow::Result<()> {
        let said = args.join(" ");
        let status = self
            .command(args)
            .status()
            .await
            .map_err(|e| anyhow!("cannot run brew ({e}); run `brew {said}` yourself"))?;
        ensure!(status.success(), "`brew {said}` ended with {status}");
        Ok(())
    }

    async fn ask(&self, args: &[&str]) -> anyhow::Result<String> {
        let out = self
            .command(args)
            .stderr(Stdio::inherit())
            .output()
            .await
            .context("cannot run brew")?;
        ensure!(
            out.status.success(),
            "`brew {}` ended with {}",
            args.join(" "),
            out.status
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// The version the tap has.
    async fn offered(&self) -> anyhow::Result<String> {
        #[derive(Deserialize)]
        struct Info {
            formulae: Vec<Formula>,
        }
        let text = self.ask(&["info", "--json=v2", FORMULA]).await?;
        let info: Info = serde_json::from_str(&text).context("`brew info` is not understood")?;
        info.formulae
            .into_iter()
            .next()
            .and_then(|formula| formula.versions.stable)
            .ok_or_else(|| anyhow!("`brew info` names no version"))
    }

    /// Have Homebrew install release `tag`, whose signed `sums` name
    /// `archive`. `scratch` is a folder for trying it out.
    pub async fn install(
        &self,
        tag: &str,
        archive: &str,
        sums: &str,
        scratch: &Path,
    ) -> anyhow::Result<Outcome> {
        // Another tap that does not answer fails it too, so what counts is
        // whether ours has the release.
        let updated = self.run(&["update"]).await;
        if self.offered().await? != tag.trim_start_matches('v') {
            return updated.map(|()| Outcome::Behind);
        }
        self.try_out(tag, archive, sums, scratch).await?;
        self.clean().await;
        self.run(&["upgrade", FORMULA]).await?;
        Files::in_dir(&self.keg.linked_bin())
            .check(tag)
            .context("Homebrew did not install the new version")?;
        Ok(Outcome::Installed)
    }

    /// What Homebrew is about to install is the signed release, and it runs.
    async fn try_out(
        &self,
        tag: &str,
        archive: &str,
        sums: &str,
        scratch: &Path,
    ) -> anyhow::Result<()> {
        self.run(&["fetch", FORMULA]).await?;
        let fetched = self.ask(&["--cache", FORMULA]).await?;
        let _ = std::fs::remove_dir_all(scratch);
        std::fs::create_dir_all(scratch)?;
        let good = upgrade::unpack_verified(scratch, Path::new(fetched.trim()), archive, sums)
            .and_then(|files| files.check(tag));
        let _ = std::fs::remove_dir_all(scratch);
        good.map_err(upgrade::Refused::because)
    }

    /// Remove the versions before the linked one, unless something runs from
    /// them or the user keeps old versions. Any doubt leaves them.
    async fn clean(&self) {
        if self.keeps_old {
            return;
        }
        let Ok(linked) = self.keg.linked_bin().canonicalize() else {
            return;
        };
        let kegs = std::fs::read_dir(self.keg.rack())
            .into_iter()
            .flatten()
            .flatten();
        let old: Vec<PathBuf> = kegs
            .map(|keg| keg.path().join("bin"))
            .filter(|bin| bin.canonicalize().map_or(true, |bin| bin != linked))
            .collect();
        if old.is_empty() || old.iter().any(|bin| in_use(bin)) {
            return;
        }
        // The setting can also be in a brew.env, which only brew reads. It
        // lists ours too, so ask without it.
        let config = self
            .command(&["config"])
            .env_remove("HOMEBREW_NO_INSTALL_CLEANUP")
            .stderr(Stdio::null())
            .output()
            .await;
        let kept = config.map_or(true, |out| {
            !out.status.success()
                || String::from_utf8_lossy(&out.stdout).contains("HOMEBREW_NO_INSTALL_CLEANUP")
        });
        if !kept {
            if let Err(e) = self.run(&["cleanup", FORMULA]).await {
                eprintln!("note: the old version stays: {e}");
            }
        }
    }
}

/// `teumi upgrade` for a Homebrew install.
pub async fn upgrade_now(keg: &Keg) -> anyhow::Result<()> {
    println!("teumi is a Homebrew install: running `brew update` and `brew upgrade {FORMULA}`");
    let brew = Brew::of(keg);
    if let Err(e) = brew.run(&["update"]).await {
        eprintln!("note: {e}");
    }
    brew.clean().await;
    brew.run(&["upgrade", FORMULA]).await
}

/// Whether a process runs one of the two programs in `bin`, or that cannot be
/// told.
fn in_use(bin: &Path) -> bool {
    let Some(running) = running() else {
        return true;
    };
    ["teumi", crate::app::APP_BIN].iter().any(|name| {
        bin.join(name)
            .canonicalize()
            .map_or(true, |program| running.contains(&program))
    })
}

/// The programs that run now, with their links resolved. Another user's may
/// be missing; they have their own Homebrew.
#[cfg(target_os = "linux")]
fn running() -> Option<Vec<PathBuf>> {
    let processes = std::fs::read_dir("/proc").ok()?.flatten();
    let running = processes.filter_map(|process| process.path().join("exe").read_link().ok());
    Some(running.collect())
}

#[cfg(target_os = "macos")]
fn running() -> Option<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStrExt as _;
    // SAFETY: without a buffer it only counts.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Room for the ones that start in between.
    let mut pids = vec![0i32; usize::try_from(count).ok()? + 64];
    let bytes = i32::try_from(std::mem::size_of_val(pids.as_slice())).ok()?;
    // SAFETY: the buffer is as long as it is said to be.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(count).ok().filter(|count| *count > 0)?);
    let path = |pid: i32| {
        let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: as above. It answers how many bytes it wrote.
        let length =
            unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(
            &buffer[..length],
        )))
    };
    Some(pids.into_iter().filter_map(path).collect())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn running() -> Option<Vec<PathBuf>> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const ARCHIVE: &str = "teumi-test.tar.gz";

    /// A Homebrew of our own: a prefix with version 0.1.0 installed, and a
    /// `brew` that writes down its calls and does what the real one does to
    /// the files.
    struct Fake {
        root: tempfile::TempDir,
    }

    const BREW: &str = r#"#!/bin/sh
P=$(cd "$(dirname "$0")/.." && pwd)
echo "$* cleanup=${HOMEBREW_NO_INSTALL_CLEANUP-on}" >> "$P/calls"
R=$P/Cellar/teumi
case $1 in
update) test ! -e "$P/offline" ;;
info) echo "{\"formulae\":[{\"versions\":{\"stable\":\"$(cat "$P/tap")\"}}],\"casks\":[]}" ;;
--cache) echo "$P/fetched.tar.gz" ;;
config) echo "HOMEBREW_VERSION: 7.0.0"; cat "$P/config" 2>/dev/null || true ;;
cleanup) for keg in "$R"/*; do test "$(readlink "$P/opt/teumi")" = "$keg" || rm -r "$keg"; done ;;
upgrade) V=$(cat "$P/tap"); mkdir -p "$R/$V/bin"
  tar -xzf "$P/fetched.tar.gz" -C "$R/$V/bin"
  rm "$P/opt/teumi"; ln -s "$R/$V" "$P/opt/teumi" ;;
esac
"#;

    /// Another process writes it: one that a test beside this one starts could
    /// inherit a file open for writing, and such a file cannot be run.
    fn program(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        sh(
            "printf %s \"$1\" > \"$2\" && chmod 755 \"$2\"",
            &[text.as_ref(), path],
        );
    }

    fn sh(script: &str, args: &[&Path]) {
        let mut command = std::process::Command::new("sh");
        let status = command.args(["-c", script, "sh"]).args(args).status();
        assert!(status.unwrap().success(), "{script}");
    }

    impl Fake {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let fake = Self { root };
            program(&fake.path("bin/brew"), BREW);
            fake.keg("0.1.0", "#!/bin/sh\necho teumi 0.1.0\n");
            std::fs::create_dir_all(fake.path("opt")).unwrap();
            symlink(fake.path("Cellar/teumi/0.1.0"), fake.path("opt/teumi")).unwrap();
            fake
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().canonicalize().unwrap().join(name)
        }

        fn keg(&self, version: &str, text: &str) {
            for name in ["teumi", crate::app::APP_BIN] {
                let bin = self.path("Cellar/teumi").join(version).join("bin");
                program(&bin.join(name), text);
            }
        }

        /// The tap has `version`, whose `teumi` prints `says`. Its checksums.
        fn release(&self, version: &str, says: &str) -> String {
            std::fs::write(self.path("tap"), version).unwrap();
            let src = self.path("src");
            for name in ["teumi", crate::app::APP_BIN] {
                program(&src.join(name), &format!("#!/bin/sh\necho '{says}'\n"));
            }
            let fetched = self.path("fetched.tar.gz");
            let packed = std::process::Command::new("tar")
                .arg("-czf")
                .arg(&fetched)
                .arg("-C")
                .args([
                    src.as_path(),
                    Path::new("teumi"),
                    Path::new("teumi-app-tui"),
                ])
                .status();
            assert!(packed.unwrap().success());
            let digest = crate::checksums::sha256_file(&fetched).unwrap();
            format!("{}  {ARCHIVE}\n", crate::checksums::to_hex(&digest))
        }

        async fn install(&self, tag: &str, sums: &str) -> anyhow::Result<Outcome> {
            let keg = self.linked();
            let scratch = self.path("scratch");
            let done = Brew::of(&keg).install(tag, ARCHIVE, sums, &scratch).await;
            assert!(!scratch.exists());
            done
        }

        fn linked(&self) -> Keg {
            let teumi = self.path("opt/teumi/bin/teumi").canonicalize().unwrap();
            match teumi_types::update::Install::of(&teumi) {
                teumi_types::update::Install::Homebrew(keg) => keg,
                other => panic!("{other:?}"),
            }
        }

        /// What `brew` was called with so far, without the settings.
        fn calls(&self) -> Vec<String> {
            let calls = std::fs::read_to_string(self.path("calls")).unwrap_or_default();
            let first = |line: &str| line.split_whitespace().next().map(String::from);
            calls.lines().filter_map(first).collect()
        }
    }

    #[tokio::test]
    async fn homebrew_installs_a_signed_release_beside_the_version_that_runs() {
        let fake = Fake::new();
        let sums = fake.release("0.2.0", "teumi 0.2.0");
        let done = fake.install("v0.2.0", &sums).await.unwrap();
        assert_eq!(done, Outcome::Installed);
        assert_eq!(fake.linked().version, "0.2.0");
        assert!(fake.path("Cellar/teumi/0.1.0/bin/teumi").is_file());
        let calls = std::fs::read_to_string(fake.path("calls")).unwrap();
        assert!(
            calls.ends_with("upgrade howlerops/tap/teumi cleanup=1\n"),
            "{calls}"
        );
        assert_eq!(
            fake.calls(),
            ["update", "info", "fetch", "--cache", "upgrade"]
        );
    }

    #[tokio::test]
    async fn a_tap_that_is_behind_is_waited_for() {
        let fake = Fake::new();
        let sums = fake.release("0.1.0", "teumi 0.1.0");
        let done = fake.install("v0.2.0", &sums).await.unwrap();
        assert_eq!(done, Outcome::Behind);
        assert_eq!(fake.calls(), ["update", "info"]);
        // It is not known to be behind when it could not be asked.
        std::fs::write(fake.path("offline"), "").unwrap();
        assert!(fake.install("v0.2.0", &sums).await.is_err());
        // Another tap failed, ours has it.
        let sums = fake.release("0.2.0", "teumi 0.2.0");
        let done = fake.install("v0.2.0", &sums).await.unwrap();
        assert_eq!(done, Outcome::Installed);
    }

    #[tokio::test]
    async fn an_archive_that_is_not_the_signed_one_or_does_not_run_is_not_installed() {
        let fake = Fake::new();
        let signed = fake.release("0.2.0", "teumi 0.2.0");
        fake.release("0.2.0", "teumi 0.2.0, and more");
        let error = fake.install("v0.2.0", &signed).await.unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"), "{error}");
        assert!(error.is::<upgrade::Refused>());
        let sums = fake.release("0.2.0", "teumi 0.1.9");
        let error = fake.install("v0.2.0", &sums).await.unwrap_err();
        assert!(error.to_string().contains("not v0.2.0"), "{error}");
        assert_eq!(fake.linked().version, "0.1.0");
        assert!(!fake.calls().contains(&"upgrade".to_string()));
    }

    #[tokio::test]
    async fn an_old_version_goes_once_nothing_runs_from_it() {
        let fake = Fake::new();
        let old = fake.path("Cellar/teumi/0.0.9");
        fake.keg("0.0.9", "");
        // A real program: what runs a script is the shell. Not `sleep`: on
        // Ubuntu 26.04 a copy of it with another name ends at once.
        let runs = old.join("bin/teumi");
        sh("cp /bin/bash \"$1\"", &[&runs]);
        let mut window = std::process::Command::new(&runs);
        window.args(["-c", "read"]).stdin(Stdio::piped());
        let mut window = window.spawn().unwrap();
        let keg = fake.linked();
        let mut brew = Brew::of(&keg);
        // GitHub's Macs have the setting on.
        brew.keeps_old = false;
        brew.clean().await;
        assert!(old.exists(), "a window is open on it");

        window.kill().unwrap();
        window.wait().unwrap();
        std::fs::write(fake.path("config"), "HOMEBREW_NO_INSTALL_CLEANUP: set\n").unwrap();
        brew.clean().await;
        assert!(old.exists(), "the user keeps old versions");

        std::fs::remove_file(fake.path("config")).unwrap();
        brew.keeps_old = true;
        brew.clean().await;
        assert!(old.exists(), "the same, set in the environment");

        brew.keeps_old = false;
        brew.clean().await;
        assert!(!old.exists());
        assert_eq!(fake.linked().version, "0.1.0");
        let calls = fake.calls().len();
        brew.clean().await;
        assert_eq!(fake.calls().len(), calls, "nothing old, nothing to ask");
    }

    #[test]
    fn a_pinned_version_is_known() {
        let fake = Fake::new();
        let keg = fake.linked();
        assert!(!Brew::of(&keg).pinned());
        std::fs::create_dir_all(fake.path("var/homebrew/pinned")).unwrap();
        symlink(
            fake.path("Cellar/teumi/0.1.0"),
            fake.path("var/homebrew/pinned/teumi"),
        )
        .unwrap();
        assert!(Brew::of(&keg).pinned());
    }
}
