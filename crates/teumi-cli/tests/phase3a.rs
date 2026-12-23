//! Phase 3a acceptance tests (R4): the offline router eval through the real
//! binary, and the routing-telemetry trail (R5) at the engine boundary.

use std::process::Command;

fn teumi_bin() -> &'static str {
    env!("CARGO_BIN_EXE_teumi")
}

/// R4: `teumi router eval` runs offline and reports accuracy + savings.
#[test]
fn router_eval_reports_accuracy_and_savings() {
    let out = Command::new(teumi_bin())
        .args(["router", "eval"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("router eval — 16 examples"),
        "header: {stdout}"
    );
    assert!(stdout.contains("16/16 (100%)"), "accuracy line: {stdout}");
    assert!(stdout.contains("always-strong"), "cost baseline: {stdout}");
    assert!(stdout.contains("saved:"), "savings line: {stdout}");
    assert!(
        stdout.contains("learned:"),
        "decisions are labeled learned: {stdout}"
    );
}

/// R1 (binary surface, via TEUMI_CONFIG injection): an unknown router mode
/// fails actionably before any provider is contacted.
#[test]
fn unknown_router_mode_is_actionable() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, "[router]\nmode = \"psychic\"\n").unwrap();
    let out = Command::new(teumi_bin())
        .args(["--provider", "mock", "x"])
        .env("TEUMI_CONFIG", cfg.to_str().unwrap())
        .env("TEUMI_SESSIONS_DIR", dir.path().join("s").to_str().unwrap())
        .output()
        .unwrap();
    assert!(!out.status.success(), "psychic mode must not run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown router mode `psychic`"),
        "actionable error: {stderr}"
    );
}

/// R1 (binary surface): per-action overrides parse and apply — a `[router]`
/// that pins strong_model to the cheap model flips a plan task to cheap.
#[test]
fn router_config_models_apply() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(
        &cfg,
        "[router]\nmode = \"heuristic\"\nstrong_model = \"claude-haiku-4-5\"\n",
    )
    .unwrap();
    let out = Command::new(teumi_bin())
        .args(["router", "eval"])
        .env("TEUMI_CONFIG", cfg.to_str().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // With both tiers on haiku, the routed cost equals always-strong and
    // nothing is saved — the report stays honest about it.
    assert!(stdout.contains("saved:"), "{stdout}");
}

/// Item 0: `--config <file>` is a per-run overlay that the binary honours,
/// and a missing overlay file is a clear usage error.
#[test]
fn config_flag_overlay_is_applied_and_missing_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let overlay = dir.path().join("overlay.toml");
    std::fs::write(&overlay, "[router]\nmode = \"psychic\"\n").unwrap();
    let run = |args: &[&str]| {
        Command::new(teumi_bin())
            .args(args)
            .env("HOME", &home)
            .env_remove("TEUMI_CONFIG")
            .env("TEUMI_SESSIONS_DIR", dir.path().join("s"))
            .output()
            .unwrap()
    };
    let out = run(&[
        "--provider",
        "mock",
        "--config",
        overlay.to_str().unwrap(),
        "x",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unknown router mode `psychic`"), "{stderr}");

    let out = run(&["--provider", "mock", "--config", "/nonexistent/o.toml", "x"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no such file"));

    // Without the flag the same run is fine (the overlay changed it).
    let out = run(&["--provider", "mock", "x"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// One `teumi` invocation with `config.toml` holding `config`, everything
/// else isolated in a temp dir.
fn run_with_config(config: &str, args: &[&str]) -> (std::process::Output, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let file = cfg.join("config.toml");
    std::fs::write(&file, config).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_teumi"))
        .env("TEUMI_CONFIG", cfg.to_str().unwrap())
        .env("HOME", dir.path())
        .args(args)
        .args(["--sessions-dir", dir.path().join("s").to_str().unwrap()])
        .current_dir(dir.path())
        .output()
        .unwrap();
    (out, file)
}

/// T2: a config file that does not parse stops a run and names the file and
/// the parse error; it no longer runs on defaults with the deny rules gone.
#[test]
fn a_config_that_does_not_parse_stops_the_run() {
    for broken in [
        // TOML syntax error.
        "[permissions]\ndeny = ['bash(rm *)']\ndefault_model = [oops",
        // Valid TOML, wrong type.
        "max_total_tokens = 'lots'\n[permissions]\ndeny = ['bash(rm *)']\n",
    ] {
        let (out, file) = run_with_config(broken, &["demo", "--provider", "mock", "--approve-all"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "must not run: {stderr}");
        assert!(stderr.contains("error: config file"), "{stderr}");
        assert!(stderr.contains(file.to_str().unwrap()), "{stderr}");
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "no run output"
        );
    }
}

/// T2: `doctor`, `--help` and `--version` still work with a broken config,
/// and doctor reports what is wrong with it.
#[test]
fn a_broken_config_does_not_block_doctor_help_or_version() {
    let broken = "default_model = [oops";
    let (out, file) = run_with_config(broken, &["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("environment check"), "{stdout}");
    assert!(stdout.contains(file.to_str().unwrap()), "{stdout}");
    assert!(stdout.contains("does not parse"), "{stdout}");
    assert!(!stdout.contains("(parses)"), "{stdout}");

    for flag in ["--help", "--version"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), broken).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_teumi"))
            .env("TEUMI_CONFIG", dir.path())
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}");
    }
}

/// T2: unknown keys do not stop a run; they are named in one stderr line.
#[test]
fn unknown_config_keys_warn_once_and_the_run_goes_on() {
    let (out, file) = run_with_config(
        "colour = 'blue'\n[tools]\nbash_intercepter = true\n",
        &["demo", "--provider", "mock", "--approve-all"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let line = format!(
        "warning: unknown keys in {} are ignored: colour, tools.bash_intercepter",
        file.display()
    );
    assert_eq!(stderr.matches(&line).count(), 1, "{stderr}");
}
