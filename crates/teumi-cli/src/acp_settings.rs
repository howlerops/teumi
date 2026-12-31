//! What an ACP client changes in a session: its mode, its model and the
//! reasoning effort. A change holds from the next step on, also in a prompt that
//! is running ([`LiveSettings`]); the engine's config stays as it was built.
//!
//! The mode is told in both of the protocol's ways, as `modes` and as the option
//! `mode`: a client that knows options does without the former.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use teumi_core::permissions::RuleEffect;
use teumi_core::{
    fsguard, ApprovalAsk, ApprovalMode, Effort, Engine, LiveSelector, LiveSettings, Phase,
    PinnedSelector, SessionId, PINNED_BY_MODEL_REASON,
};

/// A mode of an ACP session. The ids are those that Claude Code has, which
/// clients know: a client may hold on to one across agents.
struct Mode {
    id: &'static str,
    name: &'static str,
    about: &'static str,
    /// What the engine makes of it.
    sets: (ApprovalMode, Phase),
}

const DEFAULT: Mode = Mode {
    id: "default",
    name: "Ask for approval",
    about: "Asks before it changes a file or runs a command",
    sets: (ApprovalMode::Ask, Phase::Build),
};
const ACCEPT_EDITS: Mode = Mode {
    id: "acceptEdits",
    name: "Accept edits",
    about: "Changes files in the session's folder without asking; asks before the rest",
    sets: (ApprovalMode::Ask, Phase::Build),
};
const PLAN: Mode = Mode {
    id: "plan",
    name: "Plan only",
    about: "Looks around and plans; changes nothing",
    sets: (ApprovalMode::Ask, Phase::Plan),
};
const DENY: Mode = Mode {
    id: "dontAsk",
    name: "Deny what would ask",
    about: "Does without every step that it would have to ask about",
    sets: (ApprovalMode::Deny, Phase::Build),
};
const BYPASS: Mode = Mode {
    id: "bypassPermissions",
    name: "Skip approvals",
    about: "Asks only where a rule says so, and about AGENTS.md and CLAUDE.md",
    sets: (ApprovalMode::ApproveAll, Phase::Build),
};
const MODES: [&Mode; 5] = [&DEFAULT, &ACCEPT_EDITS, &PLAN, &DENY, &BYPASS];

/// The model value that leaves the choice to Teumi, turn by turn.
const AUTO: &str = "auto";
/// The effort value that leaves it to the model's provider.
const PROVIDER_DEFAULT: &str = "default";
const EFFORTS: [Effort; 5] = [
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
];

/// What a client changed in one session.
#[derive(Clone, Default)]
pub struct Settings {
    live: LiveSettings,
    accepts_edits: Arc<AtomicBool>,
    /// The `(model, provider)` of an engine that stays with one.
    own_model: Option<(String, String)>,
    /// The mode changed since it was last saved.
    unsaved: bool,
}

