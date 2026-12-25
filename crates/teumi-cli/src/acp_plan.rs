//! The plan of a session, for an ACP client. The `plan` tool changes one item
//! at a time, and a client wants the whole plan each time.

use crate::acp_steps::Steps;
use serde_json::{json, Value};
use teumi_core::{PlanItem, SessionEvent, ToolActivity};

/// The plan as it stands, and the calls that are about to change it.
#[derive(Default)]
pub struct Plan {
    items: Vec<PlanItem>,
    open: Vec<(Option<String>, Value)>,
}

impl Plan {
    /// The one that a saved session ended with.
    pub fn of(events: &[SessionEvent]) -> Self {
        let live = teumi_types::branch::live_events(events);
        let items = live.iter().rev().find_map(|event| match event {
            SessionEvent::Plan { items } => Some(items.clone()),
            _ => None,
        });
        Self {
            items: items.unwrap_or_default(),
            open: Vec::new(),
        }
    }

    /// Between two runs, when no call is open.
    pub fn at_rest(mut self) -> Self {
        self.open.clear();
        self
    }

    /// Follows a tool call: true when it has changed the plan.
    pub fn follow(&mut self, activity: &ToolActivity) -> bool {
        match activity {
            ToolActivity::Start {
                name,
                call_id,
                arguments: Some(args),
            } if name == "plan" => {
                self.open.push((call_id.clone(), args.clone()));
                false
            }
            ToolActivity::Done {
                name,
                call_id,
                is_error,
                ..
            } if name == "plan" => {
                let at = self.open.iter().position(|(id, _)| id == call_id);
                let args = at.map(|at| self.open.remove(at).1);
                !is_error && args.is_some_and(|args| self.change(&args).is_some())
            }
            _ => false,
        }
    }

    /// What the tool did with `args`, on the plan here.
    fn change(&mut self, args: &Value) -> Option<()> {
        let text = |of: &Value, key: &str| of.get(key)?.as_str().map(str::to_string);
        // The tool goes by `op`, and by what is there without one.
        let set = match args.get("op") {
            Some(op) => op == "set",
            None => args.get("items").is_some(),
        };
        if set {
            let items = args.get("items")?.as_array()?;
            let item = |item: &Value| PlanItem {
                text: text(item, "text").unwrap_or_default(),
                done_criteria: text(item, "done_criteria").unwrap_or_default(),
                status: text(item, "status").unwrap_or_else(|| "pending".into()),
            };
            self.items = items.iter().map(item).collect();
            return Some(());
        }
        let index = usize::try_from(args.get("index")?.as_u64()?).ok()?;
        self.items.get_mut(index)?.status = text(args, "status")?;
        Some(())
    }

    /// The ACP `plan` update, or `None` when there is no plan.
    pub fn told(&self, steps: &Steps) -> Option<Value> {
        if self.items.is_empty() {
            return None;
        }
        let entry = |item: &PlanItem| {
            let text = steps.clean(&item.text);
            // ACP has no word for an item that is stuck.
            let (content, status) = match item.status.as_str() {
                "done" => (text, "completed"),
                "active" => (text, "in_progress"),
                "blocked" => (format!("{text} (blocked)"), "pending"),
                _ => (text, "pending"),
            };
            json!({"content": content, "priority": "medium", "status": status})
        };
        let entries: Vec<Value> = self.items.iter().map(entry).collect();
        Some(json!({"sessionUpdate": "plan", "entries": entries}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(plan: &mut Plan, args: Value, is_error: bool) -> bool {
        let start = ToolActivity::Start {
            name: "plan".into(),
            call_id: Some("c".into()),
            arguments: Some(args),
        };
        assert!(!plan.follow(&start), "not before it is done");
        plan.follow(&ToolActivity::Done {
            name: "plan".into(),
            is_error,
            bytes: 0,
            call_id: Some("c".into()),
            output: None,
        })
    }

    #[test]
    fn the_whole_plan_is_told_after_each_change() {
        let mut plan = Plan::default();
        assert!(plan.told(&Steps::default()).is_none());
        let items = json!([
            {"text": "Look", "done_criteria": "read", "status": "active"},
            {"text": "Build", "done_criteria": "tests pass"},
        ]);
        assert!(call(&mut plan, json!({"op": "set", "items": items}), false));
        let update =
            |index: u64, status: &str| json!({"op": "update", "index": index, "status": status});
        // `items` next to an update means nothing.
        let mut first = update(0, "done");
        first["items"] = json!([]);
        assert!(call(&mut plan, first, false));
        assert!(call(&mut plan, update(1, "blocked"), false));
        assert!(!call(&mut plan, update(7, "done"), true));
        assert!(
            !call(&mut plan, update(1, "done"), true),
            "the tool refused"
        );
        let told = plan.told(&Steps::default()).unwrap();
        assert_eq!(told["sessionUpdate"], "plan");
        assert_eq!(
            told["entries"],
            json!([
                {"content": "Look", "priority": "medium", "status": "completed"},
                {"content": "Build (blocked)", "priority": "medium", "status": "pending"},
            ])
        );
    }
}
