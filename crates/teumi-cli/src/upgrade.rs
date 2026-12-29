//! Self-upgrade (Phase 6e): `teumi upgrade` fetches the latest GitHub
//! release for this repo (`howlerops/teumi`, falling back to `jbeck018/modron`,
//! its name before the move, which GitHub redirects: a 404 on the first moves
//! on to the second), downloads the platform archive and the release's
//! `SHA256SUMS`, verifies the archive digest (see `crate::checksums`), and only
//! then extracts it and replaces the running binary (backup kept).
//!
//! `SHA256SUMS` itself must carry a signature by a key this build knows
//! (`crate::signature`), so that whoever can replace the release's files still
//! cannot get them installed. A build that knows no key checks the digest
//! alone, which detects a broken download and no more.
//!
//! Every binary the release archive ships (`teumi` and `teumi-app-tui`,
//! see release.yml) is installed together: both must be in the archive and
//! the new `teumi` must run before anything installed is touched, and if any
//! rename fails the ones already done are rolled back. Afterwards the `modron`
//! name next to them is refreshed as a symlink to `teumi`, so scripts and
//! habits written for the old name keep working.
//!
//! The archive is `teumi-<arch>-<os>.tar.gz`; a release that only has the
//! transition archive `modron-<arch>-<os>.tar.gz` (binaries named `modron`
//! and `modron-app-tui`, copies of the new ones) is accepted too and its
//! files are installed under the new names.
//!
//! Downgrades are refused: `run_upgrade` only installs a tag that is newer
//! than the running version, and there is no flag to override that. The one
//! exception is a repair: when the latest release IS the running version and
//! `teumi-app-tui` cannot be found, that release is installed again (an
//! upgrade by 0.1.2 or older replaced only `modron` and left the app out).
//! Redirects are followed only to https URLs.
//!
//! Update checks are cached under `~/.teumi/update-check.json` so startup
//! stays fast and offline-friendly: `teumi chat` asks at most once a day, the
//! app's background update (`crate::update`) at most once an hour.
//!
//! Access: unauthenticated first; on failure, `TEUMI_GITHUB_TOKEN`, then
//! `GITHUB_TOKEN`, then the `gh` keyring token — needed while the repo is
//! private. A public repo needs none of it.

use crate::checksums::{push_sums_chunk, verify_archive};
use anyhow::{anyhow, bail};
use serde_json::json;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use teumi_types::update::Install;
pub use teumi_types::update::{is_newer, parse_version};

/// The asset name of the checksum manifest the release workflow uploads.
pub const SUMS_ASSET: &str = "SHA256SUMS";
/// The signature over it.
pub const SIGNATURE_ASSET: &str = "SHA256SUMS.sig";
/// Redirect hops allowed for a download (reqwest's own default).
const MAX_REDIRECTS: usize = 10;

/// The GitHub repository releases come from.
pub const REPO: &str = "howlerops/teumi";
/// The repository before the move (GitHub redirects it to [`REPO`]): tried
/// when [`REPO`] answers 404.
pub const FALLBACK_REPO: &str = "jbeck018/modron";
/// The terminal app shipped in the same archive as `teumi` (release.yml).
pub use crate::app::APP_BIN;
use crate::app::{app_file_name, legacy_app_file_name};
/// The server binary's name before the rename.
const LEGACY_BIN: &str = "modron";

/// Repositories to ask for releases, in order.
pub fn repos() -> [&'static str; 2] {
    [REPO, FALLBACK_REPO]
}
/// How long the notice of `teumi chat` goes by the last check. The app's
/// background look has a shorter limit of its own (`crate::update`).
const NOTICE_TTL: Duration = Duration::from_secs(24 * 3_600);

/// `(arch, os)` as release archives spell them.
fn platform_parts() -> anyhow::Result<(&'static str, &'static str)> {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        "x86_64" => "x86_64",
        other => return Err(anyhow!("unsupported architecture: {other}")),
    };
    let os = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" => "unknown-linux-gnu",
        other => return Err(anyhow!("unsupported OS: {other} (build from source)")),
    };
    Ok((arch, os))
}

/// The platform archive name — MUST match the release workflow
/// (`.github/workflows/release.yml`) and `install.sh`.
pub fn platform_archive() -> anyhow::Result<String> {
    let (arch, os) = platform_parts()?;
    Ok(format!("teumi-{arch}-{os}.tar.gz"))
}

/// The transition-period archive name (binaries `modron`, `modron-app-tui`).
pub fn legacy_platform_archive() -> anyhow::Result<String> {
    let (arch, os) = platform_parts()?;
    Ok(format!("modron-{arch}-{os}.tar.gz"))
}

/// Resolve the GitHub API auth header value: explicit env wins, then the gh
/// keyring (the repo is private until published). `None` = try anonymous.
fn github_token() -> Option<String> {
    if let Some(t) = teumi_core::brand::env_var("TEUMI_GITHUB_TOKEN") {
        if !t.is_empty() {
            return Some(t);
        }
    }
    if let Ok(t) = std::env::var("GITHUB_TOKEN") {
        if !t.is_empty() {
            return Some(t);
        }
    }
    // Fall back to the gh keyring if the CLI exists.
    let out = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .ok()?;
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && !token.is_empty() {
        Some(token)
    } else {
        None
    }
}

fn api_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("teumi-upgrade")
        // A stalled GitHub connection must time out — `teumi upgrade` runs
        // interactively and must not hang forever on a dead network.
        .connect_timeout(std::time::Duration::from_secs(10))
        // Between two reads, not for the whole archive: a slow line is fine.
        .read_timeout(std::time::Duration::from_secs(60))
        .redirect(redirect_policy())
        .build()
}

