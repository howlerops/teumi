//! The phone host: the page ([`crate::page`]) in an app of its own. NSH's
//! engine clocks it; the owner signs in to a portal (docs/PORTAL.md) as in a
//! browser, and follows a chat over the same websocket a page would.
//!
//! What a browser does by itself for a page of the portal is done here: the
//! cookie of the sign-in is kept (in the Keychain) and sent to that portal and
//! to nothing else. Every path the page asks for is a path of that portal.
//!
//! An alert says what kind of thing happened and never what: a lock screen is
//! read by others. It names the chat, and a press on it opens that one.

use std::{
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use nsh_core::{
    notifications::NotificationPermission, picker::PickRequest, platform::Lifecycle, prelude::*,
};
use nsh_extra::push::{self as remote, ForegroundPresentation, PushEvent, RemoteNotification};
use serde::{Deserialize, Serialize};
use teumi_mobile_core::view::{
    APPROVAL_GONE_NOTE, CHAT_GONE_NOTE, CHAT_OFFLINE_NOTE, PUSH_BLOCKED_PHONE_LABEL,
    PUSH_FAILED_LABEL, PUSH_NOT_ALLOWED_LABEL, PUSH_NO_APPLE_KEY_HINT, SIGN_IN_ADDRESS_WRONG,
};
use teumi_mobile_core::{
    connection_label, ConnectionState, PortalSession, RemoteClient, ViewModelSnapshot,
};
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedSender},
    oneshot,
};
use uuid::Uuid;

use crate::{
    chat::{link, Client, UiAction},
    cloud,
    demo::Player,
    nav::Screen,
    page::{Browser, Feed, Page, Probe, PushState, Reply},
    portal::{self, Mode, PortalRow},
    prefs,
    push::{self, Permission},
    session::{Driver, Live, LiveOptions, TICK},
};

/// The settings in `app.toml`: the portal, and this phone's address at Apple's
/// push service (`off` once the user turned the alerts off).
const PORTAL_KEY: &str = "portal";
const PUSH_KEY: &str = "push";
const PUSH_OFF: &str = "off";

/// The cookie of the owner's sign-in (cloud/bridge/src/portal.ts).
const COOKIE: &str = "modron_owner";

/// The app was out of sight this long: iOS has put it to sleep, and its
/// connections are taken for dead.
const AWAY_MS: f64 = 5_000.0;
/// How long a chat that an alert led to has to show what waits.
const SETTLE_MS: f64 = 2_500.0;
/// The pause between tries to finish a sign-out that found no network.
const LEAVE_AGAIN_MS: f64 = 30_000.0;
/// The wait for the answer of one request, and the most of it that is read.
const ANSWER_TIME: Duration = Duration::from_secs(20);
const ANSWER_MOST: u64 = 8 * 1024 * 1024;
/// How long Apple's push service has to name this phone.
const TOKEN_TIME: Duration = Duration::from_secs(20);

/// Pictures go out no larger than a model reads them.
const PICTURE_SIDE: i32 = 2048;
const PICTURES: u32 = 4;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// What the phone shows by the `GET /api/me` status. Without an answer it is
/// the list, which says so and asks again: the sign-in may well hold.
pub(crate) fn mode(me_status: u16) -> Mode {
    match me_status {
        401 => Mode::SignIn,
        _ => Mode::Portal,
    }
}

// ---- the sign-in ----

/// The portal the page's requests go to, and the sign-in there.
struct Access {
    origin: String,
    cookie: Option<String>,
    /// `app.toml`.
    file: Option<PathBuf>,
}

static ACCESS: Mutex<Access> =
    Mutex::new(Access { origin: String::new(), cookie: None, file: None });

fn setting(key: &str) -> Option<String> {
    let file = lock(&ACCESS).file.clone()?;
    prefs::get(&file, key).filter(|value| !value.is_empty())
}

fn set_setting(key: &str, value: &str) {
    if let Some(file) = lock(&ACCESS).file.clone() {
        let _ = prefs::set(&file, key, value);
    }
}

