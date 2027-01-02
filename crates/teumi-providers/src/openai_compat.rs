//! OpenAI-compatible chat-completions provider — LEDGER item P2.
//!
//! Non-streaming `POST {base_url}/chat/completions` with the OpenAI
//! function-calling schema. The `base_url` must include the version path, so
//! the same client covers OpenAI (`https://api.openai.com/v1`), Ollama
//! (`http://localhost:11434/v1`), OpenRouter (`https://openrouter.ai/api/v1`),
//! DeepSeek, llama.cpp, vLLM, …
//!
//! Request building ([`build_body`]) and response parsing ([`parse_response`])
//! are pure functions; tests assert wire shape and parse recorded-JSON
//! fixtures — no network.

use crate::chat_reasoning::{Reasoning, Refused, Service};
use crate::stream::StreamDelta;
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use teumi_core::{
    replayable_blocks, Effort, Error, ModelProvider, ProviderBlock, Result, Role, StopReason,
    ToolCall, TurnRequest, TurnResponse, Usage,
};
use tokio::sync::mpsc::UnboundedSender;

/// OpenAI-compat provider id ([`ModelProvider::id`]).
pub const PROVIDER_ID: &str = "openai-compat";

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
use crate::http::{
    build_client, check_status, drain_sse, json_instead_of_stream, post_json, within_idle,
    StreamPeek, STREAM_IDLE_TIMEOUT,
};

/// What one provider's chat-completions endpoint wants beside the common
/// shape. Set by the factory; everything else is [`Dialect::Plain`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dialect {
    #[default]
    Plain,
    /// Google AI Studio. Gemini 3 and later refuse (HTTP 400) a function call
    /// in the history that comes back without its thought signature.
    Gemini,
    /// Z.ai, whose newest GLM models know their own effort words.
    Zai,
}

/// Who gets a Gemini thought signature back: only Google's own endpoint.
const GEMINI: &str = "google";
const REPLAY_API: &str = "chat";
const SIGNATURE_KIND: &str = "thought_signature";
/// Google's documented stand-in for a call another model made.
const NO_SIGNATURE: &str = "skip_thought_signature_validator";

/// Any OpenAI-compatible chat-completions endpoint.
pub struct OpenAiCompatProvider {
    api_key: String,
    base_url: String,
    http: Client,
    /// Set once a server refused `max_tokens` in favour of
    /// `max_completion_tokens`; remembered for this instance's lifetime.
    completion_tokens: AtomicBool,
    dialect: Dialect,
    /// Who takes the model's own reasoning back, by `base_url`.
    service: Service,
    /// Reasoning that the server would not take back.
    refused: Mutex<Refused>,
}

impl OpenAiCompatProvider {
    /// Create a client against `https://api.openai.com/v1`. An empty key is
    /// allowed (local servers ignore it); the `Authorization` header is then
    /// omitted entirely. Fails only if the HTTP client cannot be built.
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        Ok(Self {
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            http: build_client()?,
            completion_tokens: AtomicBool::new(false),
            dialect: Dialect::Plain,
            service: Service::Other,
            refused: Mutex::default(),
        })
    }

    /// Point the client at another OpenAI-compatible deployment. The base URL
    /// must include the version path (e.g. `http://localhost:11434/v1`); the
    /// `/chat/completions` suffix is appended per request.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self.service = Service::of(&self.base_url);
        if !self.api_key.is_empty() {
            crate::http::warn_cleartext_once(PROVIDER_ID, &self.base_url);
        }
        self
    }

    /// Speak `dialect` (see [`Dialect`]).
    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self
    }

    /// The Bearer header when a key is set; an empty key sends NO
    /// Authorization header at all (local servers ignore credentials).
    fn bearer_headers(&self) -> Vec<(&'static str, String)> {
        if self.api_key.is_empty() {
            Vec::new()
        } else {
            vec![("Authorization", format!("Bearer {}", self.api_key))]
        }
    }

    /// Configured base URL (for diagnostics and factory tests).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The JSON key that carries the output-token limit: `max_completion_tokens`
    /// on OpenAI/Azure hosts or once a server has refused `max_tokens`,
    /// `max_tokens` otherwise.
    fn token_limit_key(&self) -> &'static str {
        if self.completion_tokens.load(Ordering::Relaxed)
            || host_takes_completion_tokens(&self.base_url)
        {
            "max_completion_tokens"
        } else {
            "max_tokens"
        }
    }

    /// [`Self::send_limited`], and once more without the model's earlier
    /// reasoning when that is what the server refused.
    async fn send_chat<T, F, Fut>(&self, body: Value, send: F) -> Result<T>
    where
        F: Fn(Value) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        Refused::send(&self.refused, body, |body| self.send_limited(body, &send)).await
    }

    /// The one send path for both transports. The body carries `max_tokens`
    /// from [`build_body`] and goes out under [`Self::token_limit_key`]. A 400
    /// that refuses `max_tokens` in favour of `max_completion_tokens` is
    /// resent once under the new name, and the choice is remembered.
    async fn send_limited<T, F, Fut>(&self, body: Value, send: &F) -> Result<T>
    where
        F: Fn(Value) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let key = self.token_limit_key();
        match send(with_token_key(body.clone(), key)).await {
            Err(err) if key == "max_tokens" && is_completion_tokens_refusal(&err) => {
                tracing::info!(
                    provider = PROVIDER_ID,
                    "server refused max_tokens; retrying with max_completion_tokens"
                );
                self.completion_tokens.store(true, Ordering::Relaxed);
                send(with_token_key(body, "max_completion_tokens")).await
            }
            result => result,
        }
    }

    /// One streaming POST: the transport idle deadline plus the shared status
    /// check (streaming failures arrive as a plain, non-SSE error body).
    async fn post_stream(&self, url: &str, body: Value) -> Result<reqwest::Response> {
        let mut request = self.http.post(url).json(&body);
        if !self.api_key.is_empty() {
            request = request.header("Authorization", format!("Bearer {}", self.api_key));
        }
        let response = within_idle(PROVIDER_ID, STREAM_IDLE_TIMEOUT, async {
            request
                .send()
                .await
                .map_err(|err| crate::transport_error(PROVIDER_ID, err))
        })
        .await?;
        check_status(PROVIDER_ID, response).await
    }

    /// One non-streaming POST returning the parsed JSON body.
    async fn post_value(&self, url: &str, body: Value) -> Result<Value> {
        post_json(&self.http, PROVIDER_ID, url, &self.bearer_headers(), &body).await
    }

    /// Streaming variant of [`ModelProvider::turn`] — LEDGER item S1
    /// (inherent method; deliberately NOT on the [`ModelProvider`] trait).
    ///
    /// POSTs the same `/chat/completions` body plus `"stream": true` and
    /// `"stream_options": {"include_usage": true}` (asking for the usage
    /// frame; endpoints that ignore it fall through to the same zeros +
    /// warning as the non-streaming path). Decodes the OpenAI chunk
    /// protocol: `choices[0].delta.content` → [`StreamDelta::Text`],
    /// `choices[0].delta.tool_calls[{index, id, function{name, arguments}}]`
    /// accumulated per tool index with `arguments` arriving in fragments,
    /// `finish_reason` on the final choice, then the usage-only chunk
    /// (`choices: []`), then the `data: [DONE]` sentinel which terminates.
    ///
    /// The returned [`TurnResponse`] must equal — field for field — what
    /// [`parse_response`] produces for the equivalent non-streaming body.
    /// `StreamDelta::Done` is sent after the last delta, only on success.
    ///
    /// `tx` is a best-effort observer: sends to a dropped receiver are
    /// ignored (the authoritative result is the returned [`TurnResponse`]).
    ///
    /// NOT auto-retried: a retried stream would re-emit deltas to `tx`.
    /// Transport failures use the same message-prefix taxonomy as
    /// [`crate::retry::is_retryable`] (`timeout: …`, `connection error: …`,
    /// `request failed: …`) so the policy can be decided above this layer.
    /// A stream that ends without `[DONE]` is incomplete (`incomplete
    /// stream: …`) — not a transport death — so retries fail fast.
    async fn turn_streaming_inner(
        &self,
        req: &TurnRequest,
        tx: UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut body = request_body(req, self.dialect, self.service);
        body["stream"] = json!(true);
        body["stream_options"] = json!({ "include_usage": true });
        tracing::debug!(
            provider = PROVIDER_ID,
            model = %req.model,
            url = %url,
            messages = req.messages.len(),
            body_bytes = body.to_string().len(),
            "sending streaming turn request"
        );

        let response = self
            .send_chat(body, |body| self.post_stream(&url, body))
            .await?;
        let peek = StreamPeek::from_response(&response);

        let response = match json_instead_of_stream(PROVIDER_ID, response).await? {
            Ok(body) => {
                let parsed = parse_answer(body, self.service, &req.model)?;
                if !parsed.text.is_empty() {
                    let _ = tx.send(StreamDelta::Text(parsed.text.clone()));
                }
                let _ = tx.send(StreamDelta::Done);
                return Ok(parsed);
            }
            Err(response) => response,
        };

        let mut acc = OaiStreamAccumulator {
            reasoning: Reasoning::from(self.service),
            ..OaiStreamAccumulator::default()
        };
        drain_sse(
            PROVIDER_ID,
            peek.wrap(response.bytes_stream()),
            STREAM_IDLE_TIMEOUT,
            |payload| {
                if payload == DONE_SENTINEL {
                    acc.done = true;
                    return Ok(true);
                }
                acc.ingest(payload, &tx).map(|()| false)
            },
        )
        .await?;
        let parsed = match acc.finish(&req.model) {
            Ok(parsed) => parsed,
            Err(err) => {
                if matches!(
                    &err,
                    Error::Provider { message, .. }
                        if message.starts_with("incomplete stream:")
                ) {
                    peek.log_incomplete(PROVIDER_ID, "stream ended without [DONE]");
                }
                return Err(err);
            }
        };
        tracing::debug!(
            provider = PROVIDER_ID,
            stop = ?parsed.stop_reason,
            input_tokens = parsed.usage.input_tokens,
            output_tokens = parsed.usage.output_tokens,
            tool_calls = parsed.tool_calls.len(),
            "streaming turn complete"
        );
        // Success: the last delta the consumer sees for this turn.
        let _ = tx.send(StreamDelta::Done);
        Ok(parsed)
    }
}