impl Settings {
    /// Puts the session's engine under these settings.
    pub fn rule(&mut self, engine: &mut Engine) {
        self.own_model = engine.selector.fixed();
        engine.config.live = self.live.clone();
        engine.selector = Arc::new(LiveSelector {
            base: Arc::clone(&engine.selector),
            live: self.live.clone(),
        });
        let Some(ask) = engine.config.approver.take() else {
            return;
        };
        let accepts = Arc::clone(&self.accepts_edits);
        let rules = engine.config.approvals.rules.clone();
        let cwd = engine.config.working_dir.clone();
        engine.config.approver = Some(Arc::new(move |question: &ApprovalAsk<'_>| {
            let call = question.call;
            let ruled = || {
                let verdict = rules.evaluate(&call.name, &call.arguments);
                verdict.is_some_and(|verdict| verdict.effect == RuleEffect::Ask)
            };
            let accepted = accepts.load(Ordering::SeqCst)
                && question.instructions.is_none()
                && edits_inside(&call.name, &call.arguments, &cwd)
                && !ruled();
            accepted || ask(question)
        }));
    }

    /// Saves the mode with the session, when it changed. While it only plans,
    /// the approval mode that was saved before stays.
    pub fn save(&mut self, engine: &Engine, id: SessionId) {
        let Some((mode, phase)) = self.live.mode().filter(|_| self.unsaved) else {
            return;
        };
        let store = &engine.store;
        let mut plan_state = store.saved_plan_state(id);
        plan_state.planning = phase == Phase::Plan;
        plan_state.waits &= plan_state.planning;
        let saved = store
            .save_plan_state(id, plan_state)
            .and_then(|()| match phase {
                Phase::Build => store.save_approval_mode(id, mode),
                Phase::Plan => Ok(()),
            });
        match saved {
            Ok(()) => self.unsaved = false,
            Err(error) => {
                tracing::warn!(session = %id, %error, "the approval mode was not saved with the session");
            }
        }
    }

    fn mode(&self, engine: &Engine) -> &'static Mode {
        let config = &engine.config;
        let accepts = self.accepts_edits.load(Ordering::SeqCst);
        match (config.phase(), config.approval_mode()) {
            (Phase::Plan, _) => &PLAN,
            (_, ApprovalMode::Deny) => &DENY,
            (_, ApprovalMode::ApproveAll) => &BYPASS,
            (_, ApprovalMode::Ask) if accepts => &ACCEPT_EDITS,
            (_, ApprovalMode::Ask) => &DEFAULT,
        }
    }

    /// `None` when there is no such mode.
    fn set_mode(&mut self, id: &str) -> Option<()> {
        let mode = MODES.iter().find(|mode| mode.id == id)?;
        // Edits are the looser part: first off, last on.
        let accepts = mode.id == ACCEPT_EDITS.id;
        if !accepts {
            self.accepts_edits.store(false, Ordering::SeqCst);
        }
        self.live.set_mode(mode.sets.0, mode.sets.1);
        self.accepts_edits.store(accepts, Ordering::SeqCst);
        self.unsaved = true;
        Some(())
    }

    /// Sets one of [`Self::options`].
    pub fn set_option(&mut self, engine: &Engine, id: &str, value: &Value) -> Result<(), String> {
        let unfit = || format!("{value} is no value of the option `{id}`");
        let value = value.as_str().ok_or_else(unfit)?;
        match id {
            "mode" => self.set_mode(value).ok_or_else(unfit)?,
            "model" => {
                if value == self.own_value() {
                    self.live.set_model(None);
                } else {
                    self.pick(engine, value).ok_or_else(unfit)?;
                }
            }
            "effort" if value == PROVIDER_DEFAULT => self.live.set_effort(None),
            "effort" => {
                let effort = EFFORTS.into_iter().find(|effort| effort.label() == value);
                self.live.set_effort(Some(effort.ok_or_else(unfit)?));
            }
            _ => return Err(format!("unknown configId: {id}")),
        }
        Ok(())
    }

    /// `None` when no provider that is set up serves `model`.
    fn pick(&self, engine: &Engine, model: &str) -> Option<()> {
        let served = |(name, _): &(String, String)| name == model;
        let (model, provider) = models(engine).into_iter().find(served)?;
        let picked = PinnedSelector::new(model, provider, PINNED_BY_MODEL_REASON);
        self.live.set_model(Some(picked));
        Some(())
    }

    /// The value for the model that the engine takes by itself.
    fn own_value(&self) -> &str {
        self.own_model.as_ref().map_or(AUTO, |(model, _)| model)
    }

    /// The protocol's `SessionModeState`.
    pub fn modes(&self, engine: &Engine) -> Value {
        let available: Vec<Value> = MODES
            .iter()
            .map(|mode| json!({"id": mode.id, "name": mode.name, "description": mode.about}))
            .collect();
        json!({"currentModeId": self.mode_id(engine), "availableModes": available})
    }

    pub fn mode_id(&self, engine: &Engine) -> &'static str {
        self.mode(engine).id
    }

    /// The protocol's `configOptions`: the mode, the model and the effort.
    pub fn options(&self, engine: &Engine) -> Value {
        let value = |id: &str, name: &str| json!({"value": id, "name": name});
        let select = |id: &str, name: &str, category: &str, now: &str, options: Vec<Value>| {
            json!({
                "id": id, "name": name, "category": category, "type": "select",
                "currentValue": now, "options": options
            })
        };
        let modes = MODES
            .iter()
            .map(|mode| json!({"value": mode.id, "name": mode.name, "description": mode.about}));
        let mut options = vec![select(
            "mode",
            "Mode",
            "mode",
            self.mode_id(engine),
            modes.collect(),
        )];

        let model = |model: &str, provider: &str| json!({"value": model, "name": model, "description": provider});
        let picked = self
            .live
            .model()
            .map(|picked| (picked.model, picked.provider));
        let known = models(engine);
        let mut rows = match self.own_model {
            Some(_) => Vec::new(),
            None => vec![value(AUTO, "Automatic")],
        };
        // Those that no list has, such as a model of a server of the user's own.
        let mut unlisted: Vec<_> = self.own_model.iter().chain(&picked).collect();
        unlisted.retain(|(own, _)| !known.iter().any(|(name, _)| name == own));
        unlisted.dedup_by(|a, b| a.0 == b.0);
        rows.extend(unlisted.into_iter().map(|(name, by)| model(name, by)));
        rows.extend(known.iter().map(|(name, by)| model(name, by)));
        let now = picked.map_or_else(|| self.own_value().to_string(), |(model, _)| model);
        options.push(select("model", "Model", "model", &now, rows));

        let now = engine.config.effort();
        let mut efforts = vec![value(PROVIDER_DEFAULT, "The model's own")];
        efforts.extend(EFFORTS.map(|effort| value(effort.label(), effort.label())));
        options.push(select(
            "effort",
            "Effort",
            "thought_level",
            now.map_or(PROVIDER_DEFAULT, Effort::label),
            efforts,
        ));
        json!(options)
    }
}

/// The models of the providers that are set up, each with the one that runs it.
fn models(engine: &Engine) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let usable = teumi_router::all()
        .into_iter()
        .filter(|model| engine.providers.contains_key(&model.provider));
    usable
        .filter(|model| seen.insert(model.name.as_str()))
        .map(|model| (model.name.clone(), model.provider.clone()))
        .collect()
}

/// Whether a call changes one file, in `cwd`. A `replace` goes through many, and
/// no rule about a file is asked for it.
fn edits_inside(name: &str, args: &Value, cwd: &Path) -> bool {
    let path = args.get("path").and_then(Value::as_str);
    let path = path.filter(|_| matches!(name, "write" | "edit" | "edit_lines"));
    path.is_some_and(|path| {
        fsguard::stalled_at(&cwd.join(path)).is_none()
            && tokio::task::block_in_place(|| teumi_tools::is_inside(cwd, path))
    })
}
