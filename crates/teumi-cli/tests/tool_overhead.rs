//! G7 CI guard: per-call harness overhead must not regress by an order of
//! magnitude. Runs `teumi bench tools --check` on a small synthetic tree;
//! the thresholds are the plan's targets times 5 (times 20 in an unoptimised
//! build), so a busy CI machine does not flake it, but a grep that went
//! sequential again, a preflight that spawns a shell for every command, or
//! change detection that scans the tree twice does.

use std::process::Command;

#[test]
fn tool_overhead_stays_within_generous_limits_on_a_small_tree() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_teumi"))
        .args([
            "bench", "tools", "--check", "--files", "1500", "--runs", "5",
        ])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("cfg"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .current_dir(home.path())
        .output()
        .expect("run teumi bench tools");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "tool overhead check failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("check: ok"), "{stdout}");
    for row in [
        "grep (common pattern, capped)",
        "glob (**/*.rs, capped)",
        "bash change detection",
        "preflight check",
    ] {
        assert!(stdout.contains(row), "row `{row}` missing:\n{stdout}");
    }
}