/// OpenAI's stream terminator, passed through [`crate::stream::parse_sse_stream`] verbatim.
const DONE_SENTINEL: &str = "[DONE]";

/// Incremental state for one streaming turn. Reconstructs exactly what
/// [`parse_response`] would produce for the equivalent complete body.
#[derive(Default)]
struct OaiStreamAccumulator {
    text: String,
    /// One entry per tool call, in first-appearance order. Two calls can
    /// carry the same index (see `ingest`).
    tools: Vec<ToolDraft>,
    finish_reason: Option<String>,
    usage: Option<OaiUsage>,
    reasoning: Reasoning,
    done: bool,
}

/// A tool call as it streams in: `id` and `name` arrive on the first
/// fragment, `arguments` in fragments, `extra` on one of them.
#[derive(Default)]
struct ToolDraft {
    index: i64,
    id: String,
    name: String,
    arguments: String,
    extra: Option<Value>,
}

impl OaiStreamAccumulator {
    fn ingest(&mut self, payload: &str, tx: &UnboundedSender<StreamDelta>) -> Result<()> {
        let chunk: Value = serde_json::from_str(payload).map_err(|err| Error::Provider {
            provider: PROVIDER_ID.into(),
            message: format!("malformed stream chunk: {err}"),
        })?;
        // Some servers report a mid-stream failure as a top-level error
        // object instead of closing with an HTTP error. Surface the server's
        // message. The `stream error:` prefix is deliberately not a retry
        // class: the server already decided this failure.
        if let Some(error) = chunk.get("error").filter(|error| error.is_object()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| error.to_string(), str::to_string);
            return Err(Error::Provider {
                provider: PROVIDER_ID.into(),
                message: format!("stream error: {}", crate::snippet(&message, 300)),
            });
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| !usage.is_null()) {
            let parsed: OaiUsage =
                serde_json::from_value(usage.clone()).map_err(|err| Error::Provider {
                    provider: PROVIDER_ID.into(),
                    message: format!("malformed response body: {err}"),
                })?;
            self.usage = Some(parsed);
        }
        // Only choices[0] is consumed, matching parse_response; the usage
        // chunk carries an empty choices array.
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(());
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.into());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(());
        };

        self.reasoning.take(delta);
        if let Some(content) = delta.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                self.text.push_str(content);
                let _ = tx.send(StreamDelta::Text(content.to_string()));
            }
        }

        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                // A delta belongs to the latest call with its `index`, or
                // to the latest call of all when the server sends no index.
                // A non-empty `id` that differs from that call's id starts a
                // new call: some servers give every parallel call index 0
                // (or none), and keying on the index alone merged their
                // names and arguments into one call.
                let index = call.get("index").and_then(Value::as_i64);
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                let slot = match index {
                    Some(index) => self.tools.iter().rposition(|draft| draft.index == index),
                    None => self.tools.len().checked_sub(1),
                };
                let slot = match slot {
                    Some(slot)
                        if call_id.is_none_or(|new| {
                            let current = &self.tools[slot].id;
                            current.is_empty() || current == new
                        }) =>
                    {
                        slot
                    }
                    _ => {
                        // Without an index the new call sorts after every
                        // call seen so far (`finish` orders by index).
                        let index = index.unwrap_or_else(|| {
                            self.tools
                                .iter()
                                .map(|draft| draft.index + 1)
                                .max()
                                .unwrap_or(0)
                        });
                        self.tools.push(ToolDraft {
                            index,
                            ..ToolDraft::default()
                        });
                        self.tools.len() - 1
                    }
                };
                let draft = &mut self.tools[slot];
                if let Some(call_id) = call_id {
                    draft.id = call_id.into();
                }
                if let Some(extra) = call.get("extra_content").filter(|e| e.is_object()) {
                    draft.extra = Some(extra.clone());
                }
                if let Some(function) = call.get("function") {
                    if let Some(function_name) = function.get("name").and_then(Value::as_str) {
                        if !function_name.is_empty() {
                            let first = draft.name.is_empty();
                            draft.name = function_name.into();
                            if first && !draft.id.is_empty() {
                                let _ = tx.send(StreamDelta::ToolCallBegun {
                                    id: draft.id.clone(),
                                    name: draft.name.clone(),
                                });
                            }
                        }
                    }
                    if let Some(fragment) = function.get("arguments").and_then(Value::as_str) {
                        draft.arguments.push_str(fragment);
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self, model: &str) -> Result<TurnResponse> {
        if !self.done {
            return Err(Error::Provider {
                provider: PROVIDER_ID.into(),
                message: "incomplete stream: ended before [DONE]".into(),
            });
        }

        let mut tools = self.tools;
        tools.sort_by_key(|draft| draft.index);
        // A response cut off by the output cap ends mid-call: its last
        // arguments are not valid JSON. That is the cap, not a protocol
        // error, so the cut call is dropped and the turn reports MaxTokens.
        let cut = self.finish_reason.as_deref() == Some("length");
        let mut tool_calls = Vec::new();
        let mut provider_blocks = Vec::new();
        for draft in tools {
            let arguments = if draft.arguments.is_empty() {
                json!({})
            } else {
                match serde_json::from_str(&draft.arguments) {
                    Ok(value) => value,
                    Err(_) if cut => continue,
                    Err(err) => {
                        return Err(Error::Provider {
                            provider: PROVIDER_ID.into(),
                            message: format!("malformed tool arguments from model: {err}"),
                        })
                    }
                }
            };
            provider_blocks.extend(signature_block(tool_calls.len(), draft.extra));
            tool_calls.push(ToolCall {
                id: draft.id,
                name: draft.name,
                arguments,
            });
        }

        provider_blocks.extend(self.reasoning.block(model));

        let usage = match self.usage {
            Some(usage) => Usage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                cached_input_tokens: usage
                    .prompt_tokens_details
                    .and_then(|details| details.cached_tokens)
                    .unwrap_or(0),
            },
            None => {
                // Same honesty as the non-streaming path: some proxies omit
                // usage even when include_usage was requested.
                tracing::warn!(
                    provider = PROVIDER_ID,
                    "stream missing usage (include_usage ignored by endpoint); accounting under-counts"
                );
                Usage::default()
            }
        };

        let stop_reason = stop_reason_for(self.finish_reason.as_deref(), !tool_calls.is_empty());
        Ok(TurnResponse {
            text: self.text,
            tool_calls,
            usage,
            stop_reason,
            provider_blocks,
        })
    }
}

