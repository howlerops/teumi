//! A session's secrets (`/secret`): values a user gives the agent to use
//! without showing them to it.
//!
//! A value lives in this process only, never in a file. The shell commands
//! of the session get it as an environment variable; everything on its way
//! to a model, to the session log or to a client has it replaced by
//! [`marker`]. The two decorators here ([`SessionSecrets::guard`]) sit
//! around the providers and the store, so no path to either can forget.
//!
//! What this cannot do: a command may send or store the value wherever it
//! likes, and a value it prints in some other shape (reversed, encoded) is
//! not recognized. It keeps honest work from leaking, not a hostile command.

use crate::{
    Engine, ModelProvider, Result, SessionEvent, SessionId, SessionMeta, SessionStore, StreamDelta,
    TurnRequest, TurnResponse,
};
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::sync::{Arc, RwLock};

/// The shortest value taken. A shorter one also occurs in ordinary text,
/// which would be riddled with markers that spell it out.
pub const MIN_CHARS: usize = 8;
/// The shortest line of a value of several lines (a key file) that is
/// hidden where it stands alone.
const MIN_LINE_CHARS: usize = 20;

struct Secret {
    name: String,
    value: String,
    /// Every spelling that is replaced, the longest first.
    spellings: Vec<String>,
    /// Commands do not get it any more; it is hidden as before.
    left: bool,
}

/// The secrets of one session, shared by its sub-agents. Clones are handles
/// on the same list.
#[derive(Clone, Default)]
pub struct SessionSecrets(Arc<RwLock<Vec<Secret>>>);

/// Names only: a config that is printed must not print them.
impl std::fmt::Debug for SessionSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SessionSecrets")
            .field(&self.names())
            .finish()
    }
}

/// What stands where the value of the secret `name` was.
pub fn marker(name: &str) -> String {
    format!("[secret {name}]")
}

impl SessionSecrets {
    /// Add a secret, or give one a new value.
    pub fn set(&self, name: &str, value: &str) -> std::result::Result<(), String> {
        if let Some(problem) = teumi_types::secret::name_problem(name) {
            return Err(problem);
        }
        // Pasted with its line end; no token has one.
        let value = value.trim_end_matches(['\n', '\r']);
        if value.contains('\0') {
            return Err("a secret cannot hold a zero byte".into());
        }
        if value.trim().chars().count() < MIN_CHARS {
            return Err(format!(
                "a secret needs at least {MIN_CHARS} characters: a shorter one cannot be told \
                 from ordinary text, so it could not be hidden"
            ));
        }
        let mut list = self.0.write().unwrap_or_else(|e| e.into_inner());
        list.retain(|s| s.name != name);
        list.push(Secret {
            name: name.to_string(),
            value: value.to_string(),
            spellings: spellings(value),
            left: false,
        });
        Ok(())
    }