/// The sign-in, as the chat's websocket needs it.
fn sign_in() -> Option<PortalSession> {
    let access = lock(&ACCESS);
    let cookie = access.cookie.as_ref()?;
    Some(PortalSession { origin: access.origin.clone(), cookie: format!("{COOKIE}={cookie}") })
}

/// What a `Set-Cookie` header does to the sign-in: a new one, or none any more.
/// `None` when it is about another cookie.
fn cookie_change(header: &str) -> Option<Option<String>> {
    let pair = header.split(';').next()?;
    let (name, value) = pair.split_once('=')?;
    let fits = |b: u8| b.is_ascii_graphic() && !matches!(b, b'"' | b',' | b'\\');
    (name.trim() == COOKIE)
        .then(|| Some(value.trim().to_string()).filter(|v| !v.is_empty() && v.bytes().all(fits)))
}

fn keep_cookie(origin: &str, change: Option<String>) {
    let mut access = lock(&ACCESS);
    // The answer of a portal that was left meanwhile.
    if access.origin != origin {
        return;
    }
    if change.is_some() && access.cookie != change {
        secrets::keep(secrets::COOKIE, change.as_deref());
    } else if change.is_none() {
        secrets::keep(secrets::COOKIE, None);
    }
    access.cookie = change;
}

/// Secrets, in the phone's Keychain. They stay on this phone: no backup and no
/// other device of the owner gets them. On a computer (tests) they are in
/// memory only.
mod secrets {
    pub const COOKIE: &str = "portal-sign-in";
    pub const LEAVING: &str = "portal-sign-out";

    #[cfg(target_os = "ios")]
    mod store {
        use security_framework::{
            access_control::{ProtectionMode, SecAccessControl},
            passwords::{
                delete_generic_password, generic_password, set_generic_password_options,
                PasswordOptions,
            },
        };

        const SERVICE: &str = "dev.howlerops.teumi";

        pub fn set(name: &str, value: &str) {
            // Written anew, so that what guards it is always what is said here.
            let _ = delete_generic_password(SERVICE, name);
            let mut options = PasswordOptions::new_generic_password(SERVICE, name);
            if let Ok(guard) = SecAccessControl::create_with_protection(
                Some(ProtectionMode::AccessibleWhenUnlockedThisDeviceOnly),
                0,
            ) {
                options.set_access_control(guard);
            }
            if let Err(error) = set_generic_password_options(value.as_bytes(), options) {
                eprintln!("teumi: the Keychain refused {name}: {error}");
            }
        }

        pub fn get(name: &str) -> Option<String> {
            let options = PasswordOptions::new_generic_password(SERVICE, name);
            String::from_utf8(generic_password(options).ok()?).ok()
        }

        pub fn remove(name: &str) {
            let _ = delete_generic_password(SERVICE, name);
        }
    }

    #[cfg(not(target_os = "ios"))]
    mod store {
        use std::{collections::BTreeMap, sync::Mutex};

        static KEPT: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

        pub fn set(name: &str, value: &str) {
            super::super::lock(&KEPT).insert(name.into(), value.into());
        }

        pub fn get(name: &str) -> Option<String> {
            super::super::lock(&KEPT).get(name).cloned()
        }

        pub fn remove(name: &str) {
            super::super::lock(&KEPT).remove(name);
        }
    }

    pub use store::get;

    pub fn keep(name: &str, value: Option<&str>) {
        match value {
            Some(value) => store::set(name, value),
            None => store::remove(name),
        }
    }
}

// ---- requests ----

