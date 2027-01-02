//! Several sign-ins or API keys for one provider, used in the user's order.
//!
//! [`AccountsProvider`] stands where a [`RetryingProvider`] stands for a
//! provider with one account. It asks the first account that can be used, and
//! goes on to the next when that one is refused for a reason of its own:
//!
//! - its usage limit is reached, for longer than a wait would take;
//! - its sign-in or key is not accepted (after a refresh was tried);
//! - it has no right to the model.
//!
//! A short rate limit is waited out as before, and only then another account is
//! asked: a move costs the whole prompt cache. A server that fails, or cannot
//! be reached, is the same for every account, so nothing moves.
//!
//! Once an account answers, its run stays with it. The first one is asked again
//! with the user's next message, or when the history was summed up: then little
//! or nothing is lost from the cache. What was refused is kept for all windows
//! in `teumi_core::accounts`.

use crate::factory::{provider_from_config, provider_from_env_with};
use crate::openai_responses::NOT_RENEWED;
use crate::retry::{
    http_status, retry_after, retry_after_tag, retry_reason, tokio_sleep, DelayFn, RetryingProvider,
};
use crate::OpenAiResponsesProvider;
use async_trait::async_trait;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use teumi_core::accounts::{self, Kind, Mark, Marks, Store, Why, CHATGPT};
use teumi_core::{
    Error, ModelProvider, Result, StreamDelta, TurnRequest, TurnResponse, RETRY_AFTER_TAG,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// A limit that ends within this is waited out (the longest single wait of
/// [`crate::retry`]).
const WAITED_OUT_SECS: u64 = crate::retry::RETRY_AFTER_CAP.as_secs();

/// With no account left to go to, a limit is waited for this long at the most.
const LAST_WAITS_SECS: u64 = 300;

/// How many conversations are remembered with the account that answers them.
const TALKS: usize = 512;

/// Build a provider with all its accounts, its failed requests asked again.
pub fn build(
    provider_id: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Arc<dyn ModelProvider>> {
    let first = provider_from_env_with(provider_id, &env)?;
    if provider_id == CHATGPT {
        if let Ok(store) = Store::open() {
            return Ok(Arc::new(AccountsProvider::of_sign_ins(store, first)));
        }
    }
    Ok(with_keys(provider_id, first, env))
}

/// `first`, built for the provider's own key, and the further keys of `env`
/// behind it.
pub fn with_keys(
    provider_id: &str,
    first: Arc<dyn ModelProvider>,
    env: impl Fn(&str) -> Option<String>,
) -> Arc<dyn ModelProvider> {
    let alone = |first| Arc::new(RetryingProvider::new(first));
    // Both speak to OpenAI with the same keys.
    let registered = match provider_id {
        "openai-responses" => "openai-compat",
        id => id,
    };
    let Some(info) = teumi_core::auth::provider_info(registered) else {
        return alone(first);
    };
    let keys = accounts::keys(info.env_var, &env);
    let own = env(info.env_var).filter(|key| !key.is_empty());
    let (Some(own), true, Ok(store)) = (own, keys.len() > 1, Store::open()) else {
        return alone(first);
    };
    let mut slots = Vec::new();
    for key in keys {
        let provider = if key == own {
            Ok(Arc::clone(&first))
        } else {
            provider_from_config(provider_id, |name| match name == info.env_var {
                true => Some(key.clone()),
                false => env(name),
            })
        };
        match provider {
            Ok(provider) => slots.push(Slot {
                id: accounts::key_id(&key),
                provider,
            }),
            Err(err) => tracing::warn!(provider_id, error = %err, "a further key is left out"),
        }
    }
    let first = Slot {
        id: accounts::key_id(&own),
        provider: first,
    };
    let source = Source::Keys(slots);
    Arc::new(AccountsProvider::new(
        info.provider_id,
        Kind::Key,
        store,
        first,
        source,
    ))
}

#[derive(Clone)]
struct Slot {
    /// The account, as `teumi_core::accounts` names it.
    id: String,
    provider: Arc<dyn ModelProvider>,
}

enum Source {
    Keys(Vec<Slot>),
    /// Read from disk for each request, so that every window knows of a new one
    /// and of a new order at once.
    SignIns(Mutex<HashMap<String, Arc<OpenAiResponsesProvider>>>),
}

pub struct AccountsProvider {
    /// What `teumi_core::accounts` calls the provider.
    name: &'static str,
    kind: Kind,
    store: Store,
    source: Source,
    /// The provider as it is built for one account, and its account's id.
    first: Slot,
    /// There was more than one account at some time.
    several: AtomicBool,
    /// The account that answers each conversation.
    talks: Mutex<HashMap<u64, String>>,
    /// What was logged last, for the runs that nobody watches.
    seen: Mutex<teumi_core::AccountSeen>,
    delay: DelayFn,
}

/// Why an account was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Refusal {
    why: Why,
    /// How long it lasts, where the provider said so.
    secs: Option<u64>,
    /// No wait would help.
    at_once: bool,
}

/// Whether `err` is about the account that asked, and not about the request or
/// the service.
fn refusal(err: &Error) -> Option<Refusal> {
    let Error::Provider { message, .. } = err else {
        return None;
    };
    let low = message.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| low.contains(word));
    // Anthropic says this one with a 400.
    let no_money = says(&[
        "credit balance",
        "insufficient balance",
        "insufficient_quota",
    ]);
    let used_up = no_money || says(&["usage limit", "usage_limit", "quota"]);
    // `The model X is not supported`, and not `X is not supported with this
    // model`, which is about the request.
    let no_model = low.contains("model_not_found")
        || low.match_indices("model").any(|(at, _)| {
            let after: String = low[at..].chars().take(80).collect();
            [
                "is not supported",
                "is not available",
                "not exist",
                "not have access",
                "not found",
            ]
            .iter()
            .any(|words| after.contains(words))
        });
    if message.starts_with(NOT_RENEWED) {
        return Some(Refusal {
            why: Why::NotRenewed,
            secs: None,
            at_once: true,
        });
    }
    let why = match http_status(message) {
        Some(401) => Why::SignIn,
        Some(402 | 429) => Why::UsedUp,
        Some(400 | 403) if used_up => Why::UsedUp,
        Some(403) => Why::NotAllowed,
        Some(400 | 404) if no_model => Why::NotAllowed,
        // A limit can also end a stream that had begun, and has no status then.
        None if used_up || says(&["rate limit reached", "rate_limit_exceeded"]) => Why::UsedUp,
        None if says(&["not signed in", "invalid_grant"]) => Why::SignIn,
        _ => return None,
    };
    let secs = match why {
        Why::UsedUp => retry_after(err)
            .map(|wait| wait.as_secs())
            .or_else(|| wait_in_words(&low)),
        _ => None,
    };
    let at_once = match secs {
        Some(secs) => secs > WAITED_OUT_SECS,
        None => why != Why::UsedUp || used_up || http_status(message) == Some(402),
    };
    Some(Refusal { why, secs, at_once })
}

