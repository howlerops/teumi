//! A model's own reasoning on the chat-completions API: kept from each answer
//! and given back with it on the next request.
//!
//! The common API has no field for reasoning, so each service added its own,
//! and only those named here say in their documentation that they take it
//! back. Every other server gets the same request as before.
//!
//! A server can also refuse reasoning that it sent itself. [`Refused`] sees to
//! that, for OpenAI's Responses API too.
//!
//! - OpenRouter: `reasoning_details`, unchanged and in order
//!   (<https://openrouter.ai/docs/guides/best-practices/reasoning-tokens>).
//! - Z.ai: `reasoning_content`, and `clear_thinking: false` to keep it across
//!   messages (<https://docs.z.ai/guides/capabilities/thinking-mode>).
//! - DeepSeek: `reasoning_content` on every answer; once tools are in use, a
//!   request without it is refused (<https://api-docs.deepseek.com/guides/thinking_mode>).
//! - Moonshot: `reasoning_content`
//!   (<https://platform.kimi.ai/docs/guide/use-thinking-models>).

use serde_json::{json, Value};
use std::collections::HashSet;
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, PoisonError};
use teumi_core::{replayable_blocks, Error, Message, ProviderBlock, Result};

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
        // An answer of another model, or from an older chat, has none to give
        // back. DeepSeek wants the field on every answer once a request has
        // tools. Kimi refuses a call without it; whether it takes an empty one
        // is not documented, so it gets a full stop.
        let stand_in = match self {
            Self::DeepSeek => "",
            Self::Moonshot if model.starts_with("kimi") && !message.tool_calls.is_empty() => ".",
            _ => return,
        };
        if out[CONTENT].is_null() {
            out[CONTENT] = json!(stand_in);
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
            account: None,
        })
    }
}

/// What a server refused to take back. Claude, for one, accepts a signed block
/// only after the exact conversation it was written in, and a long session
/// gets shortened. OpenAI's items can be read only by the account they were
/// made for, and a chat can go on with another. Such reasoning is left out
/// from then on; what the model writes later is sent as usual.
#[derive(Default)]
pub(crate) struct Refused {
    reasoning: HashSet<u64>,
    /// The server does not know the word that asks for encrypted reasoning.
    include: bool,
}

impl Refused {
    /// Sends `body` without what was refused before. When the server refuses
    /// the reasoning in it, sends it once more without any and notes that.
    pub(crate) async fn send<T, Fut>(
        this: &Mutex<Self>,
        mut body: Value,
        send: impl Fn(Value) -> Fut,
    ) -> Result<T>
    where
        Fut: Future<Output = Result<T>>,
    {
        let refused = || this.lock().unwrap_or_else(PoisonError::into_inner);
        refused().leave_out(&mut body);
        let err = match send(body.clone()).await {
            Err(err) => err,
            sent => return sent,
        };
        let Some(found) = Self::found(&err, &mut body) else {
            return Err(err);
        };
        tracing::info!(error = %err, "request refused; trying without the earlier reasoning");
        found.leave_out(&mut body);
        let sent = send(body).await?;
        let mut refused = refused();
        refused.reasoning.extend(found.reasoning);
        refused.include |= found.include;
        Ok(sent)
    }

    fn leave_out(&self, body: &mut Value) {
        sift(body, |piece| !self.reasoning.contains(&fingerprint(piece)));
        if let Some(body) = body.as_object_mut().filter(|_| self.include) {
            body.remove("include");
        }
    }

    /// What `err` may refuse in `body`, if anything. A stream can also end in
    /// such an error, before it brings anything. OpenRouter names no cause for
    /// a refusal of the model's own host.
    fn found(err: &Error, body: &mut Value) -> Option<Self> {
        let Error::Provider { message, .. } = err else {
            return None;
        };
        let message = message.to_ascii_lowercase();
        let says = |words: &[&str]| words.iter().any(|word| message.contains(word));
        let refusal = message.starts_with("http 400")
            && says(&[
                "thinking",
                "reasoning",
                "signature",
                "encrypted",
                "provider returned error",
            ]);
        if !refusal && !says(&["encrypted content", "encrypted_content"]) {
            return None;
        }
        let mut found = Self::default();
        sift(body, |piece| {
            found.reasoning.insert(fingerprint(piece));
            true
        });
        found.include = body.get("include").is_some()
            && says(&["encrypted"])
            && says(&["not supported", "unsupported"]);
        (found.include || !found.reasoning.is_empty()).then_some(found)
    }
}

/// Goes through the signed or encrypted reasoning in `body`, of either API,
/// and takes out what `keep` does not want.
fn sift(body: &mut Value, mut keep: impl FnMut(&Value) -> bool) {
    let messages = body.get_mut("messages").and_then(Value::as_array_mut);
    for message in messages.into_iter().flatten() {
        if let Some(message) = message.as_object_mut() {
            if message.get(DETAILS).is_some_and(|details| !keep(details)) {
                message.remove(DETAILS);
            }
        }
    }
    if let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
        items.retain(|item| item["type"] != "reasoning" || keep(item));
    }
}

fn fingerprint(reasoning: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    reasoning.to_string().hash(&mut hasher);
    hasher.finish()
}
