//! Updates: whose an installed `teumi` is, a downloaded update that waits
//! next to it, and how getting one goes. What the launcher, the background
//! `teumi upgrade --stage` and the terminal app all need to know.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The version an update replaced, for the first app started after it.
pub const UPDATED_FROM_ENV: &str = "TEUMI_UPDATED_FROM";

/// The Homebrew formula, by its full name: it is in a tap.
pub const FORMULA: &str = "howlerops/tap/teumi";

/// Parse "0.1.0", "v0.1.0" or a Homebrew version with a revision ("0.1.0_1")
/// into comparable numbers.
pub fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let version = tag.trim_start_matches('v');
    let version = version.split_once('_').map_or(version, |(v, _)| v);
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// True when `latest` is newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Who an installed binary belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Install {
    /// Teumi's own: install.sh, or a release archive. The folder.
    Own(PathBuf),
    Homebrew(Keg),
    /// Built from source, or in a folder this user cannot change.
    Foreign,
}

/// One installed version of a Homebrew formula:
/// `<prefix>/Cellar/<formula>/<version>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keg {
    pub prefix: PathBuf,
    pub formula: String,
    pub version: String,
}

impl Keg {
    fn of(exe: &Path) -> Option<Self> {
        let parts: Vec<Component> = exe.components().collect();
        let cellar = parts.iter().position(|part| part.as_os_str() == "Cellar")?;
        let name = |at: usize| Some(parts.get(at)?.as_os_str().to_str()?.to_string());
        Some(Self {
            prefix: parts[..cellar].iter().collect(),
            formula: name(cellar + 1)?,
            version: name(cellar + 2)?,
        })
    }

    /// The folder of all installed versions.
    pub fn rack(&self) -> PathBuf {
        self.prefix.join("Cellar").join(&self.formula)
    }

    /// The `bin` of the version Homebrew has linked now, which need not be
    /// this one.
    pub fn linked_bin(&self) -> PathBuf {
        self.prefix.join("opt").join(&self.formula).join("bin")
    }
}

impl Install {
    /// `exe` with its links resolved.
    pub fn of(exe: &Path) -> Self {
        if let Some(keg) = Keg::of(exe) {
            return Self::Homebrew(keg);
        }
        let parts: Vec<&str> = exe
            .components()
            .filter_map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        let built = parts
            .windows(2)
            .any(|pair| matches!(pair, ["target", "debug" | "release"] | [".cargo", "bin"]));
        // A target triple can stand between them.
        let built =
            built || (parts.contains(&"target") && parts.iter().rev().nth(1) == Some(&"release"));
        match exe.parent() {
            Some(dir) if !built => Self::Own(dir.to_path_buf()),
            _ => Self::Foreign,
        }
    }

    /// Where the newest installed `teumi` is, also after an update: a path
    /// that does not name a version.
    pub fn teumi(&self) -> Option<PathBuf> {
        match self {
            Self::Own(dir) => Some(dir.join("teumi")),
            Self::Homebrew(keg) => Some(keg.linked_bin().join("teumi")),
            Self::Foreign => None,
        }
    }

    /// The command that updates it by hand.
    pub fn command(&self) -> String {
        match self {
            Self::Homebrew(_) => format!("brew upgrade {FORMULA}"),
            _ => "teumi upgrade".to_string(),
        }
    }

    /// A file of the updater's own for this kind of install, under Teumi's
    /// data directory: an install folder can be one the user may not write to.
    pub fn file(&self, data_dir: &Path, extension: &str) -> PathBuf {
        let kind = match self {
            Self::Homebrew(_) => "homebrew",
            _ => "own",
        };
        data_dir.join("update").join(format!("{kind}.{extension}"))
    }
}

/// How far the background update is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// It is being downloaded, checked or installed.
    Working,
    /// The release is out, and Homebrew's tap does not have it yet.
    Waiting,
    Failed,
    /// The release is not the one that was signed, or does not run here.
    /// Nobody should install it by hand either.
    Refused,
}

/// The state of an update that is not there yet. There is none when all went
/// well: then the update itself is what there is to see.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub phase: Phase,
    /// `v0.1.9`.
    pub tag: String,
    /// Seconds since 1970.
    pub at: u64,
    /// How often this release failed.
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub error: Option<String>,
}

impl UpdateStatus {
    pub fn new(phase: Phase, tag: &str) -> Self {
        Self {
            phase,
            tag: tag.to_string(),
            at: now(),
            failures: 0,
            error: None,
        }
    }

    pub fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        write_json(path, self)
    }

    /// Seconds since it was written.
    pub fn age(&self) -> u64 {
        now().saturating_sub(self.at)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Whole or not at all.
fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(value)?)?;
    std::fs::rename(&tmp, path)
}

/// The folder next to `teumi` that updates are downloaded into: the same file
/// system, so installing one is a rename.
pub fn stage_dir(bin_dir: &Path) -> PathBuf {
    bin_dir.join(".teumi-update")
}

/// The record of an update that is downloaded, checked and ready to install.
/// Its files are in `stage_dir/<tag>/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpdate {
    /// `v0.1.9`.
    pub tag: String,
}

impl StagedUpdate {
    fn path(bin_dir: &Path) -> PathBuf {
        stage_dir(bin_dir).join("ready.json")
    }

    pub fn read(bin_dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path(bin_dir)).ok()?).ok()
    }

    /// Written last, once the files are in place.
    pub fn write(&self, bin_dir: &Path) -> std::io::Result<()> {
        write_json(&Self::path(bin_dir), self)
    }

    /// Where its files are.
    pub fn files(&self, bin_dir: &Path) -> PathBuf {
        stage_dir(bin_dir).join(&self.tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(is_newer("0.1.1", "0.1.0"));
        // Homebrew's revision of the same version.
        assert!(!is_newer("0.1.1_2", "v0.1.1"));
        assert!(is_newer("0.1.2_1", "0.1.1"));
    }

    #[test]
    fn whose_an_installed_teumi_is() {
        let of = |path: &str| Install::of(Path::new(path));
        assert_eq!(
            of("/home/a/.local/bin/teumi"),
            Install::Own("/home/a/.local/bin".into())
        );
        for built in [
            "/src/teumi/target/debug/teumi",
            "/src/teumi/target/x86_64-unknown-linux-gnu/release/teumi",
            "/home/a/.cargo/bin/teumi",
        ] {
            assert_eq!(of(built), Install::Foreign, "{built}");
        }
        let brew = of("/opt/homebrew/Cellar/teumi/0.1.8/bin/teumi");
        assert_eq!(
            brew,
            Install::Homebrew(Keg {
                prefix: "/opt/homebrew".into(),
                formula: "teumi".into(),
                version: "0.1.8".into(),
            })
        );
        // No version in it: it is there after the next one, too.
        assert_eq!(
            brew.teumi().unwrap(),
            Path::new("/opt/homebrew/opt/teumi/bin/teumi")
        );
    }
}
