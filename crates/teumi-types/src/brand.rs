//! Product naming and the Modron -> Teumi compatibility layer.
//!
//! The product was called Modron until 2026-12. Teumi is the name now; the
//! old name stays readable for everything a user or a peer may still hold:
//! `MODRON_*` environment variables, `~/.modron`-style directories, old
//! binaries and old installers. This module is the ONE place that knows the
//! old spelling; the rest of the code asks for the new name (`TEUMI_FOO`) and
//! gets the old variable as a fallback.
//!
//! Environment rule: the `TEUMI_*` variable wins when it is set (even when
//! empty); otherwise the `MODRON_*` twin is read. Variables handed to child
//! processes (hook contract variables, the app's `TEUMI_BIN`) are set under
//! both prefixes so an old binary or an old hook script keeps working.

use std::ffi::OsString;

/// The product name in commands, file names and identifiers.
pub const NAME: &str = "teumi";
/// The name before the rename; only compat code spells it out.
pub const LEGACY_NAME: &str = "modron";
/// Prefix of every environment variable the product reads.
pub const ENV_PREFIX: &str = "TEUMI_";
/// Prefix those variables had before the rename.
pub const LEGACY_ENV_PREFIX: &str = "MODRON_";

/// The pre-rename twin of a `TEUMI_*` variable name (`TEUMI_CONFIG` ->
/// `MODRON_CONFIG`). `None` when `name` does not carry the new prefix.
pub fn legacy_env_name(name: &str) -> Option<String> {
    name.strip_prefix(ENV_PREFIX)
        .map(|rest| format!("{LEGACY_ENV_PREFIX}{rest}"))
}

/// Looks `name` (a `TEUMI_*` name) up through `lookup`, then its `MODRON_*`
/// twin. This is the one place the fallback order lives; callers that take
/// an injected lookup (tests, `Env` structs) call it instead of `lookup`.
pub fn env_with<T>(lookup: &dyn Fn(&str) -> Option<T>, name: &str) -> Option<T> {
    lookup(name).or_else(|| legacy_env_name(name).and_then(|old| lookup(&old)))
}

/// `std::env::var(name).ok()` with the `MODRON_*` fallback.
pub fn env_var(name: &str) -> Option<String> {
    env_with(&|n| std::env::var(n).ok(), name)
}

/// `std::env::var_os(name)` with the `MODRON_*` fallback.
pub fn env_var_os(name: &str) -> Option<OsString> {
    env_with(&|n| std::env::var_os(n), name)
}

/// True for any variable in either product namespace (`TEUMI_*` or
/// `MODRON_*`, any case). Scrub lists use it so a child process sees neither
/// spelling of a credential.
pub fn is_brand_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with(ENV_PREFIX) || upper.starts_with(LEGACY_ENV_PREFIX)
}

/// `name` and, when it is a `TEUMI_*` name, its `MODRON_*` twin.
pub fn env_names(name: &str) -> Vec<String> {
    let mut names = vec![name.to_string()];
    names.extend(legacy_env_name(name));
    names
}

/// Adds the `MODRON_*` twin of every `TEUMI_*` entry (same value), keeping
/// the originals first. Used for the hook contract and for variables handed
/// to a possibly-old child binary.
pub fn with_legacy_twins(envs: Vec<(String, String)>) -> Vec<(String, String)> {
    let twins: Vec<(String, String)> = envs
        .iter()
        .filter_map(|(k, v)| legacy_env_name(k).map(|old| (old, v.clone())))
        .collect();
    let mut out = envs;
    out.extend(twins);
    out
}

/// Sets `name` and its `MODRON_*` twin on a child command.
pub fn command_env_both(
    command: &mut std::process::Command,
    name: &str,
    value: impl AsRef<std::ffi::OsStr>,
) {
    command.env(name, value.as_ref());
    if let Some(old) = legacy_env_name(name) {
        command.env(old, value.as_ref());
    }
}

/// Sets `name` and its `MODRON_*` twin in this process's environment.
///
/// Same caveat as `std::env::set_var`: call it before other threads read the
/// environment.
pub fn set_env_both(name: &str, value: impl AsRef<std::ffi::OsStr>) {
    std::env::set_var(name, value.as_ref());
    if let Some(old) = legacy_env_name(name) {
        std::env::set_var(old, value.as_ref());
    }
}

