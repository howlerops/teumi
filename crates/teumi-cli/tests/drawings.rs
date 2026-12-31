//! `teumi "<task>"` prints the charts of an answer as markdown: a terminal
//! that nothing draws in, or the file it is sent to, has no use for the JSON.

use std::process::Command;

#[test]
fn a_run_without_the_app_prints_a_chart_as_markdown() {
    let dir = tempfile::tempdir().expect("a folder");
    let answer = "Sizes:\n\n```teumi-ui\n{\"type\":\"chart\",\"kind\":\"bar\",\"points\":[{\"label\":\"core\",\
                  \"value\":48210}]}\n```\n\nDone.";
    let script =
        serde_json::json!({"runs": [{"prompt": "how large", "turns": [{"text": answer}]}]});
    let path = dir.path().join("script.json");
    std::fs::write(&path, script.to_string()).expect("the script");
    let mut command = Command::new(env!("CARGO_BIN_EXE_teumi"));
    for (name, _) in std::env::vars() {
        if name.starts_with("TEUMI_") || name.starts_with("MODRON_") {
            command.env_remove(name);
        }
    }
    let out = command
        .args(["how large is it?", "--provider", "mock", "--no-mcp"])
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("TEUMI_MOCK_SCRIPT", &path)
        .output()
        .expect("teumi runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("| core | 48,210 |"), "{said}");
    assert!(!said.contains("teumi-ui"), "{said}");
}

/// The examples in the instructions are what the model copies: they have to
/// be drawn as they stand.
#[test]
fn the_drawings_in_the_instructions_can_be_read() {
    let prompt = teumi_core::context::build_system_prompt(&[], "");
    let mut kinds = Vec::new();
    for (at, _) in prompt.match_indices("{\"type\":") {
        let mut values =
            serde_json::Deserializer::from_str(&prompt[at..]).into_iter::<serde_json::Value>();
        let value = values.next().expect("a value").expect("whole JSON");
        assert!(
            teumi_view::gen_ui::read(&value.to_string()).is_some(),
            "{value}"
        );
        kinds.push(value["type"].as_str().unwrap_or_default().to_string());
    }
    assert_eq!(kinds, ["chart", "form"]);
}