/// One request to the portal at `origin`, signed in with `cookie`. The status
/// is 0 when there was no answer. It follows no redirect: the cookie is for
/// that origin only.
fn call(
    origin: &str,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Option<String>,
) -> (u16, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(ANSWER_TIME))
        .build()
        .into();
    let url = format!("{origin}{path}");
    let cookie = cookie.map(|cookie| format!("{COOKIE}={cookie}"));
    macro_rules! signed {
        ($request:expr) => {{
            let request = $request.header("Origin", origin);
            match &cookie {
                Some(cookie) => request.header("Cookie", cookie),
                None => request,
            }
        }};
    }
    const JSON: &str = "application/json";
    let answer = match (method, body) {
        ("GET", _) => signed!(agent.get(&url)).call(),
        ("DELETE", None) => signed!(agent.delete(&url)).call(),
        ("DELETE", Some(body)) => {
            signed!(agent.delete(&url)).force_send_body().content_type(JSON).send(body)
        }
        ("PUT", body) => signed!(agent.put(&url)).content_type(JSON).send(body.unwrap_or_default()),
        (_, Some(body)) => signed!(agent.post(&url)).content_type(JSON).send(body),
        (_, None) => signed!(agent.post(&url)).send_empty(),
    };
    let Ok(mut answer) = answer else { return (0, String::new()) };
    for header in answer.headers().get_all("set-cookie") {
        if let Some(change) = header.to_str().ok().and_then(cookie_change) {
            keep_cookie(origin, change);
        }
    }
    let status = answer.status().as_u16();
    match answer.body_mut().with_config().limit(ANSWER_MOST).read_to_string() {
        Ok(text) => (status, text),
        Err(_) => (0, String::new()),
    }
}

/// [`call`] to the portal signed in to now, on a thread.
fn call_now(method: &str, path: &str, body: Option<String>) -> (u16, String) {
    let (origin, cookie) = {
        let access = lock(&ACCESS);
        (access.origin.clone(), access.cookie.clone())
    };
    if origin.is_empty() || !path.starts_with('/') {
        return (0, String::new());
    }
    call(&origin, cookie.as_deref(), method, path, body)
}

/// A request of the page: the answer goes to `tx` as `answer(status, body)`.
pub(crate) fn request<F>(
    method: &str,
    url: String,
    body: Option<String>,
    tx: UnboundedSender<Reply>,
    answer: F,
) where
    F: FnOnce(u16, String) -> Reply + Send + 'static,
{
    let method = method.to_string();
    std::thread::spawn(move || {
        let (status, text) = call_now(&method, &url, body);
        let _ = tx.send(answer(status, text));
    });
}

/// A request a task waits for.
async fn fetch(method: &'static str, path: &'static str, body: Option<String>) -> (u16, String) {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(call_now(method, path, body));
    });
    rx.await.unwrap_or_default()
}

// ---- signing out ----

/// A sign-out the portal has not heard of yet. Until it has, it would go on
/// sending this phone alerts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Leaving {
    origin: String,
    cookie: String,
    endpoint: Option<String>,
}

fn leaving() -> Vec<Leaving> {
    let kept = secrets::get(secrets::LEAVING);
    kept.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

fn set_leaving(list: &[Leaving]) {
    let text = (!list.is_empty()).then(|| serde_json::to_string(list).unwrap_or_default());
    secrets::keep(secrets::LEAVING, text.as_deref());
}

/// Tells the portals that were left. What gets no answer is tried again.
fn finish_leaving() {
    static ONE: Mutex<()> = Mutex::new(());
    let list = leaving();
    if list.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let Ok(_one) = ONE.try_lock() else { return };
        for left in list {
            let heard = |method, path, body| {
                let cookie = Some(left.cookie.as_str());
                // Any answer will do but a fault of its own: a sign-in that has
                // ended took its alerts along, or cannot end them.
                !matches!(call(&left.origin, cookie, method, path, body).0, 0 | 500..)
            };
            let quiet = left.endpoint.as_ref().is_none_or(|endpoint| {
                let body = push::unsubscribe_body(endpoint, None);
                heard("DELETE", "/api/push/subscribe", Some(body))
            });
            if quiet && heard("POST", "/auth/logout", None) {
                let rest: Vec<_> = leaving().into_iter().filter(|l| *l != left).collect();
                set_leaving(&rest);
            }
        }
    });
}

// ---- alerts ----

/// What an alert is about.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wanted {
    session: Uuid,
    /// Something waits for the owner there.
    asks: bool,
}

/// The chat a pressed alert names. Its payload is the portal's, by way of
/// Apple: only an id and a kind are read from it.
fn wanted(note: &RemoteNotification) -> Option<Wanted> {
    let session = note.payload["session"].as_str()?;
    let kind = note.payload["kind"].as_str().unwrap_or("");
    Some(Wanted {
        session: Uuid::parse_str(session).ok()?,
        asks: matches!(kind, "approval" | "plan"),
    })
}

