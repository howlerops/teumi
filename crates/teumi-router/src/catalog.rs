//! R2 — embedded model catalog: context windows, approximate $/1M pricing,
//! and a cheap/strong tier per model.
//!
//! The catalog lives in a compiled-in TOML string and is parsed once into a
//! static slice. It exists for pre-flight cost estimates, overflow
//! escalation in the [`crate::selector`], and the CLI's cost table — it is
//! **not** billing data.

use serde::Deserialize;
use std::sync::OnceLock;

/// Approximate pricing/context data, reviewed quarterly (last: 2026-12).
/// Deliberately a plain string: zero runtime I/O, works offline.
const CATALOG_TOML: &str = r#"
# Teumi model catalog — APPROXIMATE pricing, reviewed quarterly (last: 2026-12).
# Fields: name, provider, context_window (tokens), input_per_m / output_per_m
# (USD per 1M tokens; 0 for local models), tier ("cheap" | "strong"),
# max_output_tokens (optional; output cap per response, default 8192).
#
# Ordering matters: auto tier derivation (auto_tiers.rs) breaks price ties by
# catalog order, and the CLI's per-provider default is the first strong entry.
# List each provider's recommended models first.

# Anthropic lineup, from platform.claude.com models overview + pricing
# (reviewed 2026-12-15). Claude 4.6+ models carry a 1M window at standard
# pricing (haiku-5-5 price-tiers at the 100k prompt boundary: $0.50/$2.50
# beyond it). fable-5-2 ($8/$40) and fable-5-1 ($10/$50) sit above the
# auto-tier price ceiling, so they are only used when picked explicitly.
[[models]]
name = "claude-opus-5-5"
provider = "anthropic"
context_window = 1_000_000
input_per_m = 4.0
output_per_m = 20.0
tier = "strong"

[[models]]
name = "claude-sonnet-5-5"
provider = "anthropic"
context_window = 1_000_000
input_per_m = 2.0
output_per_m = 10.0
tier = "strong"

[[models]]
name = "claude-haiku-5-5"
provider = "anthropic"
context_window = 1_000_000
input_per_m = 0.10
output_per_m = 0.50
tier = "cheap"

[[models]]
name = "claude-fable-5-2"
provider = "anthropic"
context_window = 1_000_000
input_per_m = 8.0
output_per_m = 40.0
tier = "strong"

[[models]]
name = "claude-fable-5-1"
provider = "anthropic"
context_window = 1_000_000
input_per_m = 10.0
output_per_m = 50.0
tier = "strong"  # previous Fable; still served, superseded by fable-5-2

[[models]]
name = "claude-haiku-4-5"
provider = "anthropic"
context_window = 200_000
input_per_m = 1.0
output_per_m = 5.0
tier = "cheap"   # previous Haiku; still served

# ChatGPT subscription models (OAuth sign-in, plan-billed: 0/0 pricing).
# The lineup is whatever /backend-api/codex/models returns for the signed
# in account; other names 400 with "model is not supported when using
# Codex with a ChatGPT account". Names and windows from the Codex models
# page (reviewed 2026-12-15): gpt-6.3-astra is recommended for demanding
# work, gpt-6.2-sol for everyday work. gpt-5.6-sol/terra left the Codex
# picker on 2026-12-02 (auto-switched to gpt-6.2-sol/gpt-6.1-terra from
# 2026-12-23), so they are no longer listed. Windows the page does not
# state (gpt-6-astra, gpt-6.1-terra, gpt-6-luna) are conservative.
[[models]]
name = "gpt-6.3-astra"
provider = "chatgpt"
context_window = 272_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"

[[models]]
name = "gpt-6.2-sol"
provider = "chatgpt"
context_window = 500_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"

[[models]]
name = "gpt-6.2-astra"
provider = "chatgpt"
context_window = 272_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"

[[models]]
name = "gpt-6.1-sol"
provider = "chatgpt"
context_window = 500_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"

[[models]]
name = "gpt-6-astra"
provider = "chatgpt"
context_window = 272_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"

[[models]]
name = "gpt-6.1-terra"
provider = "chatgpt"
context_window = 272_000
input_per_m = 0.0
output_per_m = 0.0
tier = "cheap"

[[models]]
name = "gpt-6-luna"
provider = "chatgpt"
context_window = 272_000
input_per_m = 0.0
output_per_m = 0.0
tier = "cheap"

