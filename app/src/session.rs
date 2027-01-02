//! The live session driver, shared by both hosts. A [`Driver`] owns one
//! `RemoteClient`; each [`Driver::step`] applies the UI's pending actions,
//! runs the post-connect setup (attach, or pick a session), retries a dropped
//! connection, and publishes the snapshot when it changed. The view side is
//! [`Live`], which moves those snapshots into the host and the host's actions
//! back to the driver.
//!
//! Who calls `step`: the terminal host runs it on its own thread
//! ([`spawn`]); the web host runs it from the page's timer. The core needs no
//! runtime of its own on either target (native owns one; wasm uses
//! `spawn_local`), so the driver itself is plain sync code.
//!
//! Connection loss: the driver keeps the core's `disconnected` state on
//! screen, retries every 2 s (doubling, capped at 30 s), and re-attaches to
//! the session it had. [`Status::reconnecting`] tells the terminal host that
//! Esc may leave.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use teumi_mobile_core::view::{connection_address_label, no_session_to_continue, NO_SESSION_LABEL};

use teumi_mobile_core::{
    connection_label, mode_pick, mode_step, retrying_label, sandbox_next, ClientError, ConfigPatch,
    ConnectOptions, ConnectionState, Phase, PortalSession, RemoteClient, ViewModelSnapshot,
    PLAN_DECISION_LABELS,
};
use teumi_protocol::{ApprovalModeWire, SessionMetaWire};
use tokio::sync::mpsc::{
    error::TryRecvError, unbounded_channel, UnboundedReceiver, UnboundedSender,
};
use uuid::Uuid;

use crate::chat::{Host, UiAction};
use crate::clock::Instant;

/// How often the driver is stepped.
pub const TICK: Duration = Duration::from_millis(20);

/// How long a session list may take to arrive. The rows land in the state's
/// `sessions`, and an empty list looks the same as a late one, so the wait
/// is bounded.
pub const LIST_WAIT: Duration = Duration::from_secs(2);

/// How long a connection may stay `Connecting` before the driver tries
/// again (with the reconnect backoff). The core's connect is fire-and-forget,
/// so a silent failure would otherwise leave the header on "connecting".
pub const CONNECT_STALL: Duration = Duration::from_secs(3);

/// Debug trace for the driver (T1, FINDINGS F14): appends one line per call
/// to the file named by `TEUMI_APP_TRACE`. Off unless the variable is set.
pub fn trace(line: impl AsRef<str>) {
    use std::io::Write;
    let Some(path) = teumi_types::brand::env_var_os("TEUMI_APP_TRACE") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = writeln!(file, "{stamp} {}", line.as_ref());
    }
}

/// Whether a connect started at `since` has stalled by `now`.
pub fn connect_stalled(since: Instant, now: Instant) -> bool {
    now >= since + CONNECT_STALL
}

/// The first reconnect delay; each failed try doubles it up to the cap.
pub const RETRY_FIRST: Duration = Duration::from_secs(2);
/// The longest wait between reconnect tries.
pub const RETRY_MAX: Duration = Duration::from_secs(30);

/// Which session a connection attaches to when no exact one is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Resume {
    /// Nothing attached: the first submit starts a session.
    #[default]
    New,
    /// The most recently updated session whose folder is `cwd`, else new.
    Latest,
    /// The most recently updated session of any folder; none is an error.
    Continue,
}

/// Where the live driver connects, and which session it attaches to.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LiveOptions {
    pub url: String,
    pub token: Option<String>,
    /// An exact session to attach to (wins over `resume`).
    pub session: Option<Uuid>,
    /// What to attach to when `session` is None.
    pub resume: Resume,
    /// The folder `Resume::Latest` matches against (the session's
    /// `working_dir`).
    pub cwd: Option<String>,
    /// Sessions open in other windows: `Latest` and `Continue` pass over
    /// them (an exact `session` joins one).
    pub held: Vec<Uuid>,
    /// The LAN `ws://` opt-in (`--insecure-lan`).
    pub insecure_lan: bool,
    /// The config the startup flags ask for, sent in order once a session is
    /// attached (and again after a reconnect), so it applies to future turns.
    pub startup: Vec<ConfigPatch>,
    /// The marker file of the one-time note about yolo mode. The note shows
    /// when a session would start in yolo and the file does not exist yet.
    /// `None` (the web page, tests) never shows it.
    pub yolo_note: Option<std::path::PathBuf>,
    /// The owner's sign-in at the portal that serves `url` (the phone app).
    pub portal: Option<PortalSession>,
}

impl LiveOptions {
    /// Parses `--url <ws url> [--token <t>] [--session <uuid>]`. `Ok(None)`
    /// when no `--url` is given: the app then runs its demo script.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Option<Self>, String> {
        let mut args = args.into_iter();
        let (mut url, mut token, mut session) = (None, None, None);
        while let Some(flag) = args.next() {
            let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--url" => url = Some(value),
                "--token" => token = Some(value),
                "--session" => {
                    session = Some(Uuid::parse_str(&value).map_err(|e| format!("--session: {e}"))?)
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        match url {
            Some(url) => Ok(Some(Self { url, token, session, ..Self::default() })),
            None if token.is_some() || session.is_some() => {
                Err("--token and --session need --url".into())
            }
            None => Ok(None),
        }
    }

    /// Parses a page address's query, `?url=<ws url>&token=<t>&session=<uuid>`
    /// (form encoding, as `URLSearchParams` reads it). `Ok(None)` when there is
    /// no `url` value: the web host then runs the demo. Unknown keys are ignored.
    pub fn from_query(query: &str) -> Result<Option<Self>, String> {
        let (mut url, mut token, mut session) = (None, None, None);
        for pair in query.trim_start_matches('?').split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode_form(value);
            match key {
                "url" => url = Some(value),
                "token" => token = Some(value).filter(|t| !t.is_empty()),
                "session" => {
                    session = Some(Uuid::parse_str(&value).map_err(|e| format!("session: {e}"))?)
                }
                _ => {}
            }
        }
        Ok(url.filter(|u| !u.is_empty()).map(|url| Self { url, token, session, ..Self::default() }))
    }
}