/// The seconds in `please try again in 6m0.5s`, rounded up. `text` is in lower
/// case.
fn wait_in_words(text: &str) -> Option<u64> {
    const UNITS: [(&str, f64); 5] = [
        ("ms", 0.001),
        ("s", 1.0),
        ("m", 60.0),
        ("h", 3600.0),
        ("d", 86_400.0),
    ];
    let mut rest = ["try again in ", "retry in "]
        .iter()
        .find_map(|lead| text.split_once(lead))?
        .1;
    let mut total = None;
    loop {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let unit = rest[digits..].trim_start();
        let found = UNITS.iter().find(|(word, _)| unit.starts_with(word));
        let (Ok(number), Some((word, each))) = (rest[..digits].parse::<f64>(), found) else {
            return total.map(|secs: f64| secs.ceil() as u64);
        };
        total = Some(total.unwrap_or(0.0) + number * each);
        rest = &unit[word.len()..];
    }
}

/// A refusal that no wait would help with, while another account can be asked.
fn move_on(err: &Error) -> bool {
    refusal(err).is_some_and(|refused| refused.at_once)
}

/// The same with no other account: a limit that ends soon is still waited for.
fn give_up(err: &Error) -> bool {
    let long = |secs| secs > LAST_WAITS_SECS;
    refusal(err).is_some_and(|refused| {
        refused.at_once && refused.secs.is_none_or(long) && refused.why != Why::NotRenewed
    })
}