# OpenAI API-key lineup on api.openai.com, reached through the openai-compat
# provider (OPENAI_API_KEY) — no factory arm ever builds a provider
# registered as "openai", so catalog entries must not use that id. Rates
# from the OpenAI API pricing page (reviewed 2026-12-15; short-context
# rates, prompts over 272K input cost more). Names are unique catalog-wide,
# so the gpt-6.3-astra / gpt-6.2-sol / gpt-6.1-terra / gpt-6-luna flagships
# belong to the chatgpt entries above; with an OPENAI_API_KEY they still
# work via `--provider openai-compat --model gpt-6.3-astra` (forced
# provider). gpt-6-sol and gpt-5.6-cyber are API-only names.
[[models]]
name = "gpt-6-sol"
provider = "openai-compat"
context_window = 400_000
input_per_m = 2.0
output_per_m = 10.0
tier = "strong"

[[models]]
name = "gpt-5.6-cyber"
provider = "openai-compat"
context_window = 400_000
input_per_m = 12.5
output_per_m = 75.0
tier = "strong"  # specialized; price not on the 2026-12 pricing page

# Google Gemini (AI Studio, GEMINI_API_KEY), from ai.google.dev models and
# pricing pages (reviewed 2026-12-15). gemini-4-argon is the flagship (no
# free tier). gemini-3.8-flash is $0.75/$3.75 until 2026-12-31; the entry
# carries the $1.50/$7.50 list price that applies from 2027-01-01.
# gemini-2.5-* are still served "until further notice" but only to
# projects that already used them, so they are kept last.
[[models]]
name = "gemini-4-argon"
provider = "google"
context_window = 1_048_576
input_per_m = 4.0
output_per_m = 20.0
tier = "strong"

[[models]]
name = "gemini-3.5-flash-lite"
provider = "google"
context_window = 1_048_576
input_per_m = 0.30
output_per_m = 2.50
tier = "cheap"   # AI Studio free tier

[[models]]
name = "gemini-3.8-flash"
provider = "google"
context_window = 1_048_576
input_per_m = 1.50
output_per_m = 7.50
tier = "cheap"   # AI Studio free tier

[[models]]
name = "gemini-2.5-pro"
provider = "google"
context_window = 1_000_000
input_per_m = 1.25
output_per_m = 10.0
tier = "strong"  # legacy: existing users only

[[models]]
name = "gemini-2.5-flash"
provider = "google"
context_window = 1_000_000
input_per_m = 0.30
output_per_m = 2.50
tier = "cheap"   # legacy: existing users only

# DeepSeek, from api-docs.deepseek.com pricing (reviewed 2026-12-15). The
# old deepseek-chat / deepseek-reasoner names were discontinued on
# 2026-07-24. Peak-hour rates; off-peak is half price.
[[models]]
name = "deepseek-flash"
provider = "deepseek"
context_window = 1_000_000
input_per_m = 0.30
output_per_m = 1.20
tier = "cheap"

[[models]]
name = "deepseek-v4-pro"
provider = "deepseek"
context_window = 1_000_000
input_per_m = 1.32
output_per_m = 3.96
tier = "strong"

# Z.ai (Zhipu GLM) — model ids, 1M context windows and $/1M rates from
# docs.z.ai (pricing + model guide pages), reviewed 2026-12-15. Pricing is
# pay-as-you-go USD; Coding Plan subscribers pay subscription credits instead.
# Flagship = strong (agentic/coding), Flash/FlashX = cheap everyday tiers.
# glm-5.4 is the newest flagship (same rates as glm-5.3, adds image input).

[[models]]
name = "glm-5.4"
provider = "zai"
context_window = 1_000_000
input_per_m = 1.40
output_per_m = 4.40
tier = "strong"

[[models]]
name = "glm-5.3"
provider = "zai"
context_window = 1_000_000
input_per_m = 1.40
output_per_m = 4.40
tier = "strong"

[[models]]
name = "glm-5.2"
provider = "zai"
context_window = 1_000_000
input_per_m = 1.40
output_per_m = 4.40
tier = "strong"

[[models]]
name = "glm-5.3-flash"
provider = "zai"
context_window = 1_000_000
input_per_m = 0.15
output_per_m = 0.50
tier = "cheap"

[[models]]
name = "glm-5.3-flashx"
provider = "zai"
context_window = 1_000_000
input_per_m = 0.37
output_per_m = 1.25
tier = "cheap"

