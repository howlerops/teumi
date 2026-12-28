//! R2 - the model catalog: context windows, output limits, approximate $/1M
//! pricing and a cheap/strong tier per model.
//!
//! The built-in list is `catalog.toml`, compiled in and parsed once. Models
//! a signed-in provider lists that the file does not know are added while
//! Teumi runs (see [`crate::live`]); [`lookup`] and [`all`] see both,
//! [`catalog`] only the built-in ones. Automatic choices are made from the
//! built-in rows alone. Prices serve pre-flight estimates and the cost
//! table; they are **not** billing data.

use serde::{Deserialize, Serialize};
use std::sync::{OnceLock, RwLock};

/// See the file's head for the fields and what order means in it.
const CATALOG_TOML: &str = include_str!("catalog.toml");

/// One model in the catalog. Pricing is approximate, see [`catalog`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Canonical model name as sent to the provider, e.g. "claude-haiku-4-5".
    pub name: String,
    /// Provider id, e.g. "anthropic" | "chatgpt" | "openai-compat" |
    /// "google" | "deepseek" | "zai" | "ollama" (full set in the tests).
    pub provider: String,
    /// Advertised context window in tokens.
    pub context_window: u64,
    /// Approximate USD per 1M input tokens (0 for local models).
    pub input_per_m: f64,
    /// Approximate USD per 1M output tokens (0 for local models).
    pub output_per_m: f64,
    /// Routing tier: cheap models do mechanical work, strong ones do judgment.
    pub tier: Tier,
    /// The provider's output limit per response in tokens, thinking
    /// included. `None` keeps the engine's default cap.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// How much of the window a conversation may fill before it is
    /// compacted, unless the user set `max_input_tokens`. `None` keeps the
    /// engine's own cap.
    #[serde(default)]
    pub input_cap: Option<u64>,
    /// Whether automatic choices (tiers, a provider's default, the pair
    /// partner) may land on it. A model picked by name always works.
    #[serde(default = "yes")]
    pub auto: bool,
    /// The day (UTC, `YYYY-MM-DD`) the provider takes it away; the row is
    /// gone from that day on.
    #[serde(default)]
    pub until: Option<String>,
    /// `false` when a provider listed the model without a price, so
    /// `input_per_m` and `output_per_m` say nothing.
    #[serde(default = "yes")]
    pub priced: bool,
}

fn yes() -> bool {
    true
}

/// Routing tier of a model. Invalid tier strings in the embedded TOML are a
/// parse error caught by [`catalog`]'s startup check, so the enum is always
/// valid at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Cheap,
    Strong,
}

impl Tier {
    /// Machine-readable tier name (used in routing `reason` strings).
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Cheap => "cheap",
            Tier::Strong => "strong",
        }
    }
}

#[derive(Deserialize)]
struct CatalogFile {
    #[serde(default)]
    models: Vec<ModelInfo>,
}

static CATALOG: OnceLock<Vec<ModelInfo>> = OnceLock::new();

/// The rows still offered on `today` (`YYYY-MM-DD`).
fn parse_catalog(today: &str) -> Vec<ModelInfo> {
    match toml::from_str::<CatalogFile>(CATALOG_TOML) {
        Ok(file) => file
            .models
            .into_iter()
            .filter(|m| m.offered_on(today))
            .collect(),
        Err(error) => {
            // The catalog is compiled in, so a parse failure is a bug rather
            // than a runtime condition. Fail soft (empty catalog, lookups
            // return None) and say so loudly; never panic in library code.
            tracing::error!(%error, "embedded model catalog failed to parse; model lookup disabled");
            Vec::new()
        }
    }
}

/// The built-in models (parsed once, then shared) in the file's order. Use
/// [`lookup`] for one model by name and [`all`] for a list to choose from.
pub fn catalog() -> &'static [ModelInfo] {
    CATALOG.get_or_init(|| parse_catalog(&today()))
}

fn today() -> String {
    teumi_types::Timestamp::now().format("%Y-%m-%d")
}