/// What tells one conversation from another.
fn talk_of(req: &TurnRequest) -> u64 {
    let mut hasher = DefaultHasher::new();
    let first = req.messages.first().map(|first| first.content.as_str());
    first.hash(&mut hasher);
    hasher.finish()
}

impl AccountsProvider {
    fn new(name: &'static str, kind: Kind, store: Store, first: Slot, source: Source) -> Self {
        Self {
            name,
            kind,
            store,
            source,
            first,
            several: AtomicBool::new(false),
            talks: Mutex::default(),
            seen: Mutex::default(),
            delay: tokio_sleep(),
        }
    }

    /// The ChatGPT sign-ins of `store`; `first` was built for the first one.
    pub fn of_sign_ins(store: Store, first: Arc<dyn ModelProvider>) -> Self {
        let id = store.sign_ins().into_iter().next().map(|s| s.id);
        let first = Slot {
            id: id.unwrap_or_default(),
            provider: first,
        };
        let source = Source::SignIns(Mutex::default());
        Self::new(CHATGPT, Kind::SignIn, store, first, source)
    }

    /// The accounts there are now, the first one first. Empty when there is
    /// only the one this provider was built for.
    fn slots(&self) -> Vec<Slot> {
        let built = match &self.source {
            // A Claude subscription signed in to since goes before every key,
            // and no key is a backup for it.
            Source::Keys(_)
                if self.name == "anthropic" && teumi_core::auth::oauth_signed_in(self.name) =>
            {
                return Vec::new()
            }
            Source::Keys(slots) => return slots.clone(),
            Source::SignIns(built) => built,
        };
        let there = self.store.sign_ins();
        // The one that is left can be another than the one it was built for.
        if there.len() > 1 || there.first().is_some_and(|s| s.id != self.first.id) {
            self.several.store(true, Ordering::Relaxed);
        } else if !self.several.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let mut built = built.lock().unwrap_or_else(PoisonError::into_inner);
        built.retain(|id, _| there.iter().any(|s| s.id == *id));
        let mut slots = Vec::new();
        for sign_in in there {
            // Another window, or the user, can have put new tokens there.
            let known = built
                .get(&sign_in.id)
                .filter(|p| p.holds(&sign_in.auth.access_token));
            let provider = match known {
                Some(known) => Arc::clone(known),
                None => match OpenAiResponsesProvider::from_sign_in(sign_in.path, sign_in.auth) {
                    Ok(provider) => Arc::new(provider),
                    Err(err) => {
                        tracing::warn!(error = %err, "a ChatGPT sign-in is left out");
                        continue;
                    }
                },
            };
            built.insert(sign_in.id.clone(), Arc::clone(&provider));
            slots.push(Slot {
                id: sign_in.id,
                provider,
            });
        }
        slots
    }

