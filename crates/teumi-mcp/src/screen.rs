//! An MCP server that sees and controls the user's own screen, such as
//! DeskDive. The rules for its use are the engine's ([`teumi_core::screen`]);
//! here is how its program is started, asked and stopped.
//!
//! Which tools such a server has is its own matter. Three are known by their
//! name where they are there: `session_status` tells whether the user took
//! over, and `desktop_observe` with `overlay_annotate` put the sign up.

use crate::{McpServerHandle, McpToolInfo, Transport};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use teumi_core::screen::{ScreenServer, SIGN};
use tokio::sync::Mutex;

/// The server as all of its tools share it.
pub struct ScreenLink {
    handle: Arc<Mutex<McpServerHandle>>,
    server: String,
    tools: Vec<String>,
}

impl ScreenLink {
    /// Starts the program to read its tools, and ends it: it runs only while
    /// a run has the screen.
    pub async fn read_tools(
        server: &str,
        command: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
    ) -> anyhow::Result<(Arc<Mutex<McpServerHandle>>, Vec<McpToolInfo>)> {
        let (handle, tools) =
            McpServerHandle::spawn_for(server, command, args, env, cwd, true).await?;
        if let Transport::Stdio(link) = &mut handle.lock().await.transport {
            link.end().await;
        }
        Ok((handle, tools))
    }

    /// For a server whose tools were read ([`Self::read_tools`]).
    pub fn new(
        handle: Arc<Mutex<McpServerHandle>>,
        server: &str,
        tools: &[McpToolInfo],
    ) -> Arc<Self> {
        Arc::new(Self {
            handle,
            server: server.into(),
            tools: tools.iter().map(|tool| tool.name.clone()).collect(),
        })
    }

    pub(crate) fn handle(&self) -> Arc<Mutex<McpServerHandle>> {
        Arc::clone(&self.handle)
    }

    pub(crate) fn server(&self) -> &str {
        &self.server
    }

    fn has(&self, tool: &str) -> bool {
        self.tools.iter().any(|have| have == tool)
    }

    /// Puts the sign on the screen. Best effort: the status line of Teumi says
    /// it in any case.
    async fn show_sign(&self) {
        if !self.has("desktop_observe") || !self.has("overlay_annotate") {
            return;
        }
        let mut handle = self.handle.lock().await;
        // It places a mark only on what it has looked at.
        let look = json!({ "include_image": true, "max_size": [64, 64] });
        let sign = json!({ "shapes": [sign()] });
        for (tool, args) in [("desktop_observe", look), ("overlay_annotate", sign)] {
            let error = match handle.call_tool(tool, args).await {
                Ok(done) if !done.is_error => continue,
                Ok(failed) => failed.content,
                Err(error) => error.to_string(),
            };
            tracing::warn!(server = %self.server, tool, %error, "no sign on the screen");
            return;
        }
    }
}

#[async_trait]
impl ScreenServer for ScreenLink {
    fn name(&self) -> &str {
        &self.server
    }

    async fn start(&self) -> Result<(), String> {
        {
            let mut handle = self.handle.lock().await;
            if handle.transport.gone() {
                let started = handle.start_again().await;
                started.map_err(|error| error.to_string())?;
            }
        }
        self.show_sign().await;
        Ok(())
    }

    async fn taken_over(&self) -> bool {
        let mut handle = self.handle.lock().await;
        if handle.transport.gone() {
            return true;
        }
        if !self.has("session_status") {
            return false;
        }
        match handle.call_tool("session_status", json!({})).await {
            Ok(status) => serde_json::from_str(&status.content)
                .is_ok_and(|status: Value| is_set(&status, "local_resume_required")),
            Err(_) => handle.transport.gone(),
        }
    }

    async fn stop(&self) {
        let mut handle = self.handle.lock().await;
        if let Transport::Stdio(link) = &mut handle.transport {
            link.end().await;
        }
    }
}

/// Whether `key` is true anywhere in `value`.
fn is_set(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => {
            map.get(key) == Some(&Value::Bool(true)) || map.values().any(|v| is_set(v, key))
        }
        Value::Array(list) => list.iter().any(|v| is_set(v, key)),
        _ => false,
    }
}

/// The longest side of a picture of the screen that is taken unasked. Models
/// scale a bigger one down themselves, and every one stays in the chat.
const SIDE: u32 = 1568;

fn sign() -> Value {
    json!({ "label": { "at": { "x": 0.02, "y": 0.04 }, "text": SIGN } })
}

/// What a call of the model's is sent as: a picture of the screen is one that
/// no model finds too big, unless it says how big it is to be, and what it
/// draws takes the place of all that was drawn, so the sign is a part of it.
pub(crate) fn adapted(tool: &str, mut args: Value, schema: &Value) -> Value {
    if tool == "overlay_annotate" {
        if let Some(shapes) = args.get_mut("shapes").and_then(Value::as_array_mut) {
            shapes.push(sign());
        }
    }
    let takes = schema.pointer("/properties/max_size").is_some();
    if tool == "desktop_observe" && takes {
        if args.is_null() {
            args = json!({});
        }
        if let Some(args) = args.as_object_mut() {
            args.entry("max_size").or_insert(json!([SIDE, SIDE]));
        }
    }
    args
}
