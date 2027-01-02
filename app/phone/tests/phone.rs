//! The phone app on a computer: its own host (`teumi_app::phone`) and its own
//! views, laid out at the size of a phone by NSH's engine, against a portal that
//! answers as the bridge does (cloud/bridge/src/portal.ts). What only a phone
//! has is stood in for: the Keychain by memory, Apple's push service by a token.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use nsh_core::{
    platform::{Environment, Lifecycle, Os},
    prelude::*,
    Edges, Size,
};
use nsh_engine::EngineConfig;
use nsh_extra::push::{self, DeviceToken, PushProvider, RemoteNotification};
use nsh_testing::Headless;
use serde_json::json;
use teumi_app_phone::{lock, Portal, CHAT, COMMAND, COOKIE, SLEEPER, TOKEN};
use teumi_protocol::Decision;
use uuid::Uuid;

const DEVICE: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const WAIT: Duration = Duration::from_secs(10);

/// The host's state is the process's: one phone at a time.
static ONE_PHONE: Mutex<()> = Mutex::new(());

// ---- the phone ----

/// Apple's push service: it names the phone at once.
struct Apple;

impl PushProvider for Apple {
    fn register(&self) {
        push::provide_token(DeviceToken::from_string(DEVICE));
    }
}

/// The running app (none while it is being opened again).
struct App(Option<Headless>);

impl std::ops::Deref for App {
    type Target = Headless;
    fn deref(&self) -> &Headless {
        self.0.as_ref().expect("the app runs")
    }
}

impl std::ops::DerefMut for App {
    fn deref_mut(&mut self) -> &mut Headless {
        self.0.as_mut().expect("the app runs")
    }
}

struct Phone {
    app: App,
    dir: std::path::PathBuf,
    _one: MutexGuard<'static, ()>,
}