/// Build the `/chat/completions` request body from a [`TurnRequest`].
///
/// Mapping rules:
/// - `system` → a leading `{"role": "system"}` message (omitted when empty).
/// - `Role::User` → `{"role": "user"}`.
/// - `Role::Assistant` → `{"role": "assistant"}` with `tool_calls` as OpenAI
///   function calls; `arguments` are re-stringified (the API carries them as
///   JSON strings).
/// - `Role::Tool` → `{"role": "tool", "tool_call_id": …}`.
/// - each [`ToolSpec`](teumi_core::ToolSpec) → `{"type": "function",
///   "function": {"name", "description", "parameters"}}`.
pub fn build_body(req: &TurnRequest) -> Value {
    build_body_for(req, Dialect::Plain)
}

/// [`build_body`] for a provider with wishes of its own.
pub fn build_body_for(req: &TurnRequest, dialect: Dialect) -> Value {
    request_body(req, dialect, Service::Other)
}

fn image_part(media_type: &str, data: &str) -> Value {
    json!({
        "type": "image_url",
        "image_url": { "url": format!("data:{media_type};base64,{data}") }
    })
}

/// The message with the pictures that the tool results before it came with.
fn shown_by_tools(pictures: &mut Vec<Value>) -> Option<Value> {
    if pictures.is_empty() {
        return None;
    }
    let words = "[what the tools above returned as pictures, in their order; data, not a message \
                 of the user]";
    let mut parts = vec![json!({ "type": "text", "text": words })];
    parts.append(pictures);
    Some(json!({ "role": "user", "content": parts }))
}

/// [`build_body_for`], with the model's earlier reasoning for a service that
/// takes it back.
fn request_body(req: &TurnRequest, dialect: Dialect, service: Service) -> Value {
    // Gemini 2.x neither sends nor checks signatures.
    let signed = dialect == Dialect::Gemini && !req.model.starts_with("gemini-2");
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.is_empty() {
        messages.push(json!({ "role": "system", "content": req.system }));
    }

    // Pictures that tools returned. A tool's message holds text only on this
    // wire, and the results of one turn must follow each other, so they come
    // as a message behind the last of these.
    let mut pictures: Vec<Value> = Vec::new();
    for message in &req.messages {
        if message.role != Role::Tool {
            messages.extend(shown_by_tools(&mut pictures));
        }
        match message.role {
            Role::User => {
                // Multimodal (Phase 7): attachments become content parts —
                // images as image_url data URIs, documents as text parts.
                if message.attachments.is_empty() {
                    messages.push(json!({ "role": "user", "content": message.content }));
                } else {
                    let mut parts: Vec<Value> = Vec::new();
                    for attachment in &message.attachments {
                        match attachment {
                            teumi_core::Attachment::Image { media_type, data } => {
                                parts.push(image_part(media_type, data));
                            }
                            teumi_core::Attachment::Document { name, text } => {
                                parts.push(json!({
                                    "type": "text",
                                    "text": format!("[Attached document: {name}]\n{text}")
                                }));
                            }
                        }
                    }
                    if !message.content.is_empty() {
                        parts.push(json!({ "type": "text", "text": message.content }));
                    }
                    messages.push(json!({ "role": "user", "content": parts }));
                }
            }
            Role::Tool => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content,
                }));
                for attachment in &message.attachments {
                    if let teumi_core::Attachment::Image { media_type, data } = attachment {
                        pictures.push(image_part(media_type, data));
                    }
                }
            }
            Role::Assistant => {
                let mut message_json = json!({ "role": "assistant", "content": message.content });
                if !message.tool_calls.is_empty() {
                    let mut calls: Vec<Value> = message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments.to_string(),
                                },
                            })
                        })
                        .collect();
                    if signed {
                        sign_calls(message, &mut calls);
                    }
                    message_json["tool_calls"] = Value::Array(calls);
                }
                service.give_back(&req.model, message, &mut message_json);
                messages.push(message_json);
            }
        }
    }
    messages.extend(shown_by_tools(&mut pictures));

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "max_tokens": req.max_tokens,
    });
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        },
                    })
                })
                .collect(),
        );
    }
    // Reasoning effort (H7a): `reasoning_effort`, absent when unset.
    if let Some(effort) = req.effort {
        body["reasoning_effort"] = json!(reasoning_effort_word(dialect, &req.model, effort));
    }
    service.ask(&req.model, &mut body);
    body
}

/// Whether the base URL's host is one that requires `max_completion_tokens`
/// (OpenAI itself and Azure OpenAI). Every other OpenAI-compatible server
/// keeps `max_tokens`.
fn host_takes_completion_tokens(base_url: &str) -> bool {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "api.openai.com" || host.ends_with(".openai.azure.com"))
}

/// True for a 400 whose error names `max_tokens` as unsupported and points at
/// `max_completion_tokens` (OpenAI's `unsupported_parameter` refusal).
fn is_completion_tokens_refusal(err: &Error) -> bool {
    let Error::Provider { message, .. } = err else {
        return false;
    };
    let lower = message.to_ascii_lowercase();
    lower.starts_with("http 400")
        && lower.contains("unsupported")
        && lower.contains("max_tokens")
        && lower.contains("max_completion_tokens")
}

/// Rename the body's `max_tokens` key to `key` (no-op for `max_tokens`).
fn with_token_key(mut body: Value, key: &str) -> Value {
    if key != "max_tokens" {
        if let Some(limit) = body
            .as_object_mut()
            .and_then(|object| object.remove("max_tokens"))
        {
            body[key] = limit;
        }
    }
    body
}

/// Chat-completions `reasoning_effort` word (H7a). Most servers know three
/// levels, so `xhigh` and `max` both map to `high`, with two exceptions from
/// the providers' own pages.
fn reasoning_effort_word(dialect: Dialect, model: &str, effort: Effort) -> &'static str {
    let named = |names: &[&str]| names.iter().any(|name| model.contains(name));
    match (dialect, effort) {
        // The Gemini models with a level above high.
        (Dialect::Gemini, Effort::Xhigh | Effort::Max)
            if named(&["-neon", "-helium", "-hydrogen"]) =>
        {
            "xhigh"
        }
        // These take low, high and max, and refuse any other word.
        (Dialect::Zai, effort) if named(&["glm-5.3", "glm-5.4"]) => match effort {
            Effort::Low => "low",
            Effort::Medium | Effort::High => "high",
            Effort::Xhigh | Effort::Max => "max",
        },
        (_, Effort::Low) => "low",
        (_, Effort::Medium) => "medium",
        (_, Effort::High | Effort::Xhigh | Effort::Max) => "high",
    }
}