/// Redirects are followed only when the target is https and the hop limit
/// has not been reached.
pub fn redirect_allowed(url: &reqwest::Url, hops: usize) -> bool {
    url.scheme() == "https" && hops < MAX_REDIRECTS
}

fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if redirect_allowed(attempt.url(), attempt.previous().len()) {
            attempt.follow()
        } else {
            attempt.error("refusing redirect to a non-https URL or too many redirects")
        }
    })
}

/// Refuse to start a download from anything but https.
pub fn require_https(url: &str) -> anyhow::Result<()> {
    if url.starts_with("https://") {
        Ok(())
    } else {
        Err(anyhow!("refusing to download from a non-https URL"))
    }
}

/// A resolved GitHub release and the two assets an upgrade needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    /// The platform archive's name (`platform_archive`).
    pub archive_name: String,
    /// API URL of the platform archive asset.
    pub archive_url: String,
    /// API URL of the `SHA256SUMS` asset from the same release.
    pub sums_url: String,
    /// API URL of its signature, where the release has one.
    pub signature_url: Option<String>,
}

/// Pick the archive and `SHA256SUMS` assets out of a release JSON body.
/// `archive_names` are the acceptable archive names in order of preference
/// (the `teumi-` one, then the transition `modron-` one); the first the
/// release carries wins. A release without an archive or without checksums is
/// an error: there is nothing to verify against, so nothing is installed.
pub fn release_from_json(body: &Value, archive_names: &[&str]) -> anyhow::Result<Release> {
    let tag = body
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("release response missing tag_name"))?
        .to_string();
    let asset_url = |name: &str| -> Option<String> {
        body.get("assets")
            .and_then(|a| a.as_array())?
            .iter()
            .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(name))
            .and_then(|a| a.get("url").and_then(|v| v.as_str()).map(String::from))
    };
    let (archive_name, archive_url) = archive_names
        .iter()
        .find_map(|name| asset_url(name).map(|url| (*name, url)))
        .ok_or_else(|| {
            anyhow!(
                "release {tag} has no asset named `{}` — the Release \
                 workflow may have failed; check the Actions tab",
                archive_names.first().copied().unwrap_or("?")
            )
        })?;
    let sums_url = asset_url(SUMS_ASSET).ok_or_else(|| {
        anyhow!(
            "release {tag} has no {SUMS_ASSET} asset - refusing to install an \
             unverified archive (the Release workflow's checksums job uploads it)"
        )
    })?;
    Ok(Release {
        tag,
        archive_name: archive_name.to_string(),
        archive_url,
        sums_url,
        signature_url: asset_url(SIGNATURE_ASSET),
    })
}

/// True when a repository lookup should move on to the next candidate: the
/// repo (or its release) was not found. Every other status is a real answer.
pub fn is_not_found(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::NOT_FOUND
}

/// The latest release for this repo, with its archive and checksum assets.
/// Asks [`REPO`] first and [`FALLBACK_REPO`] when that answers 404; returns
/// the repo that answered alongside the release.
pub async fn latest_release() -> anyhow::Result<(&'static str, Release)> {
    let archive = platform_archive()?;
    let legacy = legacy_platform_archive()?;
    let client = api_client()?;
    let mut last_status = None;
    for repo in repos() {
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let mut request = client.get(&url);
        if let Some(token) = github_token() {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        if is_not_found(response.status()) {
            last_status = Some(response.status());
            continue;
        }
        if !response.status().is_success() {
            return Err(anyhow!(
                "cannot query releases ({}): is there a published release? \
                 (tag a version and let the Release workflow build the archives)",
                response.status()
            ));
        }
        let body: Value = response.json().await?;
        return Ok((repo, release_from_json(&body, &[&archive, &legacy])?));
    }
    Err(anyhow!(
        "cannot query releases ({}): no release found in {REPO} or {FALLBACK_REPO}? \
         (tag a version and let the Release workflow build the archives)",
        last_status.map_or_else(|| "no answer".to_string(), |s| s.to_string())
    ))
}

/// Asks GitHub now and remembers the answer: the latest release, when it is
/// newer than this version.
pub async fn look_for_update() -> anyhow::Result<Option<Release>> {
    let (_, release) = latest_release().await?;
    let newer = is_newer(&release.tag, env!("CARGO_PKG_VERSION"));
    let _ = cache_check(newer.then_some(release.tag.as_str()));
    Ok(newer.then_some(release))
}

/// The cached update-check verdict: Some(tag) when a newer version exists.
fn cached_update() -> Option<String> {
    cached_check(NOTICE_TTL).flatten()
}

/// What the last check found, `None` when it is longer than `max_age` ago (or
/// there was none).
pub fn cached_check(max_age: Duration) -> Option<Option<String>> {
    let path = check_cache_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let checked_at = value.get("checked_at")?.as_str()?;
    let checked = teumi_types::Timestamp::parse_rfc3339(checked_at)?;
    let age = teumi_types::Timestamp::now() - checked;
    // A clock that was set back must not keep an old answer.
    if !(0..max_age.as_secs() as i64).contains(&age.as_secs()) {
        return None;
    }
    let tag = value.get("newer_version")?.as_str()?;
    // This version may be the one the check found.
    Some(is_newer(tag, env!("CARGO_PKG_VERSION")).then(|| tag.to_string()))
}

fn check_cache_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| teumi_core::brand::data_dir(&h).join("update-check.json"))
}

