//! D4 — the prompt-budget CI gate: the real default registry's tool specs +
//! assembled system prompt must stay under 2048 estimated tokens. This is
//! the forcing function behind PLAN.md §3.1 ("token budget is a CI metric"):
//! any change that fattens the prompt or adds chatty tool descriptions
//! fails the build instead of silently taxing every turn.

use std::sync::Arc;
use teumi_core::{context::build_system_prompt, estimate_tokens};
use teumi_tools::{default_registry_with_memory, VerifyTool};

const BUDGET: u64 = 2048;

fn registry_with_verify() -> teumi_core::ToolRegistry {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = default_registry_with_memory(dir.path());
    registry.register(Arc::new(VerifyTool::new("cargo test --quiet")));
    registry
}

#[test]
fn default_registry_system_prompt_stays_under_budget() {
    let dir = tempfile::tempdir().unwrap();
    let registry = default_registry_with_memory(dir.path());
    let specs = registry.specs();
    let system = build_system_prompt(&specs, "");
    let spent = estimate_tokens(&system);
    assert!(
        spent < BUDGET,
        "system prompt + tool specs cost {spent} est. tokens (budget {BUDGET}) — \
         shorten descriptions or raise the budget deliberately"
    );
}

#[test]
fn with_verify_tool_registered_still_under_budget() {
    let registry = registry_with_verify();
    let specs = registry.specs();
    let system = build_system_prompt(&specs, "");
    let spent = estimate_tokens(&system);
    assert!(
        spent < BUDGET,
        "with verify: {spent} est. tokens (budget {BUDGET})"
    );
}

#[test]
fn typical_memory_section_still_under_budget() {
    let registry = registry_with_verify();
    let specs = registry.specs();
    // A realistic user-memory payload (index + a few entries).
    let memory = "## Memory\n- 2026-10-31 prefers small diffs\n- 2026-10-31 uses pnpm not npm\n\
                  - 2026-10-31 CI runs on self-hosted runners\n- 2026-10-31 main branch is protected\n";
    let system = build_system_prompt(&specs, memory);
    let spent = estimate_tokens(&system);
    assert!(
        spent < BUDGET,
        "with memory: {spent} est. tokens (budget {BUDGET})"
    );
}

#[test]
fn verify_tool_description_is_terse() {
    let registry = registry_with_verify();
    let spec = registry
        .specs()
        .into_iter()
        .find(|s| s.name == "verify")
        .expect("verify registered");
    assert!(
        spec.description.len() < 200,
        "verify spec must stay terse: {}",
        spec.description
    );
}

/// G1: the fix-cycle batching guidance lives in tool descriptions (the
/// system prompt has no room), so a trimmed description must not lose it.
#[test]
fn fix_cycle_batching_guidance_lives_in_tool_descriptions() {
    let registry = registry_with_verify();
    let specs = registry.specs();
    let desc = |name: &str| {
        specs
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} registered"))
            .description
            .clone()
    };
    assert!(
        desc("bash").contains("read every implicated file in one turn"),
        "{}",
        desc("bash")
    );
    // Scriggo, 2026-12-31: a full pass over the old code in every round.
    let older = "Old failure or yours? Run only that test on the old code";
    assert!(desc("bash").contains(older), "{}", desc("bash"));
    assert!(desc("edit").contains("run in parallel"), "{}", desc("edit"));
    assert!(desc("read").contains("run in parallel"), "{}", desc("read"));
}

/// The gates above count the assembled system text, which names each tool on
/// one line. The request a model is billed for also carries every visible
/// tool's full description and schema, more than twice as much. This gate
/// runs the real binary in an empty directory against a local endpoint and
/// measures what it sends first, so nothing can be left out of the count.
/// The ceiling sits just above the size of 2026-12-22; raise it only for
/// text that earns its cost on every request. Raised from 4,800 on 2026-12-31
/// for the formats of a chart and a form in the instructions (about 170): a
/// skill that has to be loaded first costs a whole request more each time.
const FIRST_REQUEST_BUDGET: u64 = 5_000;

#[test]
fn the_whole_first_request_stays_under_budget() {
    let request = first_request();
    let system: String = request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].to_string())
        .collect();
    let tools = request["tools"].as_array().expect("tools");
    let tool_tokens = |tool: &serde_json::Value| estimate_tokens(&tool.to_string());
    let spent = estimate_tokens(&system) + tools.iter().map(tool_tokens).sum::<u64>();
    let mut sizes: Vec<(u64, String)> = tools
        .iter()
        .map(|t| (tool_tokens(t), t["function"]["name"].to_string()))
        .collect();
    sizes.sort_by(|a, b| b.cmp(a));
    assert!(
        spent < FIRST_REQUEST_BUDGET,
        "the first request costs {spent} est. tokens (budget {FIRST_REQUEST_BUDGET}): \
         system {}, tools {sizes:?}",
        estimate_tokens(&system)
    );
    assert!(
        spent > FIRST_REQUEST_BUDGET - 700,
        "the first request shrank to {spent} est. tokens: lower FIRST_REQUEST_BUDGET to keep it"
    );
}

/// The body of the first chat request `teumi "hi"` makes.
fn first_request() -> serde_json::Value {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut raw = Vec::new();
            let mut chunk = [0u8; 16384];
            let body = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                raw.extend_from_slice(&chunk[..n]);
                let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                    if n == 0 {
                        break None;
                    }
                    continue;
                };
                let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0);
                if raw.len() >= end + 4 + length || n == 0 {
                    break Some(raw[end + 4..].to_vec());
                }
            };
            let reply = r#"{"choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            if let Some(json) = body.and_then(|b| serde_json::from_slice(&b).ok()) {
                let _ = tx.send(json);
                return;
            }
        }
    });
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_teumi"))
        .arg("hi")
        .args(["--provider", "openai-compat", "--model", "budget-model"])
        .args(["--working-dir", work.path().to_str().unwrap()])
        // A fresh user: no memory, config or personal files in the prompt.
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("OPENAI_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
        .env_remove("OPENAI_API_KEY")
        .output()
        .expect("run teumi");
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap_or_else(|_| {
            panic!(
                "no request arrived: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
}
