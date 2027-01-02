//! Several sign-ins or API keys for one provider: which there are, in which
//! order they are used, and which of them cannot be used for now.
//!
//! The provider layer (`teumi_providers::accounts`) asks the first one that
//! can be used and moves on to the next. This module only keeps the lists:
//!
//! - ChatGPT sign-ins: `auth/openai.json`, the only one older versions know,
//!   and `auth/chatgpt/<id>.json` for each further one. A file belongs to its
//!   account for good. Their order is in `auth/accounts.json`, so that a change
//!   of order never moves tokens that another window is about to refresh.
//! - API keys: the provider's variable, and the same name with a number before
//!   `_API_KEY` for each further one (`OPENAI_2_API_KEY`). The ending stays,
//!   since it is what keeps a variable from the commands the agent runs
//!   ([`crate::hooks::is_secret_env`]), in older versions too.
//! - `auth/limits.json`: who is used up or has to sign in again, so that every
//!   window knows what one of them was told.
//!
//! No file but the token files and the env file holds a token or a key.

use crate::auth::oauth::chatgpt::{self, ChatGptAuth};
use crate::auth::{self, write_private};
use crate::lockfile::{self, TryLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// The provider id of the ChatGPT sign-ins.
pub const CHATGPT: &str = "chatgpt";

/// The id of the sign-in in `auth/openai.json`.
const MAIN: &str = "main";

/// The most sign-ins, or keys, one provider may have.
pub const MOST: usize = 9;
/// A sign-in that could not be renewed is tried again after this long.
const NOT_RENEWED_SECS: u64 = 120;

/// How long an account that was refused stays out at the most before it is
/// asked again. Its limit may end early (credits bought, a limit reset), and a
/// refused request costs nothing.
const ASK_AGAIN_SECS: u64 = 60 * 60;

/// How long a used-up account stays out when nobody said until when.
const NO_END_SECS: u64 = 15 * 60;

fn short_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// A name for an API key that does not give the key away.
pub fn key_id(key: &str) -> String {
    short_hash(&format!("key:{key}"))
}

/// A name for the account of a ChatGPT sign-in that does not give the account
/// away. Members of one workspace share its account id, so the user counts too.
pub fn chatgpt_id(auth: &ChatGptAuth) -> String {
    let claims = chatgpt::claims(&auth.access_token).unwrap_or_default();
    let of_auth = &claims["https://api.openai.com/auth"];
    let user = [
        &of_auth["chatgpt_user_id"],
        &of_auth["user_id"],
        &claims["sub"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or_default();
    short_hash(&format!("chatgpt:{}:{user}", auth.account_id))
}

/// `jacob@example.com` as `ja…b@example.com`: enough to know one's own by.
fn mask_email(email: &str) -> String {
    let Some((name, host)) = email.split_once('@') else {
        return auth::mask_key(email);
    };
    let chars: Vec<char> = name.chars().collect();
    let (head, tail) = match chars.len() {
        0..=2 => (1, 0),
        3..=5 => (2, 1),
        _ => (2, 2),
    };
    let head: String = chars.iter().take(head).collect();
    let tail: String = chars[chars.len() - tail..].iter().collect();
    format!("{head}\u{2026}{tail}@{host}")
}

/// The email and the plan that a token names.
fn email_and_plan(token: &str) -> (Option<String>, Option<String>) {
    let claims = chatgpt::claims(token).unwrap_or_default();
    let text = |value: &Value| value.as_str().filter(|s| !s.is_empty()).map(String::from);
    (
        text(&claims["https://api.openai.com/profile"]["email"]).or_else(|| text(&claims["email"])),
        text(&claims["https://api.openai.com/auth"]["chatgpt_plan_type"]),
    )
}

/// One saved ChatGPT sign-in.
#[derive(Clone, Debug)]
pub struct SignIn {
    /// Its account (see [`chatgpt_id`]).
    pub id: String,
    /// The file its tokens are in.
    pub path: PathBuf,
    /// How the user knows it: masked, never a token.
    pub label: String,
    pub auth: ChatGptAuth,
    /// What [`Lists::order`] calls it.
    slot: String,
}

/// What became of a sign-in that was saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    /// Its place in the order, from 1.
    pub number: usize,
    pub total: usize,
    /// The account was there already: its tokens are new.
    pub renewed: bool,
}

/// `auth/accounts.json`.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Lists {
    /// Provider id to slots, the first one first.
    order: BTreeMap<String, Vec<String>>,
    /// Account to the name it is shown by, for tokens that do not say.
    names: BTreeMap<String, String>,
}

/// Why an account is left out for now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// Its usage limit is reached.
    UsedUp,
    /// Its sign-in or key is not accepted any more.
    SignIn,
    /// Its sign-in ran out, and could not be renewed just now.
    NotRenewed,
    /// It may not use this model.
    NotAllowed,
}

