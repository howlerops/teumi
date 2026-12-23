//! The terminal's words for things the core names in shorthand: a model's
//! id, a provider, what the approval mode means for you.

use teumi_mobile_core::view::{AuthState, StatusKind, MODEL_AUTO_LABEL, MODEL_AUTO_NAME};
use teumi_mobile_core::{ApprovalModeWire, Phase, ViewModelSnapshot};

/// A model's name as its maker writes it: `gpt-5.4` is `GPT-5.4`,
/// `claude-sonnet-5-5` is `Claude Sonnet 5.5`. Anything else stays as it is.
pub fn model(id: &str) -> String {
    // No single name would be true for the next message.
    if matches!(id, MODEL_AUTO_NAME | MODEL_AUTO_LABEL) {
        return "chosen for you".into();
    }
    let bare = id.rsplit('/').next().unwrap_or(id);
    if let Some(rest) = bare.strip_prefix("gpt-") {
        let mut parts = rest.split('-');
        let mut out = format!("GPT-{}", parts.next().unwrap_or_default());
        for part in parts {
            out.push(' ');
            out.push_str(&capital(part));
        }
        return out;
    }
    let Some(rest) = bare.strip_prefix("claude-") else {
        return if bare.is_empty() { id.to_string() } else { bare.to_string() };
    };
    let mut out = String::from("Claude");
    let mut after_number = false;
    for part in rest.split('-') {
        let number = part.bytes().all(|b| b.is_ascii_digit());
        // A date is part of the id, not of the name.
        if number && part.len() >= 6 {
            continue;
        }
        out.push(if number && after_number { '.' } else { ' ' });
        out.push_str(&capital(part));
        after_number = number;
    }
    out
}

pub fn capital(word: &str) -> String {
    if word == "oss" {
        return "OSS".into();
    }
    let mut chars = word.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// A provider by the account you have there: the subscription and the API
/// key of one company go by different names.
pub fn provider(id: &str, label: &str, by_key: bool) -> String {
    match (id, by_key) {
        ("anthropic", false) => "Claude".into(),
        ("anthropic", true) => "Anthropic".into(),
        ("chatgpt", _) | ("openai-compat", false) => "ChatGPT".into(),
        ("openai-compat" | "openai", _) => "OpenAI".into(),
        ("zai", _) => "GLM (Z.ai)".into(),
        ("google", _) => "Google Gemini".into(),
        _ if label.is_empty() => capital(id),
        _ => label.to_string(),
    }
}

/// [`provider`] for an id in a snapshot, which knows how it is signed in.
pub fn provider_in(s: &ViewModelSnapshot, id: &str) -> String {
    let row = s.providers.iter().find(|row| row.id == id);
    let key = row.is_none_or(|row| {
        let state = teumi_mobile_core::view::auth_state(&row.id, &row.status, None);
        state != AuthState::Subscription
    });
    provider(id, row.map(|row| row.label.as_str()).unwrap_or_default(), key)
}

/// What Teumi does before it acts.
pub fn mode(mode: Option<ApprovalModeWire>, phase: Phase) -> &'static str {
    match mode {
        _ if phase == Phase::Plan => "plans first",
        Some(ApprovalModeWire::Ask) => "asks first",
        Some(ApprovalModeWire::Deny) => "only reads",
        Some(ApprovalModeWire::ApproveAll) | None => "runs without asking",
    }
}

/// The model doing the work, as the status names it (one place decides).
pub fn shown_model(s: &ViewModelSnapshot) -> String {
    let named = s.status_parts.iter().find(|part| part.kind == StatusKind::Model);
    match named.map(|part| part.text.as_str()) {
        // Nothing is signed in, so nothing can answer.
        _ if s.provider_setup.is_some() => "no AI account yet".into(),
        Some(MODEL_AUTO_LABEL) => "model chosen for you".into(),
        Some("teumi") | None => String::new(),
        Some(id) => model(id),
    }
}