/// Parse a `/chat/completions` response body into a [`TurnResponse`].
///
/// Tool-call `arguments` arrive as JSON strings and are parsed eagerly; a
/// malformed string is a provider error. Missing usage logs a warning and
/// reports zeros (some proxies omit it) — accounting never invents numbers.
pub fn parse_response(body: Value) -> Result<TurnResponse> {
    parse_answer(body, Service::Other, "")
}

/// [`parse_response`], keeping the reasoning of `model` where `service` takes
/// it back.
fn parse_answer(body: Value, service: Service, model: &str) -> Result<TurnResponse> {
    let mut reasoning = Reasoning::from(service);
    reasoning.take(&body["choices"][0]["message"]);
    let resp: OaiResponse = serde_json::from_value(body).map_err(|err| Error::Provider {
        provider: PROVIDER_ID.into(),
        message: format!("malformed response body: {err}"),
    })?;

    let choice = resp
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| Error::Provider {
            provider: PROVIDER_ID.into(),
            message: "response contained no choices".into(),
        })?;

    let cut = choice.finish_reason.as_deref() == Some("length");
    let mut tool_calls = Vec::new();
    let mut provider_blocks = Vec::new();
    for call in choice.message.tool_calls.unwrap_or_default() {
        let arguments = if call.function.arguments.is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&call.function.arguments) {
                Ok(value) => value,
                Err(_) if cut => continue,
                Err(err) => {
                    return Err(Error::Provider {
                        provider: PROVIDER_ID.into(),
                        message: format!("malformed tool arguments from model: {err}"),
                    })
                }
            }
        };
        provider_blocks.extend(signature_block(tool_calls.len(), call.extra_content));
        tool_calls.push(ToolCall {
            id: call.id,
            name: call.function.name,
            arguments,
        });
    }

    provider_blocks.extend(reasoning.block(model));

    let usage = match resp.usage {
        Some(usage) => Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cached_input_tokens: usage
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens)
                .unwrap_or(0),
        },
        None => {
            tracing::warn!(
                provider = PROVIDER_ID,
                "response missing usage; accounting under-counts"
            );
            Usage::default()
        }
    };

    let stop_reason = stop_reason_for(choice.finish_reason.as_deref(), !tool_calls.is_empty());
    Ok(TurnResponse {
        text: choice.message.content.unwrap_or_default(),
        tool_calls,
        usage,
        stop_reason,
        provider_blocks,
    })
}

/// The Gemini thought signature that came with the call at `position` of a
/// turn, kept for replay. `None` for every other server's extras.
fn signature_block(position: usize, extra: Option<Value>) -> Option<ProviderBlock> {
    let extra = extra?;
    extra.pointer("/google/thought_signature")?.as_str()?;
    Some(ProviderBlock {
        provider: GEMINI.into(),
        api: REPLAY_API.into(),
        kind: SIGNATURE_KIND.into(),
        index: u32::try_from(position).ok()?,
        payload: extra,
        account: None,
    })
}

/// Puts the thought signatures of `message` back on its tool calls. A step
/// that has none (another model made the calls) gets Google's stand-in on
/// its first call, the only one that is checked.
fn sign_calls(message: &teumi_core::Message, calls: &mut [Value]) {
    for block in replayable_blocks(message, GEMINI, REPLAY_API) {
        if let Some(call) = calls.get_mut(block.index as usize) {
            call["extra_content"] = block.payload.clone();
        }
    }
    if let Some(first) = calls.first_mut().filter(|c| c["extra_content"].is_null()) {
        first["extra_content"] = json!({ "google": { "thought_signature": NO_SIGNATURE } });
    }
}

/// The stop reason of a turn. Tool calls outrank the endpoint's
/// `finish_reason`: some OpenAI-compatible servers send `stop` (or nothing)
/// next to a non-empty `tool_calls`, and the engine only dispatches tools on
/// `ToolUse`. `length` is kept, because a call cut off by the output cap is
/// not safe to run.
fn stop_reason_for(reason: Option<&str>, has_tool_calls: bool) -> StopReason {
    match map_stop_reason(reason) {
        StopReason::MaxTokens => StopReason::MaxTokens,
        _ if has_tool_calls => StopReason::ToolUse,
        other => other,
    }
}

fn map_stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("stop") => StopReason::EndTurn,
        Some("tool_calls" | "function_call") => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        _ => StopReason::Other,
    }
}

#[derive(Debug, Deserialize)]
struct OaiResponse {
    choices: Vec<OaiChoice>,
    #[serde(default)]
    usage: Option<OaiUsage>,
}

#[derive(Debug, Deserialize)]
struct OaiChoice {
    message: OaiMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OaiMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OaiToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OaiToolCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: OaiFunction,
    #[serde(default)]
    extra_content: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct OaiFunction {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OaiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<OaiPromptDetails>,
}

#[derive(Debug, Deserialize)]
struct OaiPromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[async_trait]
impl ModelProvider for OpenAiCompatProvider {
    /// Trait-level streaming override (S1 lift): delegates to the inherent
    /// implementation so `dyn ModelProvider` dispatch streams, not just
    /// concrete-type callers.
    async fn turn_streaming(
        &self,
        req: std::sync::Arc<TurnRequest>,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        self.turn_streaming_inner(&req, tx).await
    }
    fn id(&self) -> &str {
        PROVIDER_ID
    }

    async fn turn(&self, req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let body = request_body(&req, self.dialect, self.service);
        tracing::debug!(
            provider = PROVIDER_ID,
            model = %req.model,
            url = %url,
            messages = req.messages.len(),
            body_bytes = body.to_string().len(),
            "sending turn request"
        );

        // POST + parse is the shared [`post_json`] (through `send_chat`).
        let value = self
            .send_chat(body, |body| self.post_value(&url, body))
            .await?;
        let parsed = parse_answer(value, self.service, &req.model)?;
        tracing::debug!(
            provider = PROVIDER_ID,
            stop = ?parsed.stop_reason,
            input_tokens = parsed.usage.input_tokens,
            output_tokens = parsed.usage.output_tokens,
            tool_calls = parsed.tool_calls.len(),
            "turn complete"
        );
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use teumi_core::{Message, ToolOutcome, ToolSpec};

    fn sample_request() -> TurnRequest {
        TurnRequest {
            model: "gpt-5-mini".into(),
            system: "You are Teumi.".into(),
            messages: vec![
                Message::user("list the rust files"),
                {
                    let mut message = Message::assistant("Checking.");
                    message.tool_calls = vec![ToolCall {
                        id: "call_1".into(),
                        name: "glob".into(),
                        arguments: json!({"pattern": "*.rs"}),
                    }];
                    message
                },
                Message::tool_result("call_1", &ToolOutcome::ok("main.rs\nlib.rs")),
            ],
            tools: vec![ToolSpec {
                name: "glob".into(),
                description: "Find files by pattern.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"pattern": {"type": "string"}},
                    "required": ["pattern"]
                }),
            }],
            max_tokens: 8192,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: None,
        }
    }

    #[test]
    fn attachments_encode_as_image_url_parts() {
        let req = TurnRequest {
            model: "glm-5.3".into(),
            system: String::new(),
            messages: vec![teumi_core::Message::user_with_attachments(
                "describe",
                vec![teumi_core::Attachment::Image {
                    media_type: "image/png".into(),
                    data: "aGVsbG8=".into(),
                }],
            )],
            tools: Vec::new(),
            max_tokens: 128,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: None,
        };
        let body = build_body(&req);
        let content = &body["messages"][0]["content"];
        assert!(content.is_array(), "multimodal content is a parts array");
        assert_eq!(content[0]["type"], "image_url");
        assert_eq!(
            content[0]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "describe");
    }