/// An account that was refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub provider: String,
    pub account: String,
    /// The model it was refused for: limits differ by model. `None`: any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub why: Why,
    /// When its limit ends, as the provider said (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// When it is asked again at the latest.
    pub ask_again: u64,
}

impl Mark {
    /// A refusal at `now`; `secs` is how long the provider said it lasts.
    pub fn new(
        provider: &str,
        account: &str,
        model: &str,
        why: Why,
        secs: Option<u64>,
        now: u64,
    ) -> Self {
        let out = match why {
            Why::UsedUp => secs.unwrap_or(NO_END_SECS).clamp(1, ASK_AGAIN_SECS),
            Why::NotRenewed => NOT_RENEWED_SECS,
            Why::SignIn | Why::NotAllowed => ASK_AGAIN_SECS,
        };
        Self {
            provider: provider.into(),
            account: account.into(),
            model: (!matches!(why, Why::SignIn | Why::NotRenewed)).then(|| model.to_string()),
            why,
            until: secs.filter(|_| why == Why::UsedUp).map(|s| now + s),
            ask_again: now + out,
        }
    }

    fn is_of(&self, provider: &str, account: &str) -> bool {
        self.provider == provider && self.account == account
    }

    fn holds_for(&self, model: Option<&str>) -> bool {
        self.model.is_none() || model.is_none() || self.model.as_deref() == model
    }

    /// Whether it says the same as `other`, if perhaps at another time.
    fn replaces(&self, other: &Mark) -> bool {
        self.is_of(&other.provider, &other.account) && self.model == other.model
    }

    /// Why it is left out, in words that follow its name: `is used up until
    /// 14:05`.
    pub fn words_now(&self) -> String {
        self.words(&jiff::Zoned::now())
    }

    fn words(&self, now: &jiff::Zoned) -> String {
        match (self.why, self.until) {
            (Why::UsedUp, Some(until)) => {
                format!("is used up until {}", teumi_types::shown_time(until, now))
            }
            (Why::UsedUp, None) => "is used up".into(),
            (Why::SignIn, _) => "was not accepted (/auth to renew it)".into(),
            (Why::NotRenewed, _) => "could not be renewed just now".into(),
            (Why::NotAllowed, _) => match &self.model {
                Some(model) => format!("cannot use {model}"),
                None => "cannot be used".into(),
            },
        }
    }
}

/// The accounts that are left out now.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Marks {
    #[serde(default)]
    marks: Vec<Mark>,
}

