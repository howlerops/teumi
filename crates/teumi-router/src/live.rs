//! Turns a provider's own model list into catalog rows, so a model that came
//! out after this version of Teumi can be picked. No network here: the CLI
//! fetches the lists (`model_refresh.rs` there) and hands the answers over.
//!
//! What a list does not say is filled in with care: a model with no stated
//! price has none (`priced = false`), one with no stated window gets
//! [`ASSUMED_WINDOW`], and none is ever chosen automatically.

use crate::catalog::{catalog, ModelInfo, Tier};
use serde_json::Value;
use teumi_types::model_names;

/// The window of a listed model when neither the provider nor an older model
/// of its family states one.
pub const ASSUMED_WINDOW: u64 = 128_000;

/// Providers whose documentation describes a model list that a key can read.
pub const LISTING_PROVIDERS: [&str; 7] = [
    "anthropic",
    "openai-compat",
    "google",
    "groq",
    "cerebras",
    "mistral",
    "openrouter",
];

/// Words in an id that say the model does not hold a conversation with tools.
const NOT_CHAT: [&str; 20] = [
    "audio",
    "babbage",
    "computer",
    "davinci",
    "deep",
    "embed",
    "embedding",
    "guard",
    "image",
    "live",
    "moderation",
    "ocr",
    "realtime",
    "robotics",
    "safeguard",
    "search",
    "transcribe",
    "tts",
    "voxtral",
    "whisper",
];

/// The rows in `list`, the JSON a provider answered with. Entries that are
/// not chat models with tools, or that the catalog has, are left out.
pub fn rows(provider: &str, list: &Value) -> Vec<ModelInfo> {
    let entries = list
        .get("data")
        .or_else(|| list.get("models"))
        .and_then(Value::as_array);
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| row(provider, entry))
        .filter(|row| {
            !catalog()
                .iter()
                .any(|m| m.provider == row.provider && m.name == row.name)
        })
        .collect()
}

fn row(provider: &str, entry: &Value) -> Option<ModelInfo> {
    let text = |key: &str| entry.get(key).and_then(Value::as_str);
    let number = |key: &str| entry.get(key).and_then(Value::as_u64).filter(|n| *n > 0);
    let has = |key: &str, word: &str| {
        entry
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(word)))
    };
    let name = text("id").or_else(|| text("name"))?;
    let name = name.strip_prefix("models/").unwrap_or(name);
    if !plain_id(name) || !talks(name) {
        return None;
    }
    let (mut window, mut output, mut price, mut until) = (None, None, None, None);
    match provider {
        "anthropic" => {
            window = number("max_input_tokens");
            output = number("max_tokens");
        }
        "openai-compat" => {
            // The list also has fine-tunes, dated snapshots and old bases.
            if !name.starts_with("gpt-") || snapshot(name) || name.contains("instruct") {
                return None;
            }
            until = text("shutdown_date").map(str::to_string);
        }
        "google" => {
            if !name.starts_with("gemini-") || !has("supportedGenerationMethods", "generateContent")
            {
                return None;
            }
            window = number("inputTokenLimit");
            output = number("outputTokenLimit");
        }
        "groq" => {
            if entry.get("active").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            window = number("context_window");
        }
        "mistral" => {
            let can = |what: &str| {
                entry
                    .pointer(&format!("/capabilities/{what}"))
                    .and_then(Value::as_bool)
                    == Some(true)
            };
            if !can("completion_chat") || !can("function_calling") {
                return None;
            }
            window = number("max_context_length");
            until = text("deprecation").map(str::to_string);
        }
        "openrouter" => {
            if !has("supported_parameters", "tools") {
                return None;
            }
            window = number("context_length");
            output = entry
                .pointer("/top_provider/max_completion_tokens")
                .and_then(Value::as_u64);
            // USD per token, as text; a negative one means "it depends".
            let per_m = |key: &str| {
                entry
                    .pointer(&format!("/pricing/{key}"))
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| *v >= 0.0)
                    .map(|v| (v * 1e12).round() / 1e6)
            };
            price = per_m("prompt").zip(per_m("completion"));
            until = text("expiration_date").map(str::to_string);
        }
        _ => {}
    }
    let sibling = sibling(provider, name);
    let tier = sibling.map(|m| m.tier).unwrap_or(match price {
        Some((input, _)) if input < 1.0 => Tier::Cheap,
        _ => Tier::Strong,
    });
    let (input_per_m, output_per_m) = price.unwrap_or_default();
    Some(ModelInfo {
        name: name.to_string(),
        provider: provider.to_string(),
        context_window: window
            .or(sibling.map(|m| m.context_window))
            .unwrap_or(ASSUMED_WINDOW),
        input_per_m,
        output_per_m,
        tier,
        max_output_tokens: output
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0),
        input_cap: sibling.and_then(|m| m.input_cap),
        auto: false,
        // A date, whatever time of day came with it.
        until: until.and_then(|day| day.get(..10).map(str::to_string)),
        priced: price.is_some(),
    })
}

/// An id that is safe to show and to send: a list is outside data.
fn plain_id(name: &str) -> bool {
    (1..=120).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@~".contains(&b))
}

fn talks(name: &str) -> bool {
    !name
        .to_ascii_lowercase()
        .split(['-', '/', '_', ':', '.'])
        .any(|word| NOT_CHAT.contains(&word))
}

