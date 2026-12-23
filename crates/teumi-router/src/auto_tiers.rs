//! Auth-aware tier derivation: when the user configures no explicit
//! `[router] cheap_model/strong_model`, the tiers come from the models
//! their credentials can actually reach — a router that picks
//! unauthenticated anthropic tiers for a chatgpt+zai user is a bug, not
//! a default.

use crate::catalog::{catalog, ModelInfo, Tier};

/// Ordered tier candidates, the primary first. The engine's tier fallback
/// (see `EngineConfig::tier_fallbacks`) walks these when the primary's
/// provider fails with an auth-class error — a dead subscription token on
/// one provider must not take down a tier that another signed-in provider
/// can serve.
#[derive(Clone, Debug, PartialEq)]
pub struct TierCandidates {
    /// Cheapest first.
    pub cheap: Vec<&'static ModelInfo>,
    /// Strongest (per the derivation policy) first.
    pub strong: Vec<&'static ModelInfo>,
}

/// Derive (cheap, strong) tiers from the AUTHED providers (provider ids
/// as used by the catalog). None when no cataloged model is reachable.
/// Only rows the catalog lets automatic choices use (`auto`) take part.
///
/// Policy (documented, deterministic):
/// - cheap = the cheapest reachable model (min input $/M; ties prefer
///   Cheap-tier models, then catalog order). Subscription models at 0/0
///   win — their marginal cost is the plan.
/// - strong = the most expensive reachable Strong-tier model with
///   input $/M <= `STRONG_PRICE_CEILING` (limited-availability and
///   specialist tiers priced above it are not auto-picked); when that
///   filter empties the set, any reachable Strong-tier model.
pub fn derive_tiers(authed_providers: &[String]) -> Option<(String, String)> {
    let candidates = derive_tier_candidates(authed_providers)?;
    Some((
        candidates.cheap.first()?.name.clone(),
        candidates.strong.first()?.name.clone(),
    ))
}

