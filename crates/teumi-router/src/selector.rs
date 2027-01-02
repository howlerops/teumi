//! R1 — heuristic [`ModelSelector`]: maps the request's action kind, task
//! length, and context size onto a cheap/strong model tier.
//!
//! Routing is pure: no I/O, no clock, no network — a single match over the
//! action plus one catalog lookup for overflow escalation. The only lazy
//! state is the in-memory catalog (R2), parsed once per process.

use std::collections::HashMap;

use teumi_core::{ActionKind, ModelChoice, ModelSelector, SelectRequest};

use crate::catalog::{lookup, Tier};
use crate::lookup::is_clear_lookup;

/// Remaining USD below which the selector downgrades to the cheap tier
/// (budget pressure, Phase-3a R2).
const BUDGET_PRESSURE_USD: f64 = 0.50;

/// Careful by design: the cheap model gets what the engine itself calls
/// mechanical (searches by helpers, summaries) and messages that are clearly
/// look-ups ([`is_clear_lookup`]); everything else runs on the strong model.
/// A message keeps its model for all its steps ([`ModelSelector::select_step`]).
/// Escalates to the strong
/// tier when the chosen model's context window (from the R2 catalog) cannot
/// hold the request's context.
#[derive(Clone, Debug)]
pub struct HeuristicSelector {
    cheap: (String, String),
    strong: (String, String),
    /// Per-action model overrides (Phase-3a R1): `[router.actions]` in
    /// config, e.g. `plan = "glm-5.3"`. Win over tier rules; provider is
    /// looked up from the catalog.
    overrides: HashMap<ActionKind, String>,
}

impl HeuristicSelector {
    /// Build a selector with explicit (model, provider) pairs per tier.
    /// Models absent from the catalog simply skip overflow escalation.
    pub fn new(cheap: (String, String), strong: (String, String)) -> Self {
        Self {
            cheap,
            strong,
            overrides: HashMap::new(),
        }
    }

    /// Attach per-action model overrides (`[router.actions]`).
    pub fn with_overrides(mut self, overrides: HashMap<ActionKind, String>) -> Self {
        self.overrides = overrides;
        self
    }

    /// Force EVERY action onto one model (agent personas, competitive
    /// review A1): applied after per-action overrides, before tier rules.
    pub fn with_forced_model(mut self, model: Option<String>) -> Self {
        if let Some(model) = model {
            for action in [
                ActionKind::Chat,
                ActionKind::Search,
                ActionKind::Summarize,
                ActionKind::Plan,
                ActionKind::Edit,
            ] {
                self.overrides.insert(action, model.clone());
            }
        }
        self
    }
}

impl Default for HeuristicSelector {
    fn default() -> Self {
        Self {
            cheap: ("claude-haiku-5-5".to_string(), "anthropic".to_string()),
            strong: ("claude-sonnet-5-6".to_string(), "anthropic".to_string()),
            overrides: HashMap::new(),
        }
    }
}

impl HeuristicSelector {
    /// Budget pressure + per-action overrides: the checks that win over any
    /// tier decision. Shared by the direct heuristic path (`select`) and the
    /// learned router's tier path (`select_with_tier`) — persona pins and
    /// `[router.actions]` overrides must hold on both.
    pub(crate) fn pre_tier(&self, req: &SelectRequest) -> Option<ModelChoice> {
        // Budget pressure (Phase-3a R2): inside the last ~$0.50 of a capped
        // run, everything downgrades — finishing the task cheaply beats
        // failing mid-edit on an exhausted budget.
        if let Some(remaining) = req.budget_remaining_usd {
            if remaining < BUDGET_PRESSURE_USD {
                let (model, provider) = self.cheap.clone();
                let window = lookup(&model).map(|i| i.context_window);
                return Some(ModelChoice {
                    model,
                    provider,
                    reason: format!(
                        "budget pressure: ${remaining:.2} remaining of the cap → cheap tier"
                    ),
                    confident: true,
                    context_window: window,
                });
            }
        }

        // Per-action overrides win over tier rules. A model absent from the
        // catalog keeps the override model but rides the provider the tier
        // rules would have picked — an empty provider would make the engine
        // silently discard the override model.
        if let Some(model) = self.overrides.get(&req.action) {
            let fallback_provider = match route_tier(req).0 {
                Tier::Cheap => self.cheap.1.clone(),
                Tier::Strong => self.strong.1.clone(),
            };
            let provider = lookup(model)
                .map(|i| i.provider.clone())
                .unwrap_or(fallback_provider);
            return Some(ModelChoice {
                model: model.clone(),
                provider,
                reason: format!("config override: action={:?} → {model}", req.action),
                confident: true,
                context_window: lookup(model).map(|i| i.context_window),
            });
        }

        None
    }