/// Models that signed-in providers list and `catalog.toml` does not.
static LIVE: RwLock<Vec<&'static ModelInfo>> = RwLock::new(Vec::new());

/// The providers this process has a key or sign-in for.
static SERVING: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Says which providers built. A model two providers serve (OpenAI's, by a
/// ChatGPT sign-in and by an API key) then belongs to the one that can run
/// it, see [`lookup`].
pub fn set_serving(providers: &[String]) {
    *SERVING.write().unwrap_or_else(|e| e.into_inner()) = providers.to_vec();
}

/// Whether `provider` is one of [`set_serving`]'s.
pub fn serves(provider: &str) -> bool {
    let serving = SERVING.read().unwrap_or_else(|e| e.into_inner());
    serving.iter().any(|p| p == provider)
}

/// Replaces the live rows. A row whose provider and name the built-in
/// catalog has is dropped: the file's limits and prices were checked by hand.
/// The rows are never freed (every caller holds `&'static`), which is a few
/// hundred kilobytes at most because an unchanged row is kept as it is.
pub fn set_live(rows: Vec<ModelInfo>) {
    let mut live = LIVE.write().unwrap_or_else(|e| e.into_inner());
    let known = |m: &ModelInfo| {
        catalog()
            .iter()
            .any(|c| c.name == m.name && c.provider == m.provider)
    };
    let today = today();
    let next = rows
        .into_iter()
        .filter(|m| m.offered_on(&today) && !known(m))
        .map(|m| match live.iter().find(|old| ***old == m) {
            Some(old) => *old,
            None => &*Box::leak(Box::new(m)),
        })
        .collect();
    *live = next;
}

/// The built-in models, then the live ones.
pub fn all() -> Vec<&'static ModelInfo> {
    let live = LIVE.read().unwrap_or_else(|e| e.into_inner());
    catalog().iter().chain(live.iter().copied()).collect()
}

/// Look up one model by its exact name, e.g. `lookup("claude-haiku-5-5")`.
/// Of two providers with that name, the first in the catalog that is signed
/// in ([`set_serving`]), else the first. `None` for a model nobody lists.
pub fn lookup(name: &str) -> Option<&'static ModelInfo> {
    pick(name, &all(), serves)
}

fn pick(
    name: &str,
    rows: &[&'static ModelInfo],
    serving: impl Fn(&str) -> bool,
) -> Option<&'static ModelInfo> {
    let mut named = rows.iter().copied().filter(|m| m.name == name);
    let first = named.next()?;
    if serving(&first.provider) {
        return Some(first);
    }
    Some(named.find(|m| serving(&m.provider)).unwrap_or(first))
}

/// The model a provider starts on when none was chosen: its first automatic
/// strong one, else its first automatic one.
pub fn default_model(provider: &str) -> Option<&'static ModelInfo> {
    let own = || {
        catalog()
            .iter()
            .filter(|m| m.auto && m.provider == provider)
    };
    own()
        .find(|m| m.tier == Tier::Strong)
        .or_else(|| own().next())
}

/// The most output tokens a turn asks for, thinking included.
pub const MAX_OUTPUT_ASK: u32 = 64_000;

impl ModelInfo {
    fn offered_on(&self, day: &str) -> bool {
        self.until.as_deref().is_none_or(|until| day < until)
    }

    /// `(input, output)` in USD per 1M tokens, `None` when nobody stated one.
    pub fn price(&self) -> Option<(f64, f64)> {
        self.priced.then_some((self.input_per_m, self.output_per_m))
    }

    /// How much output to ask for: the model's own limit, but no more than
    /// [`MAX_OUTPUT_ASK`] and an eighth of the window, which leaves the room
    /// for the conversation that compaction counts on. `None` without a
    /// stated limit, and on OpenRouter, which wants the whole amount covered
    /// by credit before it answers.
    pub fn output_ask(&self) -> Option<u32> {
        let limit = self.max_output_tokens?;
        let share = u32::try_from(self.context_window / 8).unwrap_or(u32::MAX);
        (self.provider != "openrouter").then_some(limit.min(MAX_OUTPUT_ASK).min(share))
    }

