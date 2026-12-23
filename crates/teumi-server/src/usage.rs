//! What sessions spent, for `teumi usage` and `/usage`: provider-reported
//! tokens, priced from the catalog.

use std::collections::HashMap;

use teumi_types::{SessionEvent, Usage};

/// The usage events of one or more sessions, added up per model.
#[derive(Default)]
pub struct Spend {
    /// The models in the order they first appear.
    pub order: Vec<String>,
    pub per_model: HashMap<String, Usage>,
    pub compactions: usize,
}

impl Spend {
    /// Adds a session's log; false when it holds no usage.
    pub fn add(&mut self, events: &[SessionEvent]) -> bool {
        let mut any = false;
        for event in events {
            match event {
                SessionEvent::Usage { model, usage } => {
                    any = true;
                    if !self.per_model.contains_key(model) {
                        self.order.push(model.clone());
                    }
                    add_usage(self.per_model.entry(model.clone()).or_default(), usage);
                }
                SessionEvent::Compaction { .. } => self.compactions += 1,
                _ => {}
            }
        }
        any
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Every model together, and what it cost (`NaN` when one of them has no
    /// price).
    pub fn total(&self) -> (Usage, f64) {
        let mut total = Usage::default();
        let mut cost = 0.0;
        for model in &self.order {
            add_usage(&mut total, &self.per_model[model]);
            cost += usage_row_cost(model, &self.per_model[model]);
        }
        (total, cost)
    }
}

fn add_usage(into: &mut Usage, usage: &Usage) {
    into.input_tokens += usage.input_tokens;
    into.output_tokens += usage.output_tokens;
    into.cached_input_tokens += usage.cached_input_tokens;
}

/// Estimated USD for one usage row, cache reads at the cache rate. A
/// `subagent (tool: model)` row (the pair partner, or any subagent) is
/// priced at the model that ran it. `NaN` when the catalog has no price
/// for the model: no made-up number.
pub fn usage_row_cost(label: &str, usage: &Usage) -> f64 {
    let model = teumi_core::subagent::delegated_model(label).unwrap_or(label);
    match teumi_router::lookup(model) {
        Some(info) => teumi_core::usage_cost_usd((info.input_per_m, info.output_per_m), usage),
        None => f64::NAN,
    }
}

/// Lead and subagent spend side by side, `None` when no subagent ran (or
/// nothing has a price). Unpriced rows count as $0.
pub fn subagent_split(order: &[String], per_model: &HashMap<String, Usage>) -> Option<(f64, f64)> {
    let mut lead = 0.0;
    let mut sub = 0.0;
    let mut saw_sub = false;
    for label in order {
        let cost = usage_row_cost(label, &per_model[label]);
        let cost = if cost.is_nan() { 0.0 } else { cost };
        if label.starts_with("subagent (") {
            saw_sub = true;
            sub += cost;
        } else {
            lead += cost;
        }
    }
    (saw_sub && lead + sub > 0.0).then_some((lead, sub))
}

/// Provider-reported cache-hit rate as a rounded percentage: cached input
/// over all input (`cached_input_tokens` is the cache-read PORTION of
/// `input_tokens`, see teumi-types `Usage`). `0%` when nothing was
/// cached - never a blank or a guess.
pub fn cache_hit_column(usage: &Usage) -> String {
    let all_input = usage.input_tokens;
    if all_input == 0 {
        return "0%".to_string();
    }
    format!(
        "{:.0}%",
        (usage.cached_input_tokens as f64 / all_input as f64) * 100.0
    )
}

/// `$0.0123`, or `n/a` without a price.
pub fn cost_text(cost: f64) -> String {
    if cost.is_nan() {
        "n/a".to_string()
    } else {
        format!("${cost:.4}")
    }
}