    /// Resolve a request against an already-decided tier: budget pressure and
    /// overrides first, then the tier's model, or the strong one when the
    /// cheap model's window cannot hold the context.
    pub(crate) fn select_with_tier(
        &self,
        req: &SelectRequest,
        tier: Tier,
        mut reason: String,
    ) -> ModelChoice {
        if let Some(choice) = self.pre_tier(req) {
            return choice;
        }
        let (mut model, mut provider) = match tier {
            Tier::Cheap => self.cheap.clone(),
            Tier::Strong => self.strong.clone(),
        };

        // Overflow escalation: a model that cannot hold the context is the
        // wrong model, whatever the tier rules said. The strong pair is the
        // ceiling: if even it overflows we keep it and say so.
        if let Some(info) = lookup(&model) {
            if req.context_tokens > info.context_window {
                let over = format!(
                    "context_tokens={} overflows {} window ({})",
                    req.context_tokens, model, info.context_window
                );
                if tier == Tier::Cheap {
                    reason = format!("{reason}; {over} → stepped up to strong tier");
                    (model, provider) = self.strong.clone();
                } else {
                    reason = format!("{reason}; {over}; strong is the ceiling");
                }
            }
        }

        ModelChoice {
            model,
            provider,
            reason,
            confident: true,
            context_window: None,
        }
    }
}

impl ModelSelector for HeuristicSelector {
    /// One model on both tiers and no per-action override: there is nothing
    /// to route between.
    fn fixed(&self) -> Option<(String, String)> {
        (self.cheap == self.strong && self.overrides.is_empty()).then(|| self.strong.clone())
    }

    fn select(&self, req: &SelectRequest) -> ModelChoice {
        let (tier, reason) = route_tier(req);
        self.select_with_tier(req, tier, reason)
    }

    fn select_step(&self, req: &SelectRequest) -> ModelChoice {
        let (tier, reason) = message_tier(&req.task);
        self.select_with_tier(req, tier, reason)
    }
}

/// Tier mapping. Search/Summarize → cheap; Plan/Edit → strong; Chat goes by
/// what the message asks. `reason` is always populated and machine-readable
/// (routing decisions are auditable training data).
pub(crate) fn route_tier(req: &SelectRequest) -> (Tier, String) {
    let tier = match req.action {
        ActionKind::Search | ActionKind::Summarize => Tier::Cheap,
        ActionKind::Plan | ActionKind::Edit => Tier::Strong,
        ActionKind::Chat => return message_tier(&req.task),
    };
    let name = if tier == Tier::Cheap {
        "cheap"
    } else {
        "strong"
    };
    (
        tier,
        format!("heuristic: action={:?} → {name} tier", req.action),
    )
}