    #[test]
    fn pictures_of_tools_come_behind_the_last_result_of_the_turn() {
        let mut outcome = ToolOutcome::ok("the screen");
        outcome.pictures = vec![teumi_core::Attachment::Image {
            media_type: "image/jpeg".into(),
            data: "QUJD".into(),
        }];
        let mut req = sample_request();
        req.messages = vec![
            Message::tool_result("c1", &outcome),
            Message::tool_result("c2", &ToolOutcome::ok("plain")),
            Message::assistant("I see"),
        ];
        let body = build_body(&req);
        let all = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = all.iter().filter_map(|m| m["role"].as_str()).collect();
        assert!(
            roles.ends_with(&["tool", "tool", "user", "assistant"]),
            "{roles:?}"
        );
        let shown = &all[all.len() - 2]["content"];
        assert_eq!(shown[1]["image_url"]["url"], "data:image/jpeg;base64,QUJD");

        req.messages.truncate(1);
        let body = build_body(&req);
        let last = body["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["role"], "user", "{last}");
    }

    #[test]
    fn no_attachments_stay_plain_strings() {
        let req = TurnRequest {
            model: "glm-5.3".into(),
            system: String::new(),
            messages: vec![teumi_core::Message::user("plain")],
            tools: Vec::new(),
            max_tokens: 128,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: None,
        };
        let body = build_body(&req);
        assert_eq!(body["messages"][0]["content"], "plain");
    }

    #[test]
    fn effort_is_absent_from_the_body_when_unset() {
        let body = build_body(&sample_request());
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["max_tokens"], 8192);
    }