impl Marks {
    /// Why `account` is left out for `model` (`None`: for any).
    pub fn of(&self, provider: &str, account: &str, model: Option<&str>) -> Option<&Mark> {
        self.marks
            .iter()
            .filter(|m| m.is_of(provider, account) && m.holds_for(model))
            .max_by_key(|m| (m.why == Why::SignIn, m.until))
    }
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The folder the sign-ins are in, `~/.teumi/auth`.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self> {
        let file = chatgpt::token_file().map_err(|e| Error::new(ErrorKind::NotFound, e))?;
        Ok(Self::at(file.parent().unwrap_or(Path::new("."))))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn slot_file(&self, slot: &str) -> PathBuf {
        match slot {
            MAIN => self.dir.join("openai.json"),
            slot => self.dir.join("chatgpt").join(format!("{slot}.json")),
        }
    }

    fn lists(&self) -> Lists {
        read_json(&self.dir.join("accounts.json"))
    }

    /// The slots that have a file, in the order they are used in.
    fn slots(&self, lists: &Lists) -> Vec<String> {
        let mut there: Vec<String> = Vec::new();
        if self.slot_file(MAIN).exists() {
            there.push(MAIN.into());
        }
        let mut more: Vec<String> = std::fs::read_dir(self.dir.join("chatgpt"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                // Not the temporary file of a write, nor a lock.
                let slot = name.strip_suffix(".json")?;
                let plain = slot.chars().all(|c| c.is_ascii_alphanumeric());
                (plain && !slot.is_empty()).then(|| slot.to_string())
            })
            .collect();
        more.sort();
        there.extend(more);
        let order = lists.order.get(CHATGPT).map_or(&[][..], Vec::as_slice);
        let place = |slot: &String| order.iter().position(|o| o == slot).unwrap_or(usize::MAX);
        there.sort_by_key(place);
        there
    }

    /// Whether there is any ChatGPT sign-in.
    pub fn any_sign_in(&self) -> bool {
        self.slot_file(MAIN).exists() || !self.slots(&Lists::default()).is_empty()
    }

    /// The ChatGPT sign-ins, the first one first. One that cannot be read is
    /// left out, and so is a second one of the same account (an older version
    /// can save one).
    pub fn sign_ins(&self) -> Vec<SignIn> {
        let lists = self.lists();
        let mut found: Vec<SignIn> = Vec::new();
        for slot in self.slots(&lists) {
            let path = self.slot_file(&slot);
            let auth = match chatgpt::load_at(&path) {
                Ok(Some(auth)) => auth,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(path = %path.display(), error = %err, "sign-in left out");
                    continue;
                }
            };
            let id = chatgpt_id(&auth);
            if found.iter().any(|other| other.id == id) {
                continue;
            }
            let (email, plan) = email_and_plan(&auth.access_token);
            let name = email
                .map(|email| mask_email(&email))
                .or_else(|| lists.names.get(&id).cloned())
                .unwrap_or_else(|| format!("account {}", auth::mask_key(&auth.account_id)));
            let label = match plan {
                Some(plan) => format!("{name} ({plan})"),
                None => name,
            };
            found.push(SignIn {
                id,
                path,
                label,
                auth,
                slot,
            });
        }
        // One person in two workspaces: the workspace tells them apart.
        let labels: Vec<String> = found.iter().map(|s| s.label.clone()).collect();
        for sign_in in &mut found {
            if labels.iter().filter(|l| **l == sign_in.label).count() > 1 {
                let workspace = auth::mask_key(&sign_in.auth.account_id);
                sign_in.label = format!("{}, {workspace}", sign_in.label);
            }
        }
        found
    }

    /// Runs `change` while no other window changes the lists.
    fn change<T>(&self, change: impl FnOnce(&mut Lists) -> Result<T>) -> Result<T> {
        std::fs::create_dir_all(&self.dir)?;
        let _held = hold(&self.dir.join("accounts.json.lock"));
        let mut lists = self.lists();
        let done = change(&mut lists)?;
        let text = serde_json::to_string(&lists).map_err(Error::other)?;
        write_private(&self.dir.join("accounts.json"), &text)?;
        Ok(done)
    }

    /// Saves a sign-in the way it always was: with one or none there, it takes
    /// the place of what was there. With several, one that is not among them is
    /// added, so that none is lost unasked.
    pub fn sign_in(&self, auth: &ChatGptAuth, id_token: Option<&str>) -> Result<Saved> {
        let one = self.sign_ins();
        let slots = self.slots(&self.lists());
        // It goes where older versions look, and nothing else is written, but
        // what signing out of one of several has left.
        if slots.len() < 2 {
            save(&self.slot_file(MAIN), auth)?;
            if let Some(other) = slots.first().filter(|slot| *slot != MAIN) {
                std::fs::remove_file(self.slot_file(other))?;
            }
            let renewed = one.iter().any(|s| s.id == chatgpt_id(auth));
            self.forget_marks(CHATGPT, &chatgpt_id(auth));
            return Ok(Saved {
                number: 1,
                total: 1,
                renewed,
            });
        }
        self.add(auth, id_token)
    }