/// The tier of a whole message, from its words alone: neither the step it is
/// at nor the size of the chat moves it to the other model.
pub(crate) fn message_tier(task: &str) -> (Tier, String) {
    if is_clear_lookup(task) {
        (
            Tier::Cheap,
            "heuristic: clear look-up → cheap tier".to_string(),
        )
    } else {
        (
            Tier::Strong,
            "heuristic: no clear look-up → strong tier".to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teumi_core::ActionKind;

    const CHEAP: &str = "claude-haiku-5-5";
    const STRONG: &str = "claude-sonnet-5-6";

    fn req(action: ActionKind, task: &str, context_tokens: u64) -> SelectRequest {
        SelectRequest {
            task: task.to_string(),
            action,
            context_tokens,
            budget_remaining_usd: None,
        }
    }

    fn req_with_budget(action: ActionKind, task: &str, remaining: f64) -> SelectRequest {
        SelectRequest {
            task: task.to_string(),
            action,
            context_tokens: 1_000,
            budget_remaining_usd: Some(remaining),
        }
    }

    #[test]
    fn budget_pressure_downgrades_to_cheap_with_reason() {
        let choice = selector().select(&req_with_budget(
            ActionKind::Plan,
            "plan the migration",
            0.20,
        ));
        assert_eq!(choice.model, CHEAP, "under $0.50 remaining → cheap");
        assert!(
            choice.reason.contains("budget pressure"),
            "reason: {}",
            choice.reason
        );
    }

    #[test]
    fn healthy_budget_does_not_downgrade() {
        let choice = selector().select(&req_with_budget(
            ActionKind::Plan,
            "plan the migration",
            25.0,
        ));
        assert_eq!(choice.model, STRONG, "healthy budget keeps the tier rule");
    }

    fn selector() -> impl ModelSelector {
        HeuristicSelector::default()
    }

    #[test]
    fn default_tier_models_are_in_catalog() {
        // The overflow tests below depend on this; it is also the deployment
        // invariant (defaults must be lookable for escalation to work).
        assert!(
            lookup(CHEAP).is_some(),
            "default cheap model missing from catalog"
        );
        assert!(
            lookup(STRONG).is_some(),
            "default strong model missing from catalog"
        );
    }

    #[test]
    fn search_and_summarize_route_to_cheap() {
        let s = selector();
        for action in [ActionKind::Search, ActionKind::Summarize] {
            let c = s.select(&req(action, "find the auth code", 1_000));
            assert_eq!(c.model, CHEAP, "action {action:?} should be cheap");
            assert_eq!(c.provider, "anthropic");
            assert!(c.reason.contains("cheap"), "reason: {}", c.reason);
        }
    }

    #[test]
    fn plan_and_edit_route_to_strong() {
        let s = selector();
        for action in [ActionKind::Plan, ActionKind::Edit] {
            let c = s.select(&req(action, "refactor the module", 1_000));
            assert_eq!(c.model, STRONG, "action {action:?} should be strong");
            assert_eq!(c.provider, "anthropic");
            assert!(c.reason.contains("strong"), "reason: {}", c.reason);
        }
    }

    #[test]
    fn only_a_clear_look_up_is_cheap() {
        let c = selector().select(&req(ActionKind::Chat, "where is the config read", 100));
        assert_eq!(c.model, CHEAP);
        assert!(c.reason.contains("clear look-up"), "reason: {}", c.reason);
        // Short says nothing about easy.
        for task in ["hi there", "yes", "make the upload resumable", ""] {
            let c = selector().select(&req(ActionKind::Chat, task, 100));
            assert_eq!(c.model, STRONG, "{task:?}: {}", c.reason);
        }
    }

    #[test]
    fn a_message_keeps_its_model_for_all_its_steps() {
        let s = selector();
        for (task, model) in [
            ("where is the config read", CHEAP),
            ("make the upload resumable", STRONG),
        ] {
            for action in [ActionKind::Chat, ActionKind::Search, ActionKind::Edit] {
                for tokens in [100, 49_999, 50_000, 300_000] {
                    let c = s.select_step(&req(action, task, tokens));
                    assert_eq!(
                        c.model, model,
                        "{task:?} {action:?} at {tokens}: {}",
                        c.reason
                    );
                }
            }
        }
    }

    #[test]
    fn an_override_for_an_action_holds_for_its_steps() {
        let s = HeuristicSelector::default().with_overrides(HashMap::from([(
            ActionKind::Edit,
            "claude-opus-5-6".to_string(),
        )]));
        let step = |action| s.select_step(&req(action, "where is it", 100)).model;
        assert_eq!(step(ActionKind::Edit), "claude-opus-5-6");
        assert_eq!(step(ActionKind::Search), CHEAP);
    }

    #[test]
    fn overflow_escalates_to_strong_and_says_so() {
        let window = lookup(CHEAP).expect("cataloged").context_window;
        let c = selector().select(&req(ActionKind::Search, "grep it", window + 1));
        assert_eq!(c.model, STRONG, "should step up past cheap window");
        assert!(c.reason.contains("overflow"), "reason: {}", c.reason);
        assert!(c.reason.contains("strong"), "reason: {}", c.reason);
    }

    #[test]
    fn overflow_on_strong_keeps_strong_and_notes_it() {
        let window = lookup(STRONG).expect("cataloged").context_window;
        let c = selector().select(&req(ActionKind::Plan, "plan", window + 1));
        assert_eq!(c.model, STRONG, "strong is the ceiling");
        assert!(c.reason.contains("overflow"), "reason: {}", c.reason);
    }

    #[test]
    fn no_overflow_keeps_tier_choice() {
        let window = lookup(CHEAP).expect("cataloged").context_window;
        let c = selector().select(&req(ActionKind::Search, "grep it", window));
        assert_eq!(c.model, CHEAP);
    }

    #[test]
    fn unknown_models_skip_escalation_without_panic() {
        let s = HeuristicSelector::new(
            ("nonexistent-model".to_string(), "openai-compat".to_string()),
            ("also-missing".to_string(), "openai-compat".to_string()),
        );
        let c = s.select(&req(ActionKind::Search, "grep it", u64::MAX));
        assert_eq!(c.model, "nonexistent-model");
        assert!(!c.reason.is_empty());
    }

    #[test]
    fn every_choice_is_fully_populated() {
        // Exercise via the trait object exactly as the Engine holds it.
        let s: Box<dyn ModelSelector> = Box::new(HeuristicSelector::default());
        let actions = [
            ActionKind::Chat,
            ActionKind::Search,
            ActionKind::Summarize,
            ActionKind::Plan,
            ActionKind::Edit,
        ];
        for action in actions {
            for ctx in [0u64, 1_000, 150_000, 250_000] {
                for task in ["", "short task", "y".repeat(500).as_str()] {
                    let c = s.select(&req(action, task, ctx));
                    assert!(!c.model.is_empty(), "model empty for {action:?}/{ctx}");
                    assert!(
                        !c.provider.is_empty(),
                        "provider empty for {action:?}/{ctx}"
                    );
                    assert!(!c.reason.is_empty(), "reason empty for {action:?}/{ctx}");
                }
            }
        }
    }
}