/// `gpt-5.4-2026-03-05`: the dated copy of a model that is listed as well.
fn snapshot(name: &str) -> bool {
    name.split('-')
        .any(|part| part.len() == 4 && part.starts_with("20") && part.parse::<u16>().is_ok())
}

/// The newest catalog model of the same family from that provider.
fn sibling(provider: &str, name: &str) -> Option<&'static ModelInfo> {
    let family = model_names::family(name);
    catalog()
        .iter()
        .filter(|m| m.provider == provider && model_names::family(&m.name) == family)
        .max_by(|a, b| model_names::by_version(&a.name, &b.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(provider: &str, list: Value) -> Vec<String> {
        rows(provider, &list).into_iter().map(|m| m.name).collect()
    }

    #[test]
    fn a_new_claude_model_arrives_with_its_limits_and_no_price() {
        let list = json!({"data": [
            {"id": "claude-opus-5-6", "max_input_tokens": 1, "max_tokens": 1},
            {"id": "claude-opus-9", "max_input_tokens": 2_000_000, "max_tokens": 256_000},
        ]});
        let found = rows("anthropic", &list);
        assert_eq!(found.len(), 1, "the catalog's own rows stay as they are");
        let opus = &found[0];
        assert_eq!(opus.name, "claude-opus-9");
        assert_eq!(opus.context_window, 2_000_000);
        assert_eq!(opus.max_output_tokens, Some(256_000));
        assert_eq!(opus.tier, Tier::Strong);
        assert_eq!(opus.price(), None);
        assert!(!opus.auto, "never chosen by itself");
    }

    #[test]
    fn an_openai_list_keeps_only_chat_models() {
        let list = json!({"data": [
            {"id": "gpt-9-terra"},
            {"id": "gpt-9-terra-2027-01-02"},
            {"id": "gpt-image-3"},
            {"id": "gpt-realtime-2"},
            {"id": "gpt-4o-mini-transcribe"},
            {"id": "text-embedding-3-large"},
            {"id": "ft:gpt-5.4:acme::abc"},
            {"id": "gpt-6-luna"},
        ]});
        let found = rows("openai-compat", &list);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "gpt-9-terra");
        // The list has no limits: the family's newest model lends them.
        assert_eq!(found[0].context_window, 1_050_000);
        assert_eq!(found[0].tier, Tier::Cheap);
    }

    #[test]
    fn a_gemini_list_loses_its_prefix_and_what_cannot_chat() {
        let list = json!({"models": [
            {"name": "models/gemini-9-carbon", "inputTokenLimit": 2_097_152,
             "outputTokenLimit": 65_536, "supportedGenerationMethods": ["generateContent"]},
            {"name": "models/gemini-embedding-2", "supportedGenerationMethods": ["embedContent"]},
            {"name": "models/gemini-9-flash-image", "supportedGenerationMethods": ["generateContent"]},
            {"name": "models/veo-4", "supportedGenerationMethods": ["predictLongRunning"]},
        ]});
        assert_eq!(names("google", list), ["gemini-9-carbon"]);
    }

    #[test]
    fn openrouter_prices_are_per_token_text() {
        let list = json!({"data": [
            {"id": "acme/fast-1", "context_length": 200_000,
             "pricing": {"prompt": "0.0000003", "completion": "0.0000012"},
             "top_provider": {"max_completion_tokens": 32_000},
             "supported_parameters": ["tools", "max_tokens"],
             "expiration_date": "2099-01-07"},
            {"id": "acme/router", "context_length": 200_000,
             "pricing": {"prompt": "-1", "completion": "-1"},
             "supported_parameters": ["tools"]},
            {"id": "acme/no-tools", "supported_parameters": ["max_tokens"]},
        ]});
        let found = rows("openrouter", &list);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].price(), Some((0.3, 1.2)));
        assert_eq!(found[0].tier, Tier::Cheap);
        assert_eq!(found[0].max_output_tokens, Some(32_000));
        assert_eq!(found[0].until.as_deref(), Some("2099-01-07"));
        assert_eq!(found[1].price(), None, "a price that depends is no price");
    }

    #[test]
    fn mistral_and_groq_rows_need_tools_and_life() {
        let mistral = json!({"data": [
            {"id": "mistral-9", "max_context_length": 1_000_000,
             "capabilities": {"completion_chat": true, "function_calling": true}},
            {"id": "mistral-9-base",
             "capabilities": {"completion_chat": true, "function_calling": false}},
        ]});
        assert_eq!(names("mistral", mistral), ["mistral-9"]);
        let groq = json!({"data": [
            {"id": "acme/chat", "active": true, "context_window": 65_536},
            {"id": "acme/old", "active": false},
            {"id": "whisper-large-v3", "active": true},
        ]});
        assert_eq!(names("groq", groq), ["acme/chat"]);
    }

    #[test]
    fn an_answer_that_is_no_list_or_holds_odd_ids_adds_nothing() {
        for list in [json!({"error": "no"}), json!([]), json!({"data": "x"})] {
            assert!(rows("anthropic", &list).is_empty());
        }
        let odd = json!({"data": [{"id": "claude\u{1b}[31m"}, {"id": "a b"}, {"id": ""}, {}]});
        assert!(rows("anthropic", &odd).is_empty());
    }
}
