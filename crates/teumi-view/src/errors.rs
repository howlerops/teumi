//! Provider errors as one readable line. The wire carries the provider's raw
//! reply (`provider `anthropic` error: HTTP 429 Too Many Requests: {"type":
//! "error","error":{"type":"rate_limit_error",...},"request_id":"req_..."}`);
//! both targets show [`provider_error_line`] instead and keep the raw text
//! one keypress away ([`error_detail_rows`]).

/// How many characters of the provider's own message a line keeps.
const MESSAGE_MAX: usize = 80;

/// How many characters of the request id a line keeps.
const REQUEST_ID_MAX: usize = 12;

/// The words for a provider error type (Anthropic and OpenAI spellings).
fn type_phrase(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "rate_limit_error" | "rate_limit_exceeded" | "tokens" | "requests" => "rate limited",
        "overloaded_error" | "server_is_overloaded" => "provider overloaded",
        "authentication_error" | "invalid_api_key" => "sign-in rejected",
        "permission_error" | "insufficient_permissions" => "not permitted",
        "invalid_request_error" => "invalid request",
        "api_error" | "server_error" => "provider error",
        "not_found_error" | "model_not_found" => "not found",
        "billing_error" | "insufficient_quota" => "out of quota",
        "timeout_error" => "provider timed out",
        _ => return None,
    })
}

/// The words for an HTTP status when the body names no known type.
fn status_phrase(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "invalid request",
        401 => "sign-in rejected",
        402 => "payment required",
        403 => "not permitted",
        404 => "not found",
        408 => "provider timed out",
        413 => "request too large",
        429 => "rate limited",
        500 => "provider error",
        502..=504 => "provider unavailable",
        529 => "provider overloaded",
        _ => return None,
    })
}

/// The string value of the first `"key":"..."` in `text` at or after `from`,
/// with the index just past it. Tolerates a truncated body and `\"` escapes.
fn json_string(text: &str, key: &str, from: usize) -> Option<(String, usize)> {
    let needle = format!("\"{key}\"");
    let at = from + text.get(from..)?.find(&needle)? + needle.len();
    let rest = text.get(at..)?.trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut value = String::new();
    let mut chars = rest.chars();
    let mut used = 0;
    while let Some(c) = chars.next() {
        used += c.len_utf8();
        match c {
            '"' => break,
            '\\' => {
                let next = chars.next()?;
                used += next.len_utf8();
                value.push(match next {
                    'n' | 't' | 'r' => ' ',
                    other => other,
                });
            }
            other => value.push(other),
        }
    }
    let end = text.len() - rest.len() + used;
    Some((value, end))
}

/// The first `"type":"..."` value in `text` that names a known error type.
fn error_type(text: &str) -> Option<(String, usize)> {
    let mut from = 0;
    while let Some((value, end)) = json_string(text, "type", from) {
        if type_phrase(&value).is_some() {
            return Some((value, end));
        }
        from = end;
    }
    None
}

/// The provider's error as one line, e.g. `anthropic: rate limited (429) ·
/// req_011C...`. Text that is not a provider error comes back unchanged.
pub fn provider_error_line(raw: &str) -> String {
    let raw = raw.trim();
    // `provider `NAME` error: HTTP 429 Too Many Requests: BODY`
    let provider = raw
        .strip_prefix("provider `")
        .and_then(|rest| rest.split_once('`'))
        .map(|(name, _)| name.to_string());
    let status = raw.find("HTTP ").and_then(|at| {
        let digits: String = raw[at + 5..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<u16>().ok()
    });
    let body_start = raw.find('{').unwrap_or(raw.len());
    let body = &raw[body_start..];
    let kind = error_type(body);
    if provider.is_none() && status.is_none() && kind.is_none() {
        return raw.to_string();
    }
    let phrase = kind
        .as_ref()
        .and_then(|(k, _)| type_phrase(k))
        .or_else(|| status.and_then(status_phrase))
        .unwrap_or("request failed");
    let mut line = String::new();
    if let Some(name) = &provider {
        line.push_str(name);
        line.push_str(": ");
    }
    line.push_str(phrase);
    if let Some(code) = status {
        line.push_str(&format!(" ({code})"));
    }
    // The provider's own words, when they say more than the type does.
    let message = kind
        .as_ref()
        .and_then(|_| json_string(body, "message", 0))
        .map(|(m, _)| m)
        .or_else(|| {
            (kind.is_none())
                .then(|| plain_tail(raw, body_start))
                .flatten()
        });
    if let Some(message) = message {
        let message = message.trim();
        if message.chars().count() > 5 && !message.eq_ignore_ascii_case(phrase) {
            line.push_str(" - ");
            line.push_str(&clip(message, MESSAGE_MAX));
        }
    }
    if let Some((id, _)) = json_string(body, "request_id", 0) {
        line.push_str(" \u{b7} ");
        line.push_str(&clip(&id, REQUEST_ID_MAX));
    }
    line
}

/// The text after `HTTP 429 Too Many Requests: ` when the body is not JSON.
fn plain_tail(raw: &str, body_start: usize) -> Option<String> {
    if body_start < raw.len() {
        return None;
    }
    let at = raw.find("HTTP ")?;
    let (_, tail) = raw[at..].split_once(": ")?;
    Some(tail.to_string())
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}\u{2026}", text.chars().take(max).collect::<String>())
    }
}