/// Decodes one form-encoded query value: `+` is a space, `%XX` a byte. Bad
/// escapes are kept as written.
fn decode_form(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                {
                    Some(byte) => {
                        out.push(byte);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What becomes of a server that the app runs itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerNews {
    /// It stopped; the app starts it again. `crashed`: nobody asked it to.
    Down { crashed: bool },
    /// It answers again.
    Up,
    /// It stays off, for this reason.
    Gone(String),
}

/// Flags the driver raises for the terminal host, shared between the two.
#[derive(Debug, Default)]
pub struct Status {
    reconnecting: AtomicBool,
    fatal: Mutex<Option<String>>,
    note: Mutex<String>,
    /// What the host tells the driver of the app's own server.
    server: Mutex<Vec<ServerNews>>,
}

impl Status {
    /// Tells the driver what became of the app's own server.
    pub fn tell(&self, news: ServerNews) {
        if let Ok(mut server) = self.server.lock() {
            server.push(news);
        }
    }

    fn server_news(&self) -> Vec<ServerNews> {
        self.server.lock().map(|mut news| std::mem::take(&mut *news)).unwrap_or_default()
    }

    /// True while the connection is down and the driver is retrying.
    pub fn reconnecting(&self) -> bool {
        self.reconnecting.load(Ordering::SeqCst)
    }

    /// The reason the driver stopped on its own (for example `Resume::Continue`
    /// with no session to continue). The host leaves its screen when set.
    pub fn fatal(&self) -> Option<String> {
        self.fatal.lock().ok().and_then(|f| f.clone())
    }

    /// Text appended to the connection label, e.g. who started the server.
    pub fn set_note(&self, text: &str) {
        if let Ok(mut note) = self.note.lock() {
            *note = text.into();
        }
    }

    fn note(&self) -> String {
        self.note.lock().map(|n| n.clone()).unwrap_or_default()
    }

    fn fail(&self, reason: String) {
        if let Ok(mut fatal) = self.fatal.lock() {
            *fatal = Some(reason);
        }
    }
}

/// The view's end of the driver.
pub struct Live {
    snapshots: UnboundedReceiver<ViewModelSnapshot>,
    actions: UnboundedSender<UiAction>,
    /// The driver's flags (shared with the driver thread).
    pub status: Arc<Status>,
}

impl Live {
    /// Creates the link: the view side, the driver's action receiver and the
    /// driver's snapshot sender.
    pub fn channels() -> (Self, UnboundedReceiver<UiAction>, UnboundedSender<ViewModelSnapshot>) {
        let (snap_tx, snap_rx) = unbounded_channel();
        let (act_tx, act_rx) = unbounded_channel();
        let live = Self { snapshots: snap_rx, actions: act_tx, status: Arc::default() };
        (live, act_rx, snap_tx)
    }

    /// Moves the driver's snapshots into the host and the host's actions to
    /// the driver. Call it from the UI loop. Returns true when a snapshot
    /// arrived, so the caller redraws.
    pub fn pump(&mut self, host: &mut Host) -> bool {
        let mut changed = false;
        while let Ok(snapshot) = self.snapshots.try_recv() {
            trace(format!("pump snapshot label={:?}", snapshot.connection_label));
            host.push(&snapshot);
            changed = true;
        }
        while let Some(action) = host.try_action() {
            let _ = self.actions.send(action);
        }
        changed
    }

    /// Sends one action to the driver directly (no host in between).
    pub fn act(&self, action: UiAction) {
        let _ = self.actions.send(action);
    }

    /// The next snapshot the driver published, if one is waiting.
    pub fn try_snapshot(&mut self) -> Option<ViewModelSnapshot> {
        self.snapshots.try_recv().ok()
    }
}

/// Starts the driver on its own thread (terminal host). Connecting is
/// asynchronous: the first snapshot shows `connecting`.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(options: LiveOptions) -> std::io::Result<Live> {
    let (live, actions, out) = Live::channels();
    let status = Arc::clone(&live.status);
    std::thread::Builder::new().name("teumi-session".into()).spawn(move || {
        if let Some(mut driver) = Driver::start(options, status, actions, out) {
            while driver.step() {
                std::thread::sleep(TICK);
            }
        }
    })?;
    Ok(live)
}

/// Picks the session a connection resumes: the most recently updated row
/// (`updated_at` is RFC 3339 from the server, so text order is time order),
/// among the rows in `cwd` for [`Resume::Latest`], without the `held` ones
/// (open in another window) and the sub-agents' (one is newer than its chat
/// when its turn was cut off). `None` for `New`.
pub fn pick_session(
    rows: &[SessionMetaWire],
    resume: Resume,
    cwd: Option<&str>,
    held: &[Uuid],
) -> Option<Uuid> {
    let folder = match resume {
        Resume::New => return None,
        Resume::Latest => cwd,
        Resume::Continue => None,
    };
    rows.iter()
        .filter(|row| !row.subagent && !held.contains(&row.id))
        .filter(|row| folder.is_none_or(|dir| row.working_dir.as_deref() == Some(dir)))
        .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
        .map(|row| row.id)
}

/// How long to wait before reconnect try number `attempts` (0-based).
pub fn retry_delay(attempts: u32) -> Duration {
    let factor = 1u32.checked_shl(attempts.min(16)).unwrap_or(u32::MAX);
    RETRY_FIRST.saturating_mul(factor).min(RETRY_MAX)
}

/// Where the driver is in the session choice after a connect.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Ready,
    /// A session list was requested; choose by this deadline at the latest.
    Listing(Instant),
}

/// What the driver takes to a server that was started again: that one knows
/// the session's log and nothing else of it.
struct Again {
    session: Uuid,
    /// The snapshots seen before: the next one is the new server's.
    snapshots: u64,
    /// The settings changed in the session.
    changes: Vec<ConfigPatch>,
    /// The server died in a turn, which goes on.
    turn: bool,
}

/// The driver: one client, its connection and attach state, and the last
/// snapshot sent.
pub struct Driver {
    client: RemoteClient,
    options: LiveOptions,
    status: Arc<Status>,
    actions: UnboundedReceiver<UiAction>,
    out: UnboundedSender<ViewModelSnapshot>,
    /// The current connection ran its post-connect setup.
    linked: bool,
    stage: Stage,
    /// The session last seen attached: a reconnect re-attaches to it.
    resume: Option<Uuid>,
    /// When the next reconnect try runs, and how many have run.
    retry_at: Option<Instant>,
    /// When the current `Connecting` state began (None when not connecting).
    connecting_since: Option<Instant>,
    /// The last connection label written to the trace (debug only).
    traced: String,
    attempts: u32,
    /// The client's state, and the count of changes it was built at. A pass
    /// with nothing new uses it again: the passes run many times a second, and
    /// a long conversation is a lot to copy (see [`Driver::state`]).
    state: Option<(u64, Arc<ViewModelSnapshot>)>,
    /// The state and the connection label last published.
    last: Option<(Arc<ViewModelSnapshot>, String)>,
    /// The staged chip labels the last snapshot carried. The chips are read
    /// into the view at publish time, so a change to them publishes too.
    staged: Vec<String>,
    /// The startup config went out for the current connection.
    startup_sent: bool,
    /// Credentials actions waiting for a session (see [`needs_session`]):
    /// they run, in order, once one is attached.
    held: Vec<UiAction>,
    /// The driver asked for a new session on this connection (for the
    /// startup flags or for held actions). The server answers without
    /// subscribing this connection, so the driver attaches once the id
    /// arrives (see [`Driver::attach_asked`]).
    session_asked: bool,
    /// The file name `/export` was given, until the export arrives.
    export_to: Option<String>,
    /// A turn runs that the user did not stop, by the last state of a
    /// connection that was up.
    at_work: bool,
    /// The user stopped the running turn.
    stopped: bool,
    again: Option<Again>,
    /// Why the app's own server stays off: nothing to reconnect to.
    gone: Option<String>,
}

impl Driver {
    /// Starts the client. `None` when the URL is refused: the failure is sent
    /// as a `Disconnected` snapshot first, so the view still shows it.
    pub fn start(
        options: LiveOptions,
        status: Arc<Status>,
        actions: UnboundedReceiver<UiAction>,
        out: UnboundedSender<ViewModelSnapshot>,
    ) -> Option<Self> {
        trace(format!("driver start url={}", options.url));
        match RemoteClient::connect_with_options(
            &options.url,
            options.token.as_deref(),
            connect_options(&options),
        ) {
            Ok(client) => Some(Self {
                traced: String::new(),
                client,
                options,
                status,
                actions,
                out,
                linked: false,
                stage: Stage::Ready,
                resume: None,
                retry_at: None,
                connecting_since: None,
                attempts: 0,
                state: None,
                last: None,
                staged: Vec::new(),
                startup_sent: false,
                held: Vec::new(),
                session_asked: false,
                export_to: None,
                at_work: false,
                stopped: false,
                again: None,
                gone: None,
            }),
            Err(e) => {
                let _ = out.send(ViewModelSnapshot {
                    connection: ConnectionState::Disconnected,
                    connection_label: connection_label(&ConnectionState::Disconnected).into(),
                    last_error: Some(e.to_string()),
                    ..Default::default()
                });
                None
            }
        }
    }

    /// One pass: apply the UI's actions, keep the connection up, publish the
    /// snapshot if it changed. Returns false when the driver is finished: the
    /// view is gone, the driver hit a fatal condition (see [`Status::fatal`]),
    /// or the snapshot receiver is gone. A dropped connection is not finished:
    /// the driver retries it.
    pub fn step(&mut self) -> bool {
        loop {
            match self.actions.try_recv() {
                Ok(UiAction::RetryConnection) => self.retry_now(),
                Ok(UiAction::Wake) => self.wake(),
                Ok(action) if self.must_wait(&action) => self.held.push(action),
                Ok(action) => {
                    if let UiAction::Export(target) = &action {
                        self.export_to = target.clone();
                    }
                    if action == UiAction::Interrupt {
                        (self.stopped, self.at_work) = (true, false);
                        if let Some(again) = &mut self.again {
                            again.turn = false;
                        }
                    }
                    apply(&self.client, action);
                }
                Err(TryRecvError::Empty) => break,
                // The view is gone: nothing left to drive.
                Err(TryRecvError::Disconnected) => return false,
            }
        }
        if let Some((name, markdown)) = self.client.take_export() {
            match save_export(self.export_to.take().as_deref(), &name, &markdown) {
                Ok(note) => self.client.note_local(note),
                Err(reason) => self.client.note_local_error(reason),
            }
        }
        // The message a rewind went back before, or the command an interview
        // ended on, is the user's to change and send, unless they have typed
        // something else.
        if let Some(prompt) = self.client.take_rewind_prompt() {
            if crate::chat::composer_text().trim().is_empty() {
                crate::chat::offer_text(prompt);
            }
        }
        // What a stopped run had not read goes back into the box, after what
        // stands there.
        if let Some(text) = self.client.take_unread() {
            let empty = crate::chat::composer_text().trim().is_empty();
            crate::chat::offer_text(match empty {
                true => text,
                false => format!("\n{text}"),
            });
        }
        if let Some(fresh) = self.client.take_opened() {
            apply(&self.client, UiAction::Attach(fresh));
            apply(&self.client, UiAction::ListSessions);
        }
        for alert in self.client.take_alerts() {
            push_alert(alert);
        }
        let state = self.state();
        if self.traced != state.connection_label {
            trace(format!(
                "state {:?} label={:?} error={:?}",
                state.connection, state.connection_label, state.last_error
            ));
            self.traced = state.connection_label.clone();
        }
        if state.session_id.is_some() {
            self.resume = state.session_id;
        }
        if state.connection == ConnectionState::Connected && self.again.is_none() {
            self.stopped &= state.running;
            self.at_work = state.running && !self.stopped;
        }
        for news in self.status.server_news() {
            self.hear(news, &state);
        }
        match state.connection {
            ConnectionState::Connected => {
                self.status.reconnecting.store(false, Ordering::SeqCst);
                self.connecting_since = None;
                if !self.linked {
                    self.linked = true;
                    self.attempts = 0;
                    self.retry_at = None;
                    self.link_up();
                    // The credentials rows, for the first-run check (Nav::first_run),
                    // and the session list, whatever the resume mode (the
                    // Sessions screen shows it; a live page with no session
                    // parameter would otherwise never ask).
                    let _ = self.client.auth_providers();
                    let _ = self.client.list_sessions();
                }
            }
            ConnectionState::Connecting => {
                let since = *self.connecting_since.get_or_insert_with(Instant::now);
                // A ticketed link (an invite) never retries: its ticket is
                // single use, so a second socket is refused (and logged).
                if connect_stalled(since, Instant::now()) && !self.ticketed() {
                    self.connecting_since = None;
                    self.attempts = self.attempts.saturating_add(1);
                    self.reconnect();
                }
            }
            ConnectionState::Disconnected => {
                self.linked = false;
                self.startup_sent = false;
                self.session_asked = false;
                let ticketed = self.ticketed();
                self.status.reconnecting.store(!ticketed, Ordering::SeqCst);
                let due = *self
                    .retry_at
                    .get_or_insert_with(|| Instant::now() + retry_delay(self.attempts));
                if let Some(reason) = &self.gone {
                    // Over what the last try to connect said.
                    if state.last_error.as_ref() != Some(reason) {
                        self.client.note_local_error(reason);
                    }
                } else if !ticketed && Instant::now() >= due {
                    self.retry_at = None;
                    self.attempts = self.attempts.saturating_add(1);
                    self.reconnect();
                }
            }
        }
        if let Stage::Listing(deadline) = self.stage {
            if !state.sessions.is_empty() || Instant::now() >= deadline {
                self.stage = Stage::Ready;
                match pick_session(
                    &state.sessions,
                    self.options.resume,
                    self.options.cwd.as_deref(),
                    &self.options.held,
                ) {
                    Some(session) => {
                        let _ = self.client.attach(session, 0);
                    }
                    None if self.options.resume == Resume::Continue => {
                        self.status.fail(no_session_to_continue(&self.options.url));
                        return false;
                    }
                    None if !self.options.startup.is_empty() => self.ask_session(),
                    None => {}
                }
            }
        }
        self.attach_asked(&state);
        self.show_yolo_note(&state);
        // The startup config waits for a session: SetConfig needs one
        // attached. It goes before the held actions, so a message typed while
        // the session was being made runs under it.
        if !self.startup_sent && state.session_id.is_some() {
            self.startup_sent = true;
            for patch in self.options.startup.clone() {
                if let Err(error) = self.client.set_config(patch) {
                    self.client.note_local_error(error.to_string());
                }
            }
        }
        self.go_on();
        self.run_held(&state);
        let state = self.state();
        let label = self.label(retrying_label(&state.connection, self.status.reconnecting()));
        // A submit that clears the staged image chips changes nothing in the
        // core, so the chips are compared here too (the view copies them).
        let staged = crate::chat::staged_labels();
        if publish_due(&state, &label, self.last.as_ref()) || staged != self.staged {
            let mut snapshot = ViewModelSnapshot::clone(&state);
            snapshot.connection_label = label.clone();
            self.last = Some((state, label));
            self.staged = staged;
            if self.out.send(snapshot).is_err() {
                return false;
            }
        }
        true
    }

    /// The app's own server stopped, runs again or stays off.
    fn hear(&mut self, news: ServerNews, state: &ViewModelSnapshot) {
        trace(format!("server {news:?} at_work={}", self.at_work));
        match news {
            ServerNews::Down { crashed } => {
                let Some(session) = self.resume else { return };
                let mut changes = state.config_changes.clone();
                // It died before it got them.
                if let Some(earlier) = self.again.take().filter(|a| a.session == session) {
                    self.at_work |= earlier.turn;
                    changes = earlier.changes;
                }
                self.again = Some(Again {
                    session,
                    snapshots: self.client.snapshots(),
                    changes,
                    turn: crashed && std::mem::take(&mut self.at_work),
                });
            }
            ServerNews::Up => {
                self.attempts = 0;
                self.retry_at = Some(Instant::now());
            }
            ServerNews::Gone(reason) => {
                self.again = None;
                self.gone = Some(reason);
            }
        }
    }

    /// Once the session is open on the server that was started again: its
    /// settings, and then the turn that was cut off.
    fn go_on(&mut self) {
        let snapshots = self.client.snapshots();
        let Some(again) = self.again.take_if(|again| again.snapshots != snapshots) else {
            return;
        };
        let state = self.state();
        if state.session_id != Some(again.session) {
            return;
        }
        for patch in again.changes {
            if let Err(error) = self.client.set_config(patch) {
                self.client.note_local_error(error.to_string());
            }
        }
        if state.running || state.turn_finished != Some(false) {
            self.client.note_local(BACK);
        } else if !again.turn || !goes_on() {
            self.client.note_local(BACK_TURN_WAITS);
        } else if self.client.went_on_enough() {
            self.client.note_local_error(BACK_TOO_OFTEN);
        } else {
            self.client.note_local(BACK_GOES_ON);
            apply(&self.client, UiAction::Retry);
        }
    }

    /// The client's state, copied again only when it changed since the last
    /// call.
    fn state(&mut self) -> Arc<ViewModelSnapshot> {
        let seen = self.state.as_ref().map(|(count, _)| *count);
        if let Some((count, state)) = self.client.state_since(seen) {
            self.state = Some((count, Arc::new(state)));
        }
        self.state.as_ref().map(|(_, state)| state.clone()).unwrap_or_default()
    }

    /// Whether an action waits in [`Driver::held`]: there is no session yet
    /// and the action needs one, or it is a message and the config it must run
    /// under (a startup flag, a mode picked before the first message) is still
    /// on its way. Once something waits, later actions queue behind it.
    fn must_wait(&self, action: &UiAction) -> bool {
        if self.client.attached_session().is_some() {
            return false;
        }
        let configuring = !self.held.is_empty()
            || self.session_asked
            || (!self.options.startup.is_empty() && !self.startup_sent);
        needs_session(action) || (configuring && matches!(action, UiAction::Send(_)))
    }

    /// Says once per user that sessions start in yolo mode, unless a flag
    /// chose the mode.
    fn show_yolo_note(&mut self, state: &ViewModelSnapshot) {
        if state.approval_mode != Some(ApprovalModeWire::ApproveAll) {
            return;
        }
        let Some(marker) = self.options.yolo_note.take() else {
            return;
        };
        let chosen = self.options.startup.iter().any(|patch| patch.approval_mode.is_some());
        if !chosen && teumi_types::brand::first_time(&marker) {
            self.client.note_local_error(teumi_view::YOLO_FIRST_RUN_NOTE);
        }
    }

    /// Runs the held actions once a session is attached. With
    /// none, and no session choice still pending, it asks for a new session
    /// once per connection. The driver attaches to that session before the
    /// held actions run ([`Driver::attach_asked`]): a sign-in's progress and
    /// outcome are published to the session's subscribers.
    fn run_held(&mut self, state: &ViewModelSnapshot) {
        if self.held.is_empty() {
            return;
        }
        match state.session_id {
            Some(_) => {
                for action in std::mem::take(&mut self.held) {
                    apply(&self.client, action);
                }
            }
            None if !self.session_asked
                && self.linked
                && state.connection == ConnectionState::Connected
                && self.stage == Stage::Ready =>
            {
                self.ask_session();
            }
            None => {}
        }
    }

    /// Asks the server for a new session on this connection.
    fn ask_session(&mut self) {
        self.session_asked = true;
        if let Err(error) = self.client.new_session(None) {
            self.session_asked = false;
            self.client.note_local_error(error.to_string());
        }
    }

    /// Attaches to the session the driver asked for, once its id arrives:
    /// the server's new-session answer does not subscribe this connection,
    /// and config changes (`/model`, the startup flags) and sign-in
    /// progress need the connection attached.
    fn attach_asked(&mut self, state: &ViewModelSnapshot) {
        if !self.session_asked {
            return;
        }
        if let Some(session) = state.session_id {
            self.session_asked = false;
            if let Err(error) = self.client.attach(session, 0) {
                self.client.note_local_error(error.to_string());
            }
        }
    }

    /// The connection label with the address (and the note, when set).
    fn label(&self, base: &str) -> String {
        let note = self.status.note();
        connection_address_label(base, &self.options.url, &note)
    }

    /// The post-connect setup: an exact session is attached; with none, the
    /// resume choice runs. A reconnect that already names a session has
    /// re-attached itself (the core does it after the welcome).
    fn link_up(&mut self) {
        if self.resume.is_some() {
            return;
        }
        if let Some(session) = self.options.session {
            if self.client.attached_session() != Some(session) {
                let _ = self.client.attach(session, 0);
            }
            return;
        }
        if self.options.resume != Resume::New {
            let _ = self.client.list_sessions();
            self.stage = Stage::Listing(Instant::now() + LIST_WAIT);
        } else if !self.options.startup.is_empty() {
            // Startup flags need a session to configure: start one now.
            self.ask_session();
        }
    }

    /// Whether the link carries an invite ticket (`?ticket=`, one use only).
    fn ticketed(&self) -> bool {
        self.options.url.contains("ticket=")
    }

    /// `retry now` (web): a reconnect at once, when the driver is retrying a
    /// dropped link. A ticketed link never retries (its ticket is spent), so
    /// the action does nothing there.
    fn retry_now(&mut self) {
        if self.status.reconnecting() && !self.ticketed() {
            self.retry_at = None;
            self.reconnect();
        }
    }

    /// Connects again at once, whatever the last link looks like.
    fn wake(&mut self) {
        if self.ticketed() {
            return;
        }
        self.attempts = 0;
        self.retry_at = None;
        self.connecting_since = None;
        self.linked = false;
        self.reconnect();
    }

    /// One reconnect try: re-attach to the known session, or connect afresh
    /// when no session was ever seen (the post-connect setup runs again).
    fn reconnect(&mut self) {
        trace(format!("reconnect resume={:?} attempts={}", self.resume, self.attempts));
        let token = self.options.token.as_deref();
        match self.resume {
            Some(session) => {
                let _ = self.client.reconnect_with_options(
                    &self.options.url,
                    session,
                    token,
                    self.options.insecure_lan,
                );
            }
            None => {
                if let Ok(client) = RemoteClient::connect_with_options(
                    &self.options.url,
                    token,
                    connect_options(&self.options),
                ) {
                    self.client = client;
                    // Another client counts its changes from the start.
                    self.state = None;
                }
            }
        }
        self.stage = Stage::Ready;
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.client.disconnect();
    }
}

/// Whether the driver publishes a snapshot: the core's state or the connection
/// label is not the one last sent. A state that was not built again is the same
/// one, and is not compared.
fn publish_due(
    state: &Arc<ViewModelSnapshot>,
    label: &str,
    last: Option<&(Arc<ViewModelSnapshot>, String)>,
) -> bool {
    match last {
        Some((sent, said)) => said != label || (!Arc::ptr_eq(sent, state) && sent != state),
        None => true,
    }
}

/// Maps one UI action to its core call. A call the core refuses (no session
/// attached, a closed link) is shown as the snapshot's error, so the user
/// sees why nothing happened. Server refusals arrive as `Payload::Error` and
/// land in the same field.
fn apply(client: &RemoteClient, action: UiAction) {
    let result = match action {
        UiAction::Send(text) => {
            // The staged images go with this submit; they are cleared only
            // when the core accepts it (a refusal keeps the chips).
            let staged = crate::chat::staged_wire();
            let had_images = !staged.is_empty();
            // The one-time yolo notice stays through the first message (it may
            // have been typed before the notice came) and leaves with the next.
            let before = client.state();
            let notice_read = !before.history.is_empty()
                && before.last_error.as_deref() == Some(teumi_view::YOLO_FIRST_RUN_NOTE);
            let words = if had_images { text.clone() } else { String::new() };
            let result = client.send_message_with(text, staged);
            if result.is_ok() && had_images {
                crate::chat::keep_sent(&words);
                crate::chat::clear_staged();
            }
            if result.is_ok() && notice_read {
                client.clear_local_error();
            }
            result
        }
        // The driver handles it in `step` (its reconnect state is there).
        UiAction::RetryConnection => Ok(()),
        UiAction::Detach => {
            if crate::chat::unstage_last() {
                client.note_local(ATTACH_REMOVED_NOTE);
            }
            Ok(())
        }
        UiAction::Paste => {
            // Clipboard text is offered to the composer (no note); an empty
            // note means nothing to show.
            match paste_clipboard() {
                Ok(note) if note.is_empty() => {}
                Ok(note) => client.note_local(note),
                Err(reason) => client.note_local_error(reason),
            }
            Ok(())
        }
        UiAction::Queue(text) => client.enqueue(text),
        UiAction::Dequeue(index) => client.dequeue(u32::try_from(index).unwrap_or(u32::MAX)),
        // The answer is for the request the user saw. When that request is
        // no longer pending (answered elsewhere, timed out, or replaced by
        // the next call) the decision is dropped, never applied to another.
        UiAction::Decide { request_id, decision } => {
            if client.approval_pending(&request_id) {
                client.approve(request_id, decision)
            } else {
                Ok(())
            }
        }
        UiAction::DenySteer { request_id, text } => {
            let denied = if client.approval_pending(&request_id) {
                client.approve(request_id, teumi_protocol::Decision::Deny)
            } else {
                Ok(())
            };
            denied.and_then(|()| client.send_message(text))
        }
        UiAction::DecidePlan { approve: false, note: None } => {
            client.note_local(PLAN_CHANGE_HINT);
            Ok(())
        }
        UiAction::DecidePlan { approve, note } => {
            // PLAN_DECISION_LABELS is in protocol order: approve, then revise.
            let index = if approve { 0 } else { 1 };
            client.decide_plan(PLAN_DECISION_LABELS[index].0, note)
        }
        UiAction::ApprovePlanIn(mode) => client
            .set_config(ConfigPatch { approval_mode: Some(mode), ..Default::default() })
            .and_then(|()| client.decide_plan(PLAN_DECISION_LABELS[0].0, None)),
        UiAction::Interrupt => match client.state().session_id {
            Some(session) => client.interrupt(session),
            None => Ok(()),
        },
        UiAction::ToggleReasoning => {
            // The display follows the local toggle at once. The provider's
            // reasoning summary follows it too (the core asks the server); a
            // refusal (a portal tunnel's non-owner) shows as the error line.
            let shown = !client.state().show_reasoning;
            client.set_show_reasoning(shown);
            client.note_local(if shown {
                "what the model thinks shows, where the model tells it"
            } else {
                "what the model thinks is hidden"
            });
            client.set_reasoning_summary(shown)
        }
        UiAction::Compact(focus) => client.compact(&focus),
        UiAction::Retry => match client.retry_last_turn() {
            Ok(None) => Ok(()),
            Ok(Some(reason)) => {
                client.note_local(reason);
                Ok(())
            }
            Err(error) => Err(error),
        },
        UiAction::Copy { code } => {
            copy_answer(client, code);
            Ok(())
        }
        // The driver keeps where it goes (`Driver::step`).
        UiAction::Export(_) => client.export_session(),
        UiAction::Rename(title) => {
            with_session(client, |s| client.update_session(s, Some(title), None))
        }
        UiAction::TogglePin => client.toggle_pin(),
        UiAction::PinSession(id, pinned) => client.update_session(id, None, Some(pinned)),
        UiAction::Alerts(on) => {
            client.note_local(set_alerts(on));
            Ok(())
        }
        UiAction::Autoretry(on) => {
            client.note_local(set_autoretry(on));
            Ok(())
        }
        UiAction::Statusline(command) => {
            client.note_local(set_statusline(&command));
            Ok(())
        }
        UiAction::Browse(url) => {
            #[cfg(terminal)]
            if let Err(note) = crate::outbox::open(&url) {
                client.note_local(note);
            }
            #[cfg(not(terminal))]
            crate::device::browse(url);
            Ok(())
        }
        // The host's own (`Host::try_action`).
        UiAction::SidePanel(_) => Ok(()),
        #[cfg(terminal)]
        UiAction::Work(_) => Ok(()),
        UiAction::Voice(what) => {
            let note = run_voice(what);
            if !note.is_empty() {
                client.note_local(note);
            }
            Ok(())
        }
        UiAction::Shell { command, private: false } => client.shell(command),
        UiAction::Shell { command, private: true } => client.shell_private(command),
        UiAction::ListSessions => client.list_sessions(),
        UiAction::Attach(session) => client.attach(session, 0),
        UiAction::NewSession => client.new_session(None),
        UiAction::SetApprovalMode(mode) => {
            let s = client.state();
            client.set_config(mode_pick(mode, s.phase, s.plan_pending.is_some()))
        }
        UiAction::SetPhase(phase) => client.set_phase(phase),
        UiAction::SetEffort(effort) => client.set_effort(effort),
        UiAction::SetContextLimit(tokens) => client.set_context_limit(tokens),
        UiAction::SetAutoCompact { on, percent } => {
            client.set_auto_compact(on, percent.map(|p| f64::from(p) / 100.0))
        }
        UiAction::SetTrimOutput(on) => client.set_trim_output(on),
        UiAction::SetSandbox(policy) => {
            client.set_config(ConfigPatch { sandbox: Some(policy), ..Default::default() })
        }
        UiAction::SelectModel(model) => client.select_model(model),
        UiAction::SaveDefaultModel { model, provider } => {
            client.persist_default_model(&model, &provider)
        }
        // The catalog (`models_req`) and the router defaults: the picker
        // shows the catalog once it arrives and the defaults until then.
        UiAction::ListModels => client.request_models().and_then(|()| client.router_defaults()),
        UiAction::CycleMode => {
            let s = client.state();
            let step = mode_step(s.approval_mode, s.phase, s.plan_pending.is_some());
            client.set_config(step)
        }
        UiAction::CycleSandbox => {
            let policy = sandbox_next(client.state().sandbox_policy);
            client.set_config(ConfigPatch { sandbox: Some(policy), ..Default::default() })
        }
        UiAction::CreateTask(title) => client.create_task(&title, None),
        UiAction::AddToolRule { allow, tool } => {
            let state = client.state();
            let mut list = if allow { state.allow_tools.clone() } else { state.deny_tools.clone() };
            if !list.contains(&tool) {
                list.push(tool);
            }
            if allow {
                client.set_tool_lists(Some(list), None)
            } else {
                client.set_tool_lists(None, Some(list))
            }
        }
        UiAction::ShowToolLists => {
            let state = client.state();
            let note = format!(
                "allow: {} | deny: {}",
                tool_list_text(&state.allow_tools),
                tool_list_text(&state.deny_tools)
            );
            client.note_local(note);
            Ok(())
        }
        UiAction::Fork(turn) => with_session(client, |s| client.fork_session_at(s, turn)),
        UiAction::TaskStatus => with_session(client, |s| client.task_status(s)),
        UiAction::Share => with_session(client, |s| {
            let content = client
                .state()
                .history
                .iter()
                .map(|row| row.lines.join("\n"))
                .collect::<Vec<_>>()
                .join("\n\n");
            client.publish_page(s, SHARE_TITLE, content)
        }),
        UiAction::ShareFile(path) => with_session(client, |s| client.share_file(s, path)),
        UiAction::RemoteControl(url) => with_session(client, |s| client.remote_control(s, &url)),
        UiAction::DeleteSession(id) => client.delete_session(id),
        UiAction::SteerAgent { agent, text } => client.steer_agent(agent, text),
        UiAction::KillAgent(agent) => client.kill_agent(agent),
        UiAction::ListAuth => client.auth_providers(),
        UiAction::ListPersonas => client.request_personas(),
        UiAction::RefreshTaskStatuses => client.refresh_task_statuses().map(|_| ()),
        UiAction::AuthRemove(provider) => {
            with_session(client, |s| client.auth_remove(s, &provider))
        }
        UiAction::Plan(task) => match client.set_phase(Phase::Plan) {
            Ok(()) => client.send_message(task),
            Err(error) => Err(error),
        },
        UiAction::SetGoal(goal) => client.set_goal(goal),
        UiAction::ShowGoal => {
            client.note_local(teumi_types::goal::shown(Some(&client.state().goal)));
            Ok(())
        }
        UiAction::SetPersona(name) => client.set_persona(name),
        UiAction::SetStyle(name) => client.set_style(name),
        UiAction::ListSkills => client.request_skills(),
        UiAction::ListRules => client.request_rules(),
        UiAction::DraftRule(words) => client.draft_rule(words),
        UiAction::SaveRule { personal } => client.save_rule(personal),
        UiAction::DropHouseRule(source) => client.remove_rule(source),
        UiAction::OfferText(text) => {
            crate::chat::offer_text(text);
            Ok(())
        }
        UiAction::ListSync => client.request_sync(),
        UiAction::SyncSet { id, on } => client.sync_set(vec![id], on),
        UiAction::ListRewinds => client.request_rewind_points(),
        UiAction::Rewind { at, conversation, files } => client.rewind(at, conversation, files),
        UiAction::SetSkillHidden { name, hidden } => client.set_skill_hidden(name, hidden),
        UiAction::Reload => client.reload(),
        UiAction::Mcp(action, name) => client.mcp(action, name),
        UiAction::ShowSide(open) => {
            client.show_side(open);
            Ok(())
        }
        UiAction::AskSide(question) => with_session(client, |_| {
            // Not asked: the words go back to where they were typed.
            if !client.ask_side(&question)? && crate::chat::composer_text().trim().is_empty() {
                crate::chat::offer_text(question);
            }
            Ok(())
        }),
        UiAction::Recap => with_session(client, |s| client.recap(s)),
        UiAction::Move(folder) => with_session(client, |s| client.move_session(s, folder)),
        UiAction::Handoff(focus) => with_session(client, |s| {
            client.note_local(HANDOFF_WORKING);
            client.handoff(s, focus)
        }),
        // Asked how it is written, before there is a session to ask.
        UiAction::Timer(rounds, text) if text.is_empty() && client.state().session_id.is_none() => {
            client.note_local(crate::slash::how(if rounds { "loop" } else { "schedule" }));
            Ok(())
        }
        UiAction::Timer(rounds, text) => with_session(client, |s| client.timer(s, rounds, text)),
        UiAction::Subtask(task) => with_session(client, |s| client.subtask(s, task)),
        UiAction::Cloud(text) => client.cloud(client.state().session_id, text),
        UiAction::Workflow(text) => client.workflow(client.state().session_id, text),
        UiAction::Diff(what) => with_session(client, |s| client.request_diff(s, what)),
        UiAction::Page(page) => client.request_page(client.state().session_id, page),
        UiAction::DropOutput => with_session(client, |s| client.drop_output(s)),
        UiAction::ForgetFact(title) => client.forget_fact(client.state().session_id, title),
        UiAction::Feedback(text) => client.feedback(client.state().session_id, text),
        UiAction::SendFeedback(issue) => client.send_feedback(client.state().session_id, issue),
        UiAction::Review(what) => with_session(client, |s| client.review(s, what)),
        UiAction::Pause => with_session(client, |s| client.pause(s, !client.state().paused)),
        // The host sets the quit flag and never forwards it.
        UiAction::Exit | UiAction::Restart { .. } => Ok(()),
        UiAction::AuthStart(provider) => with_session(client, |s| client.auth_start(s, &provider)),
        UiAction::AuthReuse(provider) => with_session(client, |s| client.auth_reuse(s, &provider)),
        UiAction::SetKey(secret) => {
            with_session(client, |s| client.auth_set_key(s, &secret.provider, &secret.key))
        }
        UiAction::ListAutomations => client.list_automations(),
        UiAction::AddAutomation { name, prompt, interval_minutes } => {
            client.add_automation(name, prompt, interval_minutes)
        }
        UiAction::RemoveAutomation(name) => client.remove_automation(name),
        UiAction::TaskStatusOf(session) => client.task_status(session),
        // The rules setter replaces the whole set, so the rest is sent.
        UiAction::RemoveRule(index) => {
            match teumi_mobile_core::view::rules_without(&client.state().rules, index) {
                Some(rules) => {
                    client.set_config(ConfigPatch { rules: Some(rules), ..Default::default() })
                }
                None => Ok(()),
            }
        }
        UiAction::RemoveToolRule { allow, tool } => {
            let state = client.state();
            if allow {
                let list = teumi_mobile_core::view::tools_without(&state.allow_tools, &tool);
                client.set_tool_lists(Some(list), None)
            } else {
                let list = teumi_mobile_core::view::tools_without(&state.deny_tools, &tool);
                client.set_tool_lists(None, Some(list))
            }
        }
        UiAction::SetSecret(secret) => {
            with_session(client, |s| client.set_secret(s, &secret.provider, Some(&secret.key)))
        }
        UiAction::ForgetSecret(name) => with_session(client, |s| client.set_secret(s, &name, None)),
        UiAction::ForgetCommand(entry) => client.forget_command(entry),
        UiAction::MergeTask(session) => client.merge_task(session, None),
        UiAction::JobOutput(job) => client.job_output(job),
        UiAction::ReadHelper(agent) => client.read_agent(agent),
        UiAction::ReadWork { turn, stamp } => client.read_work(&turn, stamp),
        UiAction::ReadWorkFile(path) => client.read_work_file(&path),
        UiAction::StopJob(job) => client.stop_job(job),
        UiAction::AttachFile { name, mime, bytes } => {
            // The same chip as Ctrl+V; a refusal from the core's type check is
            // the note (the chip is not staged).
            match crate::chat::Staged::new(name, &mime, &bytes) {
                Ok(item) => {
                    let note = staged_note(&item);
                    crate::chat::stage(item);
                    if !note.is_empty() {
                        client.note_local(note);
                    }
                }
                Err(reason) => client.note_local_error(reason),
            }
            Ok(())
        }
        UiAction::Told(text) => {
            client.note_local(text);
            Ok(())
        }
        UiAction::Notice(text) => {
            client.note_local_error(text);
            Ok(())
        }
        UiAction::DismissError(error) => {
            client.dismiss_error(&error);
            Ok(())
        }
        // Navigation is applied by the host, and the owner portal's actions
        // are the web host's (`Host::take_portal`); neither reaches here.
        UiAction::Nav(_)
        | UiAction::Preview(_)
        | UiAction::Tools(_)
        | UiAction::Answers(_)
        | UiAction::SignIn(_)
        | UiAction::SignInAt(_)
        | UiAction::SignOut
        | UiAction::Home
        | UiAction::Wake
        | UiAction::RefreshPortal
        | UiAction::OpenUrl(_)
        | UiAction::ListInvites
        | UiAction::CreateInvite(_)
        | UiAction::RevokeInvite(_)
        | UiAction::CopyInvite(_)
        | UiAction::TogglePush
        | UiAction::CloudRefresh
        | UiAction::AddAccount(_)
        | UiAction::RemoveAccount(_)
        | UiAction::StartRun { .. }
        | UiAction::StopRun(_)
        | UiAction::WakeRun(_)
        | UiAction::Clear
        | UiAction::Context => Ok(()),
    };
    match result {
        // Nothing failed: a blank chat has nothing to compact or export.
        Err(ClientError::Request(why)) if why == NO_SESSION_LABEL => client.note_local(why),
        Err(error) => client.note_local_error(error.to_string()),
        Ok(()) => {}
    }
}

/// `/copy`: puts the last answer (or its last code block) on the clipboard and
/// says so on the note line.
fn copy_answer(client: &RemoteClient, code: bool) {
    use teumi_view::export::{
        copied_text, last_answer, last_code_block, COPY_NOTHING, COPY_NO_CODE,
    };
    let state = client.state();
    let entries = state.history.iter().map(|row| &row.entry);
    let text = if code { last_code_block(entries) } else { last_answer(entries) };
    let Some(text) = text else {
        client.note_local(if code { COPY_NO_CODE } else { COPY_NOTHING });
        return;
    };
    let done = copied_text(code, text.len());
    #[cfg(terminal)]
    match crate::outbox::copy(&text) {
        Ok(()) => client.note_local(done),
        Err(reason) => client.note_local_error(reason),
    }
    #[cfg(not(terminal))]
    crate::device::copy_with_note(text, client.clone(), done);
}

/// Saves an arrived export: a file in this folder on the terminal, a download
/// on the web. Returns the note line.
fn save_export(target: Option<&str>, name: &str, markdown: &str) -> Result<String, String> {
    #[cfg(terminal)]
    let saved = std::env::current_dir()
        .map_err(|e| e.to_string())
        .and_then(|dir| crate::outbox::save(&dir, target, name, markdown))
        .map(|path| path.display().to_string());
    #[cfg(not(terminal))]
    let saved = crate::device::download(target.unwrap_or(name), markdown);
    saved.map(|path| format!("exported: {path}"))
}

/// The UI loop decides whether the user is away. The web has push for that.
fn push_alert(text: String) {
    #[cfg(terminal)]
    crate::outbox::push_alert(text);
    #[cfg(not(terminal))]
    drop(text);
}

#[cfg(terminal)]
fn run_voice(what: crate::chat::Voice) -> String {
    crate::voice::run(what)
}

/// A browser and a phone's keyboard have dictation of their own.
#[cfg(not(terminal))]
fn run_voice(_what: crate::chat::Voice) -> String {
    String::new()
}

#[cfg(terminal)]
fn set_statusline(command: &str) -> String {
    crate::statusline::configure(crate::theme::FileStore::default_path().as_deref(), command)
}

#[cfg(not(terminal))]
fn set_statusline(_command: &str) -> String {
    String::new()
}

/// `/alerts [on|off]` on the terminal: saves the choice; returns the note.
fn set_alerts(on: Option<bool>) -> String {
    #[cfg(terminal)]
    return set_switch(crate::outbox::ALERTS_KEY, on).map_or_else(
        |reason| reason,
        |on| match on {
            true => {
                "alerts are on: a notification or the bell while you are in another window".into()
            }
            false => "alerts are off".into(),
        },
    );
    #[cfg(not(terminal))]
    {
        let _ = on;
        String::new()
    }
}

/// `/autoretry [on|off]` on the terminal: saves the choice; returns the note.
fn set_autoretry(on: Option<bool>) -> String {
    #[cfg(terminal)]
    return set_switch(AUTORETRY_KEY, on).map_or_else(
        |reason| reason,
        |on| match on {
            true => "autoretry is on: a turn goes on by itself when Teumi's server crashed".into(),
            false => "autoretry is off: after a crash the turn waits for /retry".into(),
        },
    );
    #[cfg(not(terminal))]
    {
        let _ = on;
        String::new()
    }
}

/// Saves one of the terminal's own settings that are on by default (`None`:
/// only reads it). Returns what it is, or why it was not saved.
#[cfg(terminal)]
fn set_switch(key: &str, on: Option<bool>) -> Result<bool, String> {
    let path = crate::theme::FileStore::default_path();
    if let (Some(on), Some(path)) = (on, &path) {
        crate::prefs::set(path, key, if on { "on" } else { "off" })
            .map_err(|reason| format!("could not save the setting: {reason}"))?;
    }
    Ok(crate::prefs::is_on(path.as_deref(), key))
}

/// Whether a turn goes on by itself after a crash of the app's own server.
fn goes_on() -> bool {
    #[cfg(terminal)]
    return crate::prefs::is_on(crate::theme::FileStore::default_path().as_deref(), AUTORETRY_KEY);
    #[cfg(not(terminal))]
    false
}

/// The setting of `/autoretry` in `app.toml`.
#[cfg(terminal)]
const AUTORETRY_KEY: &str = "autoretry";

/// What the window says when its server was started again.
const BACK: &str = "Teumi's server stopped and was started again";
const BACK_GOES_ON: &str = "Teumi's server crashed and was started again: the turn goes on";
const BACK_TURN_WAITS: &str =
    "Teumi's server stopped in the middle of the turn and was started again: /retry goes on";
const BACK_TOO_OFTEN: &str = "Teumi's server crashed again in the same turn, so it waits for you: \
                              /retry goes on, or send something else";

/// The core's connect options for these live options (the LAN opt-in and the
/// owner's sign-in at a portal).
fn connect_options(options: &LiveOptions) -> ConnectOptions {
    ConnectOptions {
        allow_insecure: options.insecure_lan,
        portal: options.portal.clone(),
        ..ConnectOptions::default()
    }
}

/// A plan sent back without a word about what should change.
const PLAN_CHANGE_HINT: &str = "say what to change and press enter: it plans again with that";

/// While the summary for a fresh session is written.
const HANDOFF_WORKING: &str = "writing the summary for a fresh session...";

/// The title of a shared transcript page (`/share`).
const SHARE_TITLE: &str = "teumi session";

/// What starts a session when a fresh launch has none yet: a shell command, a
/// review, a diff, a plan, a loop, a question on the side, the credentials actions (sign in, save a key or a secret, remove a provider; a sign-in streams its
/// progress to the session), and every setting of a session, from the approval
/// mode to the model and the goal. The driver holds them until it is there
/// instead of refusing: `shift+tab` before the first message must count for
/// that message.
fn needs_session(action: &UiAction) -> bool {
    // An empty one is only told how it is written.
    if let UiAction::Shell { command: text, .. } | UiAction::Timer(_, text) = action {
        return !text.trim().is_empty();
    }
    matches!(
        action,
        UiAction::SelectModel(_)
            | UiAction::SetEffort(_)
            | UiAction::SetGoal(_)
            | UiAction::SetPersona(_)
            | UiAction::SetStyle(_)
            | UiAction::SetContextLimit(_)
            | UiAction::SetAutoCompact { .. }
            | UiAction::SetTrimOutput(_)
            | UiAction::AuthStart(_)
            | UiAction::SetKey(_)
            | UiAction::SetSecret(_)
            | UiAction::AuthRemove(_)
            | UiAction::AuthReuse(_)
            | UiAction::Review(_)
            | UiAction::Diff(_)
            | UiAction::SetApprovalMode(_)
            | UiAction::CycleMode
            | UiAction::SetPhase(_)
            | UiAction::SetSandbox(_)
            | UiAction::CycleSandbox
            | UiAction::AddToolRule { .. }
            // Without a session its phase is refused and its task runs all
            // the same, with every tool.
            | UiAction::Plan(_)
            | UiAction::AskSide(_)
            | UiAction::Subtask(_)
            | UiAction::Rename(_)
    )
}

/// Runs a call that needs the attached session. With none, the shared
/// no-session word is the snapshot's error (the call is refused locally).
fn with_session(
    client: &RemoteClient,
    call: impl FnOnce(Uuid) -> Result<(), ClientError>,
) -> Result<(), ClientError> {
    match client.state().session_id {
        Some(session) => call(session),
        None => {
            client.note_local(NO_SESSION_LABEL);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_state_or_label_is_published_and_an_equal_one_is_not() {
        let state =
            |goal: &str| Arc::new(ViewModelSnapshot { goal: goal.into(), ..Default::default() });
        let sent = (state("a"), "connected".to_string());
        assert!(publish_due(&sent.0, "connected", None));
        assert!(!publish_due(&sent.0, "connected", Some(&sent)));
        // Built again, and the same: a change the view does not show.
        assert!(!publish_due(&state("a"), "connected", Some(&sent)));
        assert!(publish_due(&state("b"), "connected", Some(&sent)));
        assert!(publish_due(&sent.0, "reconnecting", Some(&sent)));
    }

    /// The passes run many times a second. One that finds nothing new must not
    /// copy the conversation again (it cost a tenth of a core in a long chat).
    #[test]
    fn a_pass_with_nothing_new_copies_no_state() {
        let options = LiveOptions { url: "ws://127.0.0.1:1".into(), ..Default::default() };
        let (_actions, rx) = tokio::sync::mpsc::unbounded_channel();
        let (out, mut published) = tokio::sync::mpsc::unbounded_channel();
        let mut driver = Driver::start(options, Arc::default(), rx, out).expect("a driver");
        let deadline = Instant::now() + Duration::from_secs(10);
        while driver.state().connection != ConnectionState::Disconnected {
            assert!(Instant::now() < deadline, "the refused connection never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
        // No retry in this test: it is a change.
        driver.retry_at = Some(Instant::now() + Duration::from_secs(600));
        assert!(driver.step());
        let before = driver.state();
        while published.try_recv().is_ok() {}
        for _ in 0..20 {
            assert!(driver.step());
        }
        assert!(Arc::ptr_eq(&before, &driver.state()), "an idle pass copied the state");
        assert!(published.try_recv().is_err(), "an idle pass published");
        driver.client.note_local("saved");
        assert!(driver.step());
        assert!(published.try_recv().is_ok(), "a change was not published");
        // The staged chips are no part of the core's state.
        driver.staged = vec!["[img shot.png]".into()];
        assert!(driver.step());
        assert!(published.try_recv().is_ok(), "a cleared chip was not published");
    }

    #[test]
    fn query_without_url_is_the_demo() {
        assert_eq!(LiveOptions::from_query(""), Ok(None));
        assert_eq!(LiveOptions::from_query("?token=t"), Ok(None));
        assert_eq!(LiveOptions::from_query("?url="), Ok(None));
    }

    #[test]
    fn query_reads_url_token_and_session() {
        let id = Uuid::new_v4();
        let query = format!("?url=ws%3A%2F%2Flocalhost%3A7000&token=a+b%21&session={id}");
        assert_eq!(
            LiveOptions::from_query(&query),
            Ok(Some(LiveOptions {
                url: "ws://localhost:7000".into(),
                token: Some("a b!".into()),
                session: Some(id),
                ..LiveOptions::default()
            }))
        );
    }

    #[test]
    fn query_rejects_a_bad_session_and_keeps_bad_escapes() {
        assert!(LiveOptions::from_query("?url=ws://h&session=nope").is_err());
        assert_eq!(decode_form("100%"), "100%");
        assert_eq!(decode_form("%zz"), "%zz");
    }

    fn row(id: u128, updated: &str, dir: Option<&str>) -> SessionMetaWire {
        SessionMetaWire {
            forked_from: None,
            id: Uuid::from_u128(id),
            title: format!("s{id}"),
            created_at: updated.into(),
            updated_at: updated.into(),
            message_count: 1,
            task_branch: None,
            task_state: None,
            working_dir: dir.map(String::from),
            pinned: false,
            subagent: false,
        }
    }

    #[test]
    fn latest_picks_the_newest_row_in_the_folder() {
        let rows = [
            row(1, "2026-11-14T10:00:00+00:00", Some("/work/a")),
            row(2, "2026-11-15T09:00:00+00:00", Some("/work/b")),
            row(3, "2026-11-15T08:00:00+00:00", Some("/work/a")),
        ];
        assert_eq!(
            pick_session(&rows, Resume::Latest, Some("/work/a"), &[]),
            Some(Uuid::from_u128(3))
        );
        assert_eq!(pick_session(&rows, Resume::Latest, Some("/work/c"), &[]), None);
    }

    #[test]
    fn continue_ignores_the_folder_and_new_picks_nothing() {
        let rows = [
            row(1, "2026-11-14T10:00:00+00:00", Some("/work/a")),
            row(2, "2026-11-15T09:00:00+00:00", Some("/work/b")),
        ];
        assert_eq!(
            pick_session(&rows, Resume::Continue, Some("/work/a"), &[]),
            Some(Uuid::from_u128(2))
        );
        assert_eq!(pick_session(&rows, Resume::Continue, None, &[]), Some(Uuid::from_u128(2)));
        assert_eq!(pick_session(&rows, Resume::New, None, &[]), None);
        assert_eq!(pick_session(&[], Resume::Continue, None, &[]), None);
        // Open in another window: the next newest one.
        let held = [Uuid::from_u128(2)];
        assert_eq!(pick_session(&rows, Resume::Continue, None, &held), Some(Uuid::from_u128(1)));
    }

    #[test]
    fn a_subagent_is_never_the_chat_to_go_on_with() {
        let mut rows = [
            row(1, "2026-11-15T09:00:00+00:00", Some("/work/a")),
            row(2, "2026-11-15T09:00:07+00:00", Some("/work/a")),
        ];
        rows[1].subagent = true;
        for resume in [Resume::Continue, Resume::Latest] {
            assert_eq!(pick_session(&rows, resume, Some("/work/a"), &[]), Some(Uuid::from_u128(1)));
        }
        assert_eq!(pick_session(&rows[1..], Resume::Continue, None, &[]), None);
    }

    #[test]
    fn retry_doubles_from_two_seconds_and_caps_at_thirty() {
        let secs: Vec<u64> = (0..7).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(secs, vec![2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(retry_delay(u32::MAX), RETRY_MAX);
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;

    #[test]
    fn a_connect_is_stalled_only_after_the_stall_window() {
        let since = Instant::now();
        assert!(!connect_stalled(
            since,
            since + Duration::from_millis(CONNECT_STALL.as_millis() as u64 - 1)
        ));
        assert!(connect_stalled(since, since + CONNECT_STALL));
    }
}

// The attachment notes are the core's words (shared with every target).
use teumi_mobile_core::view::ATTACH_REMOVED_NOTE;
#[cfg(terminal)]
use teumi_mobile_core::view::CLIPBOARD_EMPTY_NOTE;
/// The web host has no clipboard read: Ctrl+V there says so.
#[cfg(not(terminal))]
use teumi_mobile_core::view::CLIPBOARD_TEXT_NOTE;

/// Says that an image goes along, unless it can be seen there.
fn staged_note(item: &crate::chat::Staged) -> String {
    if item.picture.is_some() {
        return String::new();
    }
    teumi_mobile_core::view::attached_note(&crate::chat::chip_label(&item.name, item.bytes))
}

/// Ctrl+V: reads the clipboard and stages an image as a chip. Returns the
/// note the status line shows, or why the image was refused. Runs the OS
/// clipboard tools (bounded at 2 s each) on the driver's thread.
fn paste_clipboard() -> Result<String, String> {
    #[cfg(terminal)]
    {
        use crate::clipboard::{harvest, Harvest};
        match harvest() {
            Harvest::Image { name, mime, bytes } => {
                match crate::chat::Staged::new(name, mime, &bytes) {
                    Ok(item) => {
                        let note = staged_note(&item);
                        crate::chat::stage(item);
                        Ok(note)
                    }
                    Err(reason) => Err(reason),
                }
            }
            Harvest::Text(text) => {
                crate::chat::offer_text(text);
                Ok(String::new())
            }
            Harvest::Empty => Ok(CLIPBOARD_EMPTY_NOTE.to_string()),
        }
    }
    #[cfg(not(terminal))]
    {
        Ok(CLIPBOARD_TEXT_NOTE.to_string())
    }
}

/// A tool list as the status line shows it: comma separated, or `none`.
fn tool_list_text(tools: &[String]) -> String {
    if tools.is_empty() {
        "none".to_string()
    } else {
        tools.join(", ")
    }
}