/// How long ago an RFC 3339 time was.
pub fn ago(time: &str, now_ms: u64) -> String {
    let Some(then) = epoch_seconds(time) else { return String::new() };
    let minutes = (now_ms / 1000).saturating_sub(then) / 60;
    let many = |n: u64, unit: &str| match n {
        1 => format!("1 {unit} ago"),
        n => format!("{n} {unit}s ago"),
    };
    match minutes {
        0..=1 => "just now".into(),
        2..=59 => many(minutes, "minute"),
        60..=1439 => many(minutes / 60, "hour"),
        1440..=2879 => "yesterday".into(),
        2880..=43_199 => many(minutes / 1440, "day"),
        _ => many(minutes / 43_200, "month"),
    }
}

/// The seconds since 1970 of `2026-11-15T10:20:30Z` (or with an offset).
fn epoch_seconds(time: &str) -> Option<u64> {
    let part = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    let (y, m, d) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    let clock = part(11, 13)? * 3600 + part(14, 16)? * 60 + part(17, 19)?;
    let zone = time.get(19..)?.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.as_bytes().first() {
        Some(sign @ (b'+' | b'-')) => {
            let hours = zone.get(1..3)?.parse::<i64>().ok()?;
            let minutes = zone.get(4..6)?.parse::<i64>().ok()?;
            (hours * 3600 + minutes * 60) * if *sign == b'-' { -1 } else { 1 }
        }
        _ => 0,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let year = y.rem_euclid(400);
    let day = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = y.div_euclid(400) * 146_097 + year * 365 + year / 4 - year / 100 + day - 719_468;
    u64::try_from(days * 86_400 + clock - offset).ok()
}

/// The first letter up, for a line the core writes in lower case.
pub fn sentence(text: &str) -> String {
    let first = text.split(' ').next().unwrap_or_default();
    // A command, a path or a name keeps its own spelling.
    if first.contains(['/', '_', '.', '-', ':', '`']) {
        text.to_string()
    } else {
        capital(text)
    }
}

/// What is wrong with the connection, without the server's address.
pub fn connection(label: &str) -> String {
    let said: Vec<&str> = label
        .split(" \u{b7} ")
        .filter(|part| !part.contains("://") && !part.starts_with("started by"))
        .collect();
    sentence(&said.join(", "))
}

/// An error in the user's words where the core's are the system's.
pub fn trouble(error: &str) -> String {
    if error.starts_with("connect failed") || error == "connection closed" {
        return "Can't reach Teumi's server right now. It keeps trying.".to_string();
    }
    sentence(&teumi_view::terminal_text(error))
}

/// A note of the core that tells the user nothing they asked about.
pub fn noise(note: &str) -> bool {
    note.to_ascii_lowercase().starts_with("session created")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connection_is_named_without_its_address() {
        let label = "reconnecting \u{b7} ws://127.0.0.1:7699 \u{b7} started by teumi-app";
        assert_eq!(connection(label), "Reconnecting");
        assert_eq!(connection("reconnecting in 4s"), "Reconnecting in 4s");
    }

    #[test]
    fn models_go_by_their_names_and_unknown_ones_by_their_ids() {
        for (id, name) in [
            ("gpt-5.4", "GPT-5.4"),
            ("gpt-6-sol", "GPT-6 Sol"),
            ("claude-sonnet-4-5-20250929", "Claude Sonnet 4.5"),
            ("claude-haiku-5", "Claude Haiku 5"),
            ("openai/gpt-oss-120b", "GPT-oss 120b"),
            ("llama3.3:70b", "llama3.3:70b"),
            ("mock", "mock"),
        ] {
            assert_eq!(model(id), name);
        }
    }

    #[test]
    fn times_read_as_a_person_says_them() {
        let now = 1_000 * epoch_seconds("2026-12-23T15:00:00Z").expect("a time");
        assert_eq!(now, 1_798_038_000_000);
        for (time, text) in [
            ("2026-12-23T14:59:30Z", "just now"),
            ("2026-12-23T14:20:00.123Z", "40 minutes ago"),
            ("2026-12-23T07:00:00-07:00", "1 hour ago"),
            ("2026-12-22T12:00:00Z", "yesterday"),
            ("2026-12-01T12:00:00Z", "22 days ago"),
            ("not a time", ""),
        ] {
            assert_eq!(ago(time, now), text, "{time}");
        }
    }
}
