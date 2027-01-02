//! The app's page: what the web host and the phone host share. It is clocked
//! by its host's timer, feeds the view from the session, the demo or the
//! owner's portal, and makes the portal's calls. What only a browser or only a
//! phone can do is the device's (`crate::device`: the web or the phone host): the
//! request itself, the clipboard, the push service, opening an address.

use teumi_mobile_core::view::{
    invite_row, token_refused_line, CLOUD_FAILED_LABEL, CLOUD_NOT_CONFIGURED_LABEL, COPIED_LABEL,
    PORTAL_UNREACHED_LABEL, VAULT_SAVE_FAILED_LABEL,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::device as os;
use crate::{
    chat::{Host, UiAction},
    cloud::{self, AccountRow, RepoRow, QUERY_PAUSE_MS, RUNS_REFRESH_MS},
    demo::Player,
    nav::{InviteLine, Screen},
    portal::{self, Mode, PortalRow},
    push::{self, Permission},
    session::{Driver, Live},
};
use os::{now, request};

/// How often the portal list refreshes while it shows.
const PORTAL_REFRESH_MS: f64 = 15_000.0;
/// The lifetime of a share link the owner creates here.
const INVITE_TTL_HOURS: u32 = 24;

/// The answers of the page's HTTP calls. A status of 0 means no answer
/// (the request failed).
pub(crate) enum Reply {
    /// (The web's: the phone knows its portal.)
    #[cfg_attr(phone, allow(dead_code))]
    Me(u16),
    Owner(u16),
    Sessions(u16, String),
    SignedIn(u16),
    #[cfg_attr(phone, allow(dead_code))]
    SignedOut,
    Invites(u16, String),
    Created(u16, String),
    Changed,
    Copied,
    /// The page's push facts at load (see `probe_push`).
    PushProbe(Probe),
    /// A Settings push tap finished: the endpoint now subscribed (None when
    /// off), or the shared reason it did not change.
    PushDone(Result<Option<String>, &'static str>),
    /// The owner's accounts (the load-time probe, and each refresh).
    CloudAccounts(u16, String),
    /// The runs listing (the timer, and each refresh).
    CloudRuns(u16, String),
    /// A token was sent for a new account (its refusal shows GitHub's status).
    CloudAdded(u16, String),
    /// A remove, start, stop or wake answered with this status.
    CloudChanged(u16),
    /// One page of repos for the query and page asked for.
    CloudRepos {
        q: String,
        page: u32,
        status: u16,
        body: String,
    },
    /// The vault's key list (the load-time probe, and each refresh).
    Vault(u16, String),
    /// A key was saved or removed: its status.
    VaultChanged(u16),
}

/// The two feeds the page's timer advances, and the portal's states.
#[allow(clippy::large_enum_variant)] // There is one.
pub(crate) enum Feed {
    Live {
        live: Live,
        driver: Option<Driver>,
    },
    Demo {
        player: Player,
        started: f64,
    },
    /// No `url`: waiting for `/api/me` to choose the mode.
    Probing,
    /// The portal (the sign-in or the list, by the host's root). `refreshed`
    /// is when the list last loaded, in milliseconds.
    Portal {
        refreshed: f64,
    },
}

/// Everything the timer owns. Single-threaded: no locking is needed.
pub(crate) struct Page {
    pub host: Host,
    pub feed: Feed,
    replies: UnboundedReceiver<Reply>,
    pub reply_tx: UnboundedSender<Reply>,
    pub push: PushState,
    cloud: CloudState,
    /// A sign-in just went through, until the host takes it.
    pub signed_in: bool,
    /// The list that came last, until the host takes it.
    pub rows: Option<Vec<PortalRow>>,
    /// What the app's own host does: the page's actions that are not calls.
    left: Vec<UiAction>,
}

impl Page {
    pub fn new(
        host: Host,
        feed: Feed,
        replies: (UnboundedSender<Reply>, UnboundedReceiver<Reply>),
        push: PushState,
    ) -> Self {
        let (reply_tx, replies) = replies;
        Self {
            host,
            feed,
            replies,
            reply_tx,
            push,
            cloud: CloudState::default(),
            signed_in: false,
            rows: None,
            left: Vec::new(),
        }
    }

    /// One pass of the timer: the answers that came, the session's feed, the
    /// actions. Returns the actions that are the host's own ([`Self::left`]).
    pub fn tick(&mut self) -> Vec<UiAction> {
        self.host.tick_now();
        while let Ok(reply) = self.replies.try_recv() {
            self.apply_reply(reply);
        }
        match &mut self.feed {
            Feed::Live { live, driver } => {
                live.pump(&mut self.host);
                if let Some(active) = driver {
                    if !active.step() {
                        *driver = None;
                    }
                }
            }
            Feed::Demo { player, started } => {
                while self.host.try_action().is_some() {}
                let elapsed = (now() - *started).max(0.0) as u64;
                player.pump(&mut self.host, elapsed);
            }
            Feed::Probing | Feed::Portal { .. } => while self.host.try_action().is_some() {},
        }
        while let Some(action) = self.host.take_portal() {
            self.portal_action(action);
        }
        self.tick_cloud();
        self.refresh_if_due();
        std::mem::take(&mut self.left)
    }

    /// Applies one answer to the host's state.
    fn apply_reply(&mut self, reply: Reply) {
        match reply {
            Reply::Me(status) => {
                if matches!(self.feed, Feed::Probing) {
                    match os::mode(status) {
                        Mode::Live => {}
                        Mode::Demo => {
                            self.feed = Feed::Demo { player: Player::default(), started: now() }
                        }
                        Mode::SignIn => self.show_sign_in(),
                        Mode::Portal => self.show_list(),
                    }
                }
            }
            Reply::Owner(status) => self.host.set_share_enabled(status == 200),
            Reply::Sessions(status, body) => match status {
                200 => {
                    if let Some(rows) = portal::parse_sessions(&body) {
                        self.host.set_portal(&rows);
                        self.host.set_portal_note(None);
                        self.rows = Some(rows);
                    }
                }
                401 => self.show_sign_in(),
                _ => self.host.set_portal_note(Some(PORTAL_UNREACHED_LABEL.to_string())),
            },
            Reply::SignedIn(status) => match portal::sign_in_error(status) {
                None => {
                    self.signed_in = true;
                    self.show_list();
                }
                Some(message) => self.host.set_signin_error(Some(message.to_string())),
            },
            Reply::SignedOut => {}
            Reply::Invites(status, body) => match status {
                200 => {
                    if let Some(rows) = portal::parse_invites(&body) {
                        let lines = rows
                            .iter()
                            .map(|r| InviteLine {
                                id: r.id.clone(),
                                text: invite_row(&r.role, &r.expires_at),
                            })
                            .collect();
                        self.host.set_invites(lines);
                    }
                }
                401 => self.host.set_share_enabled(false),
                _ => {}
            },
            Reply::Created(status, body) => {
                if status == 201 || status == 200 {
                    let url = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v["url"].as_str().map(str::to_string));
                    self.host.set_created(url);
                    self.list_invites();
                }
            }
            Reply::Changed => self.list_invites(),
            Reply::Copied => self.host.set_share_note(Some(COPIED_LABEL.to_string())),
            Reply::PushProbe(probe) => {
                self.push.key_status = probe.key_status;
                self.push.key = probe.key;
                self.push.endpoint = probe.endpoint;
                self.push.browser = Some(probe.browser);
                self.refresh_push();
            }
            Reply::CloudAccounts(status, body) => match status {
                200 => {
                    if let Some(accounts) = cloud::parse_accounts(&body) {
                        self.host.set_cloud_available(true);
                        let rows = cloud::account_rows(&accounts)
                            .into_iter()
                            .map(|(id, login, text)| AccountRow { id, login, text })
                            .collect();
                        self.host.set_cloud_accounts(rows);
                    }
                }
                401 | 403 | 503 => self.host.set_cloud_available(false),
                _ => {}
            },
            Reply::CloudRuns(status, body) => match status {
                200 => {
                    if let Some(runs) = cloud::parse_runs(&body) {
                        self.host.set_cloud_note(None);
                        self.host.set_cloud_runs(cloud::run_rows(&runs));
                    }
                }
                503 => {
                    self.host.set_cloud_runs(Vec::new());
                    self.host.set_cloud_note(Some(CLOUD_NOT_CONFIGURED_LABEL.to_string()));
                }
                401 | 403 => self.host.set_cloud_available(false),
                _ => {}
            },
            Reply::CloudAdded(status, body) => match status {
                200 | 201 => {
                    self.host.set_cloud_note(None);
                    self.list_accounts();
                }
                400 => {
                    let note = token_refused_line(cloud::refused_status(&body));
                    self.host.set_cloud_note(Some(note));
                }
                401 | 403 => self.host.set_cloud_available(false),
                503 => self.host.set_cloud_note(Some(CLOUD_NOT_CONFIGURED_LABEL.to_string())),
                _ => self.host.set_cloud_note(Some(CLOUD_FAILED_LABEL.to_string())),
            },
            Reply::CloudChanged(status) => match status {
                200 | 201 | 204 => {
                    self.host.set_cloud_note(None);
                    self.list_accounts();
                    self.list_runs();
                }
                401 | 403 => self.host.set_cloud_available(false),
                503 => self.host.set_cloud_note(Some(CLOUD_NOT_CONFIGURED_LABEL.to_string())),
                _ => self.host.set_cloud_note(Some(CLOUD_FAILED_LABEL.to_string())),
            },
            Reply::CloudRepos { q, page, status, body } => {
                // Only the page the feed still waits for counts; a page of an
                // older query is dropped.
                let current = match self.cloud.feed.as_mut() {
                    Some(feed) if feed.q == q && feed.page == page => {
                        feed.loading = false;
                        true
                    }
                    _ => false,
                };
                if current {
                    match status {
                        200 => {
                            if let Some(parsed) = cloud::parse_repos(&body) {
                                let rows = cloud::repo_rows(&parsed.repos)
                                    .into_iter()
                                    .map(|(full_name, default_branch, text)| RepoRow {
                                        full_name,
                                        default_branch,
                                        text,
                                    })
                                    .collect();
                                self.host.set_cloud_repos(rows, parsed.next_page, page > 1);
                            }
                        }
                        401 | 403 => self.host.set_cloud_available(false),
                        _ => self.host.set_cloud_note(Some(CLOUD_FAILED_LABEL.to_string())),
                    }
                }
            }
            Reply::Vault(status, body) => {
                let rows = (status == 200).then(|| cloud::credential_rows(&body)).flatten();
                self.host.set_vault(rows);
            }
            Reply::VaultChanged(status) => {
                let saved = matches!(status, 200 | 201 | 204);
                self.host.set_vault_note((!saved).then(|| VAULT_SAVE_FAILED_LABEL.to_string()));
                self.list_vault();
            }
            Reply::PushDone(result) => {
                self.push.busy = false;
                match result {
                    Ok(endpoint) => {
                        self.push.endpoint = endpoint;
                        self.push.error = None;
                    }
                    Err(reason) => self.push.error = Some(reason.to_string()),
                }
                self.refresh_push();
            }
        }
    }

    /// The portal's sign-in screen (root), with no error.
    pub fn show_sign_in(&mut self) {
        self.host.set_signin_error(None);
        self.host.set_root(Screen::SignIn);
        self.feed = Feed::Portal { refreshed: 0.0 };
    }

    /// The portal's session list (root), loaded now.
    pub fn show_list(&mut self) {
        self.host.set_signin_error(None);
        self.host.set_root(Screen::Portal);
        self.feed = Feed::Portal { refreshed: now() };
        self.list_sessions();
    }

    pub fn list_sessions(&self) {
        request("GET", "/api/sessions".into(), None, self.reply_tx.clone(), |s, b| {
            Reply::Sessions(s, b)
        });
    }

    fn list_invites(&self) {
        if let Some(session) = self.host.session() {
            let url = format!("/api/invites?session_id={session}");
            request("GET", url, None, self.reply_tx.clone(), Reply::Invites);
        }
    }

    /// The list refreshes every [`PORTAL_REFRESH_MS`] while it shows.
    fn refresh_if_due(&mut self) {
        let shows = self.host.screen() == Screen::Portal;
        if let Feed::Portal { refreshed } = &mut self.feed {
            if shows && now() - *refreshed >= PORTAL_REFRESH_MS {
                *refreshed = now();
                self.list_sessions();
            }
        }
    }

    /// The owner portal's actions (from the views taps and keys).
    fn portal_action(&mut self, action: UiAction) {
        let tx = self.reply_tx.clone();
        match action {
            UiAction::SignIn(token) => {
                let body = serde_json::json!({ "token": token }).to_string();
                request("POST", "/auth".into(), Some(body), tx, |s, _| Reply::SignedIn(s));
            }
            UiAction::RefreshPortal => self.list_sessions(),
            UiAction::ListInvites => self.list_invites(),
            UiAction::CreateInvite(role) => {
                if let Some(session) = self.host.session() {
                    let body = serde_json::json!({
                        "session_id": session.to_string(),
                        "role": role,
                        "ttl_hours": INVITE_TTL_HOURS,
                    })
                    .to_string();
                    request("POST", "/api/invites".into(), Some(body), tx, |s, b| {
                        Reply::Created(s, b)
                    });
                }
            }
            UiAction::RevokeInvite(id) => {
                let url = format!("/api/invites/{id}");
                request("DELETE", url, None, tx, |_, _| Reply::Changed);
            }
            UiAction::CopyInvite(url) => os::copy_text(url, tx),
            UiAction::TogglePush => self.toggle_push(),
            UiAction::CloudRefresh => {
                self.cloud.runs_at = now();
                self.list_accounts();
                self.list_runs();
            }
            UiAction::AddAccount(secret) => {
                let body = cloud::add_account_body(&secret.key);
                request("POST", cloud::accounts_url(), Some(body), tx, |s, b| {
                    Reply::CloudAdded(s, b)
                });
            }
            UiAction::RemoveAccount(id) => {
                request("DELETE", cloud::account_url(&id), None, tx, |s, _| Reply::CloudChanged(s));
            }
            UiAction::StartRun { account, repo, branch } => {
                let body = cloud::start_run_body(&account, &repo, &branch);
                request("POST", cloud::runs_url(), Some(body), tx, |s, _| Reply::CloudChanged(s));
            }
            UiAction::StopRun(id) => {
                request("POST", cloud::run_action_url(&id, "stop"), None, tx, |s, _| {
                    Reply::CloudChanged(s)
                });
            }
            UiAction::WakeRun(id) => {
                request("POST", cloud::run_action_url(&id, "wake"), None, tx, |s, _| {
                    Reply::CloudChanged(s)
                });
            }
            // The vault (PLAN 10.9 item 3): while the host has one, a key
            // entry or removal goes over HTTPS to the bridge, not the session.
            UiAction::SetKey(secret) => {
                let body = cloud::credential_body(&secret.key);
                let url = cloud::credential_url(&secret.provider);
                request("PUT", url, Some(body), tx, |s, _| Reply::VaultChanged(s));
            }
            UiAction::AuthRemove(provider) => {
                let url = cloud::credential_url(&provider);
                request("DELETE", url, None, tx, |s, _| Reply::VaultChanged(s));
            }
            // Another page, and the sign-in's end: each host has its own way.
            action => self.left.push(action),
        }
    }
}

impl Page {
    /// The Settings push row's facts, once the probe has answered.
    fn push_facts(&self) -> Option<push::Facts> {
        let browser = self.push.browser?;
        Some(push::Facts {
            key_status: self.push.key_status,
            role: push::role_of(self.push.key_status, self.push.invite.is_some()),
            supported: browser.supported,
            unavailable: browser.unavailable,
            permission: browser.permission,
            subscribed: self.push.endpoint.is_some(),
        })
    }

    /// Sends the row to the host (`None` hides it).
    pub fn refresh_push(&mut self) {
        let row =
            self.push_facts().and_then(|facts| push::view(&facts, self.push.error.as_deref()));
        self.host.set_push(row);
    }

    /// A tap on the row: subscribe when it is off, unsubscribe when it is on.
    /// One at a time; any other tap (hidden, unavailable, busy) does nothing.
    fn toggle_push(&mut self) {
        if self.push.busy {
            return;
        }
        let Some(facts) = self.push_facts() else { return };
        let (tx, invite) = (self.reply_tx.clone(), self.push.invite.clone());
        match (push::row_state(&facts), self.push.endpoint.clone(), self.push.key.clone()) {
            (push::RowState::On, Some(endpoint), _) => os::push_off(endpoint, invite, tx),
            (push::RowState::Off, _, Some(key)) => os::push_on(key, invite, tx),
            _ => return,
        }
        self.push.busy = true;
        self.push.error = None;
        self.refresh_push();
    }
}

/// The Cloud screen's and the vault's page state (web host).
#[derive(Default)]
struct CloudState {
    /// When the runs list last refreshed (ms), for the screen's timer.
    runs_at: f64,
    /// The repo picker's paging, while the picker is on top.
    feed: Option<RepoFeed>,
}

/// The repo picker's paging: the query and page asked for, and whether a
/// page is in flight. The text the picker shows, and when it last changed,
/// is the pause before a new query goes out.
struct RepoFeed {
    q: String,
    page: u32,
    loading: bool,
    seen_q: String,
    seen_at: f64,
}

impl Page {
    fn list_accounts(&self) {
        request("GET", cloud::accounts_url(), None, self.reply_tx.clone(), |s, b| {
            Reply::CloudAccounts(s, b)
        });
    }

    fn list_runs(&self) {
        request("GET", cloud::runs_url(), None, self.reply_tx.clone(), |s, b| {
            Reply::CloudRuns(s, b)
        });
    }

    fn list_vault(&self) {
        request("GET", cloud::credentials_url(), None, self.reply_tx.clone(), |s, b| {
            Reply::Vault(s, b)
        });
    }

    /// The Cloud screen's timers: the runs list refreshes every
    /// [`RUNS_REFRESH_MS`] while it shows, and the repo picker runs its feed.
    fn tick_cloud(&mut self) {
        let at = now();
        match self.host.screen() {
            Screen::Cloud => {
                if at - self.cloud.runs_at >= RUNS_REFRESH_MS {
                    self.cloud.runs_at = at;
                    self.list_runs();
                }
            }
            Screen::CloudRepos => self.tick_repo_picker(at),
            _ => self.cloud.feed = None,
        }
    }

    /// The picker's feed: the first page at once; a new query once the text
    /// has not changed for [`QUERY_PAUSE_MS`] (the list is then replaced);
    /// the next page when the last row is in view.
    fn tick_repo_picker(&mut self, at: f64) {
        let (Some(q), Some(account)) = (self.host.cloud_query(), self.host.cloud_account_id())
        else {
            return;
        };
        let next = {
            let feed = self.cloud.feed.get_or_insert_with(|| RepoFeed {
                q: String::new(),
                page: 0,
                loading: false,
                seen_q: q.clone(),
                seen_at: at,
            });
            if feed.seen_q != q {
                feed.seen_q = q.clone();
                feed.seen_at = at;
            }
            let settled = at - feed.seen_at >= QUERY_PAUSE_MS;
            if feed.page == 0 || (feed.q != q && settled) {
                let replace = feed.page != 0;
                feed.q = q.clone();
                feed.page = 1;
                feed.loading = true;
                Some((q, 1, replace))
            } else if !feed.loading {
                self.host.cloud_next_page_due().map(|page| {
                    feed.page = page;
                    feed.loading = true;
                    (feed.q.clone(), page, false)
                })
            } else {
                None
            }
        };
        if let Some((q, page, replace)) = next {
            if replace {
                self.host.set_cloud_repos(Vec::new(), None, false);
            }
            let url = cloud::repos_url(&account, &q, page);
            request("GET", url, None, self.reply_tx.clone(), move |status, body| {
                Reply::CloudRepos { q, page, status, body }
            });
        }
    }
}

/// The page's push state (the Settings row). The browser's own subscription
/// is the source of truth for `endpoint`; this copy is what the row shows.
#[derive(Default)]
pub(crate) struct PushState {
    /// `GET /api/push/key`: 200 when the page may subscribe, else the status.
    pub key_status: Option<u16>,
    /// The VAPID public key (base64url) from that answer.
    pub key: Option<String>,
    pub browser: Option<Browser>,
    /// The endpoint of this device's subscription, when there is one.
    pub endpoint: Option<String>,
    /// The last tap's shared reason, shown until the next tap.
    pub error: Option<String>,
    /// A tap is in flight; further taps wait for its answer.
    pub busy: bool,
    /// The invite the page was opened with (`?invite=`), if any.
    pub invite: Option<String>,
}

/// What the browser or the phone offers for push, read at load.
#[derive(Clone, Copy)]
pub(crate) struct Browser {
    /// `navigator.serviceWorker` and `PushManager` both exist.
    pub supported: bool,
    /// Why there is none, when that is worth saying (see [`push::Facts`]).
    pub unavailable: Option<&'static str>,
    pub permission: Permission,
}

/// The load-time answers: the key route's status, the key, the browser, and
/// this device's existing subscription endpoint.
pub(crate) struct Probe {
    pub key_status: Option<u16>,
    pub key: Option<String>,
    pub browser: Browser,
    pub endpoint: Option<String>,
}
