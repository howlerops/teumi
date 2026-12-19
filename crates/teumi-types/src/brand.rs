//! Product naming and the Modron -> Teumi compatibility layer.
//!
//! The product was called Modron until 2026-12. Teumi is the name now; the
//! old name stays readable for everything a user or a peer may still hold:
//! `TEUMI_*` environment variables, `~/.modron`-style directories, old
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
}
