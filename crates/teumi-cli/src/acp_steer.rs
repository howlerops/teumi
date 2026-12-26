//! What an ACP client says beside a running prompt: a word that the run takes
//! up ([`STEER`]), and a question that leaves the conversation alone
//! ([`SIDE_QUESTION`]). ACP has neither, so both are extension methods.
//!
//! No word is lost: the request is answered once it is clear what became of the
//! word. One that comes too late for the run gets a run of its own, before the
//! prompt is answered; one that the model never saw goes back to the client.

use crate::acp_prompt;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use teumi_core::{Engine, SteerInbox};
use teumi_types::SideTurn;

/// The keys of the two in the capabilities' `_meta`. The methods have an `_` in
/// front, as the protocol wants it.
pub const STEER: &str = "com.howlerops.teumi/steer";
pub const SIDE_QUESTION: &str = "com.howlerops.teumi/sideQuestion";

/// What became of a word: the run has it, no prompt was running, or the prompt
/// ended before it was sure that the run had it.
pub const DELIVERED: &str = "delivered";
pub const IDLE: &str = "idle";
pub const DROPPED: &str = "dropped";

/// The words that came while a prompt runs.
#[derive(Default)]
pub struct Words {
    inbox: Arc<SteerInbox>,
    /// The request of each word without an answer, oldest first. The last ones
    /// are those of the inbox.
    open: VecDeque<Option<Value>>,
    /// The first of them is what a run was started with ([`Self::missed`]) that
    /// has shown nothing yet: it may still fail with the word unsaved.
    starts: bool,
}

impl Words {
    /// The run of `engine` takes up what comes.
    pub fn reach(&self, engine: &mut Engine) {
        engine.config.steer = Some(Arc::clone(&self.inbox));
    }

    pub fn add(&mut self, request: Option<Value>, word: String) {
        self.open.push_back(request);
        self.inbox.push(word);
    }

    pub fn waiting(&self) -> bool {
        !self.open.is_empty()
    }

    /// The requests whose word the run has taken up.
    pub fn taken(&mut self) -> Vec<Option<Value>> {
        if self.starts {
            return Vec::new();
        }
        let taken = self.open.len().saturating_sub(self.inbox.len());
        self.open.drain(..taken).collect()
    }

    /// The run shows signs of life, or has ended well: it saved the word that
    /// it was started with first.
    pub fn started(&mut self) {
        self.starts = false;
    }

    /// Whether the run was started with a word and got nowhere.
    pub fn unstarted(&self) -> bool {
        self.starts
    }

    /// The oldest word that the run ended without. The next run takes up those
    /// behind it.
    pub fn missed(&mut self) -> Option<String> {
        let mut words = self.inbox.drain().into_iter();
        let first = words.next();
        self.starts = first.is_some();
        words.for_each(|word| self.inbox.push(word));
        first
    }

    /// The requests whose word nobody takes up any more.
    pub fn drop_rest(&mut self) -> Vec<Option<Value>> {
        self.starts = false;
        self.inbox.drain();
        self.open.drain(..).collect()
    }
}

/// The word of a request. What a run takes up in its middle is words alone, and
/// must not turn into something else when it comes a moment later.
pub fn word(params: &Value) -> Result<String, String> {
    let (word, pictures) = acp_prompt::read(params)?;
    if !pictures.is_empty() {
        return Err("a picture has to come with a prompt of its own".into());
    }
    if teumi_core::team::parse_command(&word).is_some() {
        return Err("/team has to be a prompt of its own".into());
    }
    Ok(word)
}

/// The question of a request, and what was asked and answered on the side
/// before.
pub fn question(params: &Value) -> Result<(String, Vec<SideTurn>), String> {
    let question = params["question"].as_str().unwrap_or("").trim();
    if question.is_empty() {
        return Err("no question".into());
    }
    let earlier = match &params["earlier"] {
        Value::Null => Vec::new(),
        earlier => serde_json::from_value(earlier.clone())
            .map_err(|_| "`earlier` is a list of {question, answer}".to_string())?,
    };
    Ok((question.to_string(), earlier))
}

pub fn outcome(outcome: &str) -> Value {
    json!({"outcome": outcome})
}
