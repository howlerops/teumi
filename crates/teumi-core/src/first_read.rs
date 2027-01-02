//! What a chat was told of its project at its start: `AGENTS.md` (or
//! `CLAUDE.md`) and what is remembered from earlier chats.
//!
//! Both stand at the very start of each request. Read anew for every message,
//! a memory saved in the middle of a chat made the provider read the whole
//! chat again at the full price. So a chat keeps what it read first, and a
//! change counts from the next chat on. The model knows of what it saved
//! itself: it is in the conversation.
//!
//! It is read again once the chat is summed up ([`read_again`]), for the
//! summary may lack it and the provider reads nearly all anew then anyway; in
//! another process; and when the user has a memory forgotten.

use crate::{context, EngineConfig, SessionId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Chats kept in mind. One that falls out reads its files again.
const MAX_CHATS: usize = 512;

static READ: Mutex<Option<HashMap<SessionId, Arc<FirstRead>>>> = Mutex::new(None);

/// The sections as they stand in the system prompt; one that has nothing to
/// say is empty.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FirstRead {
    working_dir: PathBuf,
    memory_root: Option<PathBuf>,
    pub instructions: String,
    pub project: String,
    pub global: String,
}

impl FirstRead {
    fn now(config: &EngineConfig) -> Self {
        let dir = &config.working_dir;
        let (project, global) = match &config.memory_root {
            Some(root) => (
                context::with_user_memory("", &context::load_user_memory(root, dir)),
                context::with_global_memory("", &context::load_global_memory(root)),
            ),
            None => Default::default(),
        };
        Self {
            working_dir: dir.clone(),
            memory_root: config.memory_root.clone(),
            instructions: context::memory_section(&context::load_memory(dir)),
            project,
            global,
        }
    }

    fn is_for(&self, config: &EngineConfig) -> bool {
        self.working_dir == config.working_dir && self.memory_root == config.memory_root
    }
}

/// What the chat `session` was told. One that was told nothing yet gets the
/// files as they are now, and keeps that when it `begins` with it.
pub(crate) fn of(
    session: Option<SessionId>,
    begins: bool,
    config: &EngineConfig,
) -> Arc<FirstRead> {
    let known = session.and_then(|id| READ.lock().ok()?.as_ref()?.get(&id).cloned());
    if let Some(known) = known.filter(|known| known.is_for(config)) {
        return known;
    }
    // Read without the lock: the files may be on a slow drive.
    let read = Arc::new(FirstRead::now(config));
    if let (Some(id), true, Ok(mut all)) = (session, begins, READ.lock()) {
        let all = all.get_or_insert_default();
        if all.len() >= MAX_CHATS && !all.contains_key(&id) {
            let any = all.keys().next().copied();
            any.map(|any| all.remove(&any));
        }
        all.insert(id, Arc::clone(&read));
    }
    read
}

/// The chat moved to `to`, a folder of the same project. It keeps what it was
/// told, so that the provider does not read it all anew; only instructions
/// that are others there take the place of the old ones.
pub fn moved(session: SessionId, to: &std::path::Path) {
    let known = READ
        .lock()
        .ok()
        .and_then(|all| all.as_ref()?.get(&session).cloned());
    let Some(known) = known else { return };
    let read = FirstRead {
        working_dir: to.to_path_buf(),
        memory_root: known.memory_root.clone(),
        instructions: context::memory_section(&context::load_memory(to)),
        project: known.project.clone(),
        global: known.global.clone(),
    };
    if let Ok(mut all) = READ.lock() {
        all.get_or_insert_default().insert(session, Arc::new(read));
    }
}

/// The chat was summed up: its next request reads the files again.
pub(crate) fn read_again(session: SessionId) {
    if let Ok(mut all) = READ.lock() {
        all.get_or_insert_default().remove(&session);
    }
}

/// The user had a memory forgotten: no chat goes on with it.
pub fn read_again_everywhere() {
    if let Ok(mut all) = READ.lock() {
        *all = None;
    }
}
