//! Claude Code OAuth inference fingerprint (aligned with oh-my-pi / Claude Code
//! 2.1.336). Subscription Messages requests must look like the official CLI.

use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Pinned Claude Code CLI version on the Anthropic wire.
pub const DEFAULT_CLAUDE_CODE_VERSION: &str = "2.1.336";
/// `@anthropic-ai/sdk` version bundled by that Claude Code release.
pub const CLAUDE_CODE_SDK_VERSION: &str = "0.128.0";
/// Opening of Claude Code's billing system block.
pub const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
/// Identity block prepended by Claude Code's CLI runtime.
pub const SYSTEM_INSTRUCTION: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
/// Wire-only prefix for custom tools (built-ins stay unprefixed).
pub const TOOL_PREFIX: &str = "_";
const CCH_PLACEHOLDER: &str = "cch=00000";
const CCH_SEED: u64 = 0x4d_65_92_18_e3_2a_32_68;
const BILLING_SALT: &str = "59cf53e54c78";

const BUILTIN_TOOLS: &[&str] = &["web_search", "code_execution", "text_editor", "computer"];

/// Agent-turn `anthropic-beta` list (Claude Code 2.1.336 order), without
/// `context-1m` (OAuth hard-429s on that beta).
pub fn agent_betas(thinking: bool) -> Vec<&'static str> {
    let mut betas = vec![
        "claude-code-20250219",
        "oauth-2025-04-20",
        "interleaved-thinking-2025-05-14",
        "context-management-2025-06-27",
        "prompt-caching-scope-2026-01-05",
        "per-turn-control-2026-07-01",
        "mid-conversation-tool-changes-2026-07-01",
        "tool-provenance-2026-10-26",
        "thinking-token-count-2026-05-13",
        "mid-conversation-system-clear-at-2026-08-21",
    ];
    if thinking {
        betas.push("effort-2025-11-24");
        betas.push("thinking-binding-controls-2026-08-01");
    }
    betas.push("cache-diagnosis-2026-04-07");
    betas.push("fallback-credit-2026-06-01");
    betas
}

pub fn user_agent() -> String {
    format!(
        "claude-cli/{} (external, cli)",
        std::env::var("MODRON_CLAUDE_CODE_VERSION")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_CLAUDE_CODE_VERSION.into())
    )
}

pub fn stainless_headers() -> [(&'static str, String); 8] {
    [
        ("X-Stainless-Arch", stainless_arch().into()),
        ("X-Stainless-Lang", "js".into()),
        ("X-Stainless-OS", stainless_os().into()),
        (
            "X-Stainless-Package-Version",
            CLAUDE_CODE_SDK_VERSION.into(),
        ),
        ("X-Stainless-Retry-Count", "0".into()),
        ("X-Stainless-Runtime", "node".into()),
        ("X-Stainless-Runtime-Version", "v26.12.1".into()),
        ("X-Stainless-Timeout", "600".into()),
    ]
}

fn stainless_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "MacOS",
        "windows" => "Windows",
        "linux" => "Linux",
        "freebsd" => "FreeBSD",
        other => other,
    }
}

fn stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    }
}

/// Stable device id for `metadata.user_id` (install + optional account).
pub fn device_id(account_id: Option<&str>) -> String {
    let install = std::env::var("HOME").unwrap_or_else(|_| "modron".into());
    let mut hasher = Sha256::new();
    if let Some(account) = account_id.filter(|s| !s.is_empty()) {
        hasher.update(b"modron-claude-device-id-v2\0");
        hasher.update(install.as_bytes());
        hasher.update(b"\0");
        hasher.update(account.as_bytes());
    } else {
        hasher.update(b"modron-claude-device-id-v1:");
        hasher.update(install.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Minimal hex encoder (avoid a new crate for 32 bytes).
mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        const T: &[u8; 16] = b"0123456789abcdef";
        let bytes = bytes.as_ref();
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push(T[(b >> 4) as usize] as char);
            out.push(T[(b & 0xf) as usize] as char);
        }
        out
    }
}

/// Claude Code's `metadata.user_id` JSON shape.
pub fn metadata_user_id(session_id: &str, account_id: Option<&str>) -> String {
    let mut map = serde_json::Map::new();
    map.insert(
        "device_id".into(),
        serde_json::Value::String(device_id(account_id)),
    );
    if let Some(account) = account_id.filter(|s| !s.is_empty()) {
        map.insert(
            "account_uuid".into(),
            serde_json::Value::String(account.into()),
        );
    }
    map.insert(
        "session_id".into(),
        serde_json::Value::String(session_id.into()),
    );
    serde_json::Value::Object(map).to_string()
}

pub fn apply_tool_prefix(name: &str) -> String {
    if BUILTIN_TOOLS.iter().any(|b| b.eq_ignore_ascii_case(name)) {
        return name.into();
    }
    format!("{TOOL_PREFIX}{name}")
}

pub fn strip_tool_prefix(name: &str) -> String {
    name.strip_prefix(TOOL_PREFIX)
        .map(str::to_string)
        .unwrap_or_else(|| name.into())
}

