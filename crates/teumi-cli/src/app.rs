//! `teumi app`: start the NSH terminal app (`teumi-app-tui`, built from
//! app/) next to this binary. The app is a separate executable; this module
//! only finds it, sets `TEUMI_BIN` (and the old `MODRON_BIN`, for an old app
//! binary) so the app starts THIS server binary, and passes every remaining
//! argument through unchanged.
//!
//! Lookup order for the app binary:
//! 1. `TEUMI_APP_BIN` (or the old `MODRON_APP_BIN`; when set and non-empty it
//!    is authoritative: a path that is not a file is an error, with no
//!    fallback),
//! 2. `teumi-app-tui` next to the running `teumi` executable, then the old
//!    `modron-app-tui` there (an install that was upgraded in place),
//! 3. `teumi-app-tui` on `PATH`, then the old `modron-app-tui`.
//!
//! `teumi` with no subcommand is unchanged: it still starts the built-in UI.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The app's executable name (the `[[bin]]` name in app/Cargo.toml).
pub const APP_BIN: &str = "teumi-app-tui";
/// The app's executable name before the rename (old installs).
pub const LEGACY_APP_BIN: &str = "modron-app-tui";
/// Exit code when the app binary cannot be found.
pub const EXIT_NOT_FOUND: i32 = 2;

/// The app's file name on this platform.
pub(crate) fn app_file_name() -> String {
    format!("{APP_BIN}{}", std::env::consts::EXE_SUFFIX)
}

/// The pre-rename app file name on this platform.
pub(crate) fn legacy_app_file_name() -> String {
    format!("{LEGACY_APP_BIN}{}", std::env::consts::EXE_SUFFIX)
}

