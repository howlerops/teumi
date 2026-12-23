//! What a model name somebody saved or typed means today: a model its
//! provider took away becomes the one that took over (`retired.toml`), and a
//! family word (`opus`, `sol`) becomes the family's newest model.

use crate::catalog::{all, ModelInfo};
use serde::Deserialize;
use std::sync::OnceLock;

#[derive(Deserialize)]
struct Retired {
    provider: String,
    replacement: String,
    names: Vec<String>,
}

fn retired() -> &'static [Retired] {
    #[derive(Deserialize)]
    struct File {
        models: Vec<Retired>,
    }
    static RETIRED: OnceLock<Vec<Retired>> = OnceLock::new();
    RETIRED.get_or_init(|| {
        toml::from_str::<File>(include_str!("retired.toml")).map_or_else(
            |error| {
                tracing::error!(%error, "embedded list of retired models failed to parse");
                Vec::new()
            },
            |file| file.models,
        )
    })
}

/// A model name that stands for another one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed {
    pub model: String,
    pub provider: String,
    /// `true`: the provider took the old name away. `false`: the name was a
    /// short one.
    pub retired: bool,
}

impl Renamed {
    /// The note a user reads about it.
    pub fn note(&self, old: &str) -> String {
        if self.retired {
            format!(
                "{old} is no longer offered by {}; using {} instead",
                self.provider, self.model
            )
        } else {
            format!("{old} is {}", self.model)
        }
    }
}

/// What `name` stands for among the providers `usable` accepts. `None` when
/// it needs no change: one of them lists it, or nobody knows it.
pub fn renamed(name: &str, usable: impl Fn(&str) -> bool) -> Option<Renamed> {
    let rows: Vec<&ModelInfo> = all().into_iter().filter(|m| usable(&m.provider)).collect();
    if rows.iter().any(|m| m.name == name) {
        return None;
    }
    if let Some(gone) = retired()
        .iter()
        .find(|r| usable(&r.provider) && r.names.iter().any(|n| n == name))
    {
        return Some(Renamed {
            model: gone.replacement.clone(),
            provider: gone.provider.clone(),
            retired: true,
        });
    }
    let ids = rows.iter().map(|m| m.name.as_str());
    let newest = teumi_types::model_names::newest_of_family(ids, name)?;
    let info = rows.iter().find(|m| m.name == newest)?;
    Some(Renamed {
        model: info.name.clone(),
        provider: info.provider.clone(),
        retired: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;

    fn on(provider: &'static str) -> impl Fn(&str) -> bool {
        move |p| p == provider
    }

    fn model(name: &str, usable: impl Fn(&str) -> bool) -> Option<String> {
        renamed(name, usable).map(|r| r.model)
    }

    #[test]
    fn short_names_mean_the_newest_model() {
        for (short, newest) in [
            ("opus", "claude-opus-5-6"),
            ("Sonnet", "claude-sonnet-5-6"),
            ("haiku", "claude-haiku-5-5"),
            ("fable", "claude-fable-5-2"),
        ] {
            assert_eq!(model(short, on("anthropic")).as_deref(), Some(newest));
        }
        assert_eq!(model("sol", on("chatgpt")).as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            model("astra", on("chatgpt")).as_deref(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(model("opus", on("zai")), None, "not among its models");
    }

    #[test]
    fn a_retired_name_moves_on_only_where_it_is_gone() {
        assert_eq!(
            model("gpt-5.5", on("chatgpt")).as_deref(),
            Some("gpt-6.2-sol")
        );
        assert_eq!(model("gpt-5.5", on("openai-compat")), None, "still sold");
        assert_eq!(model("gpt-5.5", |_| true), None, "a key can run it");
        let gone = renamed("claude-sonnet-4-5", on("anthropic")).unwrap();
        assert_eq!(
            gone.note("claude-sonnet-4-5"),
            "claude-sonnet-4-5 is no longer offered by anthropic; using claude-sonnet-5-6 instead"
        );
    }

    #[test]
    fn a_current_or_unknown_name_is_left_alone() {
        assert_eq!(renamed("claude-opus-5-5", |_| true), None);
        assert_eq!(renamed("my-local-model", |_| true), None);
        assert_eq!(renamed("claude", |_| true), None);
    }

    #[test]
    fn every_replacement_is_listed_and_no_listed_model_is_retired() {
        assert!(!retired().is_empty());
        let listed = |provider: &str, name: &str| {
            catalog()
                .iter()
                .any(|m| m.provider == provider && m.name == name)
        };
        for r in retired() {
            assert!(
                listed(&r.provider, &r.replacement),
                "{} replaces {:?}",
                r.replacement,
                r.names
            );
            for name in &r.names {
                assert!(!listed(&r.provider, name), "{name} is listed and retired");
            }
        }
    }
}