impl Phone {
    fn new(name: &str) -> Self {
        let one = lock(&ONE_PHONE);
        let dir = std::env::temp_dir().join(format!("teumi-phone-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        push::set_provider(Some(Arc::new(Apple)));
        Self { app: App(Some(start(&dir))), dir, _one: one }
    }

    /// The app is closed, and opened again.
    fn again(&mut self) {
        // (No two at once: the host's state is the process's.)
        self.app.0.take();
        self.app.0 = Some(start(&self.dir));
    }

    fn sign_in(&mut self, portal: &Portal) {
        self.see("sign in");
        self.app.type_text("the bridge, like bridge.example.com", &portal.address).unwrap();
        self.app.type_text("owner token", TOKEN).unwrap();
        self.press_last("sign in");
        self.see("fix the router");
    }

    #[track_caller]
    fn see(&mut self, text: &str) {
        if let Err(error) = self.app.wait_for_within(text, WAIT) {
            panic!("{error}\non screen: {:#?}", self.app.screen().texts());
        }
    }

    #[track_caller]
    fn see_no(&mut self, text: &str) {
        if let Err(error) = self.app.wait_for_gone(text, WAIT) {
            panic!("{error}\non screen: {:#?}", self.app.screen().texts());
        }
    }

    /// The title of the sign-in has the button's words.
    #[track_caller]
    fn press_last(&mut self, label: &str) {
        self.app.press(&format!("role:button[{label}]")).unwrap();
    }

    #[track_caller]
    fn until(&mut self, what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + WAIT;
        while !done() {
            assert!(std::time::Instant::now() < deadline, "never: {what}");
            self.app.wait(Duration::from_millis(20)).unwrap();
        }
    }

    /// The app goes out of sight for `time`, and comes back.
    fn sleep(&mut self, time: Duration) {
        self.app.set_environment("background", |e| e.lifecycle = Lifecycle::Background).unwrap();
        self.app.wait(Duration::from_millis(50)).unwrap();
        std::thread::sleep(time);
        self.app.set_environment("front", |e| e.lifecycle = Lifecycle::Active).unwrap();
    }

    fn pressed_alert(&mut self, session: Uuid, kind: &str) {
        teumi_app::phone::press(&RemoteNotification::new(
            "1",
            session.to_string(),
            json!({ "session": session.to_string(), "kind": kind }),
        ));
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start(dir: &std::path::Path) -> Headless {
    std::fs::create_dir_all(dir).expect("data dir");
    let mut config = EngineConfig::new(nsh_testing::windowed_root::<teumi_app::App>());
    // An iPhone 16: 393 by 852, a notch and a home indicator.
    config.viewport = Size { width: px(393.0), height: px(852.0) };
    config.data_dir = Some(dir.to_path_buf());
    config.environment = Environment {
        os: Os::Ios,
        window: config.viewport,
        safe_area: Edges { top: px(59.0), right: px(0.0), bottom: px(34.0), left: px(0.0) },
        ..Default::default()
    };
    Headless::start(config).expect("the app starts")
}

const ALERTS: &str = "/api/push/subscribe";

#[test]
fn it_signs_in_follows_a_chat_and_answers_its_question() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("follow");
    phone.sign_in(&portal);
    phone.see("old work");

    phone.app.press("fix the router").unwrap();
    phone.see("Cleaning up first");
    phone.see(COMMAND);
    // The first moment of a question takes no answer (a tap meant for what
    // stood there before).
    std::thread::sleep(Duration::from_millis(400));
    phone.app.press("allow once").unwrap();
    phone.until("the decision", || !lock(&portal.seen).decided.is_empty());
    assert_eq!(lock(&portal.seen).decided, [("req-1".to_string(), Decision::AllowOnce)]);
    phone.see_no("allow once");

    // Back to the list, where the other chats are.
    phone.app.press("sessions").unwrap();
    phone.see("old work");
    assert!(lock(&portal.seen).refused.is_empty());
}

#[test]
fn a_wrong_address_or_token_says_so_and_the_sign_in_lasts() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("lasts");
    phone.see("owner token");
    phone
        .app
        .type_text("the bridge, like bridge.example.com", "http://bridge.example.com")
        .unwrap();
    phone.app.type_text("owner token", TOKEN).unwrap();
    phone.press_last("sign in");
    phone.see("that is not an address of a bridge");
    assert!(lock(&portal.seen).requests.is_empty());

    phone.app.clear("text:http://bridge.example.com").unwrap();
    phone.app.type_text("the bridge, like bridge.example.com", &portal.address).unwrap();
    phone.app.type_text("owner token", "guess").unwrap();
    phone.press_last("sign in");
    phone.see("wrong token");
    phone.app.type_text("owner token", TOKEN).unwrap();
    phone.press_last("sign in");
    phone.see("fix the router");

    phone.again();
    phone.see("fix the router");
    assert_eq!(portal.count("POST /auth "), 2);
    // The settings hold the address, and never the sign-in.
    let kept = std::fs::read_to_string(phone.dir.join("app.toml")).expect("settings");
    assert!(kept.contains(&portal.address), "{kept}");
    assert!(!kept.contains(COOKIE) && !kept.contains(TOKEN), "{kept}");
}

#[test]
fn signing_in_asks_for_alerts_and_signing_out_ends_them() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("alerts");
    phone.sign_in(&portal);
    let endpoint = format!("apns://production/{DEVICE}");
    phone.until("the phone's address", || portal.saw(&format!("POST {ALERTS}")));
    assert!(portal.saw(&format!("POST {ALERTS} {}", json!({ "endpoint": endpoint }))));

    phone.press_last("sign out");
    phone.see("owner token");
    phone.until("the sign-out", || portal.saw("POST /auth/logout"));
    assert!(portal.saw(&format!("DELETE {ALERTS} {}", json!({ "endpoint": endpoint }))));
    phone.again();
    phone.see("owner token");
}

#[test]
fn a_portal_without_apples_key_says_so_in_settings() {
    let portal = Portal::open(false);
    let mut phone = Phone::new("no-key");
    phone.sign_in(&portal);
    phone.app.press("fix the router").unwrap();
    phone.see("Cleaning up first");
    phone.app.press("settings").unwrap();
    phone.see("this bridge has no Apple key yet");
    assert!(!portal.saw(&format!("POST {ALERTS}")));
}

#[test]
fn an_alert_opens_its_chat_and_says_when_it_is_too_late() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("press");
    phone.sign_in(&portal);
    phone.pressed_alert(CHAT, "approval");
    phone.see(COMMAND);

    // Somebody answered at the computer before the next one is pressed.
    *lock(&portal.asks) = false;
    phone.app.press("sessions").unwrap();
    phone.see("old work");
    phone.pressed_alert(CHAT, "approval");
    phone.see("nothing waits for you here: it was answered already");
    phone.see_no("allow once");