    /// Adds a sign-in after the others; one that is there already is renewed in
    /// its place.
    pub fn add(&self, auth: &ChatGptAuth, id_token: Option<&str>) -> Result<Saved> {
        let id = chatgpt_id(auth);
        let saved = self.change(|lists| {
            let there = self.sign_ins();
            let known = there.iter().find(|s| s.id == id);
            if known.is_none() && there.len() >= MOST {
                return Err(Error::other(format!(
                    "there are {MOST} ChatGPT sign-ins already; sign out of one first"
                )));
            }
            let slot = match known {
                Some(known) => known.slot.clone(),
                None if !self.slot_file(MAIN).exists() => MAIN.to_string(),
                None => id.clone(),
            };
            save(&self.slot_file(&slot), auth)?;
            let mut order: Vec<String> = there.iter().map(|s| s.slot.clone()).collect();
            if !order.contains(&slot) {
                order.push(slot.clone());
            }
            if let Some(email) = id_token.and_then(|token| email_and_plan(token).0) {
                lists.names.insert(id.clone(), mask_email(&email));
            }
            let number = order.iter().position(|s| *s == slot).unwrap_or(0) + 1;
            let total = order.len();
            lists.order.insert(CHATGPT.into(), order);
            Ok(Saved {
                number,
                total,
                renewed: known.is_some(),
            })
        })?;
        self.forget_marks(CHATGPT, &id);
        Ok(saved)
    }

    /// Uses sign-in `number` before all others.
    pub fn make_first(&self, number: usize) -> Result<SignIn> {
        let chosen = self.change(|lists| {
            let mut there = self.sign_ins();
            let chosen = there.remove(at(number, there.len(), "ChatGPT sign-in")?);
            let mut order = vec![chosen.slot.clone()];
            order.extend(there.into_iter().map(|s| s.slot));
            lists.order.insert(CHATGPT.into(), order);
            Ok(chosen)
        })?;
        self.forget_marks(CHATGPT, &chosen.id);
        Ok(chosen)
    }

    /// Signs out of sign-in `number` alone.
    pub fn remove(&self, number: usize) -> Result<SignIn> {
        let gone = self.change(|lists| {
            let mut there = self.sign_ins();
            let gone = there.remove(at(number, there.len(), "ChatGPT sign-in")?);
            // A second file of the same account would come back in its place.
            for slot in self.slots(lists) {
                let path = self.slot_file(&slot);
                let same = chatgpt::load_at(&path)
                    .ok()
                    .flatten()
                    .is_some_and(|auth| chatgpt_id(&auth) == gone.id);
                if same {
                    std::fs::remove_file(&path)?;
                }
            }
            lists.names.remove(&gone.id);
            let order = there.into_iter().map(|s| s.slot).collect();
            lists.order.insert(CHATGPT.into(), order);
            Ok(gone)
        })?;
        self.forget_marks(CHATGPT, &gone.id);
        Ok(gone)
    }

