//! Real-terminal host for the unified client app: crossterm events in,
//! ratatui frames out.
//!
//! With no flags it starts `teumi serve` as its own child and stops it on exit
//! (`--keep-server` leaves it running), so every window has its own server and
//! windows run side by side; a server the user started in the same folder is
//! used instead. `TEUMI_URL` names a server to use, or where to start one.
//! `--url <ws url>` connects to that server, `--demo` plays the built-in
//! script. See `teumi_app::startup` for the order and the flags.
//! Ctrl+C interrupts a running turn; a second Ctrl+C within two seconds, or
//! Ctrl+C when idle, exits. Esc also exits while the connection is being
//! retried. Bracketed paste is on, so a pasted block arrives as one input.
//! The mouse is on: the wheel scrolls and a drag copies (`teumi_app::mouse`).

#[cfg(not(terminal))]
fn main() {
    // The web and the phone build are the `teumi_app` library: a page and the
    // app that `nsh package` makes mount it.
}

#[cfg(terminal)]
fn main() -> std::process::ExitCode {
    terminal::main()
}

#[cfg(terminal)]
mod terminal {
    use std::{
        io,
        path::{Path, PathBuf},
        process::ExitCode,
        sync::{mpsc, Arc},
        time::{Duration, Instant},
    };

    use crossterm::{
        event::{self, Event, KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers as M},
        event::{
            DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
            KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
        },
        execute,
        terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
    };
    use nsh_platform_tui::{AppOptions, AppView, CacheOptions, Input, Modifiers, Root, RunEvent};
    use ratatui::{
        backend::CrosstermBackend,
        layout::Margin,
        widgets::{Paragraph, Wrap},
        Terminal,
    };
    use teumi_app::{
        chat::link,
        demo::Player,
        mouse::{self, Capture, Select, Selected},
        outbox,
        painter::{rewrite, CellBackend, Repair, Rows},
        report::{Report, Reports},
        session::{self, Live, LiveOptions, Status},
        startup::{self, Args, Keeper, Plan, ServerChild, ServerSpec},
        statusline,
        term::{self, editor, ink},
        update, voice, App,
    };
    use teumi_mobile_core::{default_socket_path, device_token_from_env};
    use teumi_protocol::ConfigPatch;
    use teumi_types::{
        instances::{held_sessions, lease_holder, FileLock, ServerRecord},
        update::UPDATED_FROM_ENV,
    };
    use uuid::Uuid;

    /// Ctrl+J (a raw line feed) and Ctrl+Enter are the newline keys: they
    /// reach the composer as Shift+Enter, which NSH's multiline input breaks
    /// the line on.
    fn is_newline_chord(key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(M::CONTROL);
        ctrl && matches!(key.code, K::Char('j' | 'J') | K::Enter)
    }

    /// The key name NSH's keymap reads for a crossterm key. Keys the app has
    /// no use for are `Unknown`, which the keymap ignores.
    fn key_name(code: K, shift: bool) -> String {
        match code {
            K::Char(c) => c.to_string(),
            K::Enter => "Enter".into(),
            K::Esc => "Escape".into(),
            K::Backspace => "Backspace".into(),
            K::Tab if shift => "BackTab".into(),
            K::Tab => "Tab".into(),
            K::BackTab => "BackTab".into(),
            K::Up => "ArrowUp".into(),
            K::Down => "ArrowDown".into(),
            K::Left => "ArrowLeft".into(),
            K::Right => "ArrowRight".into(),
            K::Home => "Home".into(),
            K::End => "End".into(),
            K::Delete => "Delete".into(),
            K::PageUp => "PageUp".into(),
            K::PageDown => "PageDown".into(),
            K::F(n @ 1..=12) => format!("F{n}"),
            _ => "Unknown".into(),
        }
    }

    fn key_input(key: KeyEvent) -> Input {
        let mut m = key.modifiers;
        let (code, newline) = (key.code, is_newline_chord(&key));
        if newline {
            m.insert(M::SHIFT);
        }
        let name = if newline { "Enter".to_string() } else { key_name(code, m.contains(M::SHIFT)) };
        let modifiers = Modifiers {
            ctrl: m.contains(M::CONTROL) && !newline,
            alt: m.contains(M::ALT),
            shift: m.contains(M::SHIFT),
            cmd: m.contains(M::SUPER),
            // A terminal sends the character AltGr types, not the key.
            alt_graph: false,
        };
        Input::Key { key: name, modifiers, release: false }
    }

    /// What Ctrl+C does: the first press during a turn interrupts it; a press
    /// when idle, or a second one within [`CTRL_C_WINDOW`], exits.
    #[derive(Debug, PartialEq, Eq)]
    enum CtrlC {
        Interrupt,
        Exit,
    }

    const CTRL_C_WINDOW: Duration = Duration::from_secs(2);
    use teumi_mobile_core::view::CTRL_C_QUIT_HINT as CTRL_C_HINT;

    fn ctrl_c(running: bool, last: Option<Instant>, now: Instant) -> CtrlC {
        let again = last.is_some_and(|t| now.saturating_duration_since(t) <= CTRL_C_WINDOW);
        if running && !again {
            CtrlC::Interrupt
        } else {
            CtrlC::Exit
        }
    }