/// Billing system block text with `cch=00000` placeholder (patched later).
pub fn billing_header(first_user_text: &str) -> String {
    let version = std::env::var("MODRON_CLAUDE_CODE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_CLAUDE_CODE_VERSION.into());
    let k: String = [4usize, 7, 20]
        .into_iter()
        .map(|i| first_user_text.chars().nth(i).unwrap_or('0'))
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(format!("{BILLING_SALT}{k}{version}").as_bytes());
    let suffix = hex::encode(hasher.finalize());
    let version_suffix = &suffix[..3];
    format!(
        "{BILLING_HEADER_PREFIX} cc_version={version}.{version_suffix}; cc_entrypoint=cli; {CCH_PLACEHOLDER};"
    )
}

/// Replace `cch=00000` with xxHash64(body) low-20-bits (5 hex chars).
pub fn patch_cch(body: &mut [u8]) -> bool {
    let marker = br#""system":[{"type":"text","text":"x-anthropic-billing-header:"#;
    let Some(marker_at) = find_subslice(body, marker) else {
        return false;
    };
    let search_from = marker_at + marker.len();
    let window_end = (search_from + 150).min(body.len());
    let Some(rel) = find_subslice(&body[search_from..window_end], CCH_PLACEHOLDER.as_bytes())
    else {
        return false;
    };
    let idx = search_from + rel;
    let hash = twox_hash::XxHash64::oneshot(CCH_SEED, body);
    let cch = format!("{:05x}", hash & 0xf_ffff);
    body[idx + 4..idx + 9].copy_from_slice(cch.as_bytes());
    true
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len())
        .position(|window| window == needle)
}

pub fn new_session_id() -> String {
    Uuid::new_v4().to_string()
}

pub fn new_request_id() -> String {
    Uuid::new_v4().to_string()
}

/// `x-claude-code-sandy-plover`: JSON list of wire tool names already
/// called in this conversation (from assistant `tool_use` blocks in the
/// outbound body). Caps match Claude Code.
pub fn tools_used_header(body: &serde_json::Value) -> String {
    const MAX_ENTRIES: usize = 64;
    const MAX_NAME_BYTES: usize = 256;
    const MAX_BYTES: usize = 7168;
    let mut seen = std::collections::BTreeSet::new();
    let mut entries: Vec<String> = Vec::new();
    let mut bytes = 2usize; // `[]`
    let Some(messages) = body.get("messages").and_then(|v| v.as_array()) else {
        return "[]".into();
    };
    for message in messages {
        if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get("content").and_then(|v| v.as_array()) else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
                continue;
            }
            let Some(name) = block.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            if name.len() > MAX_NAME_BYTES || !seen.insert(name.to_string()) {
                continue;
            }
            let entry = serde_json::json!({ "name": name }).to_string();
            let entry_bytes = entry.len() + usize::from(!entries.is_empty());
            if entries.len() == MAX_ENTRIES || bytes + entry_bytes > MAX_BYTES {
                break;
            }
            bytes += entry_bytes;
            entries.push(entry);
        }
    }
    format!("[{}]", entries.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_prefix_round_trips_custom_tools() {
        assert_eq!(apply_tool_prefix("bash"), "_bash");
        assert_eq!(strip_tool_prefix("_bash"), "bash");
        assert_eq!(apply_tool_prefix("web_search"), "web_search");
    }

    #[test]
    fn billing_header_carries_placeholder_and_patches() {
        let header = billing_header("hello world from modron");
        assert!(header.starts_with(BILLING_HEADER_PREFIX));
        assert!(header.contains(CCH_PLACEHOLDER));
        let mut body = format!(
            r#"{{"model":"x","messages":[],"system":[{{"type":"text","text":"{header}"}},{{"type":"text","text":"{SYSTEM_INSTRUCTION}"}}]}}"#
        )
        .into_bytes();
        assert!(patch_cch(&mut body));
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains(CCH_PLACEHOLDER));
        assert!(text.contains("cch="));
    }

    #[test]
    fn metadata_user_id_is_json_with_session() {
        let id = metadata_user_id("sess-1", Some("acct-1"));
        let value: serde_json::Value = serde_json::from_str(&id).unwrap();
        assert_eq!(value["session_id"], "sess-1");
        assert_eq!(value["account_uuid"], "acct-1");
        assert!(value["device_id"].as_str().unwrap().len() == 64);
    }

    #[test]
    fn tools_used_header_lists_assistant_tool_use_names() {
        let body = serde_json::json!({
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi"}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "name": "_bash", "id": "1"},
                    {"type": "tool_use", "name": "_bash", "id": "2"},
                    {"type": "tool_use", "name": "_read", "id": "3"}
                ]}
            ]
        });
        assert_eq!(
            tools_used_header(&body),
            r#"[{"name":"_bash"},{"name":"_read"}]"#
        );
        assert_eq!(tools_used_header(&serde_json::json!({})), "[]");
    }
}
