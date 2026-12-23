//! Pair mode: a strong lead model works the task and hands broad or long
//! work to a cheaper partner model through `delegate` (Perplexity,
//! "Collaboration beats routing", 2026-12). This module only picks the two
//! models; the CLI wires them into the engine.
//!
//! The partner is chosen from the models the user's signed-in providers
//! can reach:
//! - a cheap-tier model that is not the lead, not a local model, and has a
//!   window of at least [`MIN_PARTNER_WINDOW`] tokens (the partner gets a
//!   long brief and runs its own tool loop);
//! - at most a third of the lead's input price when the lead has a price
//!   (subscription and free-tier models have none, so any partner passes);
//! - in [`PARTNER_PREFERENCE`] order first (models known to do agentic tool
//!   work well), then the cheapest of the rest.
//!
//! A cheap lead with a strong partner does worse than either alone (the
//! post's reverse pairing), so the lead must be a strong-tier model.

use crate::catalog::{catalog, lookup, ModelInfo, Tier};

/// Name of the built-in agent the lead hands work to.
pub const PARTNER_AGENT: &str = "partner";

/// Model turns the partner may take per hand-off, by default.
pub const DEFAULT_PARTNER_MAX_TURNS: u32 = 80;

/// Token budget per hand-off, by default, in price-weighted tokens (cache
/// reads count a tenth, output five times; see
/// `teumi_core::budget::cost_weighted_tokens`). A partner that reaches it
/// pauses and asks the lead whether to keep going.
pub const DEFAULT_PARTNER_BUDGET_TOKENS: u64 = 1_000_000;

/// Smallest context window a partner may have, in tokens.
pub const MIN_PARTNER_WINDOW: u64 = 100_000;

/// The partner's price must be at most this fraction of the lead's.
pub const MAX_PARTNER_PRICE_RATIO: f64 = 1.0 / 3.0;

/// Cheap models tried first, best first. Others follow by price. Models the
/// catalog marks `auto = false` are never picked here.
pub const PARTNER_PREFERENCE: [&str; 7] = [
    "deepseek-flash",
    "claude-haiku-5-5",
    "gemini-4-hydrogen",
    "gpt-6.1-terra",
    "glm-5.3-flash",
    "gemini-3.5-flash-lite",
    "mistral-small-latest",
];

/// Providers whose models never serve as an automatic partner.
const NOT_A_PARTNER_PROVIDER: [&str; 2] = ["ollama", "mock"];

/// Whether `model` can lead a pair: a strong-tier catalog model.
pub fn can_lead(model: &str) -> bool {
    lookup(model).is_some_and(|info| info.tier == Tier::Strong)
}

/// The partner for `lead` among models of `authed_providers`, or `None`
/// when no model qualifies (pair mode then stays off).
pub fn pick_partner(lead: &str, authed_providers: &[String]) -> Option<&'static ModelInfo> {
    let lead_info = lookup(lead)?;
    if lead_info.tier != Tier::Strong {
        return None;
    }
    let price_cap =
        (lead_info.input_per_m > 0.0).then_some(lead_info.input_per_m * MAX_PARTNER_PRICE_RATIO);
    let mut fits: Vec<(usize, &'static ModelInfo)> = catalog()
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.auto
                && m.name != lead
                && m.tier == Tier::Cheap
                && authed_providers.contains(&m.provider)
                && !NOT_A_PARTNER_PROVIDER.contains(&m.provider.as_str())
                && m.context_window >= MIN_PARTNER_WINDOW
                && price_cap.is_none_or(|cap| m.input_per_m <= cap)
        })
        .collect();
    let rank = |m: &ModelInfo| {
        PARTNER_PREFERENCE
            .iter()
            .position(|name| *name == m.name)
            .unwrap_or(PARTNER_PREFERENCE.len())
    };
    fits.sort_by(|(ia, a), (ib, b)| {
        rank(a)
            .cmp(&rank(b))
            .then(
                a.input_per_m
                    .partial_cmp(&b.input_per_m)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(ia.cmp(ib))
    });
    fits.first().map(|(_, m)| *m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authed(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn same_provider_partner_for_an_anthropic_lead() {
        let partner = pick_partner("claude-opus-5-6", &authed(&["anthropic"])).unwrap();
        assert_eq!(partner.name, "claude-haiku-5-5");
    }

    #[test]
    fn preferred_partner_wins_across_providers() {
        let partner = pick_partner("claude-opus-5-6", &authed(&["anthropic", "deepseek"])).unwrap();
        assert_eq!(partner.name, "deepseek-flash");
    }

    #[test]
    fn a_cheap_lead_gets_no_partner() {
        assert!(pick_partner("claude-haiku-5-5", &authed(&["anthropic"])).is_none());
        assert!(!can_lead("claude-haiku-5-5"));
        assert!(can_lead("claude-opus-5-6"));
    }

    #[test]
    fn unknown_lead_or_no_cheap_model_means_no_pair() {
        assert!(pick_partner("my-local-model", &authed(&["anthropic"])).is_none());
        // Only local models reachable besides the lead.
        assert!(pick_partner("claude-opus-5-6", &authed(&["ollama"])).is_none());
    }

    #[test]
    fn partner_must_be_much_cheaper_than_a_priced_lead() {
        // gemini-4-hydrogen ($1.50) is over a third of gemini-2.5-pro ($1.25);
        // the flash-lite model at $0.30 is not.
        let partner = pick_partner("gemini-2.5-pro", &authed(&["google"])).unwrap();
        assert!(partner.input_per_m <= 1.25 / 3.0, "{}", partner.name);
    }

    #[test]
    fn a_subscription_lead_takes_any_cheap_partner() {
        let partner = pick_partner("gpt-6.3-astra", &authed(&["chatgpt"])).unwrap();
        assert_eq!(partner.name, "gpt-6.1-terra");
    }
}