/// Store the check result (empty `newer_version` = up to date).
pub fn cache_check(newer_version: Option<&str>) -> anyhow::Result<()> {
    let Some(path) = check_cache_path() else {
        return Err(anyhow!("no home directory"));
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = json!({
        "checked_at": teumi_types::Timestamp::now().to_rfc3339(),
        "newer_version": newer_version.unwrap_or(""),
    });
    std::fs::write(&path, body.to_string())?;
    Ok(())
}

/// The startup check: cached verdict first; on cache miss, one live query
/// (short timeout) and cache the outcome. Never fails the caller.
pub fn startup_update_notice() -> Option<String> {
    if let Some(tag) = cached_update() {
        return Some(tag);
    }
    // curl subprocess, not reqwest::blocking: a blocking client panics on
    // drop inside the tokio runtime, and curl matches install.sh. The first
    // repo that answers wins (the fallback covers the pending rename).
    let output = repos().into_iter().find_map(|repo| {
        let output = std::process::Command::new("curl")
            .args([
                "-fsSL",
                "-m",
                "2",
                &format!("https://api.github.com/repos/{repo}/releases/latest"),
            ])
            .output()
            .ok()?;
        output.status.success().then_some(output)
    });
    // None: private repo without auth, offline, or no release.
    let output = output?;
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).ok()?;
    let tag = value.get("tag_name")?.as_str()?.to_string();
    let newer = is_newer(&tag, env!("CARGO_PKG_VERSION"));
    let _ = cache_check(newer.then_some(tag.as_str()));
    newer.then_some(tag)
}

/// Fetch `url` (a GitHub asset API URL) as a stream. The URL must be https,
/// and redirects are followed only to https (see `redirect_policy`).
async fn fetch_asset(url: &str) -> anyhow::Result<reqwest::Response> {
    require_https(url)?;
    let client = api_client()?;
    let mut request = client.get(url).header("Accept", "application/octet-stream");
    if let Some(token) = github_token() {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        return Err(anyhow!(
            "download failed ({}): asset access needs repo visibility or a token",
            response.status()
        ));
    }
    Ok(response)
}

/// Download `SHA256SUMS` or its signature, capped at `MAX_SUMS_BYTES`.
async fn download_text(url: &str) -> anyhow::Result<String> {
    let mut response = fetch_asset(url).await?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        push_sums_chunk(&mut body, &chunk)?;
    }
    String::from_utf8(body).map_err(|_| anyhow!("the release's checksums are not valid UTF-8"))
}

/// Stream the archive to `path`. Returns the byte count.
async fn download_archive(url: &str, path: &Path) -> anyhow::Result<u64> {
    let mut response = fetch_asset(url).await?;
    let mut file = std::fs::File::create(path)?;
    let mut total: u64 = 0;
    while let Some(chunk) = response.chunk().await? {
        total += chunk.len() as u64;
        file.write_all(&chunk)?;
    }
    file.flush()?;
    if total < 1024 {
        bail!("downloaded archive is suspiciously small");
    }
    Ok(total)
}

/// Download the release, verify it against its `SHA256SUMS`, and only then
/// replace the running binary (previous binary kept as `.bak`). Nothing
/// installed is touched unless verification has passed.
pub async fn perform_upgrade(release: &Release) -> anyhow::Result<PathBuf> {
    let current = std::env::current_exe()?;
    let Some(current) = current.parent().map(|p| p.to_path_buf()) else {
        return Err(anyhow!("cannot resolve the current binary directory"));
    };
    let staging = current.join(format!(".teumi-upgrade-{}", std::process::id()));
    std::fs::create_dir_all(&staging)?;
    let outcome = download_and_install(&current, &staging, release).await;
    let _ = std::fs::remove_dir_all(&staging);
    outcome
}

async fn download_and_install(
    current: &Path,
    staging: &Path,
    release: &Release,
) -> anyhow::Result<PathBuf> {
    let files = download(staging, release).await?;
    files.check(&release.tag)?;
    swap_in(&files, current)
}

/// A release that did not pass the checks, apart from what may work the next
/// time. It says why.
#[derive(Debug)]
pub struct Refused(String);

impl Refused {
    pub fn because(error: anyhow::Error) -> anyhow::Error {
        Self(format!("{error:#}")).into()
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Download the release into `staging`, verify it against its `SHA256SUMS`
/// and unpack it there.
pub async fn download(staging: &Path, release: &Release) -> anyhow::Result<Files> {
    let sums = signed_sums(release).await?;
    let archive_path = staging.join("teumi.tar.gz");
    download_archive(&release.archive_url, &archive_path).await?;
    let files = unpack_verified(staging, &archive_path, &release.archive_name, &sums)
        .map_err(Refused::because)?;
    let _ = std::fs::remove_file(&archive_path);
    Ok(files)
}

/// The release's `SHA256SUMS`, once its signature has been checked.
pub async fn signed_sums(release: &Release) -> anyhow::Result<String> {
    let sums = download_text(&release.sums_url).await?;
    if crate::signature::wanted() {
        let url = release.signature_url.as_deref().ok_or_else(|| {
            Refused::because(anyhow!(
                "release {} is not signed - nothing was changed",
                release.tag
            ))
        })?;
        crate::signature::verify(&sums, &download_text(url).await?).map_err(Refused::because)?;
    }
    Ok(sums)
}

/// The two binaries of a release, unpacked and not yet installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    teumi: PathBuf,
    app: PathBuf,
}

impl Files {
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            teumi: dir.join("teumi"),
            app: dir.join(app_file_name()),
        }
    }

    /// Both run here (a Linux build can need a newer libc than this machine
    /// has), and `teumi` is the version the release says.
    pub fn check(&self, tag: &str) -> anyhow::Result<()> {
        let says = says(&self.teumi, "--version")?;
        if !says
            .split_whitespace()
            .any(|word| word == tag.trim_start_matches('v'))
        {
            bail!(
                "the downloaded teumi says it is `{}`, not {tag}",
                says.trim()
            );
        }
        says_nothing_wrong(&self.app)
    }

    /// Replace both in `dir` as one unit (previous files kept as `.bak`).
    /// The app goes first so that a failure on either rolls the other back.
    pub fn install(&self, dir: &Path) -> anyhow::Result<()> {
        swap_all(
            dir,
            &[
                (app_file_name(), self.app.clone()),
                ("teumi".to_string(), self.teumi.clone()),
            ],
        )?;
        // The old name keeps working: `modron` -> `teumi`. A failure here must
        // not undo a good install.
        if let Err(e) = refresh_legacy_link(dir) {
            eprintln!("note: could not refresh the `modron` link: {e}");
        }
        Ok(())
    }
}