    /// The line printed after the terminal is restored, so the session can
    /// be reopened.
    /// The lines printed after the terminal is restored: the resume hint for
    /// the session the app was on (none when it never attached to one).
    fn exit_lines(session: Option<Uuid>) -> Vec<String> {
        session.map(resume_hint).into_iter().collect()
    }

    fn resume_hint(id: Uuid) -> String {
        format!("session: {id} - resume with teumi-app-tui --session {id}")
    }

    /// One terminal mode change. Setup and restore are both built from these
    /// steps (see [`setup_steps`] and [`restore_steps`]), so they cannot drift.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        RawOn,
        AltOn,
        PasteOn,
        FocusOn,
        MouseOn(Capture),
        KeysOn,
        KeysOff,
        MouseOff(Capture),
        FocusOff,
        PasteOff,
        AltOff,
        RawOff,
    }

    /// The steps after raw mode is on, in order. Raw mode comes first because
    /// the keyboard query reads the terminal's reply; the enhancement flags
    /// only when the terminal reports it can take them.
    fn setup_steps(keyboard: bool, capture: Capture) -> Vec<Step> {
        let mut steps = vec![Step::AltOn, Step::PasteOn, Step::FocusOn, Step::MouseOn(capture)];
        if keyboard {
            steps.push(Step::KeysOn);
        }
        steps
    }

    /// The restore steps, in the order they run: the reverse of the setup,
    /// with the keyboard flags popped and the mouse given back only when the
    /// setup took them.
    fn restore_steps(keyboard: bool, capture: Option<Capture>) -> Vec<Step> {
        let mut steps = Vec::new();
        if keyboard {
            steps.push(Step::KeysOff);
        }
        steps.extend(capture.map(Step::MouseOff));
        steps.extend([Step::FocusOff, Step::PasteOff, Step::AltOff, Step::RawOff]);
        steps
    }

    /// How long the terminal may take to say what its colours are. One that
    /// knows the question answers in a few milliseconds.
    const COLOR_WAIT: Duration = Duration::from_millis(250);

    /// Whether the keyboard enhancement flags are pushed (restored on exit).
    static KEYS_PUSHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    /// What was asked of the mouse (given back on exit).
    static CAPTURED: std::sync::Mutex<Option<Capture>> = std::sync::Mutex::new(None);

    /// What the terminal was told about the work (`teumi_app::report`), taken
    /// back by [`restore_terminal`].
    static REPORTS: Reports = Reports::new();

    /// The bytes that tell the terminal about `report`, if there is one that
    /// can read them and it does not know yet.
    fn told(report: Report) -> &'static str {
        static LISTENS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let listens = LISTENS.get_or_init(|| {
            io::IsTerminal::is_terminal(&io::stdout())
                && std::env::var("TERM").is_ok_and(|term| term != "dumb")
        });
        if *listens {
            REPORTS.say(report)
        } else {
            ""
        }
    }

    /// [`told`], written at once: for when the UI loop does not run.
    fn tell(report: Report) {
        use std::io::Write;
        let mut out = io::stdout();
        let _ = out.write_all(told(report).as_bytes()).and_then(|()| out.flush());
    }

    fn run_steps(steps: &[Step]) -> io::Result<()> {
        let mut out = io::stdout();
        for step in steps {
            match step {
                Step::RawOn => terminal::enable_raw_mode()?,
                Step::AltOn => execute!(out, EnterAlternateScreen)?,
                Step::PasteOn => execute!(out, EnableBracketedPaste)?,
                Step::KeysOn => execute!(
                    out,
                    PushKeyboardEnhancementFlags(
                        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    )
                )?,
                Step::KeysOff => execute!(out, PopKeyboardEnhancementFlags)?,
                Step::MouseOn(capture) => execute!(out, mouse::Start(*capture))?,
                Step::MouseOff(capture) => execute!(out, mouse::Stop(*capture))?,
                Step::FocusOn => execute!(out, EnableFocusChange)?,
                Step::FocusOff => execute!(out, DisableFocusChange)?,
                Step::PasteOff => execute!(out, DisableBracketedPaste)?,
                Step::AltOff => execute!(out, LeaveAlternateScreen)?,
                Step::RawOff => terminal::disable_raw_mode()?,
            }
        }
        Ok(())
    }

    /// Raw mode, alternate screen, bracketed paste, the mouse, and (when the
    /// terminal supports it, silently otherwise) the keyboard flags that make
    /// Shift+Enter reportable. Returns whether the flags were pushed.
    fn enter_terminal(capture: Capture) -> io::Result<bool> {
        run_steps(&[Step::RawOn])?;
        // Once, before anything else reads the input: what the terminal's own
        // colours are, so that Teumi's grounds sit on them.
        static ASKED: std::sync::Once = std::sync::Once::new();
        ASKED.call_once(|| {
            let depth = ink::env_depth();
            let page = matches!(depth, ink::Depth::True | ink::Depth::Indexed)
                .then(|| ink::ask(COLOR_WAIT))
                .flatten();
            ink::set_terminal(depth, page);
        });
        let keyboard = terminal::supports_keyboard_enhancement().unwrap_or(false);
        // Before the steps: a failure half way still gives the mouse back.
        *CAPTURED.lock().unwrap_or_else(|e| e.into_inner()) = Some(capture);
        run_steps(&setup_steps(keyboard, capture))?;
        KEYS_PUSHED.store(keyboard, std::sync::atomic::Ordering::SeqCst);
        Ok(keyboard)
    }

    /// Raw mode off and the alternate screen left, the keyboard flags popped
    /// when pushed. Safe to call more than once, and on every exit path (the
    /// panic hook calls it too).
    fn restore_terminal() {
        use std::io::Write;
        let _ = io::stdout().write_all(REPORTS.clear().as_bytes());
        let _ = io::stdout().write_all(teumi_app::picture::leave().as_bytes());
        let keyboard = KEYS_PUSHED.swap(false, std::sync::atomic::Ordering::SeqCst);
        let capture = CAPTURED.lock().unwrap_or_else(|e| e.into_inner()).take();
        let _ = run_steps(&restore_steps(keyboard, capture));
    }

    /// A suspend from outside (SIGTSTP). Without a handler it would leave the
    /// shell with the mouse still reporting, which types junk into it at
    /// every press. SIGTERM and SIGHUP are `startup::stop_on_signal`'s.
    #[derive(Default)]
    struct Suspend(Arc<std::sync::atomic::AtomicBool>);

    impl Suspend {
        fn install() -> io::Result<Self> {
            let this = Self::default();
            signal_hook::flag::register(signal_hook::consts::SIGTSTP, Arc::clone(&this.0))?;
            Ok(this)
        }

        /// Stops when asked to, with the shell's terminal back, and takes the
        /// terminal again on the way back. True when it did.
        fn stopped(&self, capture: Capture) -> io::Result<bool> {
            if !self.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Ok(false);
            }
            restore_terminal();
            signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGTSTP)?;
            enter_terminal(capture)?;
            Ok(true)
        }
    }

    /// Copies a selection (`outbox::copy`, as `/copy` does) on a thread of its
    /// own: a clipboard tool that hangs must not hold the screen.
    fn copy_aside(text: String) -> mpsc::Receiver<Result<(), String>> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(outbox::copy(&text));
        });
        rx
    }

    /// Opens the message in `$VISUAL` or `$EDITOR` and takes back what was
    /// saved. The error is what to tell the user.
    fn write_outside(capture: Capture) -> Result<(), String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let editor = var("VISUAL").or_else(|| var("EDITOR"));
        let editor = editor.ok_or("set EDITOR to write your message in an editor of your own")?;
        let path = std::env::temp_dir().join(format!("teumi-message-{}.md", Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let failed = |e: io::Error| format!("could not open {editor}: {e}");
        let text = editor::with(|e| e.full());
        options
            .open(&path)
            .and_then(|mut file| io::Write::write_all(&mut file, text.as_bytes()))
            .map_err(failed)?;
        restore_terminal();
        // You write, and nobody looks at the turn until you are back.
        tell(Report::Idle);
        // Through the shell: the variable may hold flags (`code --wait`).
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(&path)
            .status();
        let entered = enter_terminal(capture).map_err(|e| e.to_string());
        let saved = std::fs::read_to_string(&path);
        let _ = std::fs::remove_file(&path);
        entered?;
        if !status.map_err(failed)?.success() {
            return Err("the editor stopped with an error: your message is as it was".into());
        }
        let saved = saved.map_err(|e| format!("could not read the message back: {e}"))?;
        editor::with(|e| e.set(saved.trim_end()));
        Ok(())
    }

    /// The next event: the one kept from the last round, else what arrives
    /// within `wait`.
    fn next_event(kept: &mut Option<Event>, wait: Duration) -> io::Result<Option<Event>> {
        if let Some(event) = kept.take() {
            return Ok(Some(event));
        }
        Ok(if event::poll(wait)? { Some(event::read()?) } else { None })
    }

    /// Restores the terminal before the default panic report is printed, so
    /// the report is readable and the shell gets its terminal back.
    fn install_panic_hook() {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    }

    /// A full-screen message that waits for one key press.
    fn message_screen(lines: &[String]) -> io::Result<()> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        tell(Report::Error);
        let text = lines.join("\n");
        let result = (|| -> io::Result<()> {
            let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            loop {
                term.draw(|f| {
                    let page = Paragraph::new(text.clone()).wrap(Wrap { trim: false });
                    let area = f.area().inner(Margin::new(2, 1));
                    f.render_widget(page, area);
                })?;
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Press {
                        return Ok(());
                    }
                }
            }
        })();
        restore_terminal();
        result
    }

    fn exe_dir() -> Option<PathBuf> {
        std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf))
    }

    fn current_dir() -> Option<String> {
        std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned())
    }

    fn log_path() -> PathBuf {
        startup::log_path(
            std::env::var("XDG_STATE_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )
    }

    /// What the screen says when there is no server to talk to. `fix` is the
    /// command that helps, where one is known.
    fn fatal_lines(reason: &str, fix: Option<&str>, log: &Path) -> Vec<String> {
        let mut lines = vec!["Teumi couldn't start.".to_string(), String::new()];
        lines.extend(reason.lines().map(String::from));
        lines.push(String::new());
        match fix {
            Some(fix) => lines.push(format!("Run `{fix}`, then start it again.")),
            None => lines.extend([
                "You can also:".to_string(),
                "  teumi serve              start the server yourself, then try again".into(),
                "  teumi-app-tui --demo     look around without a server".into(),
                String::new(),
                format!("Server log: {}", log.display()),
            ]),
        }
        lines.extend([String::new(), "Press any key to leave.".into()]);
        lines
    }

    pub fn main() -> ExitCode {
        // The same first-run move `teumi` does, for a user who starts the app
        // directly (best effort: the path helpers also migrate on first use).
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let dir = |name: &str| {
                std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from)
            };
            let _ = teumi_types::brand::migrate_user_dirs(
                std::path::Path::new(&home),
                dir("XDG_STATE_HOME").as_deref(),
                dir("XDG_CONFIG_HOME").as_deref(),
            );
        }
        // Read once and taken out: the server and the commands it runs are not
        // the app these were meant for.
        let [restart_config, updated_from] =
            [startup::RESTART_CONFIG_ENV, UPDATED_FROM_ENV].map(|name| {
                let value = std::env::var(name).ok().filter(|v| !v.is_empty());
                std::env::remove_var(name);
                value
            });
        let args = match startup::parse_args(std::env::args().skip(1)) {
            Ok(args) => args,
            Err(message) => {
                eprintln!("teumi-app-tui: {message}\n{}", startup::USAGE);
                return ExitCode::from(2);
            }
        };
        if args.help {
            println!("{}", startup::USAGE);
            return ExitCode::SUCCESS;
        }
        let updated = updated_from.map(|_| updated_note());
        teumi_app::chat::set_notice(updated.clone());
        // Before an update can move it.
        let teumi = find_teumi().map(update::Teumi::at);
        let mut patches = startup::startup_patches(&args);
        patches.extend(startup::restart_patches(restart_config.as_deref()));
        let env_url = teumi_types::brand::env_var("TEUMI_URL").filter(|s| !s.is_empty());
        let socket = default_socket_path();
        let data_dir = socket.parent().map(Path::to_path_buf).unwrap_or_default();
        let sessions_dir =
            args.sessions_dir.as_ref().map_or_else(|| data_dir.join("sessions"), PathBuf::from);
        // Windows opened together (a restored terminal layout) reach this at
        // the same moment: the one with this lock may take the default
        // address, the others start on a socket of their own.
        let mut default_turn = FileLock::try_take(&start_lock(&data_dir));
        let env = startup::Env {
            url: env_url.clone(),
            running: ServerRecord::read(&socket),
            starting: default_turn.is_none(),
            holder: args.session.and_then(|id| lease_holder(&sessions_dir, id).flatten()),
            own_socket: startup::own_socket(&data_dir, std::process::id()),
            folder: folder(&args).unwrap_or_default().into(),
            socket,
        };
        let plan = startup::decide(&args, &env, startup::probe_ws, startup::probe_unix, find_teumi);
        let device = device_token_from_env();
        let token = startup::resolve_token(
            args.token.as_deref(),
            args.url.as_deref().or(env_url.as_deref()),
            device.as_deref(),
        );
        install_panic_hook();
        // With a server of its own or not: the shell gets its terminal back.
        startup::stop_on_signal(|| {
            // The UI loop goes on until the process ends.
            REPORTS.end();
            restore_terminal();
        });
        let log = log_path();
        session::trace(format!("plan {plan:?}"));
        let (live, server) = match plan {
            Plan::Demo => (None, None),
            Plan::Connect { url, .. } => (
                Some(connect(&args, url, token, held_sessions(&sessions_dir, None), patches)),
                None,
            ),
            Plan::Spawn { url, listen, socket, bin } => {
                if socket.is_some() {
                    default_turn = None;
                }
                let spec = ServerSpec {
                    bin,
                    listen,
                    socket,
                    for_app: !args.keep_server,
                    provider: args.provider.clone(),
                    model: args.model.clone(),
                    pair: args.pair,
                    no_mcp: args.no_mcp,
                    approval_mode: args.approval_mode,
                    log: log.clone(),
                    dir: None,
                    home: None,
                    working_dir: args.working_dir.clone(),
                    sessions_dir: args.sessions_dir.clone(),
                };
                match ServerChild::start(&spec, startup::START_TIMEOUT) {
                    Ok(mut child) => {
                        let pid = child.pid();
                        // Before anything can end the app: it stays up then too.
                        if args.keep_server {
                            child.detach();
                        }
                        drop(default_turn);
                        let held = held_sessions(&sessions_dir, Some(pid));
                        let live = connect(&args, url, token, held, patches);
                        live.status.set_note(teumi_mobile_core::view::OWN_SERVER_NOTE);
                        let status = Arc::clone(&live.status);
                        let keeper = (!args.keep_server)
                            .then(|| Keeper::new(child, spec, move |news| status.tell(news)));
                        (Some(live), keeper)
                    }
                    Err(error) => {
                        let old = matches!(error, startup::StartError::TooOld { .. });
                        return fatal(&error.to_string(), old.then_some("teumi upgrade"), &log);
                    }
                }
            }
            Plan::Fail { reason } => return fatal(&reason, None, &log),
        };
        teumi_app::chat::set_owns_server(startup::owns_server());
        let watch = teumi.clone().and_then(|teumi| {
            update::Watch::new(teumi, &data_dir, log.with_file_name("update.log"))
        });
        let outcome = run(live, folder(&args).unwrap_or_default(), (watch, updated));
        // What a restart takes along, but only from a server that forgets it.
        let kept = startup::owns_server();
        // The app's own server stops here (unless --keep-server).
        drop(server);
        let (outcome, session, changes) = match outcome {
            Ok(Left { reason, session, changes }) => (Ok(reason), session, changes),
            Err(e) => (Err(e), None, Vec::new()),
        };
        if teumi_app::chat::restart_requested() && matches!(outcome, Ok(None)) {
            let error = start_over(teumi, session, if kept { changes } else { Vec::new() });
            eprintln!("teumi-app-tui: cannot start again: {error}");
        }
        // The terminal is restored by now: the hint lands in the normal buffer.
        for line in exit_lines(session) {
            println!("{line}");
        }
        match outcome {
            Ok(None) => ExitCode::SUCCESS,
            Ok(Some(reason)) => fatal(&reason, None, &log),
            Err(e) => {
                eprintln!("teumi-app-tui: {e}");
                ExitCode::FAILURE
            }
        }
    }

    /// Becomes a new app on the same session. It goes through `teumi app`,
    /// which installs a waiting update first. Returns only when that fails.
    fn start_over(
        teumi: Option<update::Teumi>,
        session: Option<Uuid>,
        changes: Vec<ConfigPatch>,
    ) -> io::Error {
        use std::os::unix::process::CommandExt as _;
        let Some(teumi) = teumi else {
            return io::Error::new(io::ErrorKind::NotFound, "no teumi binary found");
        };
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut command = teumi.command();
        command.arg("app").args(startup::restart_args(&args, session));
        if let (false, Ok(json)) = (changes.is_empty(), serde_json::to_string(&changes)) {
            command.env(startup::RESTART_CONFIG_ENV, json);
        }
        command.exec()
    }

    /// The `teumi` this app belongs to (see [`startup::find_bin`]).
    fn find_teumi() -> Option<PathBuf> {
        let env_bin = teumi_types::brand::env_var("TEUMI_BIN");
        let path = std::env::var("PATH").ok();
        startup::find_bin(env_bin.as_deref(), exe_dir().as_deref(), path.as_deref(), |p| {
            p.is_file()
        })
    }

    fn updated_note() -> String {
        format!("updated to v{}: /release-notes", env!("CARGO_PKG_VERSION"))
    }

    /// Has `watch` look after updates for as long as the app runs, and tells
    /// the composer what it says. `otherwise` is the notice without one.
    fn watch_for_update(
        mut watch: update::Watch,
        otherwise: Option<String>,
        wake: impl Fn() + Send + 'static,
    ) {
        std::thread::spawn(move || {
            let mut said = None;
            loop {
                let says = watch.round();
                if says != said {
                    teumi_app::chat::set_notice(says.clone().or_else(|| otherwise.clone()));
                    wake();
                    said = says;
                }
                std::thread::sleep(update::EVERY);
            }
        });
    }

    /// Shows `reason` on a full screen, waits for a key, and fails.
    fn fatal(reason: &str, fix: Option<&str>, log: &Path) -> ExitCode {
        if let Err(e) = message_screen(&fatal_lines(reason, fix, log)) {
            eprintln!("teumi-app-tui: {reason} ({e})");
        }
        ExitCode::FAILURE
    }

    /// The lock a window holds while it starts a server on the default
    /// address.
    fn start_lock(data_dir: &Path) -> PathBuf {
        let _ = std::fs::create_dir_all(data_dir);
        data_dir.join("serve.lock")
    }

    /// The folder this window works in: `--working-dir`, else the shell's.
    fn folder(args: &Args) -> Option<String> {
        args.working_dir
            .as_ref()
            .and_then(|dir| std::path::absolute(dir).ok())
            .map(|dir| dir.to_string_lossy().into_owned())
            .or_else(current_dir)
    }

    /// `held`: the sessions other windows have open, which `--continue` and a
    /// plain start pass over.
    fn connect(
        args: &Args,
        url: String,
        token: Option<String>,
        held: Vec<Uuid>,
        startup: Vec<ConfigPatch>,
    ) -> Live {
        session::spawn(LiveOptions {
            url,
            token,
            portal: None,
            session: args.session,
            resume: startup::resume_of(args),
            cwd: folder(args),
            held,
            insecure_lan: args.insecure_lan,
            startup,
            yolo_note: std::env::var_os("HOME")
                .map(|home| teumi_types::brand::yolo_note_marker(Path::new(&home))),
        })
        .unwrap_or_else(|e| panic!("cannot start the session driver: {e}"))
    }

    /// Writes what waits for the terminal, between two frames: what Teumi
    /// does now, clipboard text (`/copy`), and an alert when the user is
    /// away. `focused` is what the terminal last reported.
    fn write_outbox(report: Report, focused: Option<bool>, since_key: Duration) -> io::Result<()> {
        use std::io::Write;
        let mut text = teumi_app::picture::update(&term::frame().marks.pictures);
        text.push_str(told(report));
        text.push_str(&outbox::take_terminal().concat());
        // One alert is enough for several events at once: the newest.
        if let Some(alert) = outbox::take_alerts().pop() {
            let config = teumi_app::theme::FileStore::default_path();
            if outbox::away(focused, since_key) && outbox::alerts_on(config.as_deref()) {
                text.push_str(&outbox::alert_sequence(&alert, |name| std::env::var(name).ok()));
            }
        }
        if !text.is_empty() {
            let mut out = io::stdout();
            out.write_all(text.as_bytes())?;
            out.flush()?;
        }
        Ok(())
    }

    /// How the UI ended.
    struct Left {
        /// Why the driver stopped, when it did so on its own.
        reason: Option<String>,
        /// The session the app was on, for the resume hint.
        session: Option<Uuid>,
        /// The settings changed in it.
        changes: Vec<ConfigPatch>,
    }

    /// Runs the UI until Ctrl+C, Esc during a reconnect, or the driver's own
    /// stop.
    fn run(
        live: Option<Live>,
        dir: String,
        (watch, updated): (Option<update::Watch>, Option<String>),
    ) -> io::Result<Left> {
        let status: Arc<Status> =
            live.as_ref().map(|live| Arc::clone(&live.status)).unwrap_or_default();
        let (mut host, client) = link();
        // The saved theme (the config file) shows at startup. It is saved again
        // only when the user picks one, so the file appears then.
        if let Some(path) = teumi_app::theme::FileStore::default_path() {
            teumi_app::theme::install_store(std::sync::Arc::new(teumi_app::theme::FileStore {
                path,
            }));
        }
        host.restore_theme(teumi_app::theme::saved_installed());
        if let Some(path) = teumi_app::theme::FileStore::default_path() {
            let panel = teumi_app::prefs::get(&path, teumi_app::chat::PANEL_KEY);
            host.restore_panel(panel.as_deref() != Some("off"));
        }
        host.set_folder(&dir);
        // What you sent from this folder before, for Up and Ctrl+R.
        let history = log_path().with_file_name("history.jsonl");
        teumi_app::chat::load_history(editor::open_history(history, &dir));
        *teumi_app::CLIENT.lock().expect("client slot") = Some(client);
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let (update_tx, status_wake) = (wake_tx.clone(), wake_tx.clone());
        if let Some(watch) = watch {
            watch_for_update(watch, updated, move || {
                let _ = update_tx.send(());
            });
        }
        let mut options = AppOptions::default();
        options.wake = Some(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        options.cache = CacheOptions::off();
        let mut view = AppView::new(options);
        term::register(&mut view);
        view.load(Root::of::<App>())?;
        view.set_focused(true);

        let mut live = live;
        let line_tx = status_wake;
        let voice_tx = std::sync::Mutex::new(line_tx.clone());
        voice::on_change(move || {
            let _ = voice_tx.lock().unwrap_or_else(|e| e.into_inner()).send(());
        });
        let mut statusline =
            statusline::Runner::new(teumi_app::theme::FileStore::default_path().as_deref(), &dir);
        let settings = mouse::Settings::load();
        let capture = settings.capture();
        let suspend = Suspend::install()?;
        enter_terminal(capture)?;
        if let Ok((cols, _)) = crossterm::terminal::size() {
            teumi_app::chat::set_term_cols(usize::from(cols));
        }
        let (start, mut demo) = (Instant::now(), Player::default());
        let mut last_ctrl_c: Option<Instant> = None;
        let mut kept: Option<Event> = None;
        // Shared by the draw (the highlight) and the events (the drag).
        let select = std::cell::RefCell::new(Select::default());
        let mut copying: Option<mpsc::Receiver<Result<(), String>>> = None;
        // For alerts: what the terminal says of its focus, and the last key.
        let mut focused: Option<bool> = None;
        let mut last_key = Instant::now();
        let mut repair = Repair::default();
        let result = (|| -> io::Result<()> {
            let mut term = Terminal::new(CellBackend(CrosstermBackend::new(io::stdout())))?;
            let paint = |frame: &mut ratatui::buffer::Buffer| select.borrow_mut().paint(frame);
            teumi_app::plain::run_app(&mut term, &mut view, paint, |wait| {
                if status.fatal().is_some() || teumi_app::chat::quit_requested() {
                    return Ok(RunEvent::Exit);
                }
                if suspend.stopped(capture)? {
                    // The screen is a new one, and empty.
                    select.borrow_mut().cancel();
                    rewrite(Rows::All);
                    return Ok(RunEvent::Redraw);
                }
                let mut redraw = wake_rx.try_iter().count() > 0;
                redraw |= host.tick_now();
                redraw |= select.borrow_mut().expire(Instant::now());
                if let Some(note) = voice::take_note() {
                    host.note(&note);
                    redraw = true;
                }
                match copying.as_ref().map(|done| done.try_recv()) {
                    None | Some(Err(mpsc::TryRecvError::Empty)) => {}
                    Some(done) => {
                        copying = None;
                        if let Ok(Err(reason)) = done {
                            host.note(&reason);
                        }
                    }
                }
                match live.as_mut() {
                    Some(live) => redraw |= live.pump(&mut host),
                    None => {
                        redraw |= demo.pump(&mut host, start.elapsed().as_millis() as u64);
                    }
                }
                let wake = line_tx.clone();
                statusline.tick(host.snapshot(), move || {
                    teumi_app::chat::redraw();
                    let _ = wake.send(());
                });
                write_outbox(host.report(), focused, last_key.elapsed())?;
                if let Some(rows) = repair.tick(host.running(), Instant::now()) {
                    rewrite(rows);
                }
                // A running turn wakes at the animation period, so the spinner moves
                // during silent waits; an idle app waits for input (no deadline).
                let wait = match teumi_app::chat::tick_deadline(host.moving()) {
                    Some(tick) => wait.min(tick),
                    None => wait,
                };
                if redraw {
                    // Input that waits is read next round, after the frame.
                    return Ok(RunEvent::Redraw);
                }
                if let Some(event) = next_event(&mut kept, wait)? {
                    // The wheel, and all of a flick at once. It has its own
                    // way to the host and never passes for an arrow key.
                    if let Some(step) = mouse::wheel_step(&event) {
                        last_key = Instant::now();
                        host.seen();
                        let (steps, rest) =
                            mouse::drain_wheel(step, || next_event(&mut None, Duration::ZERO))?;
                        kept = rest;
                        select.borrow_mut().cancel();
                        host.wheel_at(steps, settings.scroll_lines, mouse::pointer(&event));
                        return Ok(RunEvent::Redraw);
                    }
                    match event {
                        Event::FocusGained => focused = Some(true),
                        Event::FocusLost => focused = Some(false),
                        Event::Key(_) | Event::Paste(_) => {
                            last_key = Instant::now();
                            host.seen();
                            select.borrow_mut().cancel();
                        }
                        Event::Mouse(m) => {
                            last_key = Instant::now();
                            if matches!(m.kind, event::MouseEventKind::Down(_)) {
                                host.seen();
                            }
                        }
                        _ => {}
                    }
                    return Ok(match event {
                        Event::Mouse(m) => {
                            let selected = select.borrow_mut().event(m, Instant::now());
                            match selected {
                                Selected::Nothing => RunEvent::Idle,
                                Selected::Changed => RunEvent::Redraw,
                                Selected::Click(at) => {
                                    if host.click(at.x, at.y) {
                                        RunEvent::Redraw
                                    } else {
                                        RunEvent::Idle
                                    }
                                }
                                Selected::Copy(text) => {
                                    host.note(&mouse::copied_note(&text));
                                    copying = Some(copy_aside(text));
                                    RunEvent::Redraw
                                }
                            }
                        }
                        Event::Key(k)
                            if k.kind == KeyEventKind::Press
                                && k.code == K::Char('c')
                                && k.modifiers.contains(M::CONTROL) =>
                        {
                            let now = Instant::now();
                            match ctrl_c(host.running(), last_ctrl_c, now) {
                                CtrlC::Interrupt => {
                                    last_ctrl_c = Some(now);
                                    host.interrupt();
                                    status.set_note(CTRL_C_HINT);
                                    RunEvent::Redraw
                                }
                                CtrlC::Exit => RunEvent::Exit,
                            }
                        }
                        // Esc leaves while the connection is down: there is
                        // nothing to interrupt, and the retry has no end. A
                        // page or a file on top closes first.
                        Event::Key(k)
                            if k.kind == KeyEventKind::Press
                                && k.code == K::Esc
                                && status.reconnecting()
                                && host.at_talk() =>
                        {
                            RunEvent::Exit
                        }
                        // Ctrl+L: the shell's "clean up the screen" key.
                        Event::Key(k)
                            if k.kind == KeyEventKind::Press
                                && k.code == K::Char('l')
                                && k.modifiers == M::CONTROL =>
                        {
                            rewrite(Rows::All);
                            RunEvent::Redraw
                        }
                        // Ctrl+G: the message in the user's own editor.
                        Event::Key(k)
                            if k.kind == KeyEventKind::Press
                                && k.code == K::Char('g')
                                && k.modifiers == M::CONTROL
                                && host.writes() =>
                        {
                            if let Err(why) = write_outside(capture) {
                                host.note(&why);
                            }
                            rewrite(Rows::All);
                            RunEvent::Redraw
                        }
                        Event::Key(k) if k.kind == KeyEventKind::Press => {
                            if let Some(rows) = repair.key(Instant::now()) {
                                rewrite(rows);
                            }
                            host.filter(key_input(k));
                            RunEvent::Redraw
                        }
                        Event::Paste(text) => {
                            host.filter(Input::Paste(text));
                            RunEvent::Redraw
                        }
                        Event::Resize(cols, _) => {
                            select.borrow_mut().cancel();
                            host.resized(usize::from(cols));
                            RunEvent::Redraw
                        }
                        _ => RunEvent::Idle,
                    });
                }
                Ok(RunEvent::Idle)
            })
        })();
        let (session, changes) = (host.session(), host.config_changes());
        restore_terminal();
        voice::end();
        result?;
        Ok(Left { reason: status.fatal(), session, changes })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn press(code: K, mods: M) -> KeyEvent {
            KeyEvent::new(code, mods)
        }

        /// (crossterm key, expected key name, ctrl, alt, shift).
        #[test]
        fn key_map_forwards_the_keys_the_app_uses() {
            let table: &[(K, M, &str, bool, bool, bool)] = &[
                (K::Tab, M::NONE, "Tab", false, false, false),
                (K::Tab, M::SHIFT, "BackTab", false, false, true),
                (K::BackTab, M::SHIFT, "BackTab", false, false, true),
                (K::F(1), M::NONE, "F1", false, false, false),
                (K::F(2), M::NONE, "F2", false, false, false),
                (K::F(12), M::NONE, "F12", false, false, false),
                (K::F(13), M::NONE, "Unknown", false, false, false),
                (K::Left, M::NONE, "ArrowLeft", false, false, false),
                (K::Right, M::ALT, "ArrowRight", false, true, false),
                (K::Left, M::CONTROL, "ArrowLeft", true, false, false),
                (K::Home, M::NONE, "Home", false, false, false),
                (K::End, M::SHIFT, "End", false, false, true),
                (K::Delete, M::NONE, "Delete", false, false, false),
                (K::PageUp, M::NONE, "PageUp", false, false, false),
                (K::PageDown, M::ALT, "PageDown", false, true, false),
                (K::Up, M::NONE, "ArrowUp", false, false, false),
                (K::Down, M::NONE, "ArrowDown", false, false, false),
                (K::Esc, M::NONE, "Escape", false, false, false),
                (K::Backspace, M::NONE, "Backspace", false, false, false),
                (K::Enter, M::NONE, "Enter", false, false, false),
                (K::Enter, M::SHIFT, "Enter", false, false, true),
                (K::Enter, M::ALT, "Enter", false, true, false),
                (K::Char('x'), M::ALT, "x", false, true, false),
                (K::Char('a'), M::CONTROL, "a", true, false, false),
                (K::Null, M::NONE, "Unknown", false, false, false),
            ];
            for &(code, mods, name, ctrl, alt, shift) in table {
                let Input::Key { key, modifiers, release } = key_input(press(code, mods)) else {
                    panic!("not a key: {code:?}");
                };
                assert_eq!(key, name, "{code:?} {mods:?}");
                assert_eq!(
                    (modifiers.ctrl, modifiers.alt, modifiers.shift),
                    (ctrl, alt, shift),
                    "{code:?} {mods:?}"
                );
                assert!(!release);
            }
        }

        #[test]
        fn the_terminal_is_restored_in_the_mirror_order_of_its_setup() {
            let modes = [Capture::Mouse, Capture::Off];
            for (keyboard, capture) in [false, true].into_iter().zip(modes) {
                // Setup is raw mode, then setup_steps; restore must undo each
                // of them, in reverse order, and pop only what was pushed.
                let mut setup = vec![Step::RawOn];
                setup.extend(setup_steps(keyboard, capture));
                let undone: Vec<Step> = setup
                    .iter()
                    .rev()
                    .map(|step| match step {
                        Step::RawOn => Step::RawOff,
                        Step::AltOn => Step::AltOff,
                        Step::PasteOn => Step::PasteOff,
                        Step::MouseOn(capture) => Step::MouseOff(*capture),
                        Step::FocusOn => Step::FocusOff,
                        Step::KeysOn => Step::KeysOff,
                        other => panic!("setup has a restore step: {other:?}"),
                    })
                    .collect();
                assert_eq!(
                    restore_steps(keyboard, Some(capture)),
                    undone,
                    "keyboard={keyboard} {capture:?}"
                );
            }
            // Without the terminal's support nothing is pushed or popped.
            assert!(!setup_steps(false, Capture::Mouse).contains(&Step::KeysOn));
            assert!(!restore_steps(false, None).contains(&Step::KeysOff));
        }

        #[test]
        fn ctrl_j_and_ctrl_enter_are_shift_enter() {
            for code in [K::Char('j'), K::Char('J'), K::Enter] {
                let Input::Key { key, modifiers, .. } = key_input(press(code, M::CONTROL)) else {
                    panic!("not a key");
                };
                assert_eq!(key, "Enter");
                assert!(modifiers.shift && !modifiers.ctrl, "{code:?}");
            }
            // A plain j is a letter.
            let Input::Key { key, .. } = key_input(press(K::Char('j'), M::NONE)) else {
                panic!("not a key");
            };
            assert_eq!(key, "j");
        }

        #[test]
        fn ctrl_c_interrupts_once_mid_turn_and_exits_otherwise() {
            let t0 = Instant::now();
            // Idle: exit at once.
            assert_eq!(ctrl_c(false, None, t0), CtrlC::Exit);
            // Running: the first press interrupts.
            assert_eq!(ctrl_c(true, None, t0), CtrlC::Interrupt);
            // A second press within two seconds exits, still running.
            let t1 = t0 + Duration::from_millis(1500);
            assert_eq!(ctrl_c(true, Some(t0), t1), CtrlC::Exit);
            // After the window the press interrupts again.
            let t2 = t0 + Duration::from_secs(3);
            assert_eq!(ctrl_c(true, Some(t0), t2), CtrlC::Interrupt);
            // Idle after an interrupt: exit.
            assert_eq!(ctrl_c(false, Some(t0), t1), CtrlC::Exit);
        }

        #[test]
        fn the_resume_line_prints_on_exit_only_for_an_attached_session() {
            let id = Uuid::from_u128(0xdef);
            assert_eq!(exit_lines(Some(id)), vec![resume_hint(id)]);
            assert!(exit_lines(None).is_empty());
        }

        #[test]
        fn resume_hint_names_the_session_and_the_command() {
            let id = Uuid::from_u128(0xabc);
            assert_eq!(
                resume_hint(id),
                format!("session: {id} - resume with teumi-app-tui --session {id}")
            );
        }
    }
}