static PRESSED: Mutex<Option<Wanted>> = Mutex::new(None);
/// A token Apple gave in the middle of a run: the old one is over.
static TOKEN: Mutex<Option<String>> = Mutex::new(None);

/// The user pressed an alert: the chat it names opens.
pub fn press(note: &RemoteNotification) {
    if let Some(wanted) = wanted(note) {
        *lock(&PRESSED) = Some(wanted);
    }
}

/// Hears what Apple's push service has to say, from before the app starts.
pub(crate) fn listen() {
    remote::on_event(|event| match event {
        PushEvent::Press(note) => press(note),
        PushEvent::Token(token) => *lock(&TOKEN) = Some(token.as_str().to_string()),
        _ => {}
    });
}

/// The alerts of the open chat do not cover it: what they say is on screen.
fn show_alerts(session: Option<Uuid>, shown: bool) {
    let Some(session) = session else { return };
    let hidden = ForegroundPresentation::default().banner(false).list(false).sound(false);
    remote::set_thread_presentation(session.to_string(), (!shown).then_some(hidden));
}

/// Whether the phone shows this app's alerts; `ask` puts the system's question
/// if it was never put.
#[cfg(target_os = "ios")]
async fn allowed(ask: bool) -> NotificationPermission {
    match ask {
        true => request_notification_permission().await,
        false => notification_permission().await,
    }
}

/// A computer stands in for a phone whose owner said yes.
#[cfg(not(target_os = "ios"))]
async fn allowed(_ask: bool) -> NotificationPermission {
    NotificationPermission::Granted
}

fn permission(given: NotificationPermission) -> Permission {
    match given {
        NotificationPermission::Granted => Permission::Granted,
        NotificationPermission::Denied => Permission::Denied,
        _ => Permission::Default,
    }
}

/// Apple's address of this phone, or `None` when it cannot be had now.
async fn address() -> Option<String> {
    let token = async { remote::register().await.ok() };
    let late = async {
        timer(TOKEN_TIME).await;
        None
    };
    let token = first(token, late).await?;
    push::apple_endpoint(token.as_str())
}

/// Whichever of the two is done first.
async fn first<T>(
    a: impl std::future::Future<Output = T>,
    b: impl std::future::Future<Output = T>,
) -> T {
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    std::future::poll_fn(move |cx| match a.as_mut().poll(cx) {
        std::task::Poll::Ready(out) => std::task::Poll::Ready(out),
        std::task::Poll::Pending => b.as_mut().poll(cx),
    })
    .await
}

/// Gives the portal this phone's address. The portal keeps one per address, so
/// saying it again does nothing.
async fn subscribe() -> Result<Option<String>, &'static str> {
    let endpoint = address().await.ok_or(PUSH_FAILED_LABEL)?;
    let (status, _) = fetch("POST", "/api/push/subscribe", Some(push::apple_body(&endpoint))).await;
    if status != 204 {
        return Err(PUSH_FAILED_LABEL);
    }
    let before = setting(PUSH_KEY).filter(|old| old != PUSH_OFF && *old != endpoint);
    if let Some(old) = before {
        let body = push::unsubscribe_body(&old, None);
        fetch("DELETE", "/api/push/subscribe", Some(body)).await;
    }
    set_setting(PUSH_KEY, &endpoint);
    Ok(Some(endpoint))
}

/// Turns the alerts on: the system's question first, once.
pub(crate) fn push_on(_key: String, _invite: Option<String>, tx: UnboundedSender<Reply>) {
    spawn(async move {
        let done = match allowed(true).await {
            NotificationPermission::Granted => subscribe().await,
            NotificationPermission::Denied => Err(PUSH_BLOCKED_PHONE_LABEL),
            _ => Err(PUSH_NOT_ALLOWED_LABEL),
        };
        let _ = tx.send(Reply::PushDone(done));
    });
}

pub(crate) fn push_off(endpoint: String, _invite: Option<String>, tx: UnboundedSender<Reply>) {
    spawn(async move {
        let body = push::unsubscribe_body(&endpoint, None);
        let (status, _) = fetch("DELETE", "/api/push/subscribe", Some(body)).await;
        let done = match status {
            204 => {
                set_setting(PUSH_KEY, PUSH_OFF);
                Ok(None)
            }
            _ => Err(PUSH_FAILED_LABEL),
        };
        let _ = tx.send(Reply::PushDone(done));
    });
}