/// Find the app binary. `is_file` is the filesystem probe (injected in tests).
/// On failure the message names the three places that were checked.
pub fn find_app(
    env_app: Option<&OsStr>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let file_name = app_file_name();
    let legacy_file_name = legacy_app_file_name();
    let env_app = env_app.filter(|v| !v.is_empty());
    if let Some(value) = env_app {
        let path = PathBuf::from(value);
        return if is_file(&path) {
            Ok(path)
        } else {
            Err(format!(
                "teumi app: TEUMI_APP_BIN is set to {}, which is not a file",
                path.display()
            ))
        };
    }

    let beside_dir = current_exe.and_then(|exe| exe.parent());
    let beside = beside_dir.map(|dir| dir.join(&file_name));
    for name in [&file_name, &legacy_file_name] {
        if let Some(candidate) = beside_dir.map(|dir| dir.join(name)) {
            if is_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    if let Some(path_var) = path_var {
        for name in [&file_name, &legacy_file_name] {
            for dir in std::env::split_paths(path_var) {
                let candidate = dir.join(name);
                if is_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    let beside_text = match &beside {
        Some(path) => format!("{} (not found)", path.display()),
        None => "(the teumi executable path is unknown)".to_string(),
    };
    Err(format!(
        "teumi app: cannot find {APP_BIN}. Looked in:\n\
         \x20 1. TEUMI_APP_BIN (not set)\n\
         \x20 2. next to this teumi: {beside_text}\n\
         \x20 3. PATH (not found)\n\
         Run `teumi upgrade`: it installs {APP_BIN} next to teumi, and reinstalls the\n\
         current release when only the app is missing. Or get it from the release\n\
         archive (it is packaged next to teumi), or build it:\n\
         \x20 cd app && cargo build --release --bin {APP_BIN}\n\
         then put it next to teumi or set TEUMI_APP_BIN to its path."
    ))
}

/// The `TEUMI_BIN` value to give the app's child: the running teumi binary
/// unless `TEUMI_BIN` (or the old `MODRON_BIN`) is already set (non-empty).
/// `None` = leave it alone.
pub fn bin_for_app(existing: Option<&OsStr>, current_exe: Option<&Path>) -> Option<PathBuf> {
    if existing.is_some_and(|v| !v.is_empty()) {
        return None;
    }
    current_exe.map(Path::to_path_buf)
}

/// The arguments after `app` when the command line is `teumi app ...`.
/// `app` must be the first argument: everything after it, including `--`
/// and flags that teumi itself also defines, goes to the app untouched.
pub fn passthrough_args(argv: &[OsString]) -> Option<&[OsString]> {
    match argv.get(1) {
        Some(first) if first.as_os_str() == OsStr::new("app") => Some(&argv[2..]),
        _ => None,
    }
}

/// Start the app with `args` and extra environment, and return the process
/// exit code. On unix this replaces the process (`exec`) and returns only when
/// that fails.
pub fn launch_with(args: &[OsString], extra_env: &[(&str, OsString)]) -> i32 {
    let env_app = teumi_core::brand::env_var_os("TEUMI_APP_BIN");
    let current = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    let existing = teumi_core::brand::env_var_os("TEUMI_BIN");
    match plan_launch(
        args,
        extra_env,
        env_app.as_deref(),
        current.as_deref(),
        path_var.as_deref(),
        &|p: &Path| p.is_file(),
        existing.as_deref(),
    ) {
        Ok((app, command)) => run_command(command, &app),
        Err(message) => {
            eprintln!("{message}");
            EXIT_NOT_FOUND
        }
    }
}

/// Start the app for a mapped request (see [`request_from_cli`]): print the
/// notes for old flags first, then launch.
pub fn launch_request(request: &AppRequest) -> i32 {
    for note in &request.notes {
        eprintln!("{note}");
    }
    launch_with(&request.args, &request.env)
}

/// Find the app and build the command that starts it, without running it.
/// Errors carry the lookup message for a missing binary. The command gets
/// `TEUMI_BIN` and `MODRON_BIN` (unless already set), then `extra_env`.
pub fn plan_launch(
    args: &[OsString],
    extra_env: &[(&str, OsString)],
    env_app: Option<&OsStr>,
    current: Option<&Path>,
    path_var: Option<&OsStr>,
    is_file: &dyn Fn(&Path) -> bool,
    existing_bin: Option<&OsStr>,
) -> Result<(PathBuf, Command), String> {
    let app = find_app(env_app, current, path_var, is_file)?;
    let mut command = Command::new(&app);
    command.args(args);
    if let Some(bin) = bin_for_app(existing_bin, current) {
        teumi_core::brand::command_env_both(&mut command, "TEUMI_BIN", bin);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    Ok((app, command))
}

/// What `teumi` hands the app: its arguments, extra environment variables,
/// and one-line notes for old flags that no longer apply.
#[derive(Debug, Default, PartialEq)]
pub struct AppRequest {
    pub args: Vec<OsString>,
    pub env: Vec<(&'static str, OsString)>,
    pub notes: Vec<String>,
}

/// Map the parsed `teumi` command line of an interactive run (bare `teumi`
/// on a terminal, `teumi tui`) to the app's arguments.
///
/// - No `--resume`: `--new`, the fresh session the old terminal started.
/// - `--resume` (bare): `--continue`; `--resume <id>`: `--session <id>`.
/// - `--connect unix` / `unix:PATH`: `--socket`; `--connect ws://...`: `--url`.
/// - `--provider`, `--model`, `--working-dir`, `--sessions-dir`: the app passes
///   them to a server it starts. With `--connect` no server is started, so
///   they are dropped with a note.
/// - `--approval-mode` (also `--yolo` / `--approve-all`), `--effort`, `--goal`, `--agent`, `--sandbox`,
///   `--allow`, `--deny`: the app's own config flags (`--sandbox bubblewrap`
///   is `--sandbox bwrap`).
/// - `--verbose`: `RUST_LOG=debug` for the server the app starts (unless set).
/// - Limits, compaction and `--attach` have no app flag: each gets a note.
///
/// `rust_log` is the caller's `RUST_LOG`, if set.
pub(crate) fn request_from_cli(cli: &crate::Cli, rust_log: Option<&OsStr>) -> AppRequest {
    let mut request = AppRequest::default();
    let args = &mut request.args;
    let notes = &mut request.notes;

    match &cli.resume {
        Some(Some(id)) => {
            args.push("--session".into());
            args.push(id.to_string().into());
        }
        Some(None) => args.push("--continue".into()),
        None => args.push("--new".into()),
    }

    match cli.connect.as_deref() {
        None => {}
        Some("unix") => match teumi_server::pairing::default_data_dir() {
            Ok(dir) => {
                args.push("--socket".into());
                args.push(dir.join("serve.sock").into_os_string());
            }
            Err(err) => notes.push(format!("teumi: --connect unix: {err}; no socket to use")),
        },
        Some(target) => match target.strip_prefix("unix:") {
            Some(path) => {
                args.push("--socket".into());
                args.push(path.into());
            }
            None => {
                args.push("--url".into());
                args.push(target.into());
            }
        },
    }
    let remote = cli.connect.is_some();
    // Also with --connect: the app then refuses, as that server has its own.
    if cli.no_mcp {
        args.push("--no-mcp".into());
    }

    let working_dir = cli.working_dir.as_os_str();
    let working_dir_typed = cli.working_dir_typed;
    if remote {
        if cli.provider.is_some() || cli.model.is_some() || cli.pair || cli.no_pair {
            notes.push(
                "note: --provider and --model are not sent with --connect; the server keeps its own"
                    .into(),
            );
        }
        if working_dir_typed || cli.sessions_dir.is_some() {
            notes.push(
                "note: --working-dir and --sessions-dir apply only to a server teumi app starts; not with --connect"
                    .into(),
            );
        }
    } else {
        if cli.provider.is_some() || cli.model.is_some() {
            notes.push(
                "note: --provider, --model and --pair apply when teumi app starts the server; a server named by TEUMI_URL keeps its own"
                    .into(),
            );
        }
        if let Some(provider) = &cli.provider {
            args.push("--provider".into());
            args.push(provider.id().into());
        }
        if let Some(model) = &cli.model {
            args.push("--model".into());
            args.push(model.into());
        }
        if cli.pair {
            args.push("--pair".into());
        }
        if cli.no_pair {
            args.push("--no-pair".into());
        }
        if working_dir_typed {
            args.push("--working-dir".into());
            args.push(working_dir.to_owned());
        }
        if let Some(dir) = &cli.sessions_dir {
            args.push("--sessions-dir".into());
            args.push(dir.as_os_str().to_owned());
        }
    }

    match cli.approval_flag() {
        None => {}
        Some(teumi_core::ApprovalMode::ApproveAll) => args.push("--yolo".into()),
        Some(mode) => {
            args.push("--approval-mode".into());
            args.push(mode.word().into());
        }
    }
    if let Some(effort) = &cli.effort {
        args.push("--effort".into());
        args.push(effort.into());
    }
    if let Some(goal) = &cli.goal {
        args.push("--goal".into());
        args.push(goal.into());
    }
    if let Some(agent) = &cli.agent {
        args.push("--agent".into());
        args.push(agent.into());
    }
    if let Some(sandbox) = cli.sandbox {
        args.push("--sandbox".into());
        args.push(sandbox.app_word().into());
    }
    for tool in &cli.allow {
        args.push("--allow".into());
        args.push(tool.into());
    }
    for tool in &cli.deny {
        args.push("--deny".into());
        args.push(tool.into());
    }

    let dropped = [
        ("--max-input-tokens", cli.max_input_tokens.is_some()),
        ("--max-total-tokens", cli.max_total_tokens.is_some()),
        ("--max-turns", cli.max_turns.is_some()),
        ("--max-cost", cli.max_cost.is_some()),
        ("--compact-threshold", cli.compact_threshold.is_some()),
        ("--no-compact", cli.no_compact),
        ("--attach", !cli.attach.is_empty()),
    ];
    for (flag, typed) in dropped {
        if typed {
            notes.push(format!("note: {flag} does not apply in teumi app; ignored"));
        }
    }

    let mut env = Vec::new();
    if cli.verbose && rust_log.is_none_or(|v| v.is_empty()) {
        env.push(("RUST_LOG", OsString::from("debug")));
    }
    request.env = env;
    request
}

#[cfg(unix)]
fn run_command(mut command: Command, app: &Path) -> i32 {
    use std::os::unix::process::CommandExt;
    // exec only returns on failure.
    let err = command.exec();
    eprintln!("teumi app: cannot start {}: {err}", app.display());
    1
}

#[cfg(not(unix))]
fn run_command(mut command: Command, app: &Path) -> i32 {
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("teumi app: cannot start {}: {err}", app.display());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command as CliCommand};
    use clap::Parser;
    use std::collections::HashSet;

    fn probe(files: &[&str]) -> impl Fn(&Path) -> bool {
        let set: HashSet<PathBuf> = files.iter().map(PathBuf::from).collect();
        move |p: &Path| set.contains(p)
    }

    fn file_name() -> String {
        app_file_name()
    }

    #[test]
    fn env_var_wins_when_it_is_a_file() {
        let env = PathBuf::from("/opt/app/teumi-app-tui");
        let exe = PathBuf::from("/usr/bin/teumi");
        let found = find_app(
            Some(env.as_os_str()),
            Some(&exe),
            Some(OsStr::new("/usr/bin")),
            &probe(&["/opt/app/teumi-app-tui", "/usr/bin/teumi-app-tui"]),
        );
        assert_eq!(found, Ok(env));
    }

    #[test]
    fn env_var_that_is_not_a_file_is_an_error_with_no_fallback() {
        let exe = PathBuf::from("/usr/bin/teumi");
        let found = find_app(
            Some(OsStr::new("/nowhere/teumi-app-tui")),
            Some(&exe),
            None,
            &probe(&["/usr/bin/teumi-app-tui"]),
        );
        let err = found.unwrap_err();
        assert!(err.contains("TEUMI_APP_BIN is set to /nowhere/teumi-app-tui"));
    }

    #[test]
    fn empty_env_var_counts_as_unset() {
        let exe = PathBuf::from("/usr/bin/teumi");
        let found = find_app(
            Some(OsStr::new("")),
            Some(&exe),
            None,
            &probe(&["/usr/bin/teumi-app-tui"]),
        );
        assert_eq!(found, Ok(PathBuf::from("/usr/bin/teumi-app-tui")));
    }

    #[test]
    fn next_to_the_running_teumi_beats_path() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let found = find_app(
            None,
            Some(&exe),
            Some(OsStr::new("/usr/local/bin:/home/u/bin")),
            &probe(&[
                "/opt/teumi/bin/teumi-app-tui",
                "/usr/local/bin/teumi-app-tui",
            ]),
        );
        assert_eq!(found, Ok(PathBuf::from("/opt/teumi/bin/teumi-app-tui")));
    }

    #[test]
    fn path_is_searched_in_order_when_not_next_to_teumi() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let found = find_app(
            None,
            Some(&exe),
            Some(OsStr::new("/a:/b")),
            &probe(&["/b/teumi-app-tui"]),
        );
        assert_eq!(found, Ok(PathBuf::from("/b/teumi-app-tui")));
    }

    #[test]
    fn missing_everywhere_names_all_three_places_and_how_to_get_it() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let err = find_app(None, Some(&exe), Some(OsStr::new("/a")), &probe(&[])).unwrap_err();
        assert!(err.contains("TEUMI_APP_BIN (not set)"), "{err}");
        assert!(
            err.contains(&format!("/opt/teumi/bin/{}", file_name())),
            "{err}"
        );
        assert!(err.contains("PATH (not found)"), "{err}");
        assert!(
            err.contains("cargo build --release --bin teumi-app-tui"),
            "{err}"
        );
        assert!(err.contains("Run `teumi upgrade`"), "{err}");
    }

    #[test]
    fn bin_is_the_running_binary_unless_already_set() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        assert_eq!(
            bin_for_app(None, Some(&exe)),
            Some(PathBuf::from("/opt/teumi/bin/teumi"))
        );
        assert_eq!(
            bin_for_app(Some(OsStr::new("/custom/teumi")), Some(&exe)),
            None
        );
        assert_eq!(
            bin_for_app(Some(OsStr::new("")), Some(&exe)),
            Some(PathBuf::from("/opt/teumi/bin/teumi"))
        );
        assert_eq!(bin_for_app(None, None), None);
    }

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn passthrough_keeps_every_argument_after_app_untouched() {
        let line = argv(&["teumi", "app", "--model", "x", "--", "--demo", "--provider"]);
        let rest = passthrough_args(&line).unwrap();
        assert_eq!(
            rest,
            &argv(&["--model", "x", "--", "--demo", "--provider"])[..]
        );
    }

    #[test]
    fn bare_app_passes_no_arguments_and_other_commands_are_not_intercepted() {
        assert_eq!(passthrough_args(&argv(&["teumi", "app"])), Some(&[][..]));
        assert_eq!(passthrough_args(&argv(&["teumi"])), None);
        assert_eq!(passthrough_args(&argv(&["teumi", "--model", "x"])), None);
        assert_eq!(passthrough_args(&argv(&["teumi", "chat"])), None);
    }

    #[test]
    fn clap_takes_app_arguments_that_teumi_also_defines_so_main_refuses_that_path() {
        // clap hands --model and -- to teumi itself when `app` is not the
        // first argument. `teumi app ...` never reaches clap (passthrough_args
        // runs first), so main() refuses this path with a message instead.
        let cli = Cli::try_parse_from(["teumi", "--verbose", "app", "--demo"]).unwrap();
        assert!(matches!(cli.command, Some(CliCommand::App { .. })));
        let clap_takes_model = Cli::try_parse_from(["teumi", "app", "--model", "x"])
            .map(|cli| cli.model.is_some())
            .unwrap_or(false);
        assert!(clap_takes_model, "documents why the intercept exists");
    }

    fn mapped(line: &[&str], rust_log: Option<&str>) -> AppRequest {
        let mut cli = Cli::try_parse_from(line).expect("parses");
        // As `main` does before it hands the line to the app.
        cli.resolve_working_dir();
        request_from_cli(&cli, rust_log.map(OsStr::new))
    }

    fn words(request: &AppRequest) -> Vec<String> {
        request
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    const RESUME_ID: &str = "00000000-0000-0000-0000-000000000001";

    #[test]
    fn bare_teumi_starts_a_new_session_like_the_old_terminal() {
        let request = mapped(&["teumi"], None);
        assert_eq!(words(&request), ["--new"]);
        assert!(request.notes.is_empty());
        assert!(request.env.is_empty());
    }

    #[test]
    fn resume_maps_to_continue_or_session() {
        assert_eq!(words(&mapped(&["teumi", "--resume"], None)), ["--continue"]);
        let by_id = format!("--resume={RESUME_ID}");
        assert_eq!(
            words(&mapped(&["teumi", &by_id], None)),
            ["--session", RESUME_ID]
        );
    }

    #[test]
    fn connect_targets_map_to_socket_or_url() {
        assert_eq!(
            words(&mapped(&["teumi", "--connect", "unix:/tmp/s.sock"], None)),
            ["--new", "--socket", "/tmp/s.sock"]
        );
        assert_eq!(
            words(&mapped(
                &["teumi", "--connect", "ws://127.0.0.1:7699"],
                None
            )),
            ["--new", "--url", "ws://127.0.0.1:7699"]
        );
        let default = words(&mapped(&["teumi", "--connect", "unix"], None));
        assert_eq!(default[0], "--new");
        assert_eq!(default[1], "--socket");
        assert!(default[2].ends_with("serve.sock"), "{default:?}");
    }

    #[test]
    fn provider_model_and_dirs_reach_a_server_the_app_starts() {
        let request = mapped(
            &[
                "teumi",
                "--provider",
                "openai-compat",
                "--model",
                "m1",
                "--working-dir",
                "/w",
                "--sessions-dir",
                "/s",
            ],
            None,
        );
        let w = words(&request);
        for pair in [
            ["--provider", "openai-compat"],
            ["--model", "m1"],
            ["--working-dir", "/w"],
            ["--sessions-dir", "/s"],
        ] {
            assert!(
                w.windows(2).any(|p| p[0] == pair[0] && p[1] == pair[1]),
                "{pair:?} in {w:?}"
            );
        }
        assert_eq!(request.notes.len(), 1, "{:?}", request.notes);
    }

    #[test]
    fn no_mcp_reaches_the_app_also_with_a_named_server() {
        for args in [
            &["teumi", "--no-mcp"][..],
            &["teumi", "--no-mcp", "--connect", "unix:/s"],
        ] {
            let w = words(&mapped(args, None));
            assert!(w.iter().any(|word| word == "--no-mcp"), "{w:?}");
        }
    }

    #[test]
    fn default_working_dir_is_not_sent() {
        assert!(!words(&mapped(&["teumi"], None)).contains(&"--working-dir".to_string()));
    }

    #[test]
    fn server_only_flags_are_dropped_with_a_note_under_connect() {
        let request = mapped(
            &[
                "teumi",
                "--connect",
                "ws://127.0.0.1:7699",
                "--provider",
                "mock",
                "--working-dir",
                "/w",
            ],
            None,
        );
        let w = words(&request);
        assert!(!w.contains(&"--provider".to_string()), "{w:?}");
        assert!(!w.contains(&"--working-dir".to_string()), "{w:?}");
        assert_eq!(request.notes.len(), 2, "{:?}", request.notes);
        assert!(request.notes[0].contains("--provider"));
        assert!(request.notes[1].contains("--working-dir"));
    }

    #[test]
    fn config_flags_map_to_the_apps_names() {
        let request = mapped(
            &[
                "teumi",
                "--yolo",
                "--effort",
                "high",
                "--goal",
                "ship it",
                "--agent",
                "rev",
                "--sandbox",
                "bubblewrap",
                "--allow",
                "bash",
                "--deny",
                "write",
            ],
            None,
        );
        assert_eq!(
            words(&request),
            [
                "--new",
                "--yolo",
                "--effort",
                "high",
                "--goal",
                "ship it",
                "--agent",
                "rev",
                "--sandbox",
                "bwrap",
                "--allow",
                "bash",
                "--deny",
                "write",
            ]
        );
        assert_eq!(
            words(&mapped(
                &["teumi", "--approve-all", "--sandbox", "off"],
                None
            ))[1],
            "--yolo"
        );
        assert_eq!(
            words(&mapped(&["teumi", "--approval-mode", "ask"], None)),
            ["--new", "--approval-mode", "ask"]
        );
        assert_eq!(
            words(&mapped(&["teumi", "--approval-mode", "yolo"], None)),
            ["--new", "--yolo"]
        );
    }

    #[test]
    fn flags_with_no_app_equivalent_are_listed_not_silently_ignored() {
        let request = mapped(
            &[
                "teumi",
                "--max-turns",
                "5",
                "--attach",
                "x.png",
                "--no-compact",
            ],
            None,
        );
        assert_eq!(request.notes.len(), 3, "{:?}", request.notes);
        assert!(request.notes.iter().any(|n| n.contains("--max-turns")));
        assert!(request.notes.iter().any(|n| n.contains("--attach")));
        assert!(request.notes.iter().any(|n| n.contains("--no-compact")));
        assert_eq!(words(&request), ["--new"]);
    }

    #[test]
    fn verbose_sets_debug_logging_unless_rust_log_is_set() {
        assert_eq!(
            mapped(&["teumi", "--verbose"], None).env,
            [("RUST_LOG", OsString::from("debug"))]
        );
        assert!(mapped(&["teumi", "--verbose"], Some("warn")).env.is_empty());
        assert!(mapped(&["teumi"], None).env.is_empty());
    }

    #[test]
    fn tui_subcommand_maps_the_same_way_as_bare_teumi() {
        assert_eq!(
            words(&mapped(&["teumi", "tui", "--provider", "mock"], None)),
            ["--new", "--provider", "mock"]
        );
    }

    #[test]
    fn the_app_binary_is_checked_and_its_command_carries_teumi_bin_and_env() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let app = "/opt/teumi/bin/teumi-app-tui";
        let args = [OsString::from("--new")];
        let extra = [("RUST_LOG", OsString::from("debug"))];
        let (path, command) =
            plan_launch(&args, &extra, None, Some(&exe), None, &probe(&[app]), None).unwrap();
        assert_eq!(path, PathBuf::from(app));
        let envs: Vec<_> = command
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
            .collect();
        assert!(envs.contains(&(
            OsString::from("TEUMI_BIN"),
            Some(exe.clone().into_os_string())
        )));
        assert!(envs.contains(&(OsString::from("MODRON_BIN"), Some(exe.into_os_string()))));
        assert!(envs.contains(&(OsString::from("RUST_LOG"), Some(OsString::from("debug")))));
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--new"]);
    }

    #[test]
    fn a_missing_app_binary_is_the_exit_two_instructions_not_a_panic() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let err = plan_launch(&[], &[], None, Some(&exe), None, &probe(&[]), None).unwrap_err();
        assert!(
            err.contains("cargo build --release --bin teumi-app-tui"),
            "{err}"
        );
        assert_eq!(EXIT_NOT_FOUND, 2);
    }

    #[test]
    fn an_old_sibling_modron_app_tui_is_found_when_the_new_name_is_absent() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let old = format!("/opt/teumi/bin/{}", legacy_app_file_name());
        let found = find_app(None, Some(&exe), None, &probe(&[old.as_str()]));
        assert_eq!(found, Ok(PathBuf::from(&old)));
    }

    #[test]
    fn the_new_app_name_beats_the_old_one_beside_the_binary_and_on_path() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        let new = format!("/opt/teumi/bin/{}", app_file_name());
        let old = format!("/opt/teumi/bin/{}", legacy_app_file_name());
        let found = find_app(
            None,
            Some(&exe),
            None,
            &probe(&[new.as_str(), old.as_str()]),
        );
        assert_eq!(found, Ok(PathBuf::from(&new)));
        // PATH: the new name in a later directory still beats the old one in
        // an earlier directory (new name is tried across all of PATH first).
        let path = OsString::from("/a:/b");
        let old_a = format!("/a/{}", legacy_app_file_name());
        let new_b = format!("/b/{}", app_file_name());
        let found = find_app(
            None,
            None,
            Some(&path),
            &probe(&[old_a.as_str(), new_b.as_str()]),
        );
        assert_eq!(found, Ok(PathBuf::from(&new_b)));
        let only_old = find_app(None, None, Some(&path), &probe(&[old_a.as_str()]));
        assert_eq!(only_old, Ok(PathBuf::from(&old_a)));
    }

    #[test]
    fn the_old_app_bin_variable_is_honoured_through_the_central_helper() {
        // `launch_with` reads TEUMI_APP_BIN through brand::env_var_os, which
        // falls back to MODRON_APP_BIN; the unique suffix keeps this test
        // away from the real variables.
        std::env::set_var("MODRON_APP_BIN_COMPAT_TEST", "/old/app");
        let got = teumi_core::brand::env_var_os("TEUMI_APP_BIN_COMPAT_TEST");
        std::env::remove_var("MODRON_APP_BIN_COMPAT_TEST");
        assert_eq!(got, Some(OsString::from("/old/app")));
    }

    #[test]
    fn an_already_set_bin_variable_is_left_alone() {
        let exe = PathBuf::from("/opt/teumi/bin/teumi");
        assert_eq!(
            bin_for_app(Some(OsStr::new("/custom/teumi")), Some(&exe)),
            None
        );
    }
}