/// The raw error text as rows for the detail panel, cut at `width`
/// characters, under a title row. Empty when [`provider_error_line`] leaves
/// the text as it was (nothing is hidden).
pub fn error_detail_rows(raw: &str, width: usize) -> Vec<String> {
    let raw = raw.trim();
    if provider_error_line(raw) == raw {
        return Vec::new();
    }
    let mut rows = vec!["error (full text)".to_string()];
    let chars: Vec<char> = raw.chars().collect();
    rows.extend(
        chars
            .chunks(width.max(20))
            .map(|c| format!("  {}", c.iter().collect::<String>())),
    );
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: &str = "provider `anthropic` error: HTTP 429 Too Many Requests: \
{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Error\"},\
\"request_id\":\"req_011CXYZabcdefghijk\"}";

    #[test]
    fn a_rate_limit_is_one_short_line_with_the_request_id() {
        assert_eq!(
            provider_error_line(RATE),
            "anthropic: rate limited (429) \u{b7} req_011CXYZa\u{2026}"
        );
    }

    #[test]
    fn each_common_type_has_its_words() {
        let cases = [
            ("overloaded_error", 529, "provider overloaded"),
            ("authentication_error", 401, "sign-in rejected"),
            ("permission_error", 403, "not permitted"),
            ("invalid_request_error", 400, "invalid request"),
            ("api_error", 500, "provider error"),
            ("not_found_error", 404, "not found"),
        ];
        for (kind, code, words) in cases {
            let raw = format!(
                "provider `anthropic` error: HTTP {code} X: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"Error\"}}}}"
            );
            assert_eq!(
                provider_error_line(&raw),
                format!("anthropic: {words} ({code})"),
                "{kind}"
            );
        }
    }

    #[test]
    fn a_useful_message_is_kept_and_clipped() {
        let raw = "provider `openai` error: HTTP 400 Bad Request: {\"error\":{\"message\":\"max_tokens is too large for this model, lower it\",\"type\":\"invalid_request_error\"}}";
        assert_eq!(
            provider_error_line(raw),
            "openai: invalid request (400) - max_tokens is too large for this model, lower it"
        );
    }

    #[test]
    fn an_unknown_body_falls_back_to_the_status() {
        let raw = "provider `x` error: HTTP 503 Service Unavailable: upstream connect error";
        assert_eq!(
            provider_error_line(raw),
            "x: provider unavailable (503) - upstream connect error"
        );
    }

    #[test]
    fn other_text_is_left_alone() {
        assert_eq!(provider_error_line("refused"), "refused");
        assert_eq!(
            provider_error_line("not sent: socket closed"),
            "not sent: socket closed"
        );
    }

    #[test]
    fn a_truncated_body_still_reads() {
        let raw = "provider `anthropic` error: HTTP 429 Too Many Requests: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"mess";
        assert_eq!(provider_error_line(raw), "anthropic: rate limited (429)");
    }

    #[test]
    fn the_detail_keeps_the_raw_text_only_when_the_line_hid_something() {
        assert!(error_detail_rows("refused", 60).is_empty());
        let rows = error_detail_rows(RATE, 60);
        assert_eq!(rows[0], "error (full text)");
        let joined: String = rows[1..].iter().map(|r| r.trim_start()).collect();
        assert_eq!(joined, RATE);
        assert!(rows.iter().all(|r| r.chars().count() <= 62));
    }
}
