//! Model names from the command line and config.toml, brought up to date
//! before anything uses them: a model its provider took away becomes its
//! successor, and a family word (`opus`, `sol`) its newest model. The file on
//! disk is left alone; every change is said once on stderr.

use crate::{config, Cli};
use std::borrow::Cow;
use teumi_router::names::renamed;

/// Every catalog provider this process can use now: a key, a saved sign-in,
/// or a key from the portal.
pub(crate) fn note_serving() {
    let from_portal = |provider: &str| {
        teumi_core::credential_overlay::enabled()
            && teumi_core::auth::provider_info(provider).is_some_and(|info| {
                teumi_core::credential_overlay::shared()
                    .get(info.env_var)
                    .is_some()
            })
    };
    let mut serving: Vec<String> = Vec::new();
    for model in teumi_router::catalog() {
        let provider = &model.provider;
        if !serving.contains(provider)
            && !serves_any_name(provider)
            && (teumi_core::auth::catalog_provider_authenticated(provider) || from_portal(provider))
        {
            serving.push(provider.clone());
        }
    }
    teumi_router::set_serving(&serving);
}

/// The endpoints that take whatever name they are given: a server of the
/// user's own behind OPENAI_BASE_URL, and the scripted one.
fn serves_any_name(provider: &str) -> bool {
    let own_server = || {
        teumi_core::brand::env_var("OPENAI_BASE_URL")
            .is_some_and(|base| !base.is_empty() && !teumi_providers::is_openai_host(&base))
    };
    match provider {
        "mock" => true,
        "openai-compat" | "openai-responses" => own_server(),
        _ => false,
    }
}

/// `cli` and `cfg` with today's names. Call [`note_serving`] first.
pub(crate) fn brought_up_to_date<'a>(
    cli: &'a Cli,
    cfg: &'a config::Config,
) -> (Cow<'a, Cli>, Cow<'a, config::Config>) {
    let mut says = Vec::new();
    let mut new_cli = cli.clone();
    let mut new_cfg = cfg.clone();
    let forced = cli.provider.map(|p| p.id());
    let wanted = forced.or(cfg.default_provider.as_deref());
    renew(&mut new_cli.model, wanted, forced.is_some(), &mut says);
    renew(
        &mut new_cfg.default_model,
        wanted,
        forced.is_some(),
        &mut says,
    );
    if let Some(judge) = &mut new_cfg.judge {
        let provider = judge.provider.clone();
        renew(
            &mut judge.model,
            provider.as_deref(),
            provider.is_some(),
            &mut says,
        );
    }
    let mut free: Vec<&mut Option<String>> = vec![
        &mut new_cfg.escalate_on_check_failure,
        &mut new_cfg.review_model,
    ];
    if let Some(review) = &mut new_cfg.review {
        free.push(&mut review.model);
    }
    if let Some(roles) = &mut new_cfg.roles {
        free.extend([
            &mut roles.plan,
            &mut roles.subagent,
            &mut roles.critic,
            &mut roles.summary,
        ]);
    }
    if let Some(pair) = &mut new_cfg.pair {
        free.extend([&mut pair.lead, &mut pair.partner]);
    }
    if let Some(router) = &mut new_cfg.router {
        free.extend([&mut router.cheap_model, &mut router.strong_model]);
        for model in router.actions.iter_mut().flat_map(|a| a.values_mut()) {
            let mut slot = Some(std::mem::take(model));
            renew(&mut slot, None, false, &mut says);
            *model = slot.unwrap_or_default();
        }
    }
    for slot in free {
        renew(slot, None, false, &mut says);
    }
    if says.is_empty() {
        return (Cow::Borrowed(cli), Cow::Borrowed(cfg));
    }
    says.dedup();
    for line in says {
        eprintln!("note: {line}");
    }
    (Cow::Owned(new_cli), Cow::Owned(new_cfg))
}

/// Renames the model in `slot` in place. `wanted` is the provider it was
/// chosen with; `only` keeps the search to that one.
fn renew(slot: &mut Option<String>, wanted: Option<&str>, only: bool, says: &mut Vec<String>) {
    let Some(name) = slot.as_deref() else { return };
    // `provider::model` names its provider itself.
    let (prefix, name, wanted, only) = match name.split_once("::") {
        Some((provider, model)) => (Some(provider), model, Some(provider), true),
        None => (None, name, wanted, only),
    };
    if let Some(new) = today(name, wanted, only) {
        says.push(new.note(name));
        *slot = Some(match prefix {
            Some(provider) => format!("{provider}::{}", new.model),
            None => new.model,
        });
    }
}