// ---------------------------------------------------------------------------
// Directories: ~/.modron -> ~/.teumi and friends
// ---------------------------------------------------------------------------

use std::path::{Path, PathBuf};

/// Dot-directory of the per-user data (sessions, auth, memory, sockets).
pub const DATA_DIR_NAME: &str = ".teumi";
/// The same directory before the rename.
pub const LEGACY_DATA_DIR_NAME: &str = ".modron";
/// Per-project directory (skills, agents, worktrees, automations).
pub const PROJECT_DIR_NAME: &str = ".teumi";
/// The same directory before the rename.
pub const LEGACY_PROJECT_DIR_NAME: &str = ".modron";

/// What [`migrate_dir`] did.
#[derive(Debug)]
pub enum Migration {
    /// The old directory does not exist: nothing to move.
    NothingToDo,
    /// The new path already exists: it is used as is and the old one (if any)
    /// is left untouched.
    AlreadyMigrated,
    /// The old directory was renamed to the new path. `linked` says whether
    /// a symlink was left at the old path (so an old binary keeps working);
    /// on platforms without symlinks, or when linking failed, it is false.
    Migrated { linked: bool },
    /// The rename failed; the old directory is still where it was.
    Failed(std::io::Error),
}

fn exists_or_dangles(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Moves `old` to `new` when `new` is missing and `old` exists, then leaves a
/// symlink at `old` pointing to `new`.
///
/// Idempotent: a second call finds `new` and does nothing. When both exist,
/// `new` wins and `old` is not touched. Safe on failure: nothing is deleted,
/// a failed rename leaves `old` in place (see [`Migration::Failed`]), and a
/// concurrent migration by another process counts as already done.
pub fn migrate_dir(old: &Path, new: &Path) -> Migration {
    if exists_or_dangles(new) {
        return Migration::AlreadyMigrated;
    }
    if !exists_or_dangles(old) {
        return Migration::NothingToDo;
    }
    if let Some(parent) = new.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            return Migration::Failed(err);
        }
    }
    if let Err(err) = std::fs::rename(old, new) {
        // Another process may have won the race between the checks above.
        return if exists_or_dangles(new) {
            Migration::AlreadyMigrated
        } else {
            Migration::Failed(err)
        };
    }
    Migration::Migrated {
        linked: link_old_to_new(old, new),
    }
}

#[cfg(unix)]
fn link_old_to_new(old: &Path, new: &Path) -> bool {
    std::os::unix::fs::symlink(new, old).is_ok()
}

#[cfg(not(unix))]
fn link_old_to_new(_old: &Path, _new: &Path) -> bool {
    false
}

/// `parent/new_name`, after migrating `parent/old_name` to it when needed.
/// Falls back to `parent/old_name` only when the migration failed and the old
/// directory is still there (read-only home, permissions): the data stays
/// reachable, nothing is lost.
pub fn resolve_named(parent: &Path, new_name: &str, old_name: &str) -> PathBuf {
    let new = parent.join(new_name);
    let old = parent.join(old_name);
    match migrate_dir(&old, &new) {
        Migration::Failed(_) if exists_or_dangles(&old) => old,
        _ => new,
    }
}

/// The per-user data directory (`~/.teumi`), migrated from `~/.modron`.
pub fn data_dir(home: &Path) -> PathBuf {
    resolve_named(home, DATA_DIR_NAME, LEGACY_DATA_DIR_NAME)
}

/// True the first time it is called for `marker` (a file it creates), false
/// ever after: for a line a user should see once. Also false when the marker
/// cannot be written, so the line never repeats on every start.
pub fn first_time(marker: &Path) -> bool {
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .is_ok()
}

/// The marker of the one-time note about yolo mode (see [`first_time`]).
pub fn yolo_note_marker(home: &Path) -> PathBuf {
    data_dir(home).join("yolo-note-shown")
}

/// The per-user config directory (`~/.config/teumi`), migrated from
/// `~/.config/modron`.
pub fn config_dir(home: &Path) -> PathBuf {
    resolve_named(&home.join(".config"), NAME, LEGACY_NAME)
}

/// The user's config.toml, for whoever reads or writes it: `TEUMI_CONFIG`
/// (a directory, or the file itself), else `~/.config/teumi/config.toml` on
/// every platform. `None` without a home directory.
pub fn config_file(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = env_var("TEUMI_CONFIG").filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        let is_file = path.extension().is_some_and(|e| e == "toml") || path.is_file();
        return Some(if is_file {
            path
        } else {
            path.join("config.toml")
        });
    }
    home.map(|home| config_dir(home).join("config.toml"))
}