/// The full ordered candidate lists behind [`derive_tiers`]: index 0 of
/// each list is exactly the model `derive_tiers` picks; the rest are the
/// remaining reachable candidates in descending preference.
///
/// - cheap: every reachable model, cheapest first (same ordering as the
///   primary pick).
/// - strong: reachable Strong-tier models at or under the price ceiling,
///   priciest first; then the Strong-tier models above the ceiling in
///   catalog order; when no Strong-tier model is reachable at all, every
///   reachable model priciest first (the stand-in rule).
/// - a model that two signed-in providers serve counts once, on the first;
///   the other provider's row goes to the end of the list, for when the
///   first one's sign-in is refused.
pub fn derive_tier_candidates(authed_providers: &[String]) -> Option<TierCandidates> {
    const STRONG_PRICE_CEILING: f64 = 5.0;
    let mut reachable: Vec<(usize, &'static ModelInfo)> = Vec::new();
    let mut second: Vec<&'static ModelInfo> = Vec::new();
    for (index, model) in catalog().iter().enumerate() {
        if !model.auto || !authed_providers.contains(&model.provider) {
            continue;
        }
        if reachable.iter().any(|(_, m)| m.name == model.name) {
            second.push(model);
        } else {
            reachable.push((index, model));
        }
    }
    if reachable.is_empty() {
        return None;
    }

    let mut cheap_sorted = reachable.clone();
    cheap_sorted.sort_by(|(ia, a), (ib, b)| {
        a.input_per_m
            .partial_cmp(&b.input_per_m)
            .unwrap_or(std::cmp::Ordering::Equal)
            // Cheap-tier wins price ties (bool: true sorts AFTER false, so
            // compare reversed to favor it); the earliest catalog entry
            // wins full ties.
            .then(b.tier.matches_cheap().cmp(&a.tier.matches_cheap()))
            .then(ia.cmp(ib))
    });
    let mut cheap: Vec<_> = cheap_sorted.iter().map(|(_, m)| *m).collect();

    // Descending price, earlier catalog entry first on ties (matches the
    // primary's max_by tie rule).
    let by_price_desc = |(ia, a): &(usize, &ModelInfo), (ib, b): &(usize, &ModelInfo)| {
        b.input_per_m
            .partial_cmp(&a.input_per_m)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(ia.cmp(ib))
    };

    let strong_pool: Vec<_> = reachable
        .iter()
        .filter(|(_, m)| m.tier == Tier::Strong)
        .cloned()
        .collect();
    let mut strong: Vec<_> = if strong_pool.is_empty() {
        // No Strong-tier catalog model reachable (single cheap provider):
        // the priciest reachable models stand in rather than letting the
        // caller fall back to unauthenticated defaults.
        let mut all = reachable.clone();
        all.sort_by(by_price_desc);
        all.iter().map(|(_, m)| *m).collect()
    } else {
        let mut under: Vec<_> = strong_pool
            .iter()
            .filter(|(_, m)| m.input_per_m <= STRONG_PRICE_CEILING)
            .cloned()
            .collect();
        under.sort_by(by_price_desc);
        // Above-ceiling Strong-tier models follow in catalog order — the
        // primary's "any reachable Strong-tier model" fallback order.
        let over = strong_pool
            .iter()
            .filter(|(_, m)| m.input_per_m > STRONG_PRICE_CEILING);
        under.iter().chain(over).map(|(_, m)| *m).collect()
    };
    cheap.extend(&second);
    strong.extend(second.iter().filter(|m| m.tier == Tier::Strong));

    Some(TierCandidates { cheap, strong })
}

impl Tier {
    fn matches_cheap(&self) -> bool {
        matches!(self, Tier::Cheap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn empty_or_mock_only_auth_yields_none() {
        assert!(derive_tiers(&[]).is_none());
        assert!(derive_tiers(&ids(&["mock"])).is_none());
        assert!(derive_tier_candidates(&[]).is_none());
    }

    #[test]
    fn chatgpt_plus_anthropic_picks_plan_cheap_and_mid_flagship() {
        // Subscription 0/0 models win cheap (Cheap-tier preferred on
        // ties); strong stays under the price ceiling (fable-5-2 at $8 is
        // above it, opus-5-6 at $4 is the pick).
        let (cheap, strong) = derive_tiers(&ids(&["chatgpt", "anthropic"])).unwrap();
        assert_eq!(cheap, "gpt-6.1-terra", "0/0 cheap-tier first");
        assert_eq!(strong, "claude-opus-5-6", "priciest strong under $5/M");
    }

    #[test]
    fn zai_only_derives_within_zai() {
        let (cheap, strong) = derive_tiers(&ids(&["zai"])).unwrap();
        for name in [cheap.clone(), strong.clone()] {
            let m = crate::lookup(&name).unwrap();
            assert_eq!(m.provider, "zai", "{name}");
        }
    }

    #[test]
    fn google_only_stays_within_google() {
        let (cheap, strong) = derive_tiers(&ids(&["google"])).unwrap();
        assert_eq!(cheap, "gemini-3.5-flash-lite", "cheapest current model");
        assert_eq!(strong, "gemini-4-carbon", "current flagship");
    }

    #[test]
    fn candidates_lead_with_the_derived_primaries() {
        // The fallback lists must begin with exactly what derive_tiers
        // picks — the engine matches a failed model against index 0.
        for authed in [
            ids(&["chatgpt", "anthropic"]),
            ids(&["zai"]),
            ids(&["google"]),
            ids(&["chatgpt", "anthropic", "zai", "google"]),
        ] {
            let (cheap, strong) = derive_tiers(&authed).unwrap();
            let candidates = derive_tier_candidates(&authed).unwrap();
            assert_eq!(candidates.cheap[0].name, cheap, "{authed:?}");
            assert_eq!(candidates.strong[0].name, strong, "{authed:?}");
        }
    }

    #[test]
    fn strong_candidates_cross_providers_after_the_primary() {
        // The dead-token scenario: opus is the strong primary, and a
        // signed-in ChatGPT plan must offer strong alternates on a
        // DIFFERENT provider for the engine's auth fallback.
        let candidates = derive_tier_candidates(&ids(&["chatgpt", "anthropic"])).unwrap();
        assert_eq!(candidates.strong[0].name, "claude-opus-5-6");
        let alt_providers: Vec<String> = candidates.strong[1..]
            .iter()
            .map(|m| m.provider.clone())
            .collect();
        assert!(
            alt_providers.iter().any(|p| p == "chatgpt"),
            "a chatgpt strong alternate must follow the anthropic primary: {:?}",
            candidates.strong
        );
        // Every candidate is Strong-tier and reachable.
        for m in &candidates.strong {
            assert_eq!(m.tier, Tier::Strong, "{}", m.name);
            assert!(["chatgpt", "anthropic"].contains(&m.provider.as_str()));
        }
    }

    #[test]
    fn candidates_have_no_duplicates() {
        let candidates =
            derive_tier_candidates(&ids(&["chatgpt", "anthropic", "zai", "google"])).unwrap();
        for list in [&candidates.cheap, &candidates.strong] {
            let mut seen = std::collections::HashSet::new();
            for m in list {
                assert!(seen.insert(&m.name), "duplicate candidate {}", m.name);
            }
        }
    }

    #[test]
    fn an_openai_key_starts_on_sol_for_both_tiers() {
        // Terra and Luna are cheaper and listed, but an API key user was not
        // moved to them (`auto = false`).
        let (cheap, strong) = derive_tiers(&ids(&["openai-compat"])).unwrap();
        assert_eq!(
            (cheap.as_str(), strong.as_str()),
            ("gpt-6.2-sol", "gpt-6.2-sol")
        );
    }

    #[test]
    fn a_model_two_providers_serve_counts_once_and_falls_back() {
        // The plan pays first; the API key takes over when it is refused.
        let candidates = derive_tier_candidates(&ids(&["chatgpt", "openai-compat"])).unwrap();
        assert_eq!(candidates.strong[0].name, "gpt-6.3-astra");
        assert_eq!(candidates.strong[0].provider, "chatgpt");
        let next = candidates.strong.iter().find(|m| m.provider != "chatgpt");
        assert_eq!(next.unwrap().name, "gpt-6.2-sol");
    }

    #[test]
    fn older_and_gated_models_are_never_automatic() {
        let every: Vec<String> = catalog().iter().map(|m| m.provider.clone()).collect();
        let candidates = derive_tier_candidates(&every).unwrap();
        for m in candidates.cheap.iter().chain(&candidates.strong) {
            assert!(m.auto, "{}", m.name);
        }
    }
}