    /// Forget a secret; whether there was one.
    pub fn remove(&self, name: &str) -> bool {
        let mut list = self.0.write().unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|s| s.name != name);
        list.len() < before
    }

    /// The names, in the order they were added.
    pub fn names(&self) -> Vec<String> {
        let list = self.list();
        let given = list.iter().filter(|s| !s.left);
        given.map(|s| s.name.clone()).collect()
    }

    /// The session went to another project: its commands there get none of the
    /// secrets, which stay hidden all the same. Returns their names.
    pub fn leave_behind(&self) -> Vec<String> {
        let names = self.names();
        let mut list = self.0.write().unwrap_or_else(|e| e.into_inner());
        list.iter_mut().for_each(|s| s.left = true);
        names
    }

    pub fn is_empty(&self) -> bool {
        self.list().is_empty()
    }

    /// The variables a shell command of this session gets.
    pub fn env(&self) -> Vec<(String, String)> {
        self.list()
            .iter()
            .filter(|s| !s.left)
            .map(|s| (s.name.clone(), s.value.clone()))
            .collect()
    }

    /// `text` with every value replaced by its marker; `None` when it holds
    /// none.
    pub fn clean_text(&self, text: &str) -> Option<String> {
        let list = self.list();
        let mut found: Vec<(&str, &str)> = list
            .iter()
            .flat_map(|s| s.spellings.iter().map(|v| (v.as_str(), s.name.as_str())))
            .filter(|(value, _)| text.contains(value))
            .collect();
        if found.is_empty() {
            return None;
        }
        // One value may lie within another: the longer one goes first.
        found.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        let mut text = text.to_string();
        for (value, name) in found {
            text = text.replace(value, &marker(name));
        }
        Some(text)
    }

    /// Clean every string in `value`; whether one changed.
    pub fn clean_value(&self, value: &mut Value) -> bool {
        match value {
            Value::String(text) => match self.clean_text(text) {
                Some(clean) => {
                    *text = clean;
                    true
                }
                None => false,
            },
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |any, item| self.clean_value(item) | any),
            Value::Object(map) => map
                .values_mut()
                .fold(false, |any, item| self.clean_value(item) | any),
            _ => false,
        }
    }

    /// A copy of `value` without the secrets; `None` when it holds none.
    pub fn clean<T: Serialize + DeserializeOwned>(&self, value: &T) -> Option<T> {
        if self.is_empty() {
            return None;
        }
        let mut json = serde_json::to_value(value).ok()?;
        if !self.clean_value(&mut json) {
            return None;
        }
        serde_json::from_value(json).ok()
    }

    /// `event` as the log may hold it. The copy of a file that a rewind puts
    /// back stays whole: a marker written into the user's file would destroy
    /// what stands there, and the file holds the value anyway.
    pub fn clean_event(&self, event: &SessionEvent) -> Option<SessionEvent> {
        match event {
            SessionEvent::Checkpoint { .. } => None,
            _ => self.clean(event),
        }
    }

    /// The secret whose marker stands in `args`: a call built from hidden
    /// text, which would put the marker where the value belongs.
    pub fn marker_in(&self, args: &Value) -> Option<String> {
        fn holds(value: &Value, marker: &str) -> bool {
            match value {
                Value::String(text) => text.contains(marker),
                Value::Array(items) => items.iter().any(|v| holds(v, marker)),
                Value::Object(map) => map.values().any(|v| holds(v, marker)),
                _ => false,
            }
        }
        self.names()
            .into_iter()
            .find(|name| holds(args, &marker(name)))
    }

    /// What the system prompt says about them ("" when there are none).
    pub fn section(&self) -> String {
        let names = self.names();
        if names.is_empty() {
            return String::new();
        }
        let list = names
            .iter()
            .map(|n| format!("${n}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "\n\n## Secrets\nThe user set these for you to use in `bash`, as environment \
             variables: {list}. You never see a value: wherever one appears you read \
             `{}` instead. Refer to the variable, never write the marker into a command \
             or a file, and never try to print or encode a value.",
            marker(&names[0])
        )
    }

    /// Put `engine`'s providers and store behind these secrets, so that
    /// whatever it sends or saves is clean.
    pub fn guard(&self, engine: &mut Engine) {
        engine.config.secrets = self.clone();
        for provider in engine.providers.values_mut() {
            *provider = self.guard_provider(Arc::clone(provider));
        }
        engine.store = self.guard_store(Arc::clone(&engine.store));
    }

    pub fn guard_store(&self, inner: Arc<dyn SessionStore>) -> Arc<dyn SessionStore> {
        Arc::new(CleanStore {
            inner,
            secrets: self.clone(),
        })
    }

    pub fn guard_provider(&self, inner: Arc<dyn ModelProvider>) -> Arc<dyn ModelProvider> {
        Arc::new(CleanProvider {
            inner,
            secrets: self.clone(),
        })
    }

    fn list(&self) -> std::sync::RwLockReadGuard<'_, Vec<Secret>> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// The value as it may appear: as it is, inside JSON, inside a URL, and the
/// long lines of one that has several.
fn spellings(value: &str) -> Vec<String> {
    let mut all = vec![value.to_string()];
    if let Ok(json) = serde_json::to_string(value) {
        all.push(json[1..json.len() - 1].to_string());
    }
    all.push(value.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
        out
    }));
    if value.contains('\n') {
        all.extend(
            value
                .lines()
                .map(str::trim)
                .filter(|line| line.chars().count() >= MIN_LINE_CHARS && !line.starts_with("-----"))
                .map(String::from),
        );
    }
    all.sort_by_key(|v| std::cmp::Reverse(v.len()));
    all.dedup();
    all
}

struct CleanProvider {
    inner: Arc<dyn ModelProvider>,
    secrets: SessionSecrets,
}