fn today(name: &str, wanted: Option<&str>, only: bool) -> Option<teumi_router::names::Renamed> {
    if let Some(wanted) = wanted {
        if serves_any_name(wanted) {
            return None;
        }
        // Both ids mean an OpenAI key.
        let listed = match wanted {
            "openai-responses" => "openai-compat",
            other => other,
        };
        if let Some(new) = renamed(name, |p| p == listed) {
            return Some(new);
        }
        if only
            || teumi_router::all()
                .iter()
                .any(|m| m.provider == listed && m.name == name)
        {
            return None;
        }
    }
    renamed(name, teumi_router::serves)
}

/// An agent's model: its provider from the catalog, or a short or retired
/// name turned into today's model. A model that cannot be resolved without
/// an explicit provider is dropped with a warning, so the agent routes as
/// usual instead of failing every call.
pub(crate) fn resolve_agent_model(name: &str, spec: &mut teumi_core::PersonaSpec) {
    let Some(model) = spec.model.clone() else {
        return;
    };
    if let Some(provider) = spec.provider.clone() {
        if let Some(new) = today(&model, Some(&provider), true) {
            spec.model = Some(new.model);
        }
        return;
    }
    // opencode writes `anthropic/claude-sonnet-5`.
    let model = match model.rsplit_once('/') {
        Some((_, bare)) if teumi_router::lookup(&model).is_none() => bare.to_string(),
        _ => model,
    };
    spec.model = Some(model.clone());
    if let Some(info) = teumi_router::lookup(&model) {
        spec.provider = Some(info.provider.clone());
        return;
    }
    // Signed-in providers first; else what the name means at all, so the
    // error names the missing sign-in and not the model.
    if let Some(new) = renamed(&model, teumi_router::serves).or_else(|| renamed(&model, |_| true)) {
        spec.model = Some(new.model);
        spec.provider = Some(new.provider);
        return;
    }
    tracing::warn!(agent = name, model = %model, "agent model not in the catalog and no provider set; routing as usual");
    spec.model = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renewed(name: &str, provider: &str) -> (String, Vec<String>) {
        let mut slot = Some(name.to_string());
        let mut says = Vec::new();
        renew(&mut slot, Some(provider), true, &mut says);
        (slot.unwrap(), says)
    }

    #[test]
    fn a_saved_model_that_went_away_runs_on_its_successor_and_says_so() {
        let (model, says) = renewed("claude-sonnet-4-5", "anthropic");
        assert_eq!(model, "claude-sonnet-5-6");
        assert_eq!(says.len(), 1);
        assert!(says[0].contains("claude-sonnet-4-5 is no longer offered"));
        // The plan dropped it; nobody is moved to a paid key instead.
        assert_eq!(renewed("gpt-5.5", "chatgpt").0, "gpt-6.2-sol");
    }

    #[test]
    fn a_name_that_works_stays() {
        for (name, provider) in [
            ("claude-opus-5-5", "anthropic"),
            ("gpt-5.5", "openai-compat"),
            ("something-new", "anthropic"),
            ("claude-sonnet-4-5", "openrouter"),
        ] {
            assert_eq!(renewed(name, provider), (name.to_string(), Vec::new()));
        }
    }

    #[test]
    fn a_provider_prefix_is_kept() {
        let mut slot = Some("anthropic::opus".to_string());
        renew(&mut slot, None, false, &mut Vec::new());
        assert_eq!(slot.as_deref(), Some("anthropic::claude-opus-5-6"));
    }

    #[test]
    fn an_agent_file_may_name_the_provider_before_the_model() {
        let mut spec = teumi_core::PersonaSpec {
            model: Some("anthropic/claude-opus-5-5".into()),
            ..Default::default()
        };
        resolve_agent_model("looker", &mut spec);
        assert_eq!(spec.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(spec.provider.as_deref(), Some("anthropic"));
    }
}
