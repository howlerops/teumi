//! A model's own reasoning on the chat-completions API: kept from each answer
//! and given back with it on the next request.
//!
//! The common API has no field for reasoning, so each service added its own,
//! and only those named here say in their documentation that they take it
//! back. Every other server gets the same request as before.
//!
//! - OpenRouter: `reasoning_details`, unchanged and in order
//!   (<https://openrouter.ai/docs/guides/best-practices/reasoning-tokens>).
//! - Z.ai: `reasoning_content`, and `clear_thinking: false` to keep it across
//!   messages (<https://docs.z.ai/guides/capabilities/thinking-mode>).
//! - DeepSeek: `reasoning_content`; once tools are in use, a request without
//!   it is refused (<https://api-docs.deepseek.com/guides/thinking_mode>).
//! - Moonshot: `reasoning_content`
//!   (<https://platform.kimi.ai/docs/guide/use-thinking-models>).

use serde_json::{json, Value};
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use teumi_core::{replayable_blocks, Error, Message, ProviderBlock};

const API: &str = "chat";
const DETAILS: &str = "reasoning_details";
const CONTENT: &str = "reasoning_content";
const PLAIN: &str = "reasoning";

/// A service that takes reasoning back, told by the host of its base URL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Service {
    /// Any other server: nothing is kept and nothing is sent.
    #[default]
    Other,
    OpenRouter,
    Zai,
    DeepSeek,
    Moonshot,
}

impl Service {
    pub(crate) fn of(base_url: &str) -> Self {
        let host = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        let at = |domain: &str| {
            host.strip_suffix(domain)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        };
        if at("openrouter.ai") {
            Self::OpenRouter
        } else if at("z.ai") || at("bigmodel.cn") {
            Self::Zai
        } else if at("deepseek.com") {
            Self::DeepSeek
        } else if at("moonshot.ai") || at("moonshot.cn") {
            Self::Moonshot
        } else {
            Self::Other
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Other => "",
            Self::OpenRouter => "openrouter",
            Self::Zai => "zai",
            Self::DeepSeek => "deepseek",
            Self::Moonshot => "moonshot",
        }
    }

    /// OpenRouter's details can be signed or encrypted for one model, so they
    /// are kept under its name. The others send plain text.
    fn api(self, model: &str) -> String {
        match self {
            Self::OpenRouter => format!("{API}/{model}"),
            _ => API.into(),
        }
    }

    /// Puts the reasoning of `message` on `out`, its form in the request.
    pub(crate) fn give_back(self, model: &str, message: &Message, out: &mut Value) {
        if self == Self::Other {
            return;
        }
        for block in replayable_blocks(message, self.id(), &self.api(model)) {
            out[block.kind.as_str()] = block.payload.clone();
        }
        // A call that another model made has no reasoning to give back, and
        // DeepSeek refuses a call without the field.
        if self == Self::DeepSeek && !message.tool_calls.is_empty() && out[CONTENT].is_null() {
            out[CONTENT] = json!("");
        }
    }

    /// What the request itself has to say for the reasoning to be used.
    pub(crate) fn ask(self, model: &str, body: &mut Value) {
        // From GLM-4.7 on thinking is on by default, so this changes only
        // what becomes of the thinking that is sent back.
        if self == Self::Zai && teumi_types::model_names::version(model) >= vec![4, 7] {
            body["thinking"] = json!({ "type": "enabled", "clear_thinking": false });
        }
    }
}

/// The reasoning of one answer, whole or as it streams in.
#[derive(Default)]
pub(crate) struct Reasoning {
    service: Service,
    details: Vec<Value>,
    text: String,
}

impl Reasoning {
    pub(crate) fn from(service: Service) -> Self {
        Self {
            service,
            ..Self::default()
        }
    }

    /// Takes the reasoning in `part`: a message, or one piece of it.
    pub(crate) fn take(&mut self, part: &Value) {
        if self.service == Service::Other {
            return;
        }
        let text = [CONTENT, PLAIN].iter().find_map(|key| part[*key].as_str());
        self.text.push_str(text.unwrap_or_default());
        if self.service == Service::OpenRouter {
            for detail in part[DETAILS].as_array().into_iter().flatten() {
                self.take_detail(detail);
            }
        }
    }