    phone.pressed_alert(SLEEPER, "done");
    phone.see("that chat is offline: its computer is not connected");
    phone.pressed_alert(Uuid::from_u128(9), "done");
    phone.see("that chat is not on the bridge any more");
}

#[test]
fn an_alert_that_starts_the_app_waits_for_the_sign_in() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("cold");
    phone.sign_in(&portal);
    phone.pressed_alert(CHAT, "approval");
    phone.again();
    phone.see(COMMAND);
}

#[test]
fn a_lost_connection_comes_back_with_the_chat() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("lost");
    phone.sign_in(&portal);
    phone.app.press("fix the router").unwrap();
    phone.see(COMMAND);

    portal.cut.send(()).unwrap();
    phone.see("reconnecting");
    // A question of before is not there to answer while nobody hears it.
    *lock(&portal.asks) = false;
    phone.app.press("retry now").unwrap();
    phone.see("connected");
    phone.see("Cleaning up first");
    phone.see_no("allow once");
}

#[test]
fn back_after_a_while_it_connects_anew() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("away");
    phone.sign_in(&portal);
    phone.app.press("fix the router").unwrap();
    phone.see(COMMAND);
    assert_eq!(lock(&portal.seen).attached, 1);
    phone.sleep(Duration::from_millis(300));
    phone.app.wait(Duration::from_millis(300)).unwrap();
    assert_eq!(lock(&portal.seen).attached, 1, "a short look away is none");
    phone.sleep(Duration::from_millis(5200));
    phone.until("a new connection", || lock(&portal.seen).attached == 2);
    phone.see(COMMAND);
}

#[test]
fn a_message_is_written_and_sent_with_the_keyboard_up() {
    let portal = Portal::open(true);
    *lock(&portal.asks) = false;
    let mut phone = Phone::new("write");
    phone.sign_in(&portal);
    phone.app.press("fix the router").unwrap();
    phone.see("Cleaning up first");
    phone.app.set_environment("keyboard", |e| e.keyboard_height = px(336.0)).unwrap();
    let hint = teumi_view::COMPOSER_PLACEHOLDER;
    phone.app.type_text(hint, "and the docs").unwrap();
    phone.app.press("send").unwrap();
    phone.until("the message", || !lock(&portal.seen).said.is_empty());
    assert_eq!(lock(&portal.seen).said, ["and the docs"]);
    phone.see(hint);
}

/// What is on screen stays on it, clear of the notch, the home indicator and
/// the keyboard, and a thumb finds every control.
#[test]
fn a_question_fits_a_phone_also_with_the_keyboard_up() {
    let portal = Portal::open(true);
    let mut phone = Phone::new("fits");
    phone.sign_in(&portal);
    phone.app.press("fix the router").unwrap();
    phone.see(COMMAND);
    for keyboard in [0.0, 336.0] {
        phone.app.set_environment("keyboard", |e| e.keyboard_height = px(keyboard)).unwrap();
        phone.app.wait(Duration::from_millis(200)).unwrap();
        let bottom = 852.0 - f32::max(keyboard, 34.0);
        let inside = |what: &str, at: &Bounds<Points>| {
            let ends =
                (f32::from(at.origin.x + at.size.width), f32::from(at.origin.y + at.size.height));
            assert!(at.origin.x >= px(0.0) && ends.0 <= 393.0, "{what} runs off the side: {at:?}");
            assert!(at.origin.y >= px(59.0) && ends.1 <= bottom, "{what} is covered: {at:?}");
        };
        let screen = phone.app.screen();
        // (The keyboard leaves room for the first answers; the others scroll.)
        for label in
            ["sessions", "settings", "help", "allow once", "deny", "queue", "attach", "stop"]
                .iter()
                .chain(["allow all", "allow bash for session"].iter().filter(|_| keyboard == 0.0))
        {
            let button = screen.layout(&format!("role:button[{label}]")).unwrap().unwrap().bounds;
            inside(label, &button);
            assert!(button.size.height >= px(44.0), "{label}: {button:?}");
            let words = screen.layout(&format!("text:{label}")).unwrap().unwrap().bounds;
            assert!(words.size.width <= button.size.width, "{label} is wider than its button");
        }
        inside("the command", &screen.layout(&format!("text:{COMMAND}")).unwrap().unwrap().bounds);
        inside("the answer", &screen.layout("text:Cleaning up first").unwrap().unwrap().bounds);
    }
}
