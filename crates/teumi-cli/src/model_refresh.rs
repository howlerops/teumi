//! Keeps the model list current between releases: once a day `teumi serve`
//! asks each provider with an API key which models it has, and the ones the
//! built-in catalog lacks can then be picked by name.
//!
//! It never stands in the way of a start. The lists are read from a file
//! that an earlier run saved; the asking happens in the background, a few
//! seconds after the server is up, and a provider that does not answer
//! changes nothing. ChatGPT and Claude sign-ins are not asked: only API keys
//! have a documented list. `[models] refresh = false` turns it off.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use teumi_router::live::{rows, LISTING_PROVIDERS};
use teumi_router::ModelInfo;
use teumi_types::Timestamp;

const FIRST_LOOK: Duration = Duration::from_secs(5);
/// How often to see whether a list is due; a key added meanwhile is found.
const LOOK_EVERY: Duration = Duration::from_secs(600);
const FRESH_FOR_HOURS: i64 = 24;
/// Wait after a provider did not answer.
const RETRY_AFTER: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Listed {
    at: String,
    models: Vec<ModelInfo>,
}

type Lists = BTreeMap<String, Listed>;

fn path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| teumi_core::brand::data_dir(&home).join("model-lists.json"))
}

fn read(path: &Path) -> Lists {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Whole or not at all: another Teumi may read it right now.
fn write(path: &Path, lists: &Lists) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, lists)?;
    file.persist(path)?;
    Ok(())
}

fn publish(lists: &Lists) {
    teumi_router::set_live(lists.values().flat_map(|l| l.models.clone()).collect());
}

/// The lists the last run saved.
pub(crate) fn use_saved() {
    if let Some(path) = path() {
        publish(&read(&path));
    }
}

fn is_due(listed: Option<&Listed>, now: Timestamp) -> bool {
    let at = listed.and_then(|l| Timestamp::parse_rfc3339(&l.at));
    // A date in the future is a clock that was wrong.
    at.is_none_or(|at| !(0..FRESH_FOR_HOURS * 3600).contains(&(now - at).as_secs()))
}

/// The API key for `provider`, unless it is pointed at another server.
fn key(provider: &str) -> Option<String> {
    let base = teumi_providers::model_list::base_url_var(provider)?;
    if teumi_core::brand::env_var(base).is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let var = teumi_core::auth::provider_info(provider)?.env_var;
    Some(teumi_core::auth::key_source(var).1)
        .filter(|key| !key.is_empty())
        .or_else(|| {
            teumi_core::credential_overlay::enabled()
                .then(|| teumi_core::credential_overlay::shared().get(var))
                .flatten()
        })
}

/// Starts the background task (see the module doc).
pub(crate) fn keep_fresh() {
    let Some(path) = path() else { return };
    tokio::spawn(async move {
        let mut failed: HashMap<&str, Instant> = HashMap::new();
        tokio::time::sleep(FIRST_LOOK).await;
        loop {
            for provider in LISTING_PROVIDERS {
                let waiting = failed
                    .get(provider)
                    .is_some_and(|at| at.elapsed() < RETRY_AFTER);
                if waiting || !is_due(read(&path).get(provider), Timestamp::now()) {
                    continue;
                }
                let Some(key) = key(provider) else { continue };
                match teumi_providers::model_list::fetch(provider, &key).await {
                    Ok(list) => {
                        failed.remove(provider);
                        keep(&path, provider, rows(provider, &list));
                    }
                    Err(error) => {
                        tracing::info!(provider, %error, "no model list; trying again later");
                        failed.insert(provider, Instant::now());
                    }
                }
            }
            // Another Teumi may have asked in the meantime.
            publish(&read(&path));
            tokio::time::sleep(LOOK_EVERY).await;
        }
    });
}

fn keep(path: &Path, provider: &str, models: Vec<ModelInfo>) {
    tracing::info!(provider, new = models.len(), "read the model list");
    let mut lists = read(path);
    let at = Timestamp::now().to_rfc3339();
    lists.insert(provider.to_string(), Listed { at, models });
    if let Err(error) = write(path, &lists) {
        tracing::info!(%error, "the model list was not saved");
    }
    publish(&lists);
}

#[cfg(test)]
mod tests {
    use super::*;
    use teumi_types::Timestamp;

    fn listed(at: &str) -> Listed {
        Listed {
            at: at.into(),
            models: Vec::new(),
        }
    }

    #[test]
    fn a_list_is_asked_for_once_a_day() {
        let now = Timestamp::parse_rfc3339("2026-12-23T12:00:00Z").unwrap();
        assert!(is_due(None, now));
        assert!(!is_due(Some(&listed("2026-12-22T12:00:01Z")), now));
        assert!(is_due(Some(&listed("2026-12-22T12:00:00Z")), now));
        assert!(is_due(Some(&listed("2027-06-01T00:00:00Z")), now));
        assert!(is_due(Some(&listed("gibberish")), now));
    }

    #[test]
    fn a_saved_list_reads_back_and_a_broken_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lists/model-lists.json");
        assert!(read(&path).is_empty());
        let list = serde_json::json!({"data": [
            {"id": "claude-opus-9", "max_input_tokens": 2_000_000, "max_tokens": 256_000}
        ]});
        let lists = Lists::from([(
            "anthropic".to_string(),
            Listed {
                at: "2026-12-23T12:00:00Z".into(),
                models: rows("anthropic", &list),
            },
        )]);
        write(&path, &lists).unwrap();
        assert_eq!(read(&path), lists);
        std::fs::write(&path, "{").unwrap();
        assert!(read(&path).is_empty());
    }
}