    /// Signs out of all of them. Whether there was one.
    pub fn remove_all(&self) -> Result<bool> {
        let mut any = false;
        for slot in self.slots(&Lists::default()) {
            match std::fs::remove_file(self.slot_file(&slot)) {
                Ok(()) => any = true,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if self.dir.join("accounts.json").exists() {
            self.change(|lists| {
                *lists = Lists::default();
                Ok(())
            })?;
        }
        Ok(any)
    }

    /// The accounts left out at `now`.
    pub fn marks(&self, now: u64) -> Marks {
        let mut marks: Marks = read_json(&self.dir.join("limits.json"));
        marks.marks.retain(|m| m.ask_again > now);
        marks
    }

    fn change_marks(&self, change: impl FnOnce(&mut Vec<Mark>)) {
        let file = self.dir.join("limits.json");
        let write = || -> Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            let _held = hold(&self.dir.join("limits.json.lock"));
            let mut marks = self.marks(now_unix());
            change(&mut marks.marks);
            write_private(&file, &serde_json::to_string(&marks).map_err(Error::other)?)
        };
        // Without it the account is asked again next time, and refused again.
        if let Err(err) = write() {
            tracing::warn!(path = %file.display(), error = %err, "limits not saved");
        }
    }

    /// Leaves an account out.
    pub fn mark(&self, mark: Mark) {
        self.change_marks(|marks| {
            marks.retain(|old| !mark.replaces(old));
            marks.push(mark);
        });
    }

    /// `account` answered for `model`: it is not left out any more.
    pub fn answered(&self, provider: &str, account: &str, model: &str) {
        let of = |m: &Mark| m.is_of(provider, account) && m.holds_for(Some(model));
        // Most often there is nothing to take away, and nothing to write.
        let all: Marks = read_json(&self.dir.join("limits.json"));
        if all.marks.iter().any(of) {
            self.change_marks(|marks| marks.retain(|m| !of(m)));
        }
    }

    /// Forgets why `account` was left out: the user has just seen to it.
    pub fn forget_marks(&self, provider: &str, account: &str) {
        let all: Marks = read_json(&self.dir.join("limits.json"));
        if all.marks.iter().any(|m| m.is_of(provider, account)) {
            self.change_marks(|marks| marks.retain(|m| !m.is_of(provider, account)));
        }
    }
}

fn save(path: &Path, auth: &ChatGptAuth) -> Result<()> {
    chatgpt::save_at(path, auth).map_err(Error::other)
}

/// The index of `number`, which counts from 1.
fn at(number: usize, len: usize, what: &str) -> Result<usize> {
    match number.checked_sub(1).filter(|i| *i < len) {
        Some(index) => Ok(index),
        None => Err(Error::new(
            ErrorKind::NotFound,
            format!("there is no {what} {number} (there are {len})"),
        )),
    }
}

fn read_json<T: Default + serde::de::DeserializeOwned>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Waits a moment for the lock at `path`. Without it the change goes on: a
/// window that hangs must not keep the user from signing in.
fn hold(path: &Path) -> Option<lockfile::LockFile> {
    for _ in 0..100 {
        match lockfile::try_acquire(path, Duration::from_secs(10)) {
            TryLock::Held(lock) => return Some(lock),
            TryLock::Busy => std::thread::sleep(Duration::from_millis(20)),
            TryLock::Unavailable => return None,
        }
    }
    None
}

// ---------------------------------------------------------------------------
// API keys
// ---------------------------------------------------------------------------

/// The variable of a provider's key `number`, from 1: `OPENAI_API_KEY`,
/// `OPENAI_2_API_KEY`, ...
pub fn key_var(env_var: &str, number: usize) -> String {
    match (number, env_var.strip_suffix("_API_KEY")) {
        (0 | 1, _) => env_var.to_string(),
        (_, Some(name)) => format!("{name}_{number}_API_KEY"),
        (_, None) => format!("{env_var}_{number}"),
    }
}

/// The keys that `env` has for a provider, the first one first.
pub fn keys(env_var: &str, env: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for number in 1..=MOST {
        let key = env(&key_var(env_var, number)).filter(|key| !key.is_empty());
        if let Some(key) = key.filter(|key| !keys.contains(key)) {
            keys.push(key);
        }
    }
    keys
}

/// The keys of a provider as this process would use them: what the shell set
/// wins over the saved file. A saved key that it hides comes after the others.
pub fn keys_now(env_var: &str) -> Vec<String> {
    keys_with(&auth::env_file().unwrap_or_default(), env_var)
}

/// The same with the env file at `path`.
fn keys_with(path: &Path, env_var: &str) -> Vec<String> {
    let saved = saved_keys(path, env_var);
    let mut now = keys(env_var, |name| {
        let set = std::env::var(name).ok().filter(|v| !v.is_empty());
        set.or_else(|| of_var(&saved, name))
    });
    for key in keys(env_var, |name| of_var(&saved, name)) {
        if !now.contains(&key) {
            now.push(key);
        }
    }
    now
}

/// Gives this process all the keys there are, each in a variable of its own,
/// once the env file was read.
pub fn settle_keys() {
    for info in auth::provider_registry() {
        let keys = keys_now(info.env_var);
        if keys.len() > 1 {
            for (at, key) in keys.iter().take(MOST).enumerate() {
                std::env::set_var(key_var(info.env_var, at + 1), key);
            }
        }
    }
}

fn of_var(saved: &[(String, String)], name: &str) -> Option<String> {
    let found = saved.iter().find(|(var, _)| var == name);
    found.map(|(_, key)| key.clone())
}

/// Keeps other windows from changing the env file at the same time.
pub(crate) fn hold_env_file(path: &Path) -> Option<lockfile::LockFile> {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    hold(Path::new(&lock))
}

/// The user has seen to `key`: nothing that was wrong with it counts any more.
pub fn forget_key(env_var: &str, key: &str) {
    let mut registry = auth::provider_registry().into_iter();
    let info = registry.find(|info| info.env_var == env_var);
    if let (Some(info), Ok(store)) = (info, Store::open()) {
        store.forget_marks(info.provider_id, &key_id(key));
    }
}

/// The lines of the env file that hold a key of this provider.
fn saved_keys(path: &Path, env_var: &str) -> Vec<(String, String)> {
    let vars: Vec<String> = (1..=MOST).map(|n| key_var(env_var, n)).collect();
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut saved = auth::parse_env_file(&text);
    saved.retain(|(var, _)| vars.contains(var));
    saved
}

/// Writes `keys` as the provider's saved keys, in this order, and sets them for
/// this process.
fn write_keys(path: &Path, env_var: &str, keys: &[String]) -> Result<()> {
    let vars: Vec<String> = (1..=MOST).map(|n| key_var(env_var, n)).collect();
    let pairs: Vec<(&str, &str)> = vars
        .iter()
        .map(String::as_str)
        .zip(keys.iter().map(String::as_str))
        .collect();
    auth::replace_keys_in_env_file(path, &vars, &pairs)?;
    for (at, var) in vars.iter().enumerate() {
        match keys.get(at) {
            Some(key) => std::env::set_var(var, key),
            None => std::env::remove_var(var),
        }
    }
    Ok(())
}

/// Takes key `number` of the list out of the saved ones, for `change` to put it
/// where it belongs, and saves them. Every saved key is kept, also one that this
/// process does not know of yet.
fn change_keys(
    path: &Path,
    env_var: &str,
    number: usize,
    what: &str,
    change: impl FnOnce(&mut Vec<String>, &str),
) -> Result<()> {
    let _held = hold_env_file(path);
    let now = keys_with(path, env_var);
    let chosen = &now[at(number, now.len(), &format!("{what} key"))?];
    let lines = saved_keys(path, env_var);
    let mut saved = keys(env_var, |name| of_var(&lines, name));
    if now.iter().any(|key| !saved.contains(key)) {
        return Err(Error::other(format!(
            "a {what} key ({env_var}) is not a saved one: it is set in your shell, or was removed \
             in another window. Change it in the shell, or start Teumi again"
        )));
    }
    saved.retain(|key| key != chosen);
    change(&mut saved, chosen);
    write_keys(path, env_var, &saved)?;
    forget_key(env_var, chosen);
    Ok(())
}

/// Saves `key` after the provider's other keys.
pub fn add_key(path: &Path, env_var: &str, key: &str) -> Result<Saved> {
    let key = key.trim();
    if key.is_empty() {
        return Err(Error::new(ErrorKind::InvalidInput, "the key is empty"));
    }
    let _held = hold_env_file(path);
    let there = keys_with(path, env_var);
    if let Some(known) = there.iter().position(|k| k == key) {
        forget_key(env_var, key);
        return Ok(Saved {
            number: known + 1,
            total: there.len(),
            renewed: true,
        });
    }
    let saved = saved_keys(path, env_var);
    let free = (1..=MOST)
        .map(|number| key_var(env_var, number))
        .find(|var| {
            let set = std::env::var(var).is_ok_and(|v| !v.is_empty());
            !set && of_var(&saved, var).is_none()
        })
        .filter(|_| there.len() < MOST)
        .ok_or_else(|| Error::other(format!("there are {MOST} keys already; remove one first")))?;
    auth::replace_keys_in_env_file(path, std::slice::from_ref(&free), &[(&free, key)])?;
    std::env::set_var(&free, key);
    let now = keys_with(path, env_var);
    Ok(Saved {
        number: now.iter().position(|k| k == key).unwrap_or(0) + 1,
        total: now.len(),
        renewed: false,
    })
}

/// Uses key `number` before all others.
pub fn make_key_first(path: &Path, env_var: &str, number: usize, what: &str) -> Result<()> {
    change_keys(path, env_var, number, what, |keys, chosen| {
        keys.insert(0, chosen.to_string())
    })
}

/// Removes key `number` alone; the ones after it move up.
pub fn remove_key(path: &Path, env_var: &str, number: usize, what: &str) -> Result<()> {
    change_keys(path, env_var, number, what, |_, _| {})
}

/// Removes all saved keys but the first, whose line the caller sees to.
pub fn remove_further_keys(path: &Path, env_var: &str) -> Result<bool> {
    let _held = hold_env_file(path);
    let more: Vec<String> = (2..=MOST).map(|n| key_var(env_var, n)).collect();
    if !saved_keys(path, env_var)
        .iter()
        .any(|(var, _)| more.contains(var))
    {
        return Ok(false);
    }
    auth::replace_keys_in_env_file(path, &more, &[])?;
    more.iter().for_each(|var| std::env::remove_var(var));
    Ok(true)
}

// ---------------------------------------------------------------------------
// What the user sees
// ---------------------------------------------------------------------------

/// Which account of each provider answered last in this process.
static SERVED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// `account` of `provider` has just answered.
pub fn served(provider: &str, account: &str) {
    let mut served = SERVED.lock().unwrap_or_else(PoisonError::into_inner);
    let served = served.get_or_insert_with(HashMap::new);
    served.insert(provider.into(), account.into());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    SignIn,
    Key,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::SignIn => "sign-in",
            Kind::Key => "key",
        }
    }
}

