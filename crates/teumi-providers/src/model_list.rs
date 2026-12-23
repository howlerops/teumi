//! `GET` the model list of a provider that documents one. Reading a list is
//! free of charge everywhere; it needs the key, except on OpenRouter, where
//! it is sent all the same so that the list is the account's own.

use crate::http::{build_client, check_status, MAX_SSE_BUFFER};
use futures::StreamExt;
use std::time::Duration;
use teumi_core::{Error, Result};

/// One answer's total deadline.
const DEADLINE: Duration = Duration::from_secs(20);

/// The header that carries the key, and the list's address. `None` for a
/// provider with no documented list.
fn endpoint(provider: &str) -> Option<(Header, &'static str)> {
    Some(match provider {
        "anthropic" => (
            Header::XApiKey,
            "https://api.anthropic.com/v1/models?limit=1000",
        ),
        "openai-compat" => (Header::Bearer, "https://api.openai.com/v1/models"),
        "google" => (
            Header::Google,
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000",
        ),
        "groq" => (Header::Bearer, "https://api.groq.com/openai/v1/models"),
        "cerebras" => (Header::Bearer, "https://api.cerebras.ai/v1/models"),
        "mistral" => (Header::Bearer, "https://api.mistral.ai/v1/models"),
        "openrouter" => (Header::Bearer, "https://openrouter.ai/api/v1/models"),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Header {
    XApiKey,
    Bearer,
    Google,
}

/// The variable that points a provider at another server. Its models are not
/// the provider's own then, so the list is not asked for.
pub fn base_url_var(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "anthropic" => "ANTHROPIC_BASE_URL",
        "openai-compat" => "OPENAI_BASE_URL",
        "google" => "GOOGLE_BASE_URL",
        "groq" => "GROQ_BASE_URL",
        "cerebras" => "CEREBRAS_BASE_URL",
        "mistral" => "MISTRAL_BASE_URL",
        "openrouter" => "OPENROUTER_BASE_URL",
        _ => return None,
    })
}

/// What `provider` lists for `key`, as it answered.
pub async fn fetch(provider: &str, key: &str) -> Result<serde_json::Value> {
    let (header, url) = endpoint(provider).ok_or_else(|| {
        Error::Config(format!("{provider} documents no model list"), String::new())
    })?;
    fetch_from(provider, header, url, key).await
}

async fn fetch_from(
    provider: &str,
    header: Header,
    url: &str,
    key: &str,
) -> Result<serde_json::Value> {
    let request = build_client()?.get(url).timeout(DEADLINE);
    let request = match header {
        Header::XApiKey => request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        Header::Bearer => request.header("Authorization", format!("Bearer {key}")),
        Header::Google => request.header("x-goog-api-key", key),
    };
    let response = request
        .send()
        .await
        .map_err(|err| crate::transport_error(provider, err))?;
    let mut chunks = check_status(provider, response).await?.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = chunks.next().await {
        body.extend_from_slice(&chunk.map_err(|err| crate::transport_error(provider, err))?);
        if body.len() > MAX_SSE_BUFFER {
            return Err(Error::Provider {
                provider: provider.into(),
                message: "the model list is too large".into(),
            });
        }
    }
    serde_json::from_slice(&body).map_err(|err| Error::Provider {
        provider: provider.into(),
        message: format!("malformed model list: {err}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn a_provider_with_a_list_can_be_pointed_elsewhere() {
        for provider in ["anthropic", "openai-compat", "google", "openrouter"] {
            assert!(endpoint(provider).is_some_and(|(_, url)| url.starts_with("https://")));
            assert!(base_url_var(provider).is_some());
        }
        assert!(endpoint("zai").is_none());
        assert!(endpoint("chatgpt").is_none());
    }

    #[tokio::test]
    async fn the_key_goes_in_the_header_and_the_list_comes_back() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buffer = [0u8; 1024];
                let n = socket.read(&mut buffer).await.unwrap();
                seen.extend_from_slice(&buffer[..n]);
            }
            let body = r#"{"data":[]}"#;
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8(seen).unwrap().to_ascii_lowercase()
        });
        let list = fetch_from("anthropic", Header::XApiKey, &url, "sk-test")
            .await
            .unwrap();
        assert_eq!(list, serde_json::json!({"data": []}));
        let request = server.await.unwrap();
        assert!(request.starts_with("get /v1/models"), "{request}");
        assert!(request.contains("x-api-key: sk-test"), "{request}");
        assert!(!request.contains("authorization"), "{request}");
    }
}