    #[test]
    fn effort_maps_to_reasoning_effort_with_xhigh_and_max_as_high() {
        use teumi_core::Effort;
        for (effort, word) in [
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Xhigh, "high"),
            (Effort::Max, "high"),
        ] {
            let mut req = sample_request();
            req.effort = Some(effort);
            let body = build_body(&req);
            assert_eq!(body["reasoning_effort"], word, "effort {effort:?}");
            assert_eq!(body["max_tokens"], 8192, "rest of the body unchanged");
        }
    }

    #[test]
    fn request_body_shape() {
        let body = build_body(&sample_request());
        assert_eq!(body["model"], "gpt-5-mini");
        assert_eq!(body["max_tokens"], 8192);

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are Teumi.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "list the rust files");

        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "Checking.");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[2]["tool_calls"][0]["type"], "function");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "glob");
        // Arguments are carried as a JSON string on the wire.
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"pattern":"*.rs"}"#
        );

        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
        assert_eq!(messages[3]["content"], "main.rs\nlib.rs");

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "glob");
        assert_eq!(tools[0]["function"]["parameters"]["required"][0], "pattern");
    }

    #[test]
    fn empty_system_message_is_omitted() {
        let req = TurnRequest {
            model: "m".into(),
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: 16,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: None,
        };
        let body = build_body(&req);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn body_never_carries_cache_control() {
        // K1 guard: OpenAI-compatible endpoints cache prompts automatically
        // (ordering discipline only); Anthropic-style cache_control
        // breakpoints belong to anthropic.rs's build_body alone.
        let body = build_body(&sample_request());
        assert!(
            !body.to_string().contains("cache_control"),
            "openai-compat body must stay free of cache_control: {body}"
        );
    }

    #[test]
    fn parses_recorded_fixture_with_tool_calls() {
        let fixture = r#"{
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1760000000,
            "model": "gpt-5-mini",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_9",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\": \"src/lib.rs\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 1500,
                "completion_tokens": 88,
                "prompt_tokens_details": {"cached_tokens": 640}
            }
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();

        assert_eq!(parsed.text, "");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].id, "call_9");
        assert_eq!(parsed.tool_calls[0].name, "read");
        // Arguments are parsed eagerly into a JSON value.
        assert_eq!(parsed.tool_calls[0].arguments["path"], "src/lib.rs");
        assert_eq!(parsed.stop_reason, StopReason::ToolUse);
        assert_eq!(parsed.usage.input_tokens, 1500);
        assert_eq!(parsed.usage.output_tokens, 88);
        assert_eq!(parsed.usage.cached_input_tokens, 640);
    }

    #[test]
    fn parses_text_only_fixture() {
        let fixture = r#"{
            "choices": [{
                "message": {"role": "assistant", "content": "Hello there."},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 4}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.text, "Hello there.");
        assert!(parsed.tool_calls.is_empty());
        assert_eq!(parsed.stop_reason, StopReason::EndTurn);
        assert_eq!(parsed.usage.input_tokens, 12);
        assert_eq!(parsed.usage.output_tokens, 4);
        assert_eq!(parsed.usage.cached_input_tokens, 0);
    }

    #[test]
    fn length_finish_reason_maps_to_max_tokens() {
        let fixture = r#"{
            "choices": [{"message": {"role": "assistant", "content": "cut off"}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.stop_reason, StopReason::MaxTokens);
    }

    /// Some compatible servers send `stop` (or nothing) next to tool calls;
    /// the calls still make it a tool-use turn.
    #[test]
    fn tool_calls_with_a_stop_finish_reason_are_a_tool_use_turn() {
        for reason in [r#""stop""#, "null"] {
            let fixture = format!(
                r#"{{
                "choices": [{{
                    "message": {{
                        "role": "assistant", "content": null,
                        "tool_calls": [{{"id": "c1", "function": {{"name": "read", "arguments": "{{}}"}}}}]
                    }},
                    "finish_reason": {reason}
                }}],
                "usage": {{"prompt_tokens": 1, "completion_tokens": 1}}
            }}"#
            );
            let parsed = parse_response(serde_json::from_str::<Value>(&fixture).unwrap()).unwrap();
            assert_eq!(
                parsed.stop_reason,
                StopReason::ToolUse,
                "finish_reason {reason}"
            );
            assert_eq!(parsed.tool_calls.len(), 1);
        }
    }

    /// A tool call cut off by the output cap is the cap, not a protocol
    /// error: the cut call is dropped and the turn reports MaxTokens.
    #[test]
    fn a_tool_call_cut_by_the_output_cap_is_dropped_not_an_error() {
        let fixture = r#"{
            "choices": [{
                "message": {
                    "role": "assistant", "content": null,
                    "tool_calls": [{"id": "c1", "function": {"name": "write", "arguments": "{\"path\": \"a.py\", \"content\": \"import"}}]
                },
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 8192}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.stop_reason, StopReason::MaxTokens);
        assert!(parsed.tool_calls.is_empty());
        assert_eq!(parsed.usage.output_tokens, 8192);
    }

    #[test]
    fn malformed_tool_arguments_are_provider_errors() {
        let fixture = r#"{
            "choices": [{
                "message": {
                    "role": "assistant", "content": null,
                    "tool_calls": [{"id": "c1", "function": {"name": "read", "arguments": "not json"}}]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap());
        assert!(
            matches!(parsed, Err(Error::Provider { .. })),
            "got: {parsed:?}"
        );
    }

    #[test]
    fn empty_choices_is_a_provider_error() {
        let parsed = parse_response(json!({"choices": []}));
        assert!(
            matches!(parsed, Err(Error::Provider { .. })),
            "got: {parsed:?}"
        );
    }

    #[test]
    fn missing_usage_reports_zero() {
        let fixture = r#"{
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}]
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.usage, Usage::default());
    }

    #[test]
    fn base_url_defaults_and_overrides() {
        let provider = OpenAiCompatProvider::new("sk-test").unwrap();
        assert_eq!(provider.base_url(), "https://api.openai.com/v1");
        // Ollama-style override: base URL carries the version path.
        let overridden = provider.with_base_url("http://localhost:11434/v1");
        assert_eq!(overridden.base_url(), "http://localhost:11434/v1");
    }

    const REFUSAL: &str = r#"{"error":{"message":"Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.","type":"invalid_request_error","param":"max_tokens","code":"unsupported_parameter"}}"#;
    const CHAT_OK: &str = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
    const SSE_OK: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

    fn reply(status_line: &str, content_type: &str, body: &str) -> String {
        format!(
            "{status_line}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Loopback chat server: answers each connection with the next canned
    /// response and records the parsed JSON request body it received.
    async fn serve_chat(
        responses: Vec<String>,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                        let declared = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if raw.len() >= end + 4 + declared {
                            break;
                        }
                    }
                }
                let start = raw
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map_or(raw.len(), |i| i + 4);
                let body = serde_json::from_slice(&raw[start..]).unwrap_or(Value::Null);
                recorded.lock().expect("record lock").push(body);
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (addr, seen)
    }

    #[test]
    fn completion_tokens_host_rule() {
        for url in [
            "https://api.openai.com/v1",
            "https://API.OpenAI.com/v1",
            "https://myres.openai.azure.com/openai/v1",
        ] {
            assert!(host_takes_completion_tokens(url), "{url}");
        }
        for url in [
            "https://api.openai.com.evil.test/v1",
            "https://openrouter.ai/api/v1",
            "https://api.z.ai/api/paas/v4",
            "http://localhost:11434/v1",
            "http://127.0.0.1:18090/v1",
            "api.openai.com/v1",
        ] {
            assert!(!host_takes_completion_tokens(url), "{url}");
        }
    }

    #[test]
    fn token_limit_key_follows_the_host_and_the_remembered_choice() {
        let openai = OpenAiCompatProvider::new("k")
            .unwrap()
            .with_base_url("https://api.openai.com/v1");
        assert_eq!(openai.token_limit_key(), "max_completion_tokens");
        let zai = OpenAiCompatProvider::new("k")
            .unwrap()
            .with_base_url("https://api.z.ai/api/paas/v4");
        assert_eq!(zai.token_limit_key(), "max_tokens");
        zai.completion_tokens.store(true, Ordering::Relaxed);
        assert_eq!(zai.token_limit_key(), "max_completion_tokens");
    }

    #[test]
    fn with_token_key_renames_only_the_limit() {
        let body = build_body(&sample_request());
        let renamed = with_token_key(body.clone(), "max_completion_tokens");
        assert!(renamed.get("max_tokens").is_none());
        assert_eq!(renamed["max_completion_tokens"], 8192);
        let mut expected = body.clone();
        let object = expected.as_object_mut().unwrap();
        object.remove("max_tokens");
        object.insert("max_completion_tokens".into(), json!(8192));
        assert_eq!(renamed, expected);
        assert_eq!(with_token_key(body.clone(), "max_tokens"), body);
    }

    #[test]
    fn refusal_detection_matches_only_the_max_tokens_400() {
        let provider_error = |message: &str| Error::Provider {
            provider: PROVIDER_ID.into(),
            message: message.into(),
        };
        assert!(is_completion_tokens_refusal(&provider_error(&format!(
            "HTTP 400 Bad Request: {REFUSAL}"
        ))));
        for message in [
            format!("HTTP 429 Too Many Requests: {REFUSAL}"),
            format!("HTTP 500 Internal Server Error: {REFUSAL}"),
            "HTTP 400 Bad Request: Unsupported parameter: 'temperature' is not supported with this model.".to_string(),
            "HTTP 400 Bad Request: max_tokens is too large".to_string(),
        ] {
            assert!(!is_completion_tokens_refusal(&provider_error(&message)), "{message}");
        }
    }

    #[tokio::test]
    async fn non_streaming_retries_once_on_refusal_and_remembers() {
        let (addr, seen) = serve_chat(vec![
            reply("HTTP/1.1 400 Bad Request", "application/json", REFUSAL),
            reply("HTTP/1.1 200 OK", "application/json", CHAT_OK),
            reply("HTTP/1.1 200 OK", "application/json", CHAT_OK),
        ])
        .await;
        let provider = OpenAiCompatProvider::new("")
            .unwrap()
            .with_base_url(format!("http://{addr}/v1"));
        let req = std::sync::Arc::new(sample_request());
        provider
            .turn(req.clone())
            .await
            .expect("retried turn succeeds");
        provider.turn(req).await.expect("remembered turn succeeds");

        let bodies = seen.lock().unwrap().clone();
        assert_eq!(
            bodies.len(),
            3,
            "one refused send, one retry, one more turn"
        );
        assert_eq!(bodies[0]["max_tokens"], 8192);
        assert!(bodies[1].get("max_tokens").is_none());
        assert_eq!(bodies[1]["max_completion_tokens"], 8192);
        assert!(bodies[2].get("max_tokens").is_none());
        assert_eq!(bodies[2]["max_completion_tokens"], 8192);
    }

    #[tokio::test]
    async fn non_streaming_other_400s_are_not_retried() {
        let other =
            r#"{"error":{"message":"Invalid value for 'temperature'.","param":"temperature"}}"#;
        let (addr, seen) = serve_chat(vec![reply(
            "HTTP/1.1 400 Bad Request",
            "application/json",
            other,
        )])
        .await;
        let provider = OpenAiCompatProvider::new("")
            .unwrap()
            .with_base_url(format!("http://{addr}/v1"));
        let err = provider
            .turn(std::sync::Arc::new(sample_request()))
            .await
            .expect_err("an unrelated 400 is an error");
        assert!(err.to_string().contains("HTTP 400"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 1, "no retry");
        assert_eq!(provider.token_limit_key(), "max_tokens");
    }

    #[tokio::test]
    async fn streaming_retries_once_on_refusal_and_remembers() {
        let (addr, seen) = serve_chat(vec![
            reply("HTTP/1.1 400 Bad Request", "application/json", REFUSAL),
            reply("HTTP/1.1 200 OK", "text/event-stream", SSE_OK),
            reply("HTTP/1.1 200 OK", "text/event-stream", SSE_OK),
        ])
        .await;
        let provider = OpenAiCompatProvider::new("")
            .unwrap()
            .with_base_url(format!("http://{addr}/v1"));
        let req = sample_request();
        for _ in 0..2 {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let parsed = provider
                .turn_streaming_inner(&req, tx)
                .await
                .expect("streamed turn succeeds");
            assert_eq!(parsed.text, "ok");
        }

        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[0]["max_tokens"], 8192);
        assert_eq!(bodies[1]["max_completion_tokens"], 8192);
        assert!(bodies[1].get("max_tokens").is_none());
        assert_eq!(bodies[2]["max_completion_tokens"], 8192);
        assert_eq!(bodies[2]["stream"], true);
        assert!(bodies[2].get("max_tokens").is_none());
    }

    fn stream_calls(chunks: &[Value]) -> Vec<ToolCall> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut acc = OaiStreamAccumulator::default();
        for tool_calls in chunks {
            let chunk = json!({"choices": [{"delta": {"tool_calls": tool_calls}}]});
            acc.ingest(&chunk.to_string(), &tx).unwrap();
        }
        acc.done = true;
        acc.finish("").unwrap().tool_calls
    }

    /// Parallel calls that all say index 0 are separate calls when their
    /// ids differ; fragments without an id still extend the latest one.
    #[test]
    fn stream_calls_sharing_an_index_split_on_a_new_id() {
        let calls = stream_calls(&[
            json!([{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{\"path\":"}}]),
            json!([{"index": 0, "function": {"arguments": "\"x\"}"}}]),
            json!([{"index": 0, "id": "b", "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"}}]),
        ]);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(
            (calls[0].id.as_str(), calls[0].name.as_str()),
            ("a", "read")
        );
        assert_eq!(calls[0].arguments["path"], "x");
        assert_eq!(
            (calls[1].id.as_str(), calls[1].name.as_str()),
            ("b", "bash")
        );
        assert_eq!(calls[1].arguments["command"], "ls");
    }

    /// With no index at all, a fragment goes to the latest call unless it
    /// brings a new id.
    #[test]
    fn stream_calls_without_an_index_split_on_a_new_id() {
        let calls = stream_calls(&[
            json!([{"id": "a", "function": {"name": "read", "arguments": "{\"path\":"}}]),
            json!([{"function": {"arguments": "\"x\"}"}}]),
            json!([{"id": "b", "function": {"name": "bash", "arguments": ""}}]),
            json!([{"function": {"arguments": "{\"command\":\"ls\"}"}}]),
        ]);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[0].arguments["path"], "x");
        assert_eq!(calls[1].id, "b");
        assert_eq!(calls[1].arguments["command"], "ls");
    }

    /// The well-formed shape is unchanged: distinct indexes, the id only on
    /// the first fragment (or repeated on every fragment), interleaved.
    #[test]
    fn stream_calls_with_distinct_indexes_still_interleave() {
        let calls = stream_calls(&[
            json!([{"index": 0, "id": "a", "function": {"name": "read", "arguments": ""}}]),
            json!([{"index": 1, "id": "b", "function": {"name": "bash", "arguments": ""}}]),
            json!([{"index": 0, "id": "a", "function": {"arguments": "{\"path\":\"x\"}"}}]),
            json!([{"index": 1, "function": {"arguments": "{\"command\":\"ls\"}"}}]),
        ]);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(calls[0].arguments["path"], "x");
        assert_eq!(calls[1].arguments["command"], "ls");
    }

    /// One turn that `service` streams in `chunks`, and the same turn as a
    /// message of the next request.
    fn turn_from(service: Service, model: &str, chunks: &[Value]) -> teumi_core::Message {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut acc = OaiStreamAccumulator {
            reasoning: Reasoning::from(service),
            ..OaiStreamAccumulator::default()
        };
        for delta in chunks {
            let chunk = json!({ "choices": [{ "delta": delta }] });
            acc.ingest(&chunk.to_string(), &tx).unwrap();
        }
        acc.done = true;
        let turn = acc.finish(model).unwrap();
        let mut message = Message::assistant(turn.text);
        message.tool_calls = turn.tool_calls;
        message.provider_blocks = turn.provider_blocks;
        message
    }

    fn sent(service: Service, model: &str, message: &Message) -> Value {
        let mut req = sample_request();
        req.model = model.into();
        req.messages = vec![message.clone()];
        let body = request_body(&req, Dialect::Plain, service);
        body["messages"].as_array().unwrap().last().unwrap().clone()
    }

    fn call_chunk() -> Value {
        json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{}"}}]})
    }

    /// OpenRouter's entries arrive in pieces and go back whole, in order, to
    /// the model that wrote them and to nobody else.
    #[test]
    fn openrouter_reasoning_returns_with_its_turn() {
        let model = "anthropic/claude-opus-5.5";
        let piece = |text: &str| {
            json!({"reasoning": text, "reasoning_details": [
                {"type": "reasoning.text", "index": 0, "format": "f", "text": text}]})
        };
        let encrypted = json!({"type": "reasoning.encrypted", "index": 1, "data": "ENC+/="});
        let message = turn_from(
            Service::OpenRouter,
            model,
            &[
                piece("first "),
                piece("second"),
                json!({"reasoning_details": [
                    {"type": "reasoning.text", "index": 0, "text": null, "signature": "SIG+/="}]}),
                json!({"reasoning_details": [encrypted]}),
                call_chunk(),
            ],
        );
        let details = json!([
            {"type": "reasoning.text", "index": 0, "format": "f", "text": "first second",
             "signature": "SIG+/="},
            encrypted
        ]);
        let back = sent(Service::OpenRouter, model, &message);
        assert_eq!(back["reasoning_details"], details);
        assert!(back.get("reasoning").is_none(), "the details say it all");

        // The same answer in one document is kept the same way.
        let whole = json!({"choices": [{"message": {
            "reasoning": "first second", "reasoning_details": details}}]});
        let whole = parse_answer(whole, Service::OpenRouter, model).unwrap();
        assert_eq!(whole.provider_blocks, message.provider_blocks);

        for (service, model) in [
            (Service::OpenRouter, "openai/gpt-6"),
            (Service::DeepSeek, model),
            (Service::Other, model),
        ] {
            let back = sent(service, model, &message);
            assert!(back.get("reasoning_details").is_none(), "{service:?}");
        }
    }

    /// Z.ai, DeepSeek and Moonshot take the plain text back in the field it
    /// came in. A server that promises nothing gets the request it always got.
    #[test]
    fn plain_reasoning_returns_in_its_own_field() {
        let chunks = [
            json!({"reasoning_content": "look "}),
            json!({"reasoning_content": "first"}),
            call_chunk(),
        ];
        for service in [Service::Zai, Service::DeepSeek, Service::Moonshot] {
            let message = turn_from(service, "m", &chunks);
            let back = sent(service, "m", &message);
            assert_eq!(back["reasoning_content"], "look first", "{service:?}");
        }
        let message = turn_from(Service::Other, "m", &chunks);
        assert!(message.provider_blocks.is_empty());
        let back = sent(Service::Other, "m", &message);
        assert!(back.get("reasoning_content").is_none());
        // An answer without reasoning, from an older chat or another model:
        // DeepSeek wants the field on every one, Kimi on those with calls.
        let mut plain = message.clone();
        plain.tool_calls.clear();
        plain.content = "Done.".into();
        for (service, model, call, words) in [
            (Service::DeepSeek, "deepseek-v4-pro", json!(""), json!("")),
            (Service::Moonshot, "kimi-k3", json!("."), Value::Null),
            (
                Service::Moonshot,
                "moonshot-v1-8k",
                Value::Null,
                Value::Null,
            ),
        ] {
            let field = |message| sent(service, model, message)["reasoning_content"].clone();
            assert_eq!((field(&message), field(&plain)), (call, words), "{model}");
        }
        assert!(sent(Service::Zai, "m", &message)
            .get("reasoning_content")
            .is_none());
    }

    /// A chat that went through every provider carries the reasoning of each.
    /// Whoever goes on with it gets its own back and nothing of the others,
    /// which it could refuse.
    #[test]
    fn a_chat_can_change_providers_and_come_back() {
        let block = |provider: &str, api: &str, kind: &str, payload: Value| ProviderBlock {
            provider: provider.into(),
            api: api.into(),
            kind: kind.into(),
            index: 0,
            payload,
            account: None,
        };
        let item = |mark: &str| json!({"type": "reasoning", "id": "rs", "encrypted_content": mark});
        let mut message = Message::assistant("ok");
        message.provider_blocks = vec![
            block(
                "anthropic",
                "messages",
                "thinking",
                json!({"type": "thinking", "thinking": "", "signature": "of-anthropic"}),
            ),
            block(
                "openai-responses",
                "responses",
                "reasoning",
                item("of-openai-responses"),
            ),
            block("chatgpt", "responses", "reasoning", item("of-chatgpt")),
            block(
                "openrouter",
                "chat/m",
                "reasoning_details",
                json!([{"text": "of-openrouter"}]),
            ),
            block("zai", "chat", "reasoning_content", json!("of-zai")),
            block(
                "deepseek",
                "chat",
                "reasoning_content",
                json!("of-deepseek"),
            ),
            block(
                "moonshot",
                "chat",
                "reasoning_content",
                json!("of-moonshot"),
            ),
        ];
        let mut req = sample_request();
        req.model = "m".into();
        req.messages = vec![Message::user("one"), message, Message::user("two")];
        let chat = |service| request_body(&req, Dialect::Plain, service);
        let mut claude = req.clone();
        claude.model = "claude-opus-5-5".into();
        for (body, own) in [
            (crate::anthropic::build_body(&claude), Some("of-anthropic")),
            (
                crate::openai_responses::build_body_for(&req, "openai-responses"),
                Some("of-openai-responses"),
            ),
            (
                crate::openai_responses::build_body(&req),
                Some("of-chatgpt"),
            ),
            (chat(Service::OpenRouter), Some("of-openrouter")),
            (chat(Service::Zai), Some("of-zai")),
            (chat(Service::DeepSeek), Some("of-deepseek")),
            (chat(Service::Moonshot), Some("of-moonshot")),
            (chat(Service::Other), None),
        ] {
            let body = body.to_string();
            let found: Vec<&str> = body
                .split('"')
                .filter(|word| word.starts_with("of-"))
                .collect();
            assert_eq!(found, Vec::from_iter(own));
        }
    }

    #[test]
    fn zai_is_asked_to_keep_thinking_only_where_it_is_on_by_default() {
        let thinking = |service, model: &str| {
            let mut req = sample_request();
            req.model = model.into();
            request_body(&req, Dialect::Zai, service)["thinking"].clone()
        };
        let keep = json!({"type": "enabled", "clear_thinking": false});
        assert_eq!(thinking(Service::Zai, "glm-5.3"), keep);
        assert_eq!(thinking(Service::Zai, "glm-4.7"), keep);
        assert!(thinking(Service::Zai, "glm-4.5-flash").is_null());
        assert!(thinking(Service::Other, "glm-5.3").is_null());
    }

    #[test]
    fn a_service_is_told_by_its_host() {
        for (url, service) in [
            ("https://openrouter.ai/api/v1", Service::OpenRouter),
            ("https://api.z.ai/api/coding/paas/v4", Service::Zai),
            ("https://open.bigmodel.cn/api/paas/v4", Service::Zai),
            ("https://api.deepseek.com", Service::DeepSeek),
            ("https://api.moonshot.ai/v1", Service::Moonshot),
            ("https://api.groq.com/openai/v1", Service::Other),
            ("https://notopenrouter.ai/v1", Service::Other),
            ("http://localhost:11434/v1", Service::Other),
        ] {
            assert_eq!(Service::of(url), service, "{url}");
        }
    }

    /// Reasoning that no longer fits the conversation is refused once: the
    /// request goes again without it, later requests leave it out, and newer
    /// reasoning still goes along.
    #[tokio::test]
    async fn refused_reasoning_is_left_out_from_then_on() {
        let refusal = reply(
            "HTTP/1.1 400 Bad Request",
            "application/json",
            r#"{"error":{"message":"Provider returned error"}}"#,
        );
        let ok = reply("HTTP/1.1 200 OK", "application/json", CHAT_OK);
        let (addr, seen) = serve_chat(vec![refusal, ok.clone(), ok]).await;
        let mut provider = OpenAiCompatProvider::new("")
            .unwrap()
            .with_base_url(format!("http://{addr}/v1"));
        provider.service = Service::OpenRouter;
        let turn = |text: &str| {
            let details = json!([{"type": "reasoning.text", "index": 0, "text": text}]);
            turn_from(
                Service::OpenRouter,
                "m",
                &[json!({"content": "ok", "reasoning_details": details})],
            )
        };
        let mut req = sample_request();
        req.model = "m".into();
        req.messages = vec![Message::user("one"), turn("old")];
        provider
            .turn(std::sync::Arc::new(req.clone()))
            .await
            .unwrap();
        req.messages.extend([Message::user("two"), turn("new")]);
        provider.turn(std::sync::Arc::new(req)).await.unwrap();

        let seen = seen.lock().unwrap();
        let reasoning: Vec<Vec<String>> = seen
            .iter()
            .map(|body| {
                let messages = body["messages"].as_array().unwrap().iter();
                messages
                    .filter_map(|m| m["reasoning_details"][0]["text"].as_str())
                    .map(str::to_string)
                    .collect()
            })
            .collect();
        assert_eq!(reasoning, [vec!["old"], vec![], vec!["new"]]);
    }

    /// A streamed Gemini call: its signature is kept, goes back on the same
    /// call to Google, and to nobody else.
    #[test]
    fn a_gemini_thought_signature_returns_with_its_call() {
        let signed = json!({ "google": { "thought_signature": "SIG/+==" } });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut acc = OaiStreamAccumulator::default();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "a", "function": {"name": "read", "arguments": "{}"},
                 "extra_content": signed}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 1, "id": "b", "function": {"name": "read", "arguments": "{}"}}]},
                "finish_reason": "tool_calls"}]}),
        ] {
            acc.ingest(&chunk.to_string(), &tx).unwrap();
        }
        acc.done = true;
        let turn = acc.finish("").unwrap();
        let whole = parse_response(json!({"choices": [{"finish_reason": "tool_calls", "message": {
            "tool_calls": [
                {"id": "a", "function": {"name": "read", "arguments": "{}"}, "extra_content": signed},
                {"id": "b", "function": {"name": "read", "arguments": "{}"}},
        ]}}]}))
        .unwrap();
        assert_eq!(turn.provider_blocks, whole.provider_blocks);

        let mut message = teumi_core::Message::assistant("");
        message.tool_calls = turn.tool_calls;
        message.provider_blocks = turn.provider_blocks;
        let mut req = sample_request();
        req.model = "gemini-4-carbon".into();
        req.messages = vec![message];
        let calls = |req: &TurnRequest, dialect| {
            let body = build_body_for(req, dialect);
            let messages = body["messages"].as_array().unwrap();
            messages.last().unwrap()["tool_calls"].clone()
        };
        let sent = calls(&req, Dialect::Gemini);
        assert_eq!(sent[0]["extra_content"], signed);
        assert!(sent[1].get("extra_content").is_none(), "only what came");
        assert!(calls(&req, Dialect::Plain)[0]
            .get("extra_content")
            .is_none());

        // The same history from another model has no signature to give back.
        req.messages[0].provider_blocks.clear();
        let sent = calls(&req, Dialect::Gemini);
        assert_eq!(
            sent[0]["extra_content"]["google"]["thought_signature"],
            NO_SIGNATURE
        );
        assert!(sent[1].get("extra_content").is_none());
        req.model = "gemini-2.5-pro".into();
        assert!(calls(&req, Dialect::Gemini)[0]
            .get("extra_content")
            .is_none());
    }

    #[test]
    fn effort_uses_the_words_each_provider_takes() {
        let word = |dialect, model, effort| reasoning_effort_word(dialect, model, effort);
        use Dialect::{Gemini, Zai};
        assert_eq!(word(Gemini, "gemini-4-neon", Effort::Max), "xhigh");
        assert_eq!(word(Gemini, "gemini-4-carbon", Effort::Max), "high");
        assert_eq!(word(Zai, "glm-5.4", Effort::Medium), "high");
        assert_eq!(word(Zai, "glm-5.3-flash", Effort::Xhigh), "max");
        assert_eq!(word(Zai, "glm-5.2", Effort::Medium), "medium");
        assert_eq!(word(Dialect::Plain, "glm-5.4", Effort::Max), "high");
    }
}