/// `<base>/teumi`, migrated from `<base>/modron`. For XDG-style roots
/// (`$XDG_STATE_HOME`, `~/.local/state`, a config dir from `dirs`).
pub fn xdg_dir(base: &Path) -> PathBuf {
    resolve_named(base, NAME, LEGACY_NAME)
}

/// One directory [`migrate_user_dirs`] looked at.
#[derive(Debug)]
pub struct MigrationReport {
    pub old: PathBuf,
    pub new: PathBuf,
    pub outcome: Migration,
}

/// Runs the migration of every per-user directory up front: `~/.modron`,
/// `~/.config/modron`, the state directory (`$XDG_STATE_HOME/modron`, else
/// `~/.local/state/modron`) and `$XDG_CONFIG_HOME/modron` (the app's
/// `app.toml`). Call it once at startup so the move happens before anything
/// creates the new directories by accident; every path helper above also
/// migrates on first use, so skipping it is safe. Returns what happened per
/// directory (only the ones that existed or failed are worth reporting).
pub fn migrate_user_dirs(
    home: &Path,
    xdg_state_home: Option<&Path>,
    xdg_config_home: Option<&Path>,
) -> Vec<MigrationReport> {
    let state_base = xdg_state_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".local/state"));
    let mut pairs = vec![
        (home.join(LEGACY_DATA_DIR_NAME), home.join(DATA_DIR_NAME)),
        (
            home.join(".config").join(LEGACY_NAME),
            home.join(".config").join(NAME),
        ),
        (state_base.join(LEGACY_NAME), state_base.join(NAME)),
    ];
    if let Some(config_base) = xdg_config_home {
        pairs.push((config_base.join(LEGACY_NAME), config_base.join(NAME)));
    }
    pairs
        .into_iter()
        .map(|(old, new)| {
            let outcome = migrate_dir(&old, &new);
            MigrationReport { old, new, outcome }
        })
        .collect()
}

/// The project directories under `root`, in READ order: `.teumi` first, then
/// the pre-rename `.modron`. New files are written under the first. The
/// project directory is not migrated (it can be tracked in git, and a rename
/// would dirty the user's repository), only read from both places.
pub fn project_dirs(root: &Path) -> [PathBuf; 2] {
    [
        root.join(PROJECT_DIR_NAME),
        root.join(LEGACY_PROJECT_DIR_NAME),
    ]
}

/// Where new project files go: `<root>/.teumi`.
pub fn project_dir(root: &Path) -> PathBuf {
    root.join(PROJECT_DIR_NAME)
}