/// What the alerts' row in Settings needs to know. A phone that is subscribed
/// says so to the portal again, which may have forgotten it; one that was never
/// asked is, since alerts are what the app is for.
fn probe(tx: UnboundedSender<Reply>) {
    spawn(async move {
        let (status, body) = fetch("GET", "/api/push/key", None).await;
        let sends = push::sends_to_apple(&body);
        let given = permission(allowed(false).await);
        let here = remote::available().await;
        let supported = here && sends;
        let browser = Browser {
            supported,
            unavailable: (here && !sends).then_some(PUSH_NO_APPLE_KEY_HINT),
            permission: given,
        };
        let before = setting(PUSH_KEY);
        let on = before.clone().filter(|e| e != PUSH_OFF && given == Permission::Granted);
        let _ = tx.send(Reply::PushProbe(Probe {
            // 503: a portal that sends none at all, which the row says too.
            key_status: match status {
                0 => None,
                503 => Some(200),
                _ => Some(status),
            },
            // The portal signs with its own: there is no key to hand over.
            key: supported.then(String::new),
            browser,
            endpoint: on.clone(),
        }));
        if status != 200 || !supported {
            return;
        }
        if on.is_some() {
            // Without news: a failure leaves things as they were.
            let _ = subscribe().await;
        } else if before.is_none() {
            push_on(String::new(), None, tx);
        }
    });
}

// ---- the device ----

pub(crate) fn copy_text(url: String, tx: UnboundedSender<Reply>) {
    drop(set_clipboard_text(url));
    let _ = tx.send(Reply::Copied);
}

/// `/copy`: puts `text` on the clipboard and shows `done`.
pub(crate) fn copy_with_note(text: String, client: RemoteClient, done: String) {
    drop(set_clipboard_text(text));
    client.note_local(done);
}

/// A link of an answer.
pub(crate) fn browse(url: String) {
    if url.starts_with("https://") || url.starts_with("http://") {
        drop(open_url(url));
    }
}

/// `/export`.
pub(crate) fn download(_name: &str, _text: &str) -> Result<String, String> {
    Err("a phone has no folder for it: /copy takes the last answer".to_string())
}

/// The attach control: pictures of the phone's library, as chips above the box.
pub(crate) fn open_file_picker(actions: UnboundedSender<UiAction>) {
    spawn(async move {
        let mut wish = PickRequest::default();
        wish.limit = PICTURES;
        wish.max_dimension = Some(DevicePixels(PICTURE_SIDE));
        for file in pick_images(wish).await {
            let bytes = file.data.bytes().to_vec();
            let _ = actions.send(UiAction::AttachFile { name: file.name, mime: file.mime, bytes });
        }
    });
}

// ---- the host ----

/// The page and what only a phone has around it.
struct Phone {
    page: Page,
    /// Since when the app is out of sight.
    away: Option<f64>,
    /// The chat an alert leads to, until it is open.
    wanted: Option<Wanted>,
    /// It is open since then: what waited may be gone.
    settling: Option<(Uuid, f64)>,
    /// The chat that was open last, whose unsent words stand in the box.
    last: String,
    /// The chat whose alerts are held back.
    quiet: Option<Uuid>,
    /// When a sign-out was last tried again.
    left_at: f64,
}

impl Phone {
    fn tick(&mut self, sight: Lifecycle) {
        self.sleep_or_wake(sight);
        for action in self.page.tick() {
            self.act(action);
        }
        if std::mem::take(&mut self.page.signed_in) {
            let origin = lock(&ACCESS).origin.clone();
            set_setting(PORTAL_KEY, &origin);
            // Another sign-in, another set of alerts.
            self.ask_portal();
        }
        if let Some(pressed) = lock(&PRESSED).take() {
            self.follow(pressed);
        }
        if let Some(rows) = self.page.rows.take() {
            self.open_wanted(&rows);
        }
        let keyboard = keyboard_height();
        crate::chat::set_window_height(f32::from(window().height - keyboard));
        self.settle();
        self.hold_alerts();
        self.renew_address();
        if now() - self.left_at > LEAVE_AGAIN_MS {
            self.left_at = now();
            finish_leaving();
        }
    }

