//! A downloaded update that waits next to the installed binaries: what the
//! launcher and the terminal app both need to know about it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The version an update replaced, for the first app started after it.
pub const UPDATED_FROM_ENV: &str = "TEUMI_UPDATED_FROM";
/// A line for the app to show about an update it cannot switch to itself.
pub const UPDATE_NOTICE_ENV: &str = "TEUMI_UPDATE_NOTICE";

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
        let path = Self::path(bin_dir);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, &path)
    }

    /// Where its files are.
    pub fn files(&self, bin_dir: &Path) -> PathBuf {
        stage_dir(bin_dir).join(&self.tag)
    }
}