/// `<root>/.teumi/<rel>` when it exists, else `<root>/.modron/<rel>` when
/// that exists, else the `.teumi` path (the place a new file would go).
pub fn project_path(root: &Path, rel: impl AsRef<Path>) -> PathBuf {
    let rel = rel.as_ref();
    let [new, old] = project_dirs(root);
    let (new, old) = (new.join(rel), old.join(rel));
    if new.exists() || !old.exists() {
        new
    } else {
        old
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    type Env = HashMap<&'static str, &'static str>;

    fn lookup_in(map: &Env) -> impl Fn(&str) -> Option<String> + '_ {
        move |k| map.get(k).map(|v| (*v).to_string())
    }

    #[test]
    fn legacy_name_swaps_only_the_new_prefix() {
        assert_eq!(
            legacy_env_name("TEUMI_CONFIG").as_deref(),
            Some("MODRON_CONFIG")
        );
        assert_eq!(legacy_env_name("MODRON_CONFIG"), None);
        assert_eq!(legacy_env_name("HOME"), None);
    }

    #[test]
    fn new_variable_wins_over_the_old_one() {
        let map = HashMap::from([("TEUMI_X", "new"), ("MODRON_X", "old")]);
        assert_eq!(
            env_with(&lookup_in(&map), "TEUMI_X").as_deref(),
            Some("new")
        );
    }

    #[test]
    fn old_variable_is_the_fallback() {
        let map = HashMap::from([("MODRON_X", "old")]);
        assert_eq!(
            env_with(&lookup_in(&map), "TEUMI_X").as_deref(),
            Some("old")
        );
        let none = HashMap::new();
        assert_eq!(env_with(&lookup_in(&none), "TEUMI_X"), None);
    }

    #[test]
    fn a_set_but_empty_new_variable_still_wins() {
        let map = HashMap::from([("TEUMI_X", ""), ("MODRON_X", "old")]);
        assert_eq!(env_with(&lookup_in(&map), "TEUMI_X").as_deref(), Some(""));
    }

    #[test]
    fn process_env_fallback_reads_the_old_name() {
        // Unique names: no other test touches these.
        std::env::set_var("MODRON_BRAND_TEST_A1", "from-old");
        assert_eq!(env_var("TEUMI_BRAND_TEST_A1").as_deref(), Some("from-old"));
        assert_eq!(
            env_var_os("TEUMI_BRAND_TEST_A1").as_deref(),
            Some(std::ffi::OsStr::new("from-old"))
        );
        std::env::set_var("TEUMI_BRAND_TEST_A1", "from-new");
        assert_eq!(env_var("TEUMI_BRAND_TEST_A1").as_deref(), Some("from-new"));
        std::env::remove_var("MODRON_BRAND_TEST_A1");
        std::env::remove_var("TEUMI_BRAND_TEST_A1");
    }

    #[test]
    fn brand_env_covers_both_prefixes_in_any_case() {
        assert!(is_brand_env("TEUMI_HOST_TOKEN"));
        assert!(is_brand_env("MODRON_HOST_TOKEN"));
        assert!(is_brand_env("modron_device_token"));
        assert!(is_brand_env("teumi_device_token"));
        assert!(!is_brand_env("HOME"));
        assert!(!is_brand_env("XTEUMI_A"));
        assert!(is_brand_env("modron_device_token"));
        assert!(is_brand_env("teumi_device_token"));
    }

    #[test]
    fn twins_are_added_after_the_originals() {
        let out = with_legacy_twins(vec![
            ("TEUMI_EVENT".into(), "turn_end".into()),
            ("OTHER".into(), "x".into()),
        ]);
        assert_eq!(
            out,
            vec![
                ("TEUMI_EVENT".to_string(), "turn_end".to_string()),
                ("OTHER".to_string(), "x".to_string()),
                ("MODRON_EVENT".to_string(), "turn_end".to_string()),
            ]
        );
        assert_eq!(env_names("TEUMI_BIN"), vec!["TEUMI_BIN", "MODRON_BIN"]);
        assert_eq!(env_names("PATH"), vec!["PATH"]);
    }

    #[test]
    fn command_env_sets_both_spellings() {
        let mut cmd = std::process::Command::new("true");
        command_env_both(&mut cmd, "TEUMI_BIN", "/x/teumi");
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(|v| v.to_owned())))
            .collect();
        assert!(envs.contains(&("TEUMI_BIN".into(), Some("/x/teumi".into()))));
        assert!(envs.contains(&("MODRON_BIN".into(), Some("/x/teumi".into()))));
    }

    // ---- directory migration -------------------------------------------

    fn tmp() -> std::path::PathBuf {
        // A counter, not just the clock: tests run in parallel threads and
        // the clock can repeat.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "teumi-brand-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn nothing_to_do_without_an_old_directory() {
        let home = tmp();
        assert!(matches!(
            migrate_dir(&home.join(".modron"), &home.join(".teumi")),
            Migration::NothingToDo
        ));
        // Resolving still names the new path and creates nothing.
        assert_eq!(data_dir(&home), home.join(".teumi"));
        assert!(!home.join(".teumi").exists());
        std::fs::remove_dir_all(&home).ok();
    }

    #[cfg(unix)]
    #[test]
    fn old_directory_moves_and_leaves_a_symlink_behind() {
        let home = tmp();
        std::fs::create_dir_all(home.join(".modron/sessions")).unwrap();
        std::fs::write(home.join(".modron/sessions/a.json"), b"A").unwrap();
        assert_eq!(data_dir(&home), home.join(".teumi"));
        assert_eq!(
            std::fs::read(home.join(".teumi/sessions/a.json")).unwrap(),
            b"A"
        );
        let meta = std::fs::symlink_metadata(home.join(".modron")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(home.join(".modron")).unwrap(),
            home.join(".teumi")
        );
        // An old binary reads the same data through the link, and what it
        // writes lands in the new directory.
        std::fs::write(home.join(".modron/sessions/b.json"), b"B").unwrap();
        assert_eq!(
            std::fs::read(home.join(".teumi/sessions/b.json")).unwrap(),
            b"B"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    #[cfg(unix)]
    #[test]
    fn migration_is_idempotent() {
        let home = tmp();
        std::fs::create_dir_all(home.join(".config/modron")).unwrap();
        std::fs::write(home.join(".config/modron/config.toml"), b"x=1").unwrap();
        let first = config_dir(&home);
        let second = config_dir(&home);
        assert_eq!(first, second);
        assert_eq!(first, home.join(".config/teumi"));
        assert_eq!(std::fs::read(first.join("config.toml")).unwrap(), b"x=1");
        assert!(matches!(
            migrate_dir(&home.join(".config/modron"), &home.join(".config/teumi")),
            Migration::AlreadyMigrated
        ));
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn when_both_exist_the_new_one_wins_and_the_old_is_untouched() {
        let home = tmp();
        std::fs::create_dir_all(home.join(".modron")).unwrap();
        std::fs::create_dir_all(home.join(".teumi")).unwrap();
        std::fs::write(home.join(".modron/old.txt"), b"old").unwrap();
        std::fs::write(home.join(".teumi/new.txt"), b"new").unwrap();
        assert_eq!(data_dir(&home), home.join(".teumi"));
        assert!(home.join(".modron/old.txt").exists());
        assert!(!home.join(".teumi/old.txt").exists());
        assert!(!std::fs::symlink_metadata(home.join(".modron"))
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_dir_all(&home).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_migration_falls_back_to_reading_the_old_directory() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp();
        let parent = home.join("state");
        std::fs::create_dir_all(parent.join("modron")).unwrap();
        std::fs::write(parent.join("modron/app-serve.log"), b"log").unwrap();
        // A read-only parent: the rename cannot succeed.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(parent.join(".probe"))
            .is_ok();
        let got = xdg_dir(&parent);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            // Running as root: permissions do not bite, skip the assertion.
            std::fs::remove_dir_all(&home).ok();
            return;
        }
        assert_eq!(
            got,
            parent.join("modron"),
            "falls back to the old directory"
        );
        assert_eq!(
            std::fs::read(parent.join("modron/app-serve.log")).unwrap(),
            b"log"
        );
        assert!(!parent.join("teumi").exists());
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn project_files_are_read_from_either_directory_new_first() {
        let root = tmp();
        // Only the old directory: reads go there.
        std::fs::create_dir_all(root.join(".modron/skills")).unwrap();
        assert_eq!(project_path(&root, "skills"), root.join(".modron/skills"));
        // Both: the new one wins.
        std::fs::create_dir_all(root.join(".teumi/skills")).unwrap();
        assert_eq!(project_path(&root, "skills"), root.join(".teumi/skills"));
        // Neither: the place a new file would go.
        assert_eq!(project_path(&root, "agents"), root.join(".teumi/agents"));
        assert_eq!(project_dirs(&root)[1], root.join(".modron"));
        assert_eq!(project_dir(&root), root.join(".teumi"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn startup_migration_moves_every_user_directory_and_is_idempotent() {
        let home = tmp();
        for dir in [".modron/sessions", ".config/modron", ".local/state/modron"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(home.join(".modron/sessions/s.jsonl"), b"S").unwrap();
        let first = migrate_user_dirs(&home, None, None);
        assert_eq!(first.len(), 3);
        assert!(first
            .iter()
            .all(|r| matches!(r.outcome, Migration::Migrated { linked: true })));
        assert_eq!(
            std::fs::read(home.join(".teumi/sessions/s.jsonl")).unwrap(),
            b"S"
        );
        assert!(home.join(".config/teumi").is_dir());
        assert!(home.join(".local/state/teumi").is_dir());
        let again = migrate_user_dirs(&home, None, None);
        assert!(again
            .iter()
            .all(|r| matches!(r.outcome, Migration::AlreadyMigrated)));
        // An XDG state base is honoured, and a missing old directory is a no-op.
        let xdg = home.join("xdg-state");
        std::fs::create_dir_all(xdg.join("modron")).unwrap();
        let reports = migrate_user_dirs(&home, Some(&xdg), None);
        assert!(
            reports
                .iter()
                .any(|r| r.new == xdg.join("teumi")
                    && matches!(r.outcome, Migration::Migrated { .. }))
        );
        std::fs::remove_dir_all(&home).ok();
    }
}