/// What `program argument` prints.
fn says(program: &Path, argument: &str) -> anyhow::Result<String> {
    let out = std::process::Command::new(program).arg(argument).output()?;
    if !out.status.success() {
        bail!(
            "the downloaded {} does not run here: it failed {argument} ({}) {}",
            program.file_name().unwrap_or_default().to_string_lossy(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn says_nothing_wrong(app: &Path) -> anyhow::Result<()> {
    says(app, "--help").map(drop)
}

/// Install unpacked `files` into `current`, saying what happened.
fn swap_in(files: &Files, current: &Path) -> anyhow::Result<PathBuf> {
    let app = current.join(app_file_name());
    let verb = if app.exists() {
        "replaced"
    } else {
        "installed"
    };
    files.install(current).map_err(|e| {
        anyhow!(
            "{e} - nothing was changed (are you upgrading a cargo-built \
             target/release binary? upgrade the installed one)"
        )
    })?;
    println!("{verb} {APP_BIN} ({})", app.display());
    Ok(current.join("teumi"))
}

/// Verify `archive_path` against `sums` for the asset `archive_name`, then
/// extract it into `staging`. Verification runs first.
pub fn unpack_verified(
    staging: &Path,
    archive_path: &Path,
    archive_name: &str,
    sums: &str,
) -> anyhow::Result<Files> {
    verify_archive(archive_path, archive_name, sums)?;

    // Extract with the system tar (the archive contains `teumi` and
    // `teumi-app-tui`; the transition archive holds the same files named
    // `modron` and `modron-app-tui`).
    let extract = std::process::Command::new("tar")
        .args(["-xzf"])
        .arg(archive_path)
        .current_dir(staging)
        .output()?;
    if !extract.status.success() {
        return Err(anyhow!(
            "tar extraction failed: {}",
            String::from_utf8_lossy(&extract.stderr)
        ));
    }

    // Both binaries must be in the archive before anything is replaced: a
    // teumi without its app cannot start the terminal UI. Either spelling of
    // the names is accepted; both are installed under the new names.
    let app_name = app_file_name();
    let legacy_app_name = legacy_app_file_name();
    let first_file = |names: &[&str]| {
        names
            .iter()
            .map(|n| staging.join(n))
            .find(|path| path.is_file())
    };
    let Some(new_binary) = first_file(&["teumi", LEGACY_BIN]) else {
        bail!("the {archive_name} archive has no `teumi` binary - nothing was changed");
    };
    let Some(new_app) = first_file(&[app_name.as_str(), legacy_app_name.as_str()]) else {
        bail!(
            "the {archive_name} archive has no `{APP_BIN}` - refusing to install a \
             teumi that cannot start its app; nothing was changed"
        );
    };
    // Under the names they are installed as.
    let files = Files::in_dir(staging);
    for (found, wanted) in [(&new_binary, &files.teumi), (&new_app, &files.app)] {
        if found != wanted {
            std::fs::rename(found, wanted)?;
        }
    }
    Ok(files)
}

/// Make `dir/modron` a symlink to `teumi` (relative, so the directory can
/// move). Idempotent: a link that already points there is left alone, a plain
/// file or another link is kept as `modron.bak` first. A no-op where there
/// are no symlinks.
#[cfg(unix)]
pub(crate) fn refresh_legacy_link(dir: &Path) -> std::io::Result<()> {
    let link = dir.join(LEGACY_BIN);
    if std::fs::read_link(&link).is_ok_and(|target| target == Path::new("teumi")) {
        return Ok(());
    }
    if std::fs::symlink_metadata(&link).is_ok() {
        let backup = dir.join(format!("{LEGACY_BIN}.bak"));
        let _ = std::fs::remove_file(&backup);
        std::fs::rename(&link, &backup)?;
    }
    std::os::unix::fs::symlink("teumi", &link)
}

#[cfg(not(unix))]
pub(crate) fn refresh_legacy_link(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Install each `(name, staged file)` into `dir` as one unit, in order (same
/// filesystem: the staging folder lives under `dir`). Each previous file is
/// kept as `name.bak`. If any step fails, every file already swapped is put
/// back: its previous file restored, or the new one removed when there was
/// none before.
fn swap_all(dir: &Path, files: &[(String, PathBuf)]) -> anyhow::Result<()> {
    // (installed path, backup path, had a previous file)
    let mut done: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for (name, staged) in files {
        let installed = dir.join(name);
        let backup = dir.join(format!("{name}.bak"));
        match swap_one(&installed, &backup, staged) {
            Ok(had_previous) => done.push((installed, backup, had_previous)),
            Err(e) => {
                for (installed, backup, had_previous) in done.iter().rev() {
                    if *had_previous {
                        let _ = std::fs::rename(backup, installed);
                    } else {
                        let _ = std::fs::remove_file(installed);
                    }
                }
                return Err(anyhow!("cannot install the new {name}: {e}"));
            }
        }
    }
    Ok(())
}

/// Move `installed` to `backup` (if it exists), then `staged` to `installed`.
/// On failure the previous file is restored. Returns whether one existed.
fn swap_one(installed: &Path, backup: &Path, staged: &Path) -> std::io::Result<bool> {
    let _ = std::fs::remove_file(backup);
    let had_previous = std::fs::symlink_metadata(installed).is_ok();
    if had_previous {
        std::fs::rename(installed, backup)?;
    }
    if let Err(e) = std::fs::rename(staged, installed) {
        if had_previous {
            let _ = std::fs::rename(backup, installed);
        }
        return Err(e);
    }
    Ok(had_previous)
}

/// What `teumi upgrade` does with the latest release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradePlan {
    /// A newer release exists: install it.
    Upgrade,
    /// The latest release is the running version but the app is missing:
    /// install the same release again.
    Repair,
    /// Nothing to do (same version with the app present, or the latest
    /// release is older: downgrades are refused).
    UpToDate,
}

/// Decide what to do with release `latest` when `current` is running and
/// the app binary was (`app_found`) or was not found.
pub fn plan_upgrade(latest: &str, current: &str, app_found: bool) -> UpgradePlan {
    if is_newer(latest, current) {
        UpgradePlan::Upgrade
    } else if !app_found
        && parse_version(latest).is_some()
        && parse_version(latest) == parse_version(current)
    {
        UpgradePlan::Repair
    } else {
        UpgradePlan::UpToDate
    }
}

/// True when `teumi app` would find the app binary (same lookup).
fn app_is_found() -> bool {
    let env_app = teumi_core::brand::env_var_os("TEUMI_APP_BIN");
    let current = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    crate::app::find_app(
        env_app.as_deref(),
        current.as_deref(),
        path_var.as_deref(),
        &|p: &Path| p.is_file(),
    )
    .is_ok()
}

/// `teumi upgrade` (Phase 6e).
pub(crate) async fn run_upgrade() -> anyhow::Result<()> {
    if let Install::Homebrew(keg) = crate::update::installed() {
        return crate::brew::upgrade_now(&keg).await;
    }
    let current = env!("CARGO_PKG_VERSION");
    println!("teumi {current} — checking {REPO} for the latest release…");
    let (repo, release) = latest_release().await?;
    if repo != REPO {
        println!("({REPO} not found; using {repo})");
    }
    // Downgrades are refused here, and so is a re-install of the same version
    // unless the app is missing; there is deliberately no flag to override
    // this.
    match plan_upgrade(&release.tag, current, app_is_found()) {
        UpgradePlan::UpToDate => {
            println!("already up to date ({current} ≥ {})", release.tag);
            return Ok(());
        }
        UpgradePlan::Repair => println!(
            "teumi {current} is installed but {APP_BIN} is missing - reinstalling {}…",
            release.tag
        ),
        UpgradePlan::Upgrade => println!("upgrading {current} → {}…", release.tag),
    }
    let installed = perform_upgrade(&release).await?;
    let _ = cache_check(None); // stale notice cleared by the next startup check
    println!(
        "upgraded → {} ({}), sha256 verified against {SUMS_ASSET}",
        release.tag,
        installed.display()
    );
    let tag = &release.tag;
    println!("the running process is still the old binary — restart to use {tag}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_name_matches_the_release_workflow() {
        // On this macOS host the expected archive mirrors release.yml's
        // aarch64-apple-darwin target.
        if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
            assert_eq!(
                platform_archive().unwrap(),
                "teumi-aarch64-apple-darwin.tar.gz"
            );
        }
    }

    /// Unpack, check and install, as `teumi upgrade` does with a download.
    fn install_verified(
        current: &Path,
        staging: &Path,
        archive: &Path,
        name: &str,
        sums: &str,
    ) -> anyhow::Result<PathBuf> {
        let files = unpack_verified(staging, archive, name, sums)?;
        files.check("v9.9.9")?;
        swap_in(&files, current)
    }

    /// A dir with a `staging` subdir holding each `(name, contents)` file.
    fn staged(dir: &Path, files: &[(&str, &str)]) -> Vec<(String, PathBuf)> {
        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        files
            .iter()
            .map(|(name, body)| {
                let path = staging.join(name);
                std::fs::write(&path, body).unwrap();
                (name.to_string(), path)
            })
            .collect()
    }

    #[test]
    fn swap_all_keeps_backups_and_installs_every_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(APP_BIN), b"old app").unwrap();
        std::fs::write(dir.path().join("teumi"), b"old teumi").unwrap();
        let files = staged(dir.path(), &[(APP_BIN, "new app"), ("teumi", "new teumi")]);

        swap_all(dir.path(), &files).unwrap();

        assert_eq!(std::fs::read(dir.path().join(APP_BIN)).unwrap(), b"new app");
        assert_eq!(
            std::fs::read(dir.path().join("teumi")).unwrap(),
            b"new teumi"
        );
        assert_eq!(
            std::fs::read(dir.path().join(format!("{APP_BIN}.bak"))).unwrap(),
            b"old app"
        );
        assert_eq!(
            std::fs::read(dir.path().join("teumi.bak")).unwrap(),
            b"old teumi"
        );
        assert!(files.iter().all(|(_, path)| !path.exists()));
    }

    #[test]
    fn swap_all_installs_a_file_that_was_not_installed_yet() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("teumi"), b"old teumi").unwrap();
        let files = staged(dir.path(), &[(APP_BIN, "new app"), ("teumi", "new teumi")]);

        swap_all(dir.path(), &files).unwrap();

        assert_eq!(std::fs::read(dir.path().join(APP_BIN)).unwrap(), b"new app");
        assert!(!dir.path().join(format!("{APP_BIN}.bak")).exists());
    }

    #[test]
    fn swap_all_rolls_back_earlier_files_when_a_later_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("teumi"), b"old teumi").unwrap();
        let mut files = staged(dir.path(), &[(APP_BIN, "new app")]);
        // The staged teumi does not exist, so its install step fails after
        // the app was already swapped in.
        files.push((
            "teumi".to_string(),
            dir.path().join("staging").join("teumi"),
        ));

        let err = swap_all(dir.path(), &files).unwrap_err().to_string();

        assert!(err.contains("cannot install the new teumi"), "{err}");
        assert_eq!(
            std::fs::read(dir.path().join("teumi")).unwrap(),
            b"old teumi"
        );
        assert!(
            !dir.path().join(APP_BIN).exists(),
            "the newly installed app is removed again"
        );
    }

    #[test]
    fn swap_all_restores_a_replaced_file_when_a_later_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(APP_BIN), b"old app").unwrap();
        std::fs::write(dir.path().join("teumi"), b"old teumi").unwrap();
        let mut files = staged(dir.path(), &[(APP_BIN, "new app")]);
        files.push((
            "teumi".to_string(),
            dir.path().join("staging").join("teumi"),
        ));

        assert!(swap_all(dir.path(), &files).is_err());
        assert_eq!(std::fs::read(dir.path().join(APP_BIN)).unwrap(), b"old app");
        assert_eq!(
            std::fs::read(dir.path().join("teumi")).unwrap(),
            b"old teumi"
        );
    }

    #[test]
    fn plan_upgrades_to_newer_releases_only() {
        assert_eq!(plan_upgrade("v0.1.4", "0.1.3", true), UpgradePlan::Upgrade);
        assert_eq!(plan_upgrade("v0.1.4", "0.1.3", false), UpgradePlan::Upgrade);
        assert_eq!(plan_upgrade("v0.1.3", "0.1.3", true), UpgradePlan::UpToDate);
        // A downgrade is refused even when the app is missing.
        assert_eq!(
            plan_upgrade("v0.1.2", "0.1.3", false),
            UpgradePlan::UpToDate
        );
        assert_eq!(
            plan_upgrade("garbage", "0.1.3", false),
            UpgradePlan::UpToDate
        );
    }

    #[test]
    fn plan_repairs_the_same_version_when_the_app_is_missing() {
        assert_eq!(plan_upgrade("v0.1.3", "0.1.3", false), UpgradePlan::Repair);
        assert_eq!(plan_upgrade("0.1.3", "0.1.3", false), UpgradePlan::Repair);
    }

    const ARCHIVE: &str = "teumi-x86_64-unknown-linux-gnu.tar.gz";

    fn release_body(assets: &[&str]) -> Value {
        let assets: Vec<Value> = assets
            .iter()
            .map(|name| json!({ "name": name, "url": format!("https://api.example/{name}") }))
            .collect();
        json!({ "tag_name": "v9.9.9", "assets": assets })
    }

    #[test]
    fn release_resolves_both_archive_and_sums_assets() {
        let release =
            release_from_json(&release_body(&[ARCHIVE, "SHA256SUMS"]), &[ARCHIVE]).unwrap();
        assert_eq!(release.tag, "v9.9.9");
        assert_eq!(
            release.archive_url,
            format!("https://api.example/{ARCHIVE}")
        );
        assert_eq!(release.sums_url, "https://api.example/SHA256SUMS");
    }

    #[test]
    fn release_without_sums_is_refused() {
        let err = release_from_json(&release_body(&[ARCHIVE]), &[ARCHIVE])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no SHA256SUMS asset"), "{err}");
        assert!(err.contains("unverified"), "{err}");
    }

    #[test]
    fn release_without_archive_is_refused() {
        let err = release_from_json(&release_body(&["SHA256SUMS"]), &[ARCHIVE])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no asset named"), "{err}");
    }

    #[test]
    fn release_without_tag_is_refused() {
        let body = json!({ "assets": [] });
        assert!(release_from_json(&body, &[ARCHIVE]).is_err());
    }

    #[test]
    fn redirects_only_to_https_within_the_hop_limit() {
        let https = reqwest::Url::parse("https://objects.example/asset").unwrap();
        let http = reqwest::Url::parse("http://objects.example/asset").unwrap();
        let ftp = reqwest::Url::parse("ftp://objects.example/asset").unwrap();
        let cases: &[(&reqwest::Url, usize, bool)] = &[
            (&https, 0, true),
            (&https, MAX_REDIRECTS - 1, true),
            (&https, MAX_REDIRECTS, false),
            (&http, 0, false),
            (&ftp, 0, false),
        ];
        for (url, hops, expected) in cases {
            assert_eq!(
                redirect_allowed(url, *hops),
                *expected,
                "{url} after {hops}"
            );
        }
    }

    #[test]
    fn download_urls_must_be_https() {
        assert!(require_https("https://api.example/asset").is_ok());
        assert!(require_https("http://api.example/asset").is_err());
        assert!(require_https("file:///etc/passwd").is_err());
    }

    /// Build `root/<name>` as a gzipped tar holding an executable `teumi`
    /// that prints `version_text`, and the app binary.
    #[cfg(unix)]
    fn fake_archive(root: &Path, name: &str, version_text: &str) -> PathBuf {
        archive_of(root, name, version_text, true)
    }

    /// As `fake_archive`, with or without the app binary.
    #[cfg(unix)]
    fn archive_of(root: &Path, name: &str, version_text: &str, with_app: bool) -> PathBuf {
        archive_named(root, name, version_text, with_app, "teumi", APP_BIN)
    }

    /// As `archive_of`, with the binaries under the given names (the
    /// transition archive calls them `modron` and `modron-app-tui`).
    #[cfg(unix)]
    fn archive_named(
        root: &Path,
        name: &str,
        version_text: &str,
        with_app: bool,
        bin_name: &'static str,
        app_name: &'static str,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let src = root.join(format!("src-{name}"));
        std::fs::create_dir_all(&src).unwrap();
        let mut entries = vec![(bin_name, version_text.to_string())];
        if with_app {
            entries.push((app_name, format!("{app_name} 9.9.9")));
        }
        for (file, text) in &entries {
            let bin = src.join(file);
            std::fs::write(&bin, format!("#!/bin/sh\necho \"{text}\"\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let archive = root.join(name);
        let status = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .args(entries.iter().map(|(file, _)| *file))
            .status()
            .unwrap();
        assert!(status.success());
        archive
    }

    /// An install dir holding `teumi` = "old teumi", plus a staging dir.
    #[cfg(unix)]
    fn installed_dir(root: &Path) -> (PathBuf, PathBuf) {
        let current = root.join("install");
        let staging = current.join(".teumi-upgrade-test");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(current.join("teumi"), b"old teumi").unwrap();
        (current, staging)
    }

    #[cfg(unix)]
    fn sums_line(archive: &Path, name: &str) -> String {
        let digest = crate::checksums::to_hex(&crate::checksums::sha256_file(archive).unwrap());
        format!("{digest}  {name}\n")
    }

    #[cfg(unix)]
    #[test]
    fn archive_with_the_app_installs_the_app_even_when_none_was_installed() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let sums = sums_line(&archive, ARCHIVE);

        install_verified(&current, &staging, &archive, ARCHIVE, &sums).unwrap();

        let app = std::fs::read_to_string(current.join(APP_BIN)).unwrap();
        assert!(app.contains("teumi-app-tui 9.9.9"), "{app}");
        assert!(!current.join(format!("{APP_BIN}.bak")).exists());
        assert!(std::fs::read_to_string(current.join("teumi"))
            .unwrap()
            .contains("teumi 9.9.9"));
    }

    #[cfg(unix)]
    #[test]
    fn archive_with_the_app_replaces_an_installed_app_and_keeps_it_as_bak() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        std::fs::write(current.join(APP_BIN), b"old app").unwrap();
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let sums = sums_line(&archive, ARCHIVE);

        install_verified(&current, &staging, &archive, ARCHIVE, &sums).unwrap();

        assert!(std::fs::read_to_string(current.join(APP_BIN))
            .unwrap()
            .contains("teumi-app-tui 9.9.9"));
        assert_eq!(
            std::fs::read(current.join(format!("{APP_BIN}.bak"))).unwrap(),
            b"old app"
        );
    }

    #[cfg(unix)]
    #[test]
    fn good_archive_with_matching_sums_is_swapped_in() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let sums = sums_line(&archive, ARCHIVE);

        install_verified(&current, &staging, &archive, ARCHIVE, &sums).unwrap();

        let installed = std::fs::read_to_string(current.join("teumi")).unwrap();
        assert!(installed.contains("teumi 9.9.9"), "{installed}");
        assert_eq!(
            std::fs::read(current.join("teumi.bak")).unwrap(),
            b"old teumi"
        );
    }

    #[cfg(unix)]
    #[test]
    fn checksum_mismatch_leaves_the_installed_binary_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let wrong = format!("{}  {ARCHIVE}\n", "0".repeat(64));

        let err = install_verified(&current, &staging, &archive, ARCHIVE, &wrong)
            .unwrap_err()
            .to_string();

        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(err.contains(ARCHIVE), "{err}");
        assert!(err.contains(&"0".repeat(64)), "{err}");
        assert_eq!(std::fs::read(current.join("teumi")).unwrap(), b"old teumi");
        assert!(!current.join("teumi.bak").exists(), "no half-done swap");
        assert!(
            !staging.join("teumi").exists(),
            "archive must not be extracted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn archive_not_listed_in_sums_leaves_the_installed_binary_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let other = format!("{}  teumi-aarch64-apple-darwin.tar.gz\n", "1".repeat(64));

        let err = install_verified(&current, &staging, &archive, ARCHIVE, &other)
            .unwrap_err()
            .to_string();

        assert!(err.contains("does not list"), "{err}");
        assert_eq!(std::fs::read(current.join("teumi")).unwrap(), b"old teumi");
        assert!(!current.join("teumi.bak").exists());
    }

    #[cfg(unix)]
    #[test]
    fn malformed_sums_leave_the_installed_binary_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let good = sums_line(&archive, ARCHIVE);
        let malformed = format!("{}\n{good}", good.to_uppercase());

        let err = install_verified(&current, &staging, &archive, ARCHIVE, &malformed)
            .unwrap_err()
            .to_string();

        assert!(err.contains("malformed SHA256SUMS line"), "{err}");
        assert_eq!(std::fs::read(current.join("teumi")).unwrap(), b"old teumi");
        assert!(!current.join("teumi.bak").exists());
    }

    #[cfg(unix)]
    #[test]
    fn extra_entries_and_binary_marker_still_verify() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = fake_archive(root.path(), "download.tar.gz", "teumi 9.9.9");
        let digest = crate::checksums::to_hex(&crate::checksums::sha256_file(&archive).unwrap());
        let sums = format!(
            "{}  teumi-aarch64-apple-darwin.tar.gz\n{digest} *{ARCHIVE}\n",
            "2".repeat(64)
        );

        install_verified(&current, &staging, &archive, ARCHIVE, &sums).unwrap();
        assert!(std::fs::read_to_string(current.join("teumi"))
            .unwrap()
            .contains("teumi 9.9.9"));
    }

    #[cfg(unix)]
    #[test]
    fn archive_without_the_app_is_refused_and_nothing_changes() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let archive = archive_of(root.path(), "download.tar.gz", "teumi 9.9.9", false);
        let sums = sums_line(&archive, ARCHIVE);

        let err = install_verified(&current, &staging, &archive, ARCHIVE, &sums)
            .unwrap_err()
            .to_string();

        assert!(err.contains(APP_BIN), "{err}");
        assert!(err.contains("nothing was changed"), "{err}");
        assert_eq!(std::fs::read(current.join("teumi")).unwrap(), b"old teumi");
        assert!(!current.join("teumi.bak").exists());
        assert!(!current.join(APP_BIN).exists());
    }

    #[cfg(unix)]
    #[test]
    fn new_teumi_that_fails_to_run_leaves_everything_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        std::fs::write(current.join(APP_BIN), b"old app").unwrap();
        // `exit 1` makes the new teumi fail its --version check.
        let archive = fake_archive(root.path(), "download.tar.gz", "x\"; exit 1; \"");
        let sums = sums_line(&archive, ARCHIVE);

        let err = install_verified(&current, &staging, &archive, ARCHIVE, &sums)
            .unwrap_err()
            .to_string();

        assert!(err.contains("failed --version (exit status: 1)"), "{err}");
        assert_eq!(std::fs::read(current.join("teumi")).unwrap(), b"old teumi");
        assert_eq!(std::fs::read(current.join(APP_BIN)).unwrap(), b"old app");
        assert!(!current.join(format!("{APP_BIN}.bak")).exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_transition_modron_archive_installs_under_the_new_names_and_links_modron() {
        let root = tempfile::tempdir().unwrap();
        let (current, staging) = installed_dir(root.path());
        let legacy_name = "modron-x86_64-unknown-linux-gnu.tar.gz";
        // A plain `modron` file from an install before the rename.
        std::fs::write(current.join("modron"), b"old modron").unwrap();
        let archive = archive_named(
            root.path(),
            "download.tar.gz",
            "teumi 9.9.9",
            true,
            "modron",
            "modron-app-tui",
        );
        let sums = sums_line(&archive, legacy_name);

        let installed = install_verified(&current, &staging, &archive, legacy_name, &sums).unwrap();

        assert_eq!(installed, current.join("teumi"));
        assert!(std::fs::read_to_string(current.join("teumi"))
            .unwrap()
            .contains("teumi 9.9.9"));
        assert!(std::fs::read_to_string(current.join(APP_BIN))
            .unwrap()
            .contains("modron-app-tui 9.9.9"));
        // `modron` is now a link to the new binary; the old file is kept.
        assert_eq!(
            std::fs::read_link(current.join("modron")).unwrap(),
            Path::new("teumi")
        );
        assert_eq!(
            std::fs::read(current.join("modron.bak")).unwrap(),
            b"old modron"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refreshing_the_modron_link_is_idempotent_and_creates_it_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("teumi"), b"bin").unwrap();
        refresh_legacy_link(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_link(dir.path().join("modron")).unwrap(),
            Path::new("teumi")
        );
        refresh_legacy_link(dir.path()).unwrap();
        assert!(!dir.path().join("modron.bak").exists(), "left alone");
        assert_eq!(std::fs::read(dir.path().join("modron")).unwrap(), b"bin");
    }

    #[test]
    fn a_release_with_only_the_transition_archive_is_accepted_and_teumi_wins_when_both_exist() {
        let legacy = "modron-x86_64-unknown-linux-gnu.tar.gz";
        let only_old =
            release_from_json(&release_body(&[legacy, "SHA256SUMS"]), &[ARCHIVE, legacy]).unwrap();
        assert_eq!(only_old.archive_name, legacy);
        let both = release_from_json(
            &release_body(&[legacy, ARCHIVE, "SHA256SUMS"]),
            &[ARCHIVE, legacy],
        )
        .unwrap();
        assert_eq!(both.archive_name, ARCHIVE);
    }

    #[test]
    fn the_new_repo_is_asked_first_and_the_old_one_is_the_fallback_on_404_only() {
        assert_eq!(repos(), ["howlerops/teumi", "jbeck018/modron"]);
        assert!(is_not_found(reqwest::StatusCode::NOT_FOUND));
        assert!(!is_not_found(reqwest::StatusCode::FORBIDDEN));
        assert!(!is_not_found(reqwest::StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!is_not_found(reqwest::StatusCode::OK));
        assert_eq!(
            legacy_platform_archive().unwrap(),
            platform_archive().unwrap().replacen("teumi-", "modron-", 1)
        );
    }

    #[test]
    fn cache_roundtrip() {
        // Real path (home-dependent) — exercise parse only; the file path
        // test lives in the store-style integration suites.
        cache_check(Some("v9.9.9")).unwrap();
        assert_eq!(cached_update(), Some("v9.9.9".to_string()));
        cache_check(None).unwrap();
        assert_eq!(cached_update(), None);
    }
}