impl CleanProvider {
    fn clean(&self, req: Arc<TurnRequest>) -> Arc<TurnRequest> {
        if self.secrets.is_empty() {
            return req;
        }
        let mut req = Arc::unwrap_or_clone(req);
        if let Some(system) = self.secrets.clean_text(&req.system) {
            req.system = system;
        }
        for message in &mut req.messages {
            if let Some(content) = self.secrets.clean_text(&message.content) {
                message.content = content;
            }
            for call in &mut message.tool_calls {
                self.secrets.clean_value(&mut call.arguments);
            }
            // `provider_blocks` are signed by the provider and only ever
            // repeat to it what it said itself.
        }
        if let Some(place) = &mut req.place {
            if let Some(prompt) = self.secrets.clean_text(&place.prompt) {
                place.prompt = prompt.into();
            }
        }
        Arc::new(req)
    }
}

#[async_trait]
impl ModelProvider for CleanProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
        self.inner.turn(self.clean(req)).await
    }

    async fn turn_streaming(
        &self,
        req: Arc<TurnRequest>,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        self.inner.turn_streaming(self.clean(req), tx).await
    }
}

struct CleanStore {
    inner: Arc<dyn SessionStore>,
    secrets: SessionSecrets,
}

#[async_trait]
impl SessionStore for CleanStore {
    async fn create_session(&self, title: &str) -> Result<SessionMeta> {
        let clean = self.secrets.clean_text(title);
        self.inner
            .create_session(clean.as_deref().unwrap_or(title))
            .await
    }

    async fn create_session_as(&self, id: SessionId, title: &str) -> Result<SessionMeta> {
        let clean = self.secrets.clean_text(title);
        let title = clean.as_deref().unwrap_or(title);
        self.inner.create_session_as(id, title).await
    }

    fn keep_texts(
        &self,
        id: SessionId,
        texts: &[(String, String)],
    ) -> Result<Option<std::path::PathBuf>> {
        let clean = |text: &String| {
            self.secrets
                .clean_text(text)
                .unwrap_or_else(|| text.clone())
        };
        let texts: Vec<(String, String)> = texts
            .iter()
            .map(|(name, text)| (name.clone(), clean(text)))
            .collect();
        self.inner.keep_texts(id, &texts)
    }

    async fn append(&self, id: SessionId, event: &SessionEvent) -> Result<()> {
        let clean = self.secrets.clean_event(event);
        self.inner.append(id, clean.as_ref().unwrap_or(event)).await
    }

    async fn append_batch(&self, id: SessionId, events: &[SessionEvent]) -> Result<()> {
        if self.secrets.is_empty() {
            return self.inner.append_batch(id, events).await;
        }
        let clean: Vec<SessionEvent> = events
            .iter()
            .map(|e| self.secrets.clean_event(e).unwrap_or_else(|| e.clone()))
            .collect();
        self.inner.append_batch(id, &clean).await
    }

    async fn load(&self, id: SessionId) -> Result<Vec<SessionEvent>> {
        self.inner.load(id).await
    }

    async fn load_snapshot_locked(
        &self,
        id: SessionId,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, Vec<SessionEvent>)> {
        self.inner.load_snapshot_locked(id).await
    }

    async fn list(&self) -> Result<Vec<SessionMeta>> {
        self.inner.list().await
    }

    async fn delete(&self, id: SessionId) -> Result<bool> {
        self.inner.delete(id).await
    }

    async fn update_meta(
        &self,
        id: SessionId,
        title: Option<String>,
        pinned: Option<bool>,
    ) -> Result<SessionMeta> {
        let title = title.map(|t| self.secrets.clean_text(&t).unwrap_or(t));
        self.inner.update_meta(id, title, pinned).await
    }

    async fn set_agent_of(&self, id: SessionId, lead: SessionId) -> Result<()> {
        self.inner.set_agent_of(id, lead).await
    }

    async fn take_over(&self, id: SessionId) -> Result<()> {
        self.inner.take_over(id).await
    }

    async fn event_count(&self, id: SessionId) -> Result<u64> {
        self.inner.event_count(id).await
    }

    async fn fork_at(&self, from: SessionId, turn: Option<u32>) -> Result<SessionId> {
        self.inner.fork_at(from, turn).await
    }

    fn saved_folder(&self, id: SessionId) -> Option<crate::folder::SessionFolder> {
        self.inner.saved_folder(id)
    }

    fn save_folder(&self, id: SessionId, folder: crate::folder::SessionFolder) -> Result<()> {
        self.inner.save_folder(id, folder)
    }

    fn saved_goal(&self, id: SessionId) -> Option<String> {
        self.inner.saved_goal(id)
    }

