//! The `plan` tool (2026-11-11, the measurable-subtask primitive): the
//! model decomposes a goal into subtasks with measurable done criteria
//! and keeps statuses current as the run progresses. Each call writes a
//! [`SessionEvent::Plan`] to the session log (a full replacement — the
//! plan is a value, not a diff), so:
//! - every client renders the plan from the replay (checkbox rows),
//! - the engine shows the model the plan again after each change and now
//!   and then in a long run (the stays-on-track mechanism),
//! - the log becomes the evidence trail for post-run review.
//!
//! Requires `ctx.session_id` (the engine supplies it); without a session
//! the tool is a no-op error, which keeps unit tests honest.

use crate::common::tool_err;
use crate::validate::validate_args;
use teumi_core::{SessionEvent, Tool, ToolCtx, ToolOutcome, ToolSpec};

const NAME: &str = "plan";
const MAX_BYTES: usize = 8 * 1024;

/// An update reads the latest plan and writes the whole of it. A model ticks
/// off several steps in one message, and those calls run side by side: one at
/// a time here, or the last to write would undo the others' ticks.
static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct PlanTool;

impl Default for PlanTool {
    fn default() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl Tool for PlanTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.to_string(),
            description: "Maintain the run's standing plan: decompose the goal into subtasks \
                          with MEASURABLE done criteria and keep their statuses current. Call \
                          `set` first for any multi-step goal (one call replaces the whole \
                          plan), then `update` as work completes. Statuses: pending / active \
                          / done / blocked. The plan is shown to you again when it changes and is \
                          rendered to the user; done criteria must be objectively checkable. Keep it \
                          truthful."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "op": {
                        "type": "string",
                        "enum": ["set", "update"],
                        "description": "`set` replaces the whole plan; `update` changes one item's status."
                    },
                    "items": {
                        "type": "array",
                        "description": "`set` only: the full plan, in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": {"type": "string", "description": "The subtask, one line, imperative."},
                                "done_criteria": {"type": "string", "description": "The measurable done criterion (tests pass, endpoint returns 200, diff applies clean)."},
                                "status": {"type": "string", "enum": ["pending", "active", "done", "blocked"]}
                            },
                            "required": ["text", "done_criteria"]
                        }
                    },
                    "index": {"type": "integer", "description": "`update` only: the 0-based item to change."},
                    "status": {"type": "string", "enum": ["pending", "active", "done", "blocked"], "description": "`update` only: the new status."}
                },
                "required": ["op"]
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> teumi_core::Result<ToolOutcome> {
        // A call without `op` is unambiguous when it carries `items` (a
        // set) or `index` (an update). Models leave `op` out often enough
        // that refusing the call just costs a turn.
        let mut args = args;
        if args.get("op").is_none() {
            let inferred = if args.get("items").is_some() {
                Some("set")
            } else if args.get("index").is_some() {
                Some("update")
            } else {
                None
            };
            if let (Some(op), Some(object)) = (inferred, args.as_object_mut()) {
                object.insert("op".into(), serde_json::json!(op));
            }
        }
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let op = args
            .get("op")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let Some(session_id) = ctx.session_id else {
            return Ok(tool_err(
                NAME,
                "no session in context - the plan tool runs inside a session only",
                MAX_BYTES,
            ));
        };
        let Some(store) = ctx.engine.as_ref().map(|e| e.store.clone()) else {
            return Ok(tool_err(NAME, "no engine handle", MAX_BYTES));
        };

        let _one_at_a_time = WRITING.lock().await;
        match op.as_str() {
            "set" => {
                let Some(items) = args.get("items").and_then(|v| v.as_array()) else {
                    return Ok(tool_err(NAME, "set needs items", MAX_BYTES));
                };
                if items.is_empty() {
                    return Ok(tool_err(NAME, "set needs at least one item", MAX_BYTES));
                }
                let plan: Vec<teumi_core::PlanItem> = items
                    .iter()
                    .map(|item| teumi_core::PlanItem {
                        text: item
                            .get("text")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        done_criteria: item
                            .get("done_criteria")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        status: item
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("pending")
                            .to_string(),
                    })
                    .collect();
                let count = plan.len();
                store
                    .append(session_id, &SessionEvent::Plan { items: plan })
                    .await
                    .map_err(|e| teumi_core::Error::Session(e.to_string()))?;
                Ok(ToolOutcome::ok(reduce(
                    format!("plan set: {count} subtasks written"),
                    MAX_BYTES,
                )))
            }
            "update" => {
                let index = args
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| teumi_core::Error::Session("update needs index".into()))?;
                let status = args
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if !matches!(status.as_str(), "pending" | "active" | "done" | "blocked") {
                    return Ok(tool_err(
                        NAME,
                        "status must be pending | active | done | blocked",
                        MAX_BYTES,
                    ));
                }
                // Read the latest plan from the log (the plan is a value;
                // the update writes the new full state).
                let events = store
                    .load(session_id)
                    .await
                    .map_err(|e| teumi_core::Error::Session(e.to_string()))?;
                let mut plan = teumi_core::branch::live_events(&events)
                    .iter()
                    .rev()
                    .find_map(|event| match event {
                        SessionEvent::Plan { items } => Some(items.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let Some(item) = plan.get_mut(index as usize) else {
                    return Ok(tool_err(
                        NAME,
                        format!("no plan item at index {index} (set the plan first)"),
                        MAX_BYTES,
                    ));
                };
                item.status = status.clone();
                let count = plan.len();
                store
                    .append(session_id, &SessionEvent::Plan { items: plan })
                    .await
                    .map_err(|e| teumi_core::Error::Session(e.to_string()))?;
                Ok(ToolOutcome::ok(reduce(
                    format!("plan item {index} -> {status} ({count} subtasks)"),
                    MAX_BYTES,
                )))
            }
            other => Ok(tool_err(
                NAME,
                format!("unknown op {other} (set | update)"),
                MAX_BYTES,
            )),
        }
    }
}

/// Cap the outcome text (same discipline as the other tools).
fn reduce(text: String, max: usize) -> String {
    crate::reduce::reduce_output(text, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use teumi_core::testing::StaticSelector;
    use teumi_core::testing::{InMemoryStore, MockProvider};
    use teumi_core::{SessionId, SessionStore};

    /// A real engine whose store is the in-memory one, so the tool's
    /// read/append path is exactly the production path.
    fn engine_with_store(store: Arc<InMemoryStore>) -> Arc<teumi_core::Engine> {
        let mut providers: HashMap<String, Arc<dyn teumi_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::new(MockProvider::new()));
        Arc::new(teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(teumi_core::ToolRegistry::new()),
            store,
            config: teumi_core::EngineConfig::default(),
        })
    }

    fn ctx_with(engine: &Arc<teumi_core::Engine>, session: SessionId) -> ToolCtx {
        ToolCtx {
            working_dir: std::path::PathBuf::from("."),
            sandbox: teumi_core::SandboxPolicy::Off,
            engine: Some(Arc::clone(engine)),
            session_id: Some(session),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ticks_in_one_message_all_stay() {
        let store = Arc::new(InMemoryStore::default());
        let session = store.create_session("plan test").await.unwrap().id;
        let engine = engine_with_store(store.clone());
        let steps: Vec<_> = (0..8)
            .map(|n| serde_json::json!({"text": format!("step {n}"), "done_criteria": "seen"}))
            .collect();
        let set = serde_json::json!({"op": "set", "items": steps});
        let ctx = ctx_with(&engine, session);
        PlanTool.execute(set, &ctx).await.unwrap();
        let ticks = (0..8).map(|index| {
            let ctx = ctx_with(&engine, session);
            let tick = serde_json::json!({"op": "update", "index": index, "status": "done"});
            tokio::spawn(async move { PlanTool.execute(tick, &ctx).await.unwrap() })
        });
        for tick in ticks.collect::<Vec<_>>() {
            assert!(!tick.await.unwrap().is_error);
        }
        let events = store.load(session).await.unwrap();
        let Some(SessionEvent::Plan { items }) = events.last() else {
            panic!("no plan: {events:?}")
        };
        assert!(items.iter().all(|item| item.status == "done"), "{items:?}");
    }

    #[tokio::test]
    async fn set_then_update_round_trips() {
        let store = Arc::new(InMemoryStore::default());
        let session = store.create_session("plan test").await.expect("session").id;
        let engine = engine_with_store(store.clone());
        let tool = PlanTool;
        let ctx = ctx_with(&engine, session);

        // `op` left out: `items` makes it a set.
        let outcome = tool
            .execute(
                serde_json::json!({"items": [
                    {"text": "add the plan tool", "done_criteria": "tool registered"},
                    {"text": "wire the tests", "done_criteria": "tests green"}
                ]}),
                &ctx,
            )
            .await
            .expect("set runs");
        assert!(!outcome.is_error);

        let outcome = tool
            .execute(
                serde_json::json!({"op": "update", "index": 1, "status": "done"}),
                &ctx,
            )
            .await
            .expect("update runs");
        assert!(!outcome.is_error);

        let events = store.load(session).await.expect("load");
        let plans: Vec<&teumi_core::PlanItem> = events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Plan { items } => Some(items),
                _ => None,
            })
            .next_back()
            .map(|items| items.iter().collect())
            .unwrap_or_default();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[1].status, "done");
        assert_eq!(plans[0].status, "pending");
        // The tool outcome meta carries nothing; the plan lives in the log.
        assert!(outcome.content.contains("-> done"));
    }

    #[tokio::test]
    async fn update_without_a_plan_is_a_tool_error() {
        let store = Arc::new(InMemoryStore::default());
        let session = store
            .create_session("plan empty")
            .await
            .expect("session")
            .id;
        let engine = engine_with_store(store.clone());
        let tool = PlanTool;
        let ctx = ctx_with(&engine, session);
        let outcome = tool
            .execute(
                serde_json::json!({"op": "update", "index": 0, "status": "done"}),
                &ctx,
            )
            .await
            .expect("runs");
        assert!(outcome.is_error);
    }
}