    /// Back in sight after a while: what is on screen is old, and its
    /// connection with it.
    fn sleep_or_wake(&mut self, sight: Lifecycle) {
        match (sight, self.away) {
            (Lifecycle::Background, None) => self.away = Some(now()),
            (Lifecycle::Active, Some(since)) => {
                self.away = None;
                if now() - since < AWAY_MS {
                    return;
                }
                match &self.page.feed {
                    Feed::Live { live, .. } => live.act(UiAction::Wake),
                    Feed::Portal { .. } if self.page.host.screen() != Screen::SignIn => {
                        self.page.list_sessions();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn act(&mut self, action: UiAction) {
        match action {
            UiAction::SignInAt(secret) => self.sign_in_at(&secret.provider, secret.key),
            UiAction::SignOut => self.sign_out(),
            UiAction::Home => self.go_home(),
            UiAction::OpenUrl(url) => self.open(&url),
            _ => {}
        }
    }

    fn sign_in_at(&mut self, typed: &str, token: String) {
        let Some(origin) = portal::origin(typed) else {
            self.page.host.set_signin_error(Some(SIGN_IN_ADDRESS_WRONG.to_string()));
            return;
        };
        self.page.host.set_signin_address(typed.trim().to_string());
        {
            let mut access = lock(&ACCESS);
            access.origin = origin;
            access.cookie = None;
        }
        let body = serde_json::json!({ "token": token }).to_string();
        let tx = self.page.reply_tx.clone();
        request("POST", "/auth".into(), Some(body), tx, |s, _| Reply::SignedIn(s));
    }

    fn sign_out(&mut self) {
        let cookie = lock(&ACCESS).cookie.take();
        secrets::keep(secrets::COOKIE, None);
        let endpoint = setting(PUSH_KEY).filter(|endpoint| endpoint != PUSH_OFF);
        if let Some(cookie) = cookie {
            let mut list = leaving();
            list.push(Leaving { origin: lock(&ACCESS).origin.clone(), cookie, endpoint });
            set_leaving(&list);
            finish_leaving();
        }
        // The next sign-in asks for its alerts anew, unless they were off.
        if setting(PUSH_KEY).is_some_and(|endpoint| endpoint != PUSH_OFF) {
            set_setting(PUSH_KEY, "");
        }
        self.wanted = None;
        self.leave_chat();
        self.page.host.set_portal(&[]);
        self.page.host.set_push(None);
        self.page.show_sign_in();
    }

    fn leave_chat(&mut self) {
        self.settling = None;
        self.page.host.set_home(false);
    }

    fn go_home(&mut self) {
        self.leave_chat();
        // The driver goes with the feed, and its connection with that.
        self.page.show_list();
    }

    /// Opens the chat behind a page address of the portal
    /// (`/app/?url=<its websocket>`). Any other address opens nothing: the
    /// sign-in goes along.
    fn open(&mut self, address: &str) {
        let query = address.split_once('?').map_or("", |(_, query)| query);
        let options = LiveOptions::from_query(query).ok().flatten();
        let (Some(options), Some(portal)) = (options, sign_in()) else { return };
        if !portal.covers(&options.url) {
            return;
        }
        self.show(LiveOptions { portal: Some(portal), ..options });
        let tx = self.page.reply_tx.clone();
        // The owner shares the chat from its Settings.
        request("GET", "/api/me".into(), None, tx, |s, _| Reply::Owner(s));
    }

    fn show(&mut self, options: LiveOptions) {
        if self.last != options.url {
            self.last = options.url.clone();
            self.page.host.clear_box();
        }
        let (live, actions, out) = Live::channels();
        let driver = Driver::start(options, live.status.clone(), actions, out);
        // Nothing of the chat before stays on screen, its question least of all.
        self.page.host.push(&ViewModelSnapshot {
            connection: ConnectionState::Connecting,
            connection_label: connection_label(&ConnectionState::Connecting).to_string(),
            ..Default::default()
        });
        self.page.feed = Feed::Live { live, driver };
        self.page.host.set_home(true);
        self.page.host.set_root(Screen::Chat);
    }

    // -- an alert's way to its chat

    fn follow(&mut self, pressed: Wanted) {
        let open = matches!(self.page.feed, Feed::Live { .. });
        if open && self.page.host.session() == Some(pressed.session) {
            if let Feed::Live { live, .. } = &self.page.feed {
                live.act(UiAction::Wake);
            }
            // Over whatever screen of it is open.
            self.page.host.set_root(Screen::Chat);
            self.settling = pressed.asks.then(|| (pressed.session, now()));
            return;
        }
        // Waits for a list: the one asked for now, or the sign-in's.
        self.wanted = Some(pressed);
        if sign_in().is_some() {
            self.page.list_sessions();
        }
    }

    fn open_wanted(&mut self, rows: &[PortalRow]) {
        let Some(wanted) = self.wanted.take() else { return };
        let row = rows.iter().find(|row| Uuid::parse_str(&row.id) == Ok(wanted.session));
        match row {
            Some(row) if row.online => {
                self.open(&row.open_url);
                self.settling = wanted.asks.then(|| (wanted.session, now()));
            }
            other => {
                if matches!(self.page.feed, Feed::Live { .. }) {
                    self.go_home();
                }
                let note = if other.is_some() { CHAT_OFFLINE_NOTE } else { CHAT_GONE_NOTE };
                self.page.host.set_portal_note(Some(note.to_string()));
            }
        }
    }

    /// The owner came for a question: if none is there, it says so.
    fn settle(&mut self) {
        let Some((session, since)) = self.settling else { return };
        let Feed::Live { live, .. } = &self.page.feed else {
            self.settling = None;
            return;
        };
        let Some(shown) = self.page.host.snapshot() else { return };
        let here = shown.session_id == Some(session);
        if here && (shown.pending_approval.is_some() || shown.plan_pending.is_some()) {
            self.settling = None;
        } else if !here || shown.connection != ConnectionState::Connected {
            // Its time runs once the chat is there.
            self.settling = Some((session, now()));
        } else if now() - since > SETTLE_MS {
            live.act(UiAction::Told(APPROVAL_GONE_NOTE.to_string()));
            self.settling = None;
        }
    }

    fn hold_alerts(&mut self) {
        let chat = matches!(self.page.feed, Feed::Live { .. })
            && self.page.host.screen() == Screen::Chat
            && self.away.is_none();
        let open = self.page.host.session().filter(|_| chat);
        if open == self.quiet {
            return;
        }
        show_alerts(self.quiet, true);
        show_alerts(open, false);
        self.quiet = open;
        if let Some(session) = open {
            // Those that came before have been answered by opening it.
            spawn(async move {
                let _ = remote::close_thread(session.to_string()).await;
            });
        }
    }

    /// Apple may give the phone another address at any time.
    fn renew_address(&mut self) {
        let Some(token) = lock(&TOKEN).take() else { return };
        let fresh = push::apple_endpoint(&token);
        let known = setting(PUSH_KEY).filter(|known| known != PUSH_OFF);
        if known.is_some() && fresh.is_some() && known != fresh && sign_in().is_some() {
            spawn(async {
                let _ = subscribe().await;
            });
        }
    }

    /// What the portal offers its owner: the alerts, the cloud runs, the vault.
    fn ask_portal(&self) {
        let tx = || self.page.reply_tx.clone();
        probe(tx());
        request("GET", cloud::accounts_url(), None, tx(), Reply::CloudAccounts);
        request("GET", cloud::credentials_url(), None, tx(), Reply::Vault);
    }

    /// A first run, or the sign-in of the last one.
    fn start(&mut self) {
        let address = setting(PORTAL_KEY);
        // The Keychain outlives an app that was deleted; its settings do not.
        let cookie = address.as_ref().and_then(|_| secrets::get(secrets::COOKIE));
        if let Some(address) = &address {
            self.page.host.set_signin_address(address.trim_start_matches("https://").to_string());
        }
        let signed_in = cookie.is_some();
        {
            let mut access = lock(&ACCESS);
            access.origin = address.unwrap_or_default();
            access.cookie = cookie;
        }
        if signed_in {
            self.page.show_list();
            self.ask_portal();
        } else {
            self.page.show_sign_in();
        }
        self.rehearse();
    }

    /// For a simulator and the tests, where nobody types: what to start with
    /// comes from the environment. An app on a phone has none of this.
    #[cfg(any(not(target_os = "ios"), target_abi = "sim"))]
    fn rehearse(&mut self) {
        let var = |name: &str| teumi_types::brand::env_var(name).filter(|v| !v.is_empty());
        if let Some(url) = var("TEUMI_APP_URL") {
            self.show(LiveOptions { url, token: var("TEUMI_APP_TOKEN"), ..Default::default() });
        } else if let (Some(at), Some(token)) = (var("TEUMI_APP_PORTAL"), var("TEUMI_APP_TOKEN")) {
            self.sign_in_at(&at, token);
        } else if var("TEUMI_APP_DEMO").is_some() {
            self.page.feed = Feed::Demo { player: Player::default(), started: now() };
            self.page.host.set_root(Screen::Chat);
        }
        if let Some(session) = var("TEUMI_APP_ALERT").and_then(|id| Uuid::parse_str(&id).ok()) {
            self.follow(Wanted { session, asks: true });
        }
    }

    #[cfg(all(target_os = "ios", not(target_abi = "sim")))]
    fn rehearse(&mut self) {
        let _ = Player::default;
    }
}

/// Starts the page and returns the view's end of the link. On NSH's engine
/// thread, under the app's root: what it starts ends with that.
pub(crate) fn start() -> Client {
    let (mut host, client) = link();
    if let Some(dir) = data_dir() {
        let path = dir.join("app.toml");
        lock(&ACCESS).file = Some(path.clone());
        crate::theme::install_store(std::sync::Arc::new(crate::theme::FileStore { path }));
    }
    host.restore_theme(crate::theme::saved_installed());
    let channel = unbounded_channel();
    let mut phone = Phone {
        page: Page::new(host, Feed::Probing, channel, PushState::default()),
        away: None,
        wanted: None,
        settling: None,
        last: String::new(),
        quiet: None,
        left_at: 0.0,
    };
    phone.start();
    spawn(async move {
        loop {
            let sight = lifecycle();
            phone.tick(sight);
            timer(if sight == Lifecycle::Background { TICK * 25 } else { TICK }).await;
        }
    });
    client
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_sign_in_cookie_is_kept() {
        assert_eq!(
            cookie_change("modron_owner=a.b-c_1; Path=/; HttpOnly; Secure; Max-Age=2592000"),
            Some(Some("a.b-c_1".to_string()))
        );
        assert_eq!(cookie_change("modron_owner=; Path=/; Max-Age=0"), Some(None));
        assert_eq!(cookie_change("other=1; Path=/"), None);
        // Nothing that would end the header it goes out in.
        assert_eq!(cookie_change("modron_owner=a\r\nX: y"), Some(None));
    }

    #[test]
    fn an_alert_names_a_chat_and_nothing_else_is_read() {
        let note = |payload| RemoteNotification::new("1", "", payload);
        let id = Uuid::from_u128(7);
        let alert = |kind: &str| {
            wanted(&note(serde_json::json!({ "session": id.to_string(), "kind": kind })))
        };
        assert_eq!(alert("approval"), Some(Wanted { session: id, asks: true }));
        assert_eq!(alert("plan"), Some(Wanted { session: id, asks: true }));
        assert_eq!(alert("done"), Some(Wanted { session: id, asks: false }));
        assert_eq!(wanted(&note(serde_json::json!({ "session": "../evil" }))), None);
        assert_eq!(wanted(&note(serde_json::json!({ "aps": {} }))), None);
    }

    #[test]
    fn without_an_answer_the_sign_in_stays() {
        assert_eq!(mode(200), Mode::Portal);
        assert_eq!(mode(401), Mode::SignIn);
        assert_eq!(mode(0), Mode::Portal);
        assert_eq!(mode(503), Mode::Portal);
    }
}