    fn left_out<'a>(&self, marks: &'a Marks, slot: &Slot, model: &str) -> Option<&'a Mark> {
        marks.of(self.name, &slot.id, Some(model))
    }

    /// The account to ask next: one that is not left out and not among
    /// `asked`. A run that goes on stays with the one it has.
    fn next(
        &self,
        slots: &[Slot],
        marks: &Marks,
        asked: &[usize],
        req: &TurnRequest,
    ) -> Option<usize> {
        let mut free = (0..slots.len())
            .filter(|at| !asked.contains(at))
            .filter(|at| self.left_out(marks, &slots[*at], &req.model).is_none())
            .peekable();
        if free.peek().is_none() && asked.is_empty() {
            // All are left out: the one that is let in again first works, or
            // tells the user what is wrong.
            return (0..slots.len()).min_by_key(|at| {
                let mark = self.left_out(marks, &slots[*at], &req.model);
                mark.map(|m| (m.why != Why::UsedUp, m.until.unwrap_or(m.ask_again)))
            });
        }
        let first = free.peek().copied();
        let goes_on = req.place.as_ref().is_none_or(|place| place.turns > 0);
        let talks = self.talks.lock().unwrap_or_else(PoisonError::into_inner);
        let stays = talks.get(&talk_of(req)).filter(|_| goes_on);
        free.find(|at| Some(&slots[*at].id) == stays).or(first)
    }

    /// Says which account is asked, for whoever shows the run.
    fn asks(&self, slots: &[Slot], at: usize, marks: &Marks, model: &str) -> StreamDelta {
        let before = (0..at).find_map(|n| Some((n + 1, self.left_out(marks, &slots[n], model)?)));
        StreamDelta::Account {
            provider: self.name.into(),
            account: slots[at].id.clone(),
            first: at == 0,
            line: accounts::moved_line(self.name, self.kind, at + 1, before),
        }
    }

    async fn run(
        &self,
        req: Arc<TurnRequest>,
        tx: Option<UnboundedSender<StreamDelta>>,
    ) -> Result<TurnResponse> {
        let slots = self.slots();
        if slots.len() < 2 {
            let only = self.patient(slots.first().unwrap_or(&self.first), None);
            return match tx {
                Some(tx) => only.turn_streaming(req, tx).await,
                None => only.turn(req).await,
            };
        }
        let mut asked: Vec<usize> = Vec::new();
        let mut told: Option<(Error, Refusal)> = None;
        loop {
            let marks = self.store.marks(accounts::now_unix());
            let Some(at) = self.next(&slots, &marks, &asked, &req) else {
                break;
            };
            let slot = &slots[at];
            asked.push(at);
            let more = self.next(&slots, &marks, &asked, &req).is_some();
            let provider = self.patient(slot, Some(if more { move_on } else { give_up }));
            let asks = self.asks(&slots, at, &marks, &req.model);
            let (answer, shown) = match &tx {
                Some(tx) => {
                    if let Err(unheard) = tx.send(asks) {
                        self.log_move(&unheard.0);
                    }
                    watched(&provider, Arc::clone(&req), tx).await
                }
                None => {
                    self.log_move(&asks);
                    (provider.turn(Arc::clone(&req)).await, false)
                }
            };
            let err = match answer {
                Ok(answer) => {
                    self.store.answered(self.name, &slot.id, &req.model);
                    accounts::served(self.name, &slot.id);
                    self.remember(&req, &slot.id);
                    return Ok(answer);
                }
                Err(err) => err,
            };
            let Some(refused) = refusal(&err) else {
                return Err(err);
            };
            tracing::info!(provider = self.name, account = at + 1, error = %err, "account refused");
            let (why, now) = (refused.why, accounts::now_unix());
            self.store.mark(Mark::new(
                self.name,
                &slot.id,
                &req.model,
                why,
                refused.secs,
                now,
            ));
            if let (true, Some(tx)) = (shown && more, &tx) {
                // Part of an answer was shown, and it starts over.
                let _ = tx.send(StreamDelta::Retrying {
                    retry: 1,
                    wait_ms: 0,
                    reason: retry_reason(&err),
                });
            }
            // A limit says more than a sign-in that is out as well.
            let rank = |r: &Refusal| (r.why != Why::UsedUp, r.secs.unwrap_or(u64::MAX));
            if told
                .as_ref()
                .is_none_or(|(_, old)| rank(&refused) < rank(old))
            {
                told = Some((err, refused));
            }
        }
        match told {
            Some((err, refused)) if refused.why == Why::UsedUp => {
                Err(self.with_soonest_end(err, &slots, &req.model))
            }
            Some((err, _)) => Err(self.one_comes_back(&slots, &req.model).unwrap_or(err)),
            // `next` names one as long as none was asked.
            None => Err(Error::Other(anyhow::anyhow!("no account to ask"))),
        }
    }

    /// `err` with the time the first of all accounts is let in again, which is
    /// what "go on when the limit ends" waits for.
    fn with_soonest_end(&self, err: Error, slots: &[Slot], model: &str) -> Error {
        let now = accounts::now_unix();
        let marks = self.store.marks(now);
        let ends = |slot: &Slot| self.left_out(&marks, slot, model)?.until;
        match (err, slots.iter().filter_map(ends).min()) {
            (Error::Provider { provider, message }, Some(until)) => {
                let text = message.split(RETRY_AFTER_TAG).next().unwrap_or_default();
                let wait = retry_after_tag(until.saturating_sub(now));
                Error::Provider {
                    provider,
                    message: format!("{text} (all {} {}s){wait}", slots.len(), self.kind.word()),
                }
            }
            (err, _) => err,
        }
    }

    /// Every account that was asked was refused for good, but one that is used up
    /// comes back: the error that says so, and when.
    fn one_comes_back(&self, slots: &[Slot], model: &str) -> Option<Error> {
        let now = accounts::now_unix();
        let marks = self.store.marks(now);
        let out = |slot| self.left_out(&marks, slot, model);
        let soonest = slots.iter().filter_map(|slot| out(slot)?.until).min()?;
        let kind = self.kind.word();
        let each = slots.iter().enumerate();
        let each =
            each.filter_map(|(at, s)| Some(format!("{kind} {} {}", at + 1, out(s)?.words_now())));
        let message = format!(
            "HTTP 429 Too Many Requests: usage limit: {}{}",
            each.collect::<Vec<_>>().join(", "),
            retry_after_tag(soonest.saturating_sub(now))
        );
        Some(Error::Provider {
            provider: self.first.provider.id().to_string(),
            message,
        })
    }

    fn patient(&self, slot: &Slot, leaves: Option<fn(&Error) -> bool>) -> RetryingProvider {
        RetryingProvider::new(Arc::clone(&slot.provider))
            .with_delay_fn(Arc::clone(&self.delay))
            .leaving(leaves)
    }

    /// For a run that nobody watches: a one-off job shows its log.
    fn log_move(&self, asks: &StreamDelta) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(line) = seen.line(asks) {
            tracing::warn!("{line}");
        }
    }

    fn remember(&self, req: &TurnRequest, account: &str) {
        let mut talks = self.talks.lock().unwrap_or_else(PoisonError::into_inner);
        // One that is forgotten goes by the order again, which is no harm.
        if talks.len() >= TALKS {
            talks.clear();
        }
        talks.insert(talk_of(req), account.to_string());
    }
}

/// One streamed turn, and whether part of its answer stands on the screen.
async fn watched(
    provider: &RetryingProvider,
    req: Arc<TurnRequest>,
    tx: &UnboundedSender<StreamDelta>,
) -> (Result<TurnResponse>, bool) {
    let (inner, mut deltas) = unbounded_channel();
    let mut shown = false;
    let mut pass = |delta: StreamDelta| {
        shown = !matches!(delta, StreamDelta::Retrying { .. });
        let _ = tx.send(delta);
    };
    let turn = provider.turn_streaming(req, inner);
    tokio::pin!(turn);
    let answer = loop {
        tokio::select! {
            biased;
            Some(delta) = deltas.recv() => pass(delta),
            answer = &mut turn => break answer,
        }
    };
    while let Ok(delta) = deltas.try_recv() {
        pass(delta);
    }
    (answer, shown)
}

#[async_trait]
impl ModelProvider for AccountsProvider {
    fn id(&self) -> &str {
        self.first.provider.id()
    }

    async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
        self.run(req, None).await
    }

    async fn turn_streaming(
        &self,
        req: Arc<TurnRequest>,
        tx: UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        self.run(req, Some(tx)).await
    }
}

#[cfg(test)]
#[path = "accounts_tests.rs"]
mod tests;
