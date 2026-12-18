//! First-run helpers shared with `modron auth`: provider options, the env
//! file path, and sourcing saved keys into the process environment. The
//! interactive first-run path is the app's Auth screen (reuse rows plus
//! provider sign-in), not a line-mode wizard.

use std::path::PathBuf;

/// One provider option on the auth wizard.
pub struct ProviderOption {
    pub number: u8,
    pub name: &'static str,
    /// The `--provider` id the key unlocks.
    pub provider_id: &'static str,
    pub env_var: &'static str,
    pub key_url: &'static str,
    pub note: &'static str,
}

pub fn provider_options() -> Vec<ProviderOption> {
    modron_core::auth::provider_registry()
        .into_iter()
        .enumerate()
        .map(|(i, info)| ProviderOption {
            number: (i + 1) as u8,
            name: info.name,
            provider_id: info.provider_id,
            env_var: info.env_var,
            key_url: info.key_url,
            note: info.note,
        })
        .collect()
}

/// Find a registry entry by provider id (`zai`, `anthropic`, …).
pub fn option_for_provider(provider_id: &str) -> Option<modron_core::auth::ProviderInfo> {
    modron_core::auth::provider_info(provider_id)
}

/// The env file where keys are saved: `~/.config/modron/env`
/// (or `<MODRON_CONFIG>/env` when that override is set) — shared with
/// `modron auth` and the TUI `/auth` command via `modron_core::auth`.
pub fn env_file() -> anyhow::Result<PathBuf> {
    modron_core::auth::env_file().map_err(|e| anyhow::anyhow!("cannot resolve env file: {e}"))
}

/// Source the saved env file into the process environment (idempotent).
pub fn source_env_file() {
    let Ok(path) = env_file() else { return };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("export ") {
            if let Some((key, value)) = rest.split_once('=') {
                let key = key.trim();
                let value = value.trim().trim_matches('"');
                if !key.is_empty() && !value.is_empty() && std::env::var(key).is_err() {
                    std::env::set_var(key, value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_options_are_complete() {
        let opts = provider_options();
        assert!(opts.len() >= 8);
        assert!(opts.iter().all(|o| !o.env_var.is_empty()));
        assert!(opts.iter().all(|o| !o.key_url.is_empty()));
    }

    #[test]
    fn env_file_is_under_config_dir() {
        let path = env_file().unwrap();
        assert!(path.to_string_lossy().contains("modron"));
        assert!(path.to_string_lossy().contains("env"));
    }
}