    /// An entry streams in as pieces with one type and index. Its text grows
    /// with each, and a signature comes with one of them.
    fn take_detail(&mut self, detail: &Value) {
        let same = |last: &&mut Value| {
            let id = |entry: &Value| entry["id"].as_str().map(str::to_string);
            last["type"] == detail["type"]
                && last["index"] == detail["index"]
                && (id(last).is_none() || id(detail).is_none() || id(last) == id(detail))
        };
        let grows = match detail["type"].as_str() {
            Some("reasoning.text") => "text",
            Some("reasoning.summary") => "summary",
            _ => return self.details.push(detail.clone()),
        };
        let last = self.details.last_mut().filter(same);
        let (Some(last), Some(new)) = (last, detail.as_object()) else {
            return self.details.push(detail.clone());
        };
        for (key, value) in new.iter().filter(|(_, value)| !value.is_null()) {
            match (key == grows, value.as_str()) {
                (true, Some(more)) => {
                    let sofar = last[grows].as_str().unwrap_or_default();
                    last[grows] = json!(format!("{sofar}{more}"));
                }
                _ => last[key.as_str()] = value.clone(),
            }
        }
    }

    /// The block that keeps it with the answer of `model`.
    pub(crate) fn block(self, model: &str) -> Option<ProviderBlock> {
        let (kind, payload) = match self.service {
            Service::Other => return None,
            Service::OpenRouter if !self.details.is_empty() => (DETAILS, json!(self.details)),
            _ if self.text.is_empty() => return None,
            Service::OpenRouter => (PLAIN, json!(self.text)),
            _ => (CONTENT, json!(self.text)),
        };
        Some(ProviderBlock {
            provider: self.service.id().into(),
            api: self.service.api(model),
            kind: kind.into(),
            index: 0,
            payload,
        })
    }
}

/// Reasoning that a model refused to take back. Claude, for one, accepts a
/// signed block only after the exact conversation it was written in, and a
/// long session gets shortened. Such reasoning is left out from then on; what
/// the model writes later is sent as usual.
#[derive(Default)]
pub(crate) struct Refused(HashSet<u64>);

impl Refused {
    /// Leaves out of `body` what was refused before.
    pub(crate) fn leave_out(&self, body: &mut Value) {
        for message in messages(body) {
            if self.0.contains(&fingerprint(&message[DETAILS])) {
                message.remove(DETAILS);
            }
        }
    }

    /// Whether `err` may refuse the reasoning in `body`. OpenRouter names no
    /// cause for a refusal of the model's own host.
    pub(crate) fn is_refusal(err: &Error, body: &mut Value) -> bool {
        let Error::Provider { message, .. } = err else {
            return false;
        };
        let message = message.to_ascii_lowercase();
        let causes = ["thinking", "reasoning", "signature", "encrypted"];
        message.starts_with("http 400")
            && (message.contains("provider returned error")
                || causes.iter().any(|cause| message.contains(cause)))
            && messages(body).next().is_some()
    }

    /// Notes all reasoning in `body` as refused.
    pub(crate) fn note(&mut self, body: &mut Value) {
        self.0
            .extend(messages(body).map(|message| fingerprint(&message[DETAILS])));
    }
}

/// `body` without any reasoning details.
pub(crate) fn without(mut body: Value) -> Value {
    for message in messages(&mut body) {
        message.remove(DETAILS);
    }
    body
}

/// The messages of `body` that carry reasoning details.
fn messages(body: &mut Value) -> impl Iterator<Item = &mut serde_json::Map<String, Value>> {
    let messages = body["messages"].as_array_mut().into_iter().flatten();
    messages
        .filter_map(Value::as_object_mut)
        .filter(|message| message.contains_key(DETAILS))
}

fn fingerprint(details: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    details.to_string().hash(&mut hasher);
    hasher.finish()
}