[[models]]
name = "glm-4.7-flash"
provider = "zai"
context_window = 200000
input_per_m = 0.0
output_per_m = 0.0
tier = "cheap"   # free tier, verified live 2026-10-31

[[models]]
name = "glm-4.5-flash"
provider = "zai"
context_window = 128000
input_per_m = 0.0
output_per_m = 0.0
tier = "cheap"   # free tier

# Free and trial tiers on OpenAI-compatible hosts, each checked against the
# host's own docs (2026-12-15). Groq shut down its Llama 3.x models for
# free and developer accounts on 2026-08-16; Cerebras retired qwen-3-32b on
# 2026-02-16; GitHub Models was retired by GitHub on 2026-07-30 and is no
# longer a teumi provider. Groq: 10 req/min, 100 req/day on the free plan.
[[models]]
name = "openai/gpt-oss-20b"
provider = "groq"
context_window = 131_072
input_per_m = 0.0
output_per_m = 0.0
tier = "cheap"   # Groq free tier

[[models]]
name = "openai/gpt-oss-120b"
provider = "groq"
context_window = 131_072
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"  # Groq free tier; strongest free production model there

[[models]]
name = "gpt-oss-120b"
provider = "cerebras"
context_window = 65_536
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"  # Cerebras trial credits (no standing free tier since 2026-07); 65K window on trial, 131K paid

[[models]]
name = "mistral-small-latest"
provider = "mistral"
context_window = 256_000
input_per_m = 0.15
output_per_m = 0.60
tier = "cheap"   # Mistral Small 4; Mistral's free mode no longer covers the API

[[models]]
name = "z-ai/glm-5.3:free"
provider = "openrouter"
context_window = 1_000_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"  # OpenRouter :free (50 req/day without bought credits)

[[models]]
name = "moonshotai/kimi-k3"
provider = "nvidia"
context_window = 1_000_000
input_per_m = 0.0
output_per_m = 0.0
tier = "strong"  # NVIDIA NIM free trial endpoint

[[models]]
name = "llama-3.3-70b"
provider = "ollama"
context_window = 128_000
input_per_m = 0.0
output_per_m = 0.0
tier = "cheap"
"#;

/// One model in the catalog. Pricing is approximate — see [`catalog`].
#[derive(Clone, Debug, PartialEq, Deserialize)]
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
    /// Output-token limit per response, when the entry lists one. `None`
    /// (no entry lists one yet) keeps the engine's default cap.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
}

/// Routing tier of a model. Invalid tier strings in the embedded TOML are a
/// parse error caught by [`catalog`]'s startup check, so the enum is always
/// valid at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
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

fn parse_catalog() -> Vec<ModelInfo> {
    match toml::from_str::<CatalogFile>(CATALOG_TOML) {
        Ok(file) => file.models,
        Err(error) => {
            // The catalog is compiled in, so a parse failure is a bug rather
            // than a runtime condition. Fail soft (empty catalog, lookups
            // return None) and say so loudly; never panic in library code.
            tracing::error!(%error, "embedded model catalog failed to parse; model lookup disabled");
            Vec::new()
        }
    }
}

/// Approximate pricing, reviewed quarterly. Returns the whole static catalog
/// (parsed once, then shared). Order is the TOML order; callers that need a
/// specific model should use [`lookup`].
pub fn catalog() -> &'static [ModelInfo] {
    CATALOG.get_or_init(parse_catalog)
}

/// Look up one model by canonical name, e.g. `lookup("claude-haiku-4-5")`.
/// Returns `None` for unknown models (and for an empty catalog if the
/// embedded TOML ever failed to parse — see [`catalog`]).
pub fn lookup(name: &str) -> Option<&'static ModelInfo> {
    catalog().iter().find(|m| m.name == name)
}

impl ModelInfo {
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
        let mut names: Vec<&str> = cat.iter().map(|m| m.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), cat.len(), "model names must be unique");
    }

    #[test]
    fn every_required_model_is_present() {
        for name in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-fable-5-1",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-5.6-cyber",
            "gemini-4-argon",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
            "deepseek-flash",
            "deepseek-v4-pro",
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
        // Removed from the Codex picker on 2026-12-02.
        assert!(lookup("gpt-5.6-sol").is_none());
        assert!(lookup("gpt-5.6-terra").is_none());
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
}