    fn save_goal(&self, id: SessionId, goal: Option<String>) -> Result<()> {
        let goal = goal.map(|text| self.secrets.clean_text(&text).unwrap_or(text));
        self.inner.save_goal(id, goal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider};
    use crate::{Message, ToolCall};
    use serde_json::json;

    const VALUE: &str = "hunter2-hunter2&co";

    fn one() -> SessionSecrets {
        let secrets = SessionSecrets::default();
        secrets.set("DEPLOY_TOKEN", VALUE).unwrap();
        secrets
    }

    #[test]
    fn a_value_is_hidden_in_every_spelling_and_never_printed() {
        let secrets = one();
        secrets
            .set("LONGER", &format!("{VALUE}-and \"more\""))
            .unwrap();
        for (text, want) in [
            (format!("a {VALUE} b"), "a [secret DEPLOY_TOKEN] b"),
            (
                "?t=hunter2-hunter2%26co".to_string(),
                "?t=[secret DEPLOY_TOKEN]",
            ),
            (
                format!("{VALUE}-and \"more\" {VALUE}"),
                "[secret LONGER] [secret DEPLOY_TOKEN]",
            ),
            (
                format!("{{\"k\":\"{VALUE}-and \\\"more\\\"\"}}"),
                "{\"k\":\"[secret LONGER]\"}",
            ),
        ] {
            assert_eq!(secrets.clean_text(&text).as_deref(), Some(want), "{text}");
        }
        assert_eq!(secrets.clean_text("nothing here"), None);
        assert_eq!(
            format!("{secrets:?}"),
            r#"SessionSecrets(["DEPLOY_TOKEN", "LONGER"])"#
        );
    }

    #[test]
    fn a_key_file_is_hidden_line_by_line_too() {
        let secrets = SessionSecrets::default();
        let line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
        secrets
            .set("KEY", &format!("-----BEGIN KEY-----\n{line}\nab==\n"))
            .unwrap();
        assert_eq!(
            secrets.clean_text(&format!("  {line}\nab==")).as_deref(),
            Some("  [secret KEY]\nab==")
        );
        assert_eq!(secrets.clean_text("-----BEGIN KEY-----"), None);
    }

    #[test]
    fn what_cannot_be_hidden_or_named_is_refused() {
        let secrets = SessionSecrets::default();
        assert!(secrets.set("PIN", "1234").unwrap_err().contains("at least"));
        assert!(secrets.set("PATH", VALUE).is_err());
        assert!(secrets.is_empty() && secrets.section().is_empty());
        secrets.set("T", &format!("{VALUE}\n")).unwrap();
        assert_eq!(secrets.env(), [("T".to_string(), VALUE.to_string())]);
        assert!(secrets.remove("T") && !secrets.remove("T"));
        assert_eq!(secrets.clean_text(VALUE), None);
    }

    /// The two ways out of an engine: a request and a log entry. The log
    /// keeps a file's copy whole, since a rewind writes it back.
    #[tokio::test]
    async fn a_guarded_provider_and_store_get_nothing() {
        let secrets = one();
        let mock = Arc::new(MockProvider::new().then_text("ok"));
        let provider = secrets.guard_provider(mock.clone());
        let mut message = Message::user(format!("use {VALUE}"));
        message.tool_calls = vec![ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({"command": ["echo", VALUE]}),
        }];
        let req = TurnRequest {
            model: "m".into(),
            system: format!("rules: {VALUE}"),
            messages: vec![message],
            tools: vec![],
            max_tokens: 1,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: Some(crate::RunPlace {
                prompt: format!("use {VALUE}").into(),
                turns: 0,
                sent_on: None,
            }),
        };
        provider.turn(Arc::new(req)).await.unwrap();
        let sent = format!("{:?}", mock.requests());
        assert!(!sent.contains("hunter2"), "{sent}");
        assert_eq!(sent.matches("[secret DEPLOY_TOKEN]").count(), 4);

        let inner: Arc<dyn SessionStore> = Arc::new(InMemoryStore::new());
        let store = secrets.guard_store(inner.clone());
        let id = store.create_session(VALUE).await.unwrap().id;
        let task = SessionEvent::Task {
            text: VALUE.into(),
            attachments: Vec::new(),
        };
        store.append(id, &task).await.unwrap();
        store.append_batch(id, &[task]).await.unwrap();
        let kept = serde_json::to_string(&inner.load(id).await.unwrap()).unwrap();
        assert!(!kept.contains("hunter2"), "{kept}");
        assert_eq!(inner.list().await.unwrap()[0].title, marker("DEPLOY_TOKEN"));
    }
}
