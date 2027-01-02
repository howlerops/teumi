//! teumi-app: the unified client app. NSH renders the chat screen over the
//! shared client core (`teumi-mobile-core`); the host feeds snapshots in and
//! takes actions out through [`chat::link`]. Two hosts drive the screen: the
//! terminal host (`session`, `demo`, the `teumi-app-tui` binary) and the web
//! host ([`web`], wasm32 only).

pub mod chat;
#[cfg(terminal)]
pub mod clipboard;
pub mod clock;
pub mod cloud;
pub mod demo;
pub mod diff;
#[cfg(terminal)]
pub mod files;
pub mod help;
pub mod mascot;
pub mod md;
#[cfg(terminal)]
pub mod mouse;
pub mod nav;
pub mod outbox;
#[cfg(not(terminal))]
pub mod page;
#[cfg(terminal)]
pub mod painter;
#[cfg(phone)]
pub mod phone;
pub mod picture;
#[cfg(terminal)]
pub mod plain;
pub mod portal;
#[cfg(not(target_arch = "wasm32"))]
pub mod prefs;
pub mod push;
#[cfg(terminal)]
pub mod report;
pub mod screens;
pub mod session;
pub mod slash;
#[cfg(terminal)]
pub mod startup;
#[cfg(terminal)]
pub mod statusline;
pub mod suggest;
#[cfg(terminal)]
pub mod term;
pub mod theme;
pub mod ui;
pub mod ui_chat;
pub mod ui_draw;
pub mod ui_form;
pub mod ui_screens;
#[cfg(terminal)]
pub mod update;
#[cfg(terminal)]
pub mod voice;
#[cfg(target_arch = "wasm32")]
pub mod web;

/// What only the device the app runs on can do: the browser's or the phone's.
#[cfg(phone)]
pub(crate) use phone as device;
#[cfg(target_arch = "wasm32")]
pub(crate) use web as device;

use std::sync::Mutex;

use chat::Client;
#[cfg(not(terminal))]
use chat::Model;
#[cfg(not(terminal))]
use nav::NavView;
use nsh_core::element::{AdaptiveColor, Tokens};
use nsh_core::prelude::*;
#[cfg(not(terminal))]
use tokio::sync::mpsc::unbounded_channel;

/// The Oculus theme file (`theme/oculus.json`). The web build reads it from
/// `nsh.json` (`"theme"`) through the packager; the terminal has no packager.
pub const THEME_JSON: &str = include_str!("../theme/oculus.json");

/// Installs [`THEME_JSON`] as the app's design tokens (light and dark
/// values, as the theme file gives them). `App` calls this on the terminal,
/// so the semantic token names resolve there too; the terminal then draws
/// them through its own palette.
pub fn install_theme() {
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(THEME_JSON) else {
        return;
    };
    let (Some(light), Some(dark)) =
        (doc["cssVars"]["light"].as_object(), doc["cssVars"]["dark"].as_object())
    else {
        return;
    };
    let mut tokens = Tokens::default();
    for (name, value) in light {
        let Some(light) = value.as_str().and_then(parse_hex) else {
            continue;
        };
        let dark = dark.get(name).and_then(|v| v.as_str()).and_then(parse_hex).unwrap_or(light);
        tokens.set_color(name, AdaptiveColor { light, dark });
    }
    set_tokens(tokens);
}

fn parse_hex(hex: &str) -> Option<nsh_core::color::Hsla> {
    let rgba = nsh_core::color::Rgba::try_from(hex).ok()?;
    Some(AdaptiveColor::from(rgba).light)
}

/// The view's end of the link. The host sets it before the view loads; `App`
/// takes it on mount. A web page with no host set up starts its own
/// (`default_client`).
pub static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

/// The app's UI set (`nsh.json` `"rust"`): the native module the NSH CLI's
/// describe step requires, with the root component registered.
#[native_module("teumi-app/native")]
fn native(registry: &mut Registry) {
    // Before the app starts, so that the press which starts it is heard.
    #[cfg(phone)]
    phone::listen();
    registry.register::<App>();
}

/// The link for a view nobody set up: the web and the phone host start their
/// own page. (The terminal host always sets [`CLIENT`] first.)
#[cfg(not(terminal))]
fn default_client() -> Option<Client> {
    #[cfg(phone)]
    return Some(phone::start());
    #[cfg(target_arch = "wasm32")]
    return Some(web::start());
}

/// The app on the terminal: one view that draws the scene the host keeps
/// ([`term`]). Only the colour scheme is the engine's to change.
#[cfg(terminal)]
#[component]
pub fn App() -> impl IntoElement {
    // The terminal has no packager to read `nsh.json`'s theme: the app
    // installs the Oculus tokens itself, on the engine thread.
    install_theme();
    let client = CLIENT.lock().ok().and_then(|mut slot| slot.take());
    if let Some(mut rx) = client.map(|client| client.nav) {
        spawn(async move {
            // Applied once per sequence number.
            let mut applied = 0u64;
            while let Some(view) = rx.recv().await {
                let change = view.theme_change;
                if change.seq != applied {
                    applied = change.seq;
                    theme::change(change.choice, change.remember);
                }
            }
        });
    }
    nsh_core::prelude::native(term::COMPONENT).size_full()
}

#[cfg(not(terminal))]
#[component]
pub fn App() -> impl IntoElement {
    let model = signal(Model::default());
    let window_h = signal(chat::window_height_default());
    // The page's inner height, applied on the engine thread.
    let mut window_rx = chat::window_height_feed();
    spawn(async move {
        while let Some(h) = window_rx.recv().await {
            window_h.set(h);
        }
    });
    let draft = signal(String::new());
    let nav = signal(NavView::default());
    let client = CLIENT.lock().ok().and_then(|mut slot| slot.take()).or_else(default_client);
    let (actions, snapshots, navs) = match client {
        Some(client) => (client.actions, Some(client.snapshots), Some(client.nav)),
        None => (unbounded_channel().0, None, None),
    };
    if let Some(mut rx) = navs {
        // The host's navigation state: the screen, the sessions filter and
        // rows, the settings rows.
        spawn(async move {
            // The composer's completed text (Tab, Enter on a partial command,
            // a tap on a suggestion) is applied once per sequence number.
            let mut applied = 0u64;
            // The theme change is applied once per sequence number too, on
            // the engine thread (NSH's colour scheme call needs its runtime).
            let mut theme_applied = 0u64;
            while let Some(view) = rx.recv().await {
                let (seq, text) = view.completion.clone();
                if seq != applied {
                    applied = seq;
                    chat::set_draft(&text);
                    draft.set(text);
                }
                let change = view.theme_change;
                if change.seq != theme_applied {
                    theme_applied = change.seq;
                    theme::change(change.choice, change.remember);
                }
                nav.set(view);
            }
        });
    }
    if let Some(mut rx) = snapshots {
        // Runs on the engine thread under this view's owner; the channel's
        // waker wakes the engine when the host pushes a snapshot.
        spawn(async move {
            while let Some(snapshot) = rx.recv().await {
                chat::after_snapshot(&snapshot, draft);
                model.set(Model::from_snapshot(&snapshot));
            }
        });
    }
    screens::frame(model, draft, nav, window_h, actions)
}