/// One account as a list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its place in the order, from 1.
    pub number: usize,
    pub kind: Kind,
    /// Masked.
    pub label: String,
    pub in_use: bool,
    /// Why it is left out.
    pub out: Option<Why>,
    /// `in use`, `ready`, `used up until 14:05`.
    pub state: String,
}

/// The sign-ins (`chatgpt`) or keys (any other registry id) of a provider.
pub fn rows(provider: &str) -> Vec<Row> {
    let Ok(store) = Store::open() else {
        return Vec::new();
    };
    let (kind, accounts): (Kind, Vec<(String, String)>) = if provider == CHATGPT {
        let all = store.sign_ins().into_iter();
        (Kind::SignIn, all.map(|s| (s.id, s.label)).collect())
    } else {
        let Some(info) = auth::provider_info(provider) else {
            return Vec::new();
        };
        let all = keys_now(info.env_var).into_iter();
        let shown = all.map(|k| (key_id(&k), auth::mask_key(&k)));
        (Kind::Key, shown.collect())
    };
    let served = SERVED.lock().unwrap_or_else(PoisonError::into_inner);
    let last = served.as_ref().and_then(|s| s.get(provider)).cloned();
    drop(served);
    let now = now_unix();
    rows_of(
        provider,
        kind,
        &accounts,
        &store.marks(now),
        last.as_deref(),
    )
}

