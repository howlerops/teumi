//! What the model picker answers, for the kit in `evals/router`. It asks no
//! model and reads no key.
//!
//! - `picks`: one JSON request per line on stdin (`text`, and if wanted
//!   `action` and `context`), one JSON answer per line on stdout, from the
//!   picker as shipped (`learned`) and from its rules alone (`rules`).
//! - `picks who`: for every set of up to three providers, whether the picker
//!   answers at all with default settings or pair mode takes its place.
use std::io::BufRead;

use serde_json::{json, Value};
use teumi_core::{ActionKind, ModelSelector, SelectRequest};
use teumi_router::learned::LearnedRouter;
use teumi_router::{catalog, derive_tiers, pair, HeuristicSelector};

const CHEAP: &str = "claude-haiku-5-5";
const STRONG: &str = "claude-opus-5-6";

fn action(name: &str) -> ActionKind {
    match name {
        "search" => ActionKind::Search,
        "summarize" => ActionKind::Summarize,
        "plan" => ActionKind::Plan,
        "edit" => ActionKind::Edit,
        _ => ActionKind::Chat,
    }
}

fn answer(selector: &dyn ModelSelector, request: &SelectRequest) -> Value {
    let choice = selector.select(request);
    let tier = if choice.model == CHEAP {
        "cheap"
    } else {
        "strong"
    };
    json!({ "tier": tier, "sure": choice.confident, "reason": choice.reason })
}

fn picks() {
    let model = |name: &str| (name.to_string(), "anthropic".to_string());
    let rules = HeuristicSelector::new(model(CHEAP), model(STRONG));
    let learned = LearnedRouter::new(rules.clone());
    for line in std::io::stdin().lock().lines() {
        let asked: Value = serde_json::from_str(&line.expect("stdin")).expect("a JSON line");
        let request = SelectRequest {
            task: asked["text"].as_str().unwrap_or_default().to_string(),
            action: action(asked["action"].as_str().unwrap_or("chat")),
            context_tokens: asked["context"].as_u64().unwrap_or(15_000),
            budget_remaining_usd: None,
        };
        println!(
            "{}",
            json!({ "learned": answer(&learned, &request), "rules": answer(&rules, &request) })
        );
    }
}

fn who() {
    let mut providers: Vec<String> = Vec::new();
    for model in catalog() {
        if !providers.contains(&model.provider) {
            providers.push(model.provider.clone());
        }
    }
    let n = providers.len();
    let mut sets: Vec<Vec<String>> = Vec::new();
    for a in 0..n {
        sets.push(vec![providers[a].clone()]);
        for b in a + 1..n {
            sets.push(vec![providers[a].clone(), providers[b].clone()]);
            for c in b + 1..n {
                let three = [a, b, c].map(|i| providers[i].clone());
                sets.push(three.to_vec());
            }
        }
    }
    for set in sets {
        let Some((cheap, strong)) = derive_tiers(&set) else {
            println!("{}", json!({ "set": set, "who": "nobody" }));
            continue;
        };
        let partner = pair::pick_partner(&strong, &set).map(|m| m.name.clone());
        let who = match &partner {
            Some(_) => "pair mode",
            None if cheap == strong => "one model",
            None => "the picker",
        };
        println!(
            "{}",
            json!({ "set": set, "who": who, "cheap": cheap, "strong": strong, "partner": partner })
        );
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("who") => who(),
        _ => picks(),
    }
}
