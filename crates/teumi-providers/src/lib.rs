//! teumi-providers — `ModelProvider` implementations for Teumi.
//!
//! LEDGER items: P1 (Anthropic Messages), P2 (OpenAI-compatible chat
//! completions), P3 (factory from env/config), P4 (retry/backoff with an
//! error taxonomy mapped onto [`teumi_core::Error`]), S1 (SSE streaming as
//! inherent `turn_streaming` methods on the concrete providers — no trait
//! change; see [`stream`]).
//!
//! Tests never touch the network: request shapes are asserted through the
//! pure `build_body` functions and responses through recorded-JSON fixtures.
//! Streaming (S1) additionally runs against a scripted local HTTP server
//! serving SSE fixtures (see `tests/streaming_fixtures.rs`).

pub mod accounts;
pub mod anthropic;
mod chat_reasoning;
pub mod claude_code;
pub mod factory;
pub mod http;
pub mod model_list;
pub mod openai_compat;
pub mod openai_responses;
pub mod overlay;
pub mod retry;
pub mod routers;
pub use routers::{KevRouter, LlmJudgeRouter};
pub mod stream;

pub use anthropic::{cache_ttl, set_cache_ttl, AnthropicProvider, CacheTtl};
pub use factory::{
    is_openai_host, provider_from_config, provider_from_env, provider_from_env_with,
};
pub use openai_compat::OpenAiCompatProvider;
pub use openai_responses::OpenAiResponsesProvider;
pub use retry::{with_retry, DelayFn, RetryConfig, RetryingProvider};
pub use stream::{parse_sse_stream, StreamDelta};

use teumi_core::Error;

/// Classify a reqwest transport failure into the message taxonomy understood
/// by [`retry::is_retryable`]: `timeout: …`, `connection error: …`,
/// `request failed: …`. Never includes credentials.
pub(crate) fn transport_error(provider: &str, err: reqwest::Error) -> Error {
    let detail = with_causes(&err);
    let message = if err.is_timeout() {
        format!("timeout: {detail}")
    } else if err.is_connect() {
        format!("connection error: {detail}")
    } else {
        format!("request failed: {detail}")
    };
    Error::Provider {
        provider: provider.to_string(),
        message,
    }
}

/// An error's text followed by its `source()` chain, joined with `: `.
/// reqwest's own Display stops at "error sending request for url (...)";
/// the reason a user can act on (an untrusted certificate, a name that
/// does not resolve, a refused connection) is further down the chain.
/// A cause whose text is already in the message is skipped, since many
/// wrappers repeat their source in their own Display.
pub(crate) fn with_causes(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    // Bounded: a chain is a few links; a cycle must not hang the turn.
    for _ in 0..8 {
        let Some(cause) = source else { break };
        let text = cause.to_string();
        if !text.is_empty() && !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = cause.source();
    }
    out
}

/// Build the canonical non-success HTTP error: `HTTP <status>: <detail>`.
/// JSON bodies use the upstream `error.message` (or `message`) when present
/// so the TUI shows a sentence instead of raw JSON; otherwise a flat snippet.
/// [`retry::is_retryable`] parses this shape to decide on retries.
pub(crate) fn http_error(provider: &str, status: reqwest::StatusCode, body: &str) -> Error {
    let mut detail = http_error_detail(body);
    // OpenAI's name for reasoning of another account: what the caller goes by.
    const FOREIGN: &str = "invalid_encrypted_content";
    if body.contains(FOREIGN) && !detail.contains(FOREIGN) {
        detail.push_str(&format!(" ({FOREIGN})"));
    }
    Error::Provider {
        provider: provider.to_string(),
        message: format!("HTTP {status}: {detail}"),
    }
}

/// Prefer a provider error sentence; fall back to a single-line body snippet.
pub(crate) fn http_error_detail(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        for path in ["/error/message", "/message"] {
            if let Some(message) = value.pointer(path).and_then(|v| v.as_str()) {
                let trimmed = message.trim();
                if !trimmed.is_empty() {
                    return snippet(trimmed, 300);
                }
            }
        }
    }
    snippet(body, 300)
}

/// First `max_chars` characters of `s` on a single line, with an ellipsis
/// when truncated. Used to keep upstream error bodies out of logs/summaries.
pub(crate) fn snippet(s: &str, max_chars: usize) -> String {
    let mut out: String = s
        .chars()
        .take(max_chars)
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);
    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|l| l as _)
        }
    }

    #[test]
    fn with_causes_appends_the_source_chain_once() {
        let err = Layer(
            "error sending request",
            Some(Box::new(Layer(
                "client error (Connect)",
                Some(Box::new(Layer(
                    "invalid peer certificate: UnknownIssuer",
                    None,
                ))),
            ))),
        );
        assert_eq!(
            with_causes(&err),
            "error sending request: client error (Connect): invalid peer certificate: UnknownIssuer"
        );
        // A wrapper that already prints its source is not repeated.
        let err = Layer(
            "connect failed: dns error",
            Some(Box::new(Layer("dns error", None))),
        );
        assert_eq!(with_causes(&err), "connect failed: dns error");
    }

    #[tokio::test]
    async fn transport_error_names_the_cause_and_keeps_its_prefix() {
        // Nothing listens on port 1: the connect fails without leaving the host.
        // no_proxy: the sandbox's HTTP proxy must not answer for it.
        let err = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("port 1 refuses");
        let bare = err.to_string();
        let Error::Provider { message, .. } = transport_error("test", err) else {
            panic!("provider error expected");
        };
        assert!(message.starts_with("connection error: "), "{message}");
        assert!(
            message.len() > "connection error: ".len() + bare.len(),
            "{message}"
        );
    }

    #[test]
    fn snippet_is_single_line_and_truncated() {
        assert_eq!(snippet("a\nb", 10), "a b");
        assert_eq!(snippet("abcdef", 3), "abc…");
        assert_eq!(snippet("abc", 10), "abc");
    }

    #[test]
    fn http_error_detail_prefers_json_error_message() {
        assert_eq!(
            http_error_detail(
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#
            ),
            "Rate limited"
        );
        assert_eq!(
            http_error_detail(r#"{"error":{"message":"nope","type":"invalid_request_error"}}"#),
            "nope"
        );
        assert_eq!(http_error_detail("plain\ntext"), "plain text");
    }
}