fn rows_of(
    provider: &str,
    kind: Kind,
    accounts: &[(String, String)],
    marks: &Marks,
    last: Option<&str>,
) -> Vec<Row> {
    let out = |id: &str| marks.of(provider, id, None);
    let free = |id: &str| out(id).is_none();
    let in_use = accounts
        .iter()
        .find(|(id, _)| Some(id.as_str()) == last && free(id))
        .or_else(|| accounts.iter().find(|(id, _)| free(id)))
        .map(|(id, _)| id.clone());
    let clock = jiff::Zoned::now();
    let row = |(at, (id, label)): (usize, &(String, String))| {
        let mark = out(id);
        let in_use = in_use.as_ref() == Some(id);
        Row {
            number: at + 1,
            kind,
            label: label.clone(),
            in_use,
            out: mark.map(|m| m.why),
            state: match mark {
                Some(mark) => {
                    let words = mark.words(&clock);
                    let bare = |start| words.strip_prefix(start);
                    bare("is ").or(bare("was ")).unwrap_or(&words).to_string()
                }
                None if in_use => "in use".into(),
                None => "ready".into(),
            },
        }
    };
    accounts.iter().enumerate().map(row).collect()
}

/// The name of a provider in a line about its accounts.
pub fn provider_name(provider: &str) -> String {
    match provider {
        CHATGPT => "ChatGPT".into(),
        id => auth::provider_info(id).map_or_else(|| id.to_string(), |info| info.name.to_string()),
    }
}

/// The line that says that account `number` answers from here on, and why not
/// one before it: `ChatGPT: sign-in 1 is used up until 14:05, going on with
/// sign-in 2`.
pub fn moved_line(
    provider: &str,
    kind: Kind,
    number: usize,
    before: Option<(usize, &Mark)>,
) -> String {
    let (name, kind) = (provider_name(provider), kind.word());
    match before {
        Some((first, mark)) => format!(
            "{name}: {kind} {first} {}, going on with {kind} {number}",
            mark.words_now()
        ),
        None => format!("{name}: going on with {kind} {number}"),
    }
}

#[cfg(test)]
#[path = "accounts_tests.rs"]
mod tests;