    /// Estimated USD cost for the given token counts at this model's
    /// approximate rates. Exact for round inputs (e.g. 1M tokens at $3/M is
    /// exactly 3.0); an estimate everywhere else — never billing data.
    pub fn cost_usd(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        (input_tokens as f64 / 1_000_000.0) * self.input_per_m
            + (output_tokens as f64 / 1_000_000.0) * self.output_per_m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOWED_PROVIDERS: [&str; 12] = [
        "anthropic",
        "openai-compat",
        "google",
        "deepseek",
        "ollama",
        "zai",
        "groq",
        "cerebras",
        "mistral",
        "nvidia",
        "openrouter",
        "chatgpt",
    ];

    #[test]
    fn lookup_known_model() {
        let m = lookup("claude-opus-5-5").expect("opus should be in catalog");
        assert_eq!(m.provider, "anthropic");
        assert_eq!(m.tier, Tier::Strong);
        assert_eq!(m.context_window, 1_000_000);
    }

    #[test]
    fn lookup_unknown_model_is_none() {
        assert!(lookup("gpt-99-turbo").is_none());
        assert!(lookup("").is_none());
    }

    #[test]
    fn cost_math_is_exact() {
        let m = ModelInfo {
            name: "test-model".into(),
            provider: "openai".into(),
            context_window: 128_000,
            input_per_m: 3.0,
            output_per_m: 15.0,
            tier: Tier::Strong,
            max_output_tokens: None,
            input_cap: None,
            auto: true,
            until: None,
            priced: true,
        };
        assert_eq!(m.cost_usd(0, 0), 0.0);
        assert_eq!(m.cost_usd(1_000_000, 0), 3.0);
        assert_eq!(m.cost_usd(0, 1_000_000), 15.0);
        assert_eq!(m.cost_usd(1_000_000, 1_000_000), 18.0);
        assert_eq!(m.cost_usd(500_000, 2_000_000), 31.5);
    }

    #[test]
    fn catalog_cost_matches_published_rate() {
        // platform.claude.com pricing page (2026-11): opus-5-5 $4/$20.
        let opus = lookup("claude-opus-5-5").expect("in catalog");
        assert_eq!(opus.cost_usd(1_000_000, 0), 4.0);
        assert_eq!(opus.cost_usd(0, 1_000_000), 20.0);
    }

    #[test]
    fn catalog_has_at_least_twelve_valid_entries() {
        let cat = catalog();
        assert!(cat.len() >= 12, "catalog has only {} models", cat.len());
        for m in cat {
            assert!(
                ALLOWED_PROVIDERS.contains(&m.provider.as_str()),
                "provider `{}` not in allowed set",
                m.provider
            );
            assert!(m.context_window > 0, "zero context window for {}", m.name);
            assert!(m.input_per_m >= 0.0, "negative input price for {}", m.name);
            assert!(
                m.output_per_m >= 0.0,
                "negative output price for {}",
                m.name
            );
            assert!(matches!(m.tier, Tier::Cheap | Tier::Strong));
        }
        let mut keys: Vec<(&str, &str)> = cat
            .iter()
            .map(|m| (m.name.as_str(), m.provider.as_str()))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), cat.len(), "a provider lists a name once");
    }

    #[test]
    fn every_required_model_is_present() {
        for name in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-fable-5-1",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-5.6-cyber",
            "gemini-4-carbon",
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
            "deepseek-flash",
            "deepseek-v4-pro",
            "mistral-large-latest",
            "moonshotai/kimi-k3.1-pro",
            "llama-3.3-70b",
            "glm-5.4",
            "glm-5.3",
            "glm-5.2",
            "glm-5.3-flash",
            "glm-5.3-flashx",
        ] {
            assert!(lookup(name).is_some(), "missing {name}");
        }
    }

    #[test]
    fn glm_flagship_entries_are_zai_strong_with_documented_window_and_price() {
        // docs.z.ai (2026-10): glm-5.3 and glm-5.2, 1M context, $1.40/$4.40
        // per 1M (cached input $0.26 — not a catalog field).
        // glm-5.4 (2026-12) launched at the same rates.
        for name in ["glm-5.4", "glm-5.3", "glm-5.2"] {
            let m = lookup(name).unwrap_or_else(|| panic!("{name} should be in catalog"));
            assert_eq!(m.provider, "zai");
            assert_eq!(m.tier, Tier::Strong, "{name} is flagship → strong");
            assert_eq!(m.context_window, 1_000_000, "{name} documented window");
            assert_eq!(m.input_per_m, 1.40, "{name} documented input rate");
            assert_eq!(m.output_per_m, 4.40, "{name} documented output rate");
        }
        let glm = lookup("glm-5.3").expect("in catalog");
        assert_eq!(glm.cost_usd(1_000_000, 0), 1.40);
        assert_eq!(glm.cost_usd(0, 1_000_000), 4.40);
    }

    #[test]
    fn glm_flash_entries_are_zai_cheap_with_documented_window_and_price() {
        // docs.z.ai (2026-10): glm-5.3-flash $0.15/$0.50, glm-5.3-flashx
        // $0.37/$1.25; both 1M context. Flash is the cheap everyday tier.
        let flash = lookup("glm-5.3-flash").expect("in catalog");
        assert_eq!(flash.provider, "zai");
        assert_eq!(flash.tier, Tier::Cheap);
        assert_eq!(flash.context_window, 1_000_000);
        assert_eq!(flash.input_per_m, 0.15);
        assert_eq!(flash.output_per_m, 0.50);

        let flashx = lookup("glm-5.3-flashx").expect("in catalog");
        assert_eq!(flashx.provider, "zai");
        assert_eq!(flashx.tier, Tier::Cheap);
        assert_eq!(flashx.context_window, 1_000_000);
        assert_eq!(flashx.input_per_m, 0.37);
        assert_eq!(flashx.output_per_m, 1.25);
    }

    #[test]
    fn anthropic_entries_match_published_windows_and_rates() {
        // platform.claude.com (2026-12-15): fable-5-2 $8/$40, 1M; haiku-5-5
        // $0.10/$0.50 with a 1M window (not 200K); haiku-4-5 200K, $1/$5.
        let fable = lookup("claude-fable-5-2").expect("in catalog");
        assert_eq!(fable.provider, "anthropic");
        assert_eq!(fable.tier, Tier::Strong);
        assert_eq!(fable.context_window, 1_000_000);
        assert_eq!(fable.cost_usd(1_000_000, 1_000_000), 48.0);

        let haiku = lookup("claude-haiku-5-5").expect("in catalog");
        assert_eq!(haiku.context_window, 1_000_000);
        assert_eq!(haiku.tier, Tier::Cheap);

        let old_haiku = lookup("claude-haiku-4-5").expect("in catalog");
        assert_eq!(old_haiku.context_window, 200_000);
        assert_eq!(old_haiku.cost_usd(1_000_000, 1_000_000), 6.0);
    }

    #[test]
    fn chatgpt_lineup_leads_with_the_recommended_models() {
        // The CLI default for a provider is its first strong entry, and
        // subscription ties resolve by catalog order: gpt-6.3-astra is the
        // recommended demanding-work model, gpt-6.1-terra the fast one.
        let chatgpt: Vec<&ModelInfo> = catalog()
            .iter()
            .filter(|m| m.provider == "chatgpt")
            .collect();
        let first_strong = chatgpt.iter().find(|m| m.tier == Tier::Strong).unwrap();
        let first_cheap = chatgpt.iter().find(|m| m.tier == Tier::Cheap).unwrap();
        assert_eq!(first_strong.name, "gpt-6.3-astra");
        assert_eq!(first_cheap.name, "gpt-6.1-terra");
        for m in &chatgpt {
            assert_eq!(
                m.cost_usd(1_000_000, 1_000_000),
                0.0,
                "{} is plan-billed",
                m.name
            );
        }
        // Gone for a ChatGPT sign-in; an API key still buys them.
        for gone in ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.5"] {
            assert!(chatgpt.iter().all(|m| m.name != gone), "{gone}");
            assert_eq!(lookup(gone).unwrap().provider, "openai-compat");
        }
    }

    #[test]
    fn retired_model_names_are_gone() {
        // Each of these 404s or errors at its provider today.
        for name in [
            "deepseek-chat",
            "deepseek-reasoner",
            "llama-3.1-8b-instant",
            "llama-3.3-70b-versatile",
            "qwen-3-32b",
            "openai/gpt-4.1-mini",
            "gemini-4-argon",
            "gpt-5-mini",
        ] {
            assert!(lookup(name).is_none(), "{name} is retired");
        }
    }

    #[test]
    fn deepseek_entries_use_the_current_names_and_rates() {
        // api-docs.deepseek.com (2026-12-15), peak-hour rates.
        let flash = lookup("deepseek-flash").expect("in catalog");
        assert_eq!(
            (flash.provider.as_str(), flash.tier),
            ("deepseek", Tier::Cheap)
        );
        assert_eq!(flash.context_window, 1_000_000);
        let pro = lookup("deepseek-v4-pro").expect("in catalog");
        assert_eq!(
            (pro.provider.as_str(), pro.tier),
            ("deepseek", Tier::Strong)
        );
        assert_eq!(pro.input_per_m, 1.32);
        assert_eq!(pro.output_per_m, 3.96);
    }

    #[test]
    fn local_ollama_model_is_free() {
        let llama = lookup("llama-3.3-70b").expect("in catalog");
        assert_eq!(llama.provider, "ollama");
        assert_eq!(llama.cost_usd(10_000_000, 10_000_000), 0.0);
    }

    #[test]
    fn a_name_two_providers_serve_belongs_to_the_signed_in_one() {
        let rows: Vec<&'static ModelInfo> = catalog().iter().collect();
        let served_by = |providers: &'static [&'static str]| {
            pick("gpt-6.3-astra", &rows, |p| providers.contains(&p))
                .unwrap()
                .provider
                .as_str()
        };
        assert_eq!(served_by(&[]), "chatgpt", "the catalog's first");
        assert_eq!(served_by(&["openai-compat"]), "openai-compat");
        assert_eq!(served_by(&["openai-compat", "chatgpt"]), "chatgpt");
    }

    #[test]
    fn a_row_ends_on_its_day() {
        let free = "z-ai/glm-5.3:free";
        let on = |day: &str| parse_catalog(day).iter().any(|m| m.name == free);
        assert!(on("2027-01-06"));
        assert!(!on("2027-01-07"), "OpenRouter's last day for it");
    }

    #[test]
    fn each_provider_starts_on_a_model_that_is_automatic() {
        for (provider, model) in [
            ("anthropic", "claude-opus-5-6"),
            ("chatgpt", "gpt-6.3-astra"),
            ("openai-compat", "gpt-6.2-sol"),
            ("google", "gemini-4-carbon"),
            ("zai", "glm-5.4"),
            ("mistral", "mistral-small-latest"),
            ("nvidia", "moonshotai/kimi-k3.1-pro"),
        ] {
            assert_eq!(default_model(provider).unwrap().name, model);
        }
        assert!(default_model("no-such-provider").is_none());
    }

    #[test]
    fn a_turn_asks_for_a_share_of_the_window_at_most() {
        let ask = |name: &str| lookup(name).unwrap().output_ask();
        assert_eq!(ask("claude-opus-5-6"), Some(64_000));
        assert_eq!(ask("claude-haiku-4-5"), Some(25_000), "of a 200k window");
        assert_eq!(ask("gemini-4-carbon"), Some(64_000));
        assert_eq!(ask("mistral-small-latest"), None, "no stated limit");
    }

    #[test]
    fn output_limits_fit_the_window() {
        for m in catalog() {
            let limit = u64::from(m.max_output_tokens.unwrap_or(0));
            assert!(limit < m.context_window, "{}", m.name);
        }
    }
}
