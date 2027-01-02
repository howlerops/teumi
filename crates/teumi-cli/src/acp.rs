//! teumi-acp — Agent Client Protocol server (Phase 5d X1): Teumi inside
//! editors that speak ACP (Zed first). JSON-RPC 2.0 over stdio, mirroring
//! the MCP client's transport discipline.
//!
//! Implemented surface (the subset an editor needs for a working agent):
//! - `initialize` → protocol version + capabilities
//! - `session/new` → creates an agent session bound to a working directory. Its
//!   id is that of the Teumi session, which is saved from the first prompt on
//! - `session/load` → tells the client the conversation of a Teumi session and
//!   goes on with it, also one of an earlier process. One that is not saved
//!   here is an error (-32002)
//! - `mcpServers` of both → MCP servers (stdio, HTTP, SSE) for that session
//!   alone, next to those of the config ([`acp_servers`]). One that did not
//!   start is tried again with the next prompt
//! - `session/set_mode` and `session/set_config_option` → the session's mode,
//!   model and effort from the next step on, also in a prompt that is running
//!   (see [`crate::acp_settings`]); told as `current_mode_update` and
//!   `config_option_update`
//! - two methods of Teumi's own, for a client that knows them: a word for the
//!   prompt that is running, and a question beside it (see [`crate::acp_steer`])
//! - a prompt of `/compact` or `/compact <focus>` → sums up the conversation so
//!   far, as the same words do in the app, and says what came of it ([`COMPACT`]
//!   in the capabilities says so)
//! - `session/close` → stops the session's prompt and its MCP servers
//! - `session/prompt` → runs the engine in the session. An unknown `sessionId` is a JSON-RPC error (-32602).
//! - `session/cancel` (notification) → aborts the running prompt; the
//!   prompt answers `{stopReason: "cancelled"}`
//! - `session/update` notifications: `agent_message_chunk` (streamed text),
//!   `agent_thought_chunk` (the model's thinking, where the provider tells it),
//!   `plan` (the whole plan after each change, see [`crate::acp_plan`]),
//!   `tool_call` (start: what runs, see [`crate::acp_steps`]) and `tool_call_update`
//!   (completion, same `call-<n>` id as the start: what it printed and what it
//!   changed, see [`crate::acp_changes`]). A call that takes the model long to
//!   write is `pending` until it starts, and a long pause before another try at
//!   the provider is a step too (see [`crate::acp_waits`])
//! - `session/request_permission`: about the step it names, with that step's
//!   id and what is to run. A sub-agent's own call gets a step for it
//!   ([`INSTRUCTION_WRITE`] marks one that only a person may answer: it is about a
//!   change to `AGENTS.md` or `CLAUDE.md`)
//! - prompt result: `{stopReason: "end_turn" | "max_tokens" | "refusal" | …}`
//!
//! Ordering: every outbound line (updates and permission requests alike)
//! goes through one queue and is written as it arrives, in the order the
//! engine produced it.
//!
//! Deliberately not yet: fs proxies (Teumi tools run locally in the session
//! cwd), MCP-over-ACP passthrough.

use crate::acp_changes::{
    self, change_ahead, change_then, held_before, Changed, Changes, FileChange, Names,
};
use crate::acp_plan::Plan;
use crate::acp_settings::Settings;
use crate::acp_steer::{self, Words, DELIVERED, DROPPED, IDLE, SIDE_QUESTION, STEER};
use crate::acp_steps::{Step, Steps};
use crate::acp_waits::{Told, Waits};
use crate::mcp_lineup::McpStart;
use crate::{
    acp_prompt, acp_servers, begin_mcp_servers, build_agent_with, config, AgentSinks, Cli,
};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex, MutexGuard};
use std::time::Duration;
use teumi_core::instructions::ProposedWrite;
use teumi_core::{
    ApprovalDenial, Attachment, Role, SessionEvent, SessionId, StreamDelta, ToolActivity, ToolCall,
};
use teumi_types::goal::GoalCommand;
use teumi_view::gen_ui::PlainStream;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// The key in `_meta` for a change to `AGENTS.md` or `CLAUDE.md`, which steer
/// the agent. In the capabilities of the client, `true` promises that it puts
/// each such question before a person, also where it answers others by itself;
/// without it those writes stay refused. In those of the agent it says that
/// there are such questions, and in a question that this is one.
pub const INSTRUCTION_WRITE: &str = "com.howlerops.teumi/instructionWrite";

/// In the capabilities of the client, `true` says that it draws the `teumi-ui`
/// blocks of an answer itself (charts, tables, forms as JSON in a code fence).
/// Without it each of them is told as markdown, with every name and number.
/// In those of the agent it says that there are such blocks.
pub const UI_BLOCKS: &str = "com.howlerops.teumi/ui";

/// In the capabilities' `_meta`: a prompt of `/compact` sums up the conversation.
/// Without it such a prompt goes to the model as any other text.
pub const COMPACT: &str = "com.howlerops.teumi/compact";
/// The same: a prompt of `/goal` and what is to be true works until it is.
pub const GOAL: &str = "com.howlerops.teumi/goal";
/// The same: a prompt of `/review plan` has the plan read and updated.
pub const REVIEW_PLAN: &str = "com.howlerops.teumi/reviewPlan";

/// Events from the engine/UI layer that become ACP `session/update`
/// notifications.
pub enum AcUpdate {
    Delta(StreamDelta),
    Tool(ToolActivity),
    /// The end of a tool call (`done` is a `ToolActivity::Done`) that changed
    /// files.
    Ended {
        done: ToolActivity,
        changes: Changed,
    },
}

/// One item the engine side hands to the run loop, tagged with the prompt
/// run that produced it. The loop writes each one as it arrives.
pub enum RunEvent {
    /// A streamed delta or tool activity.
    Update { run: u64, update: AcUpdate },
    /// The engine waits for an answer about `call`. `agent` is the
    /// sub-agent that asks, if it is one.
    Ask {
        run: u64,
        request_id: u64,
        call: ToolCall,
        agent: Option<String>,
        instructions: Option<Guarded>,
    },
    /// Nobody answered in time.
    TimedOut { run: u64, request_id: u64 },
}

/// A question that only a person may answer: the change it is about, and how
/// long it waits (`None`: for good).
pub struct Guarded {
    write: ProposedWrite,
    wait: Option<Duration>,
}

impl Guarded {
    /// The value of [`INSTRUCTION_WRITE`] in the question.
    fn told(&self) -> Value {
        let mut told = json!({"path": self.write.path, "file": self.write.file});
        if let Some(wait) = self.wait {
            told["timeoutMs"] = json!(wait.as_millis() as u64);
        }
        told
    }

    fn change(&self) -> FileChange {
        FileChange {
            path: self.write.path.clone(),
            before: self.write.before.clone(),
            after: self.write.after.clone(),
        }
    }
}

/// One JSON-RPC message read from stdin (line-delimited).
pub fn parse_message(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    serde_json::from_str(line.trim()).ok()
}

/// The `initialize` result. Version 1 is the current ACP protocol version.
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": true, "embeddedContext": false},
            // stdio is a must and has no field.
            "mcpCapabilities": {"http": true, "sse": true},
            "sessionCapabilities": {"close": {}},
            "_meta": {INSTRUCTION_WRITE: true, STEER: true, SIDE_QUESTION: true, COMPACT: true, UI_BLOCKS: true,
                GOAL: true, REVIEW_PLAN: true}
        },
        "authMethods": []
    })
}

/// A `session/update` notification.
fn update_notification(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": update}
    })
}

/// Build a `session/update` notification for a streamed chunk: `kind` is
/// `agent_message_chunk` or `agent_thought_chunk`.
pub fn chunk_notification(session_id: &str, kind: &str, text: &str) -> Value {
    let content = json!({"type": "text", "text": text});
    update_notification(
        session_id,
        json!({"sessionUpdate": kind, "content": content}),
    )
}

/// Build a `session/update` that starts a tool call.
pub fn tool_call_notification(
    session_id: &str,
    tool_call_id: &str,
    step: &Step,
    status: &str,
) -> Value {
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": tool_call_id,
        "status": status
    });
    step.put_into(&mut update);
    update_notification(session_id, update)
}

/// Build a `session/update` that changes an existing tool call (its status,
/// and optionally its title and what came of it). `tool_call_id` is the id the start used.
pub fn tool_call_update_notification(
    session_id: &str,
    tool_call_id: &str,
    title: Option<&str>,
    status: &str,
    content: Option<Value>,
) -> Value {
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "status": status
    });
    if let Some(content) = content {
        update["content"] = content;
    }
    if let Some(title) = title {
        update["title"] = json!(title);
    }
    update_notification(session_id, update)
}

/// Build a `session/request_permission` agent→client request for one tool
/// call (Phase: ACP permission requests). `step` is the call it is about, as
/// its `tool_call` told of it, and `change` what it would do to its file. Options follow the ACP vocabulary; the client
/// answers with `{outcome: {outcome: "selected", optionId}}` or
/// `{outcome: {outcome: "cancelled"}}`.
pub fn permission_request(
    session_id: &str,
    tool_call_id: &str,
    step: &Step,
    change: Option<Value>,
    request_id: u64,
) -> Value {
    let mut call = json!({"toolCallId": tool_call_id});
    step.put_into(&mut call);
    if let Some(change) = change {
        call["content"] = json!([change]);
    }
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": call,
            // `optionId` is the schema's field name (PermissionOption:
            // optionId, name, kind); the answer echoes it back, and
            // `parse_permission_response` compares it.
            "options": [
                {"kind": "allow_once", "optionId": "allow", "name": "Allow"},
                {"kind": "reject_once", "optionId": "deny", "name": "Deny"}
            ]
        }
    })
}

/// Whether the client puts questions about instruction files before a person
/// (see [`INSTRUCTION_WRITE`]).
fn shows_instruction_writes(initialize: &Value) -> bool {
    initialize["clientCapabilities"]["_meta"][INSTRUCTION_WRITE] == true
}

/// Parse the client's outcome: true = allow.
pub fn parse_permission_response(response: &Value) -> bool {
    let outcome = response
        .get("outcome")
        .or_else(|| response.pointer("/result/outcome"));
    match outcome {
        Some(o) if o.get("outcome").and_then(|v| v.as_str()) == Some("selected") => {
            o.get("optionId").and_then(|v| v.as_str()) == Some("allow")
        }
        _ => false,
    }
}

/// Map an engine stop reason to the ACP stopReason vocabulary.
pub fn stop_reason_to_acp(reason: teumi_core::StopReason) -> &'static str {
    match reason {
        teumi_core::StopReason::EndTurn => "end_turn",
        teumi_core::StopReason::MaxTokens => "max_tokens",
        teumi_core::StopReason::ToolUse | teumi_core::StopReason::Other => "end_turn",
    }
}

/// Pure request router (unit-testable): given a request method and params,
/// decide the response result and whether a session was created. The run
/// loop owns I/O; this owns semantics.
pub fn route_initialize(params: &Value) -> Value {
    let _ = params;
    initialize_result()
}

/// The answer to `session/new` and `session/load`. A load does not need the id
/// that the client sent; clients of before read it.
fn session_result(session_id: &str, settings: &Settings, engine: &teumi_core::Engine) -> Value {
    json!({
        "sessionId": session_id,
        "modes": settings.modes(engine),
        "configOptions": settings.options(engine)
    })
}

/// Validate a session/load request: returns the id to load, which is that of a
/// Teumi session (from `session/new`, a run's footer or `teumi sessions`).
pub fn session_load_id(params: &Value) -> Option<String> {
    params
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(String::from)
        .filter(|s| !s.is_empty())
}

/// Validate a session/new request: returns the working directory.
pub fn session_new_cwd(params: &Value) -> Option<std::path::PathBuf> {
    params
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(std::path::PathBuf::from)
}

/// What a prompt of `/compact` wants kept in detail, empty when it says nothing
/// of that. `None` for any other prompt.
fn compact_focus(prompt: &str) -> Option<&str> {
    let rest = prompt.trim().strip_prefix("/compact")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

/// The effective session cwd: the editor-supplied value when present and a
/// real directory, else the launch directory. (Tested pure.)
pub fn session_cwd(params: &Value, launch_dir: &std::path::Path) -> std::path::PathBuf {
    match session_new_cwd(params) {
        Some(cwd) if cwd.is_dir() => cwd,
        _ => launch_dir.to_path_buf(),
    }
}

/// Build the per-session Engine: a cheap clone of the base engine with
/// `working_dir` pinned to the session cwd — every tool call (bash, edit,
/// write, skills) then runs in the editor's project, not the launch dir.
/// Providers, tool registry, store, and background-subagent registry are
/// Arc-shared across sessions. A session whose client brings MCP servers has a
/// registry of its own, with the same tools and those servers, which start now.
fn session_engine(
    base: &teumi_core::Engine,
    cwd: PathBuf,
    servers: Vec<McpStart>,
) -> teumi_core::Engine {
    let mut engine = base.clone();
    if !servers.is_empty() {
        let mut tools = teumi_core::ToolRegistry::clone(&base.tools);
        tools.set_mcp(acp_servers::begin(servers, base.tools.mcp()));
        engine.tools = Arc::new(tools);
    }
    engine.config.working_dir = cwd;
    engine
}

/// Tool-call id bookkeeping for one prompt run. A tool activity that carries
/// the model's `call_id` is paired exactly: its completion is the one with the
/// same `call_id`. Activity without a call id (older peers) is matched to its
/// start by tool name, first in first out. Ids are `call-<n>`; a completion
/// with no open start gets a fresh id rather than reusing another call's.
#[derive(Default)]
pub struct ToolCallIds {
    counter: u64,
    open: HashMap<String, VecDeque<String>>,
    by_call_id: HashMap<String, String>,
    /// How each call is told.
    steps: Steps,
    /// The calls of sub-agents that were asked about and have not ended. They
    /// have a step only because of the question.
    asked: Vec<Asked>,
    plan: Plan,
    waits: Waits,
    /// The step that says that the provider lets the run wait.
    pause: Option<String>,
    /// Tells the blocks of an answer as markdown. `None`: the client draws them.
    plain: Option<PlainStream>,
    spoken: Spoken,
}

/// Where the text of the run stands. A client puts chunks together with nothing
/// between them, so a message right after another one begins a paragraph.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Spoken {
    /// Nothing was said since the start or the last step.
    #[default]
    Nothing,
    Going,
    Ended,
}

/// A sub-agent's call with a step of its own (see [`ToolCallIds::asked`]).
struct Asked {
    id: String,
    request_id: u64,
    agent: String,
    /// The tool and what it acts on, as the sub-agent's progress names them.
    doing: (String, Option<String>),
    allowed: bool,
    /// What the question was about, when that is all there is to the step: a
    /// yes ends it.
    change: Option<Value>,
}

impl ToolCallIds {
    fn telling(steps: Steps, plan: Plan) -> Self {
        Self {
            steps,
            plan,
            ..Self::default()
        }
    }

    /// What the client is told of `text` that has come, and of what was held
    /// back when the message (or this try at it) is over.
    fn said(&mut self, update: &AcUpdate) -> Option<String> {
        let AcUpdate::Delta(delta) = update else {
            if matches!(update, AcUpdate::Tool(ToolActivity::Start { .. })) {
                self.spoken = Spoken::Nothing;
            }
            return self.unsaid();
        };
        let text = match (delta, &mut self.plain) {
            (StreamDelta::Text(text), None) => text.clone(),
            (StreamDelta::Text(text), Some(plain)) => plain.push(text),
            (StreamDelta::Done, _) => {
                let rest = self.unsaid();
                if rest.is_some() || self.spoken == Spoken::Going {
                    self.spoken = Spoken::Ended;
                }
                return rest;
            }
            // The answer broke off and comes again: half a block says nothing.
            (StreamDelta::Retrying { .. }, Some(plain)) => {
                *plain = PlainStream::default();
                return None;
            }
            _ => return None,
        };
        if text.is_empty() {
            return None;
        }
        match std::mem::replace(&mut self.spoken, Spoken::Going) {
            Spoken::Ended => Some(format!("\n\n{}", text.trim_start_matches('\n'))),
            _ => Some(text),
        }
    }

    fn unsaid(&mut self) -> Option<String> {
        let rest = self.plain.as_mut()?.finish();
        (!rest.is_empty()).then_some(rest)
    }

    /// The plan, when `update` has changed it.
    fn planned(&mut self, session_id: &str, update: &AcUpdate) -> Option<String> {
        match update {
            AcUpdate::Tool(activity) if self.plan.follow(activity) => self.plan_line(session_id),
            _ => None,
        }
    }

    fn plan_line(&self, session_id: &str) -> Option<String> {
        let plan = self.plan.told(&self.steps)?;
        Some(update_notification(session_id, plan).to_string())
    }

    /// The id of the running step that `call` belongs to. A command that is
    /// served by a file tool instead asks as that tool, under the command's
    /// call id with the tool's name behind it.
    fn running(&self, call: &ToolCall) -> Option<String> {
        let by_id = |id: &str| self.by_call_id.get(id).cloned();
        by_id(&call.id)
            .or_else(|| by_id(call.id.strip_suffix(&format!("-{}", call.name))?))
            .or_else(|| self.open.get(&call.name)?.back().cloned())
    }

    /// The lines for a question about `call`. `None` when it is about an
    /// instruction file and the change cannot be shown.
    fn ask(
        &mut self,
        session_id: &str,
        request_id: u64,
        call: &ToolCall,
        agent: Option<&str>,
        guarded: Option<&Guarded>,
    ) -> Option<Vec<String>> {
        let mut step = self.steps.step(&call.name, Some(&call.arguments));
        let mut change = None;
        if let Some(guarded) = guarded {
            change = Some(guarded.change().told(&self.steps)?);
            step = step.on(&guarded.write.path);
        }
        let question = |id: &str, step: &Step, change| {
            let mut ask = permission_request(session_id, id, step, change, request_id);
            if let Some(guarded) = guarded {
                ask["params"]["_meta"] = json!({INSTRUCTION_WRITE: guarded.told()});
            }
            ask.to_string()
        };
        let by_command = guarded.is_some_and(|guarded| guarded.write.by.is_some());
        let lesson = call.name == teumi_core::lessons::ASK;
        if by_command || lesson {
            // The command has run, and its step says what it printed: the change
            // that waits for a yes gets one of its own. So does a question that
            // belongs to no call.
            let write = &guarded?.write;
            let step = match lesson {
                true => step,
                false => self.steps.instruction_change(write, call),
            };
            let step = match agent {
                Some(agent) => step.by(agent),
                None => step,
            };
            let id = self.fresh();
            self.asked.push(Asked {
                id: id.clone(),
                request_id,
                agent: String::new(),
                doing: Default::default(),
                allowed: false,
                change: change.clone(),
            });
            return Some(vec![
                tool_call_notification(session_id, &id, &step, "in_progress").to_string(),
                question(&id, &step, change),
            ]);
        }
        let Some(agent) = agent else {
            let change = change.or_else(|| {
                let ahead = change_ahead(&call.name, &call.arguments, &self.steps.cwd);
                ahead?.told(&self.steps)
            });
            let id = self.running(call).unwrap_or_else(|| self.fresh());
            return Some(vec![question(&id, &step, change)]);
        };
        let (id, step) = (self.fresh(), step.by(agent));
        self.asked.push(Asked {
            id: id.clone(),
            request_id,
            agent: agent.to_string(),
            doing: (
                call.name.clone(),
                teumi_types::tool_title(&call.name, &call.arguments),
            ),
            allowed: false,
            change: None,
        });
        Some(vec![
            tool_call_notification(session_id, &id, &step, "in_progress").to_string(),
            // Its file may be one of a copy that it works in, so an ordinary
            // question shows no change.
            question(&id, &step, change),
        ])
    }

    /// A question was answered. A no ends the step of a sub-agent's call; the
    /// main run says itself how its own ends.
    fn answered(&mut self, session_id: &str, request_id: u64, allow: bool) -> Option<String> {
        let at = self.asked.iter().position(|a| a.request_id == request_id)?;
        if let (true, Some(change)) = (allow, self.asked[at].change.take()) {
            let id = self.asked.remove(at).id;
            let made = Some(json!([change]));
            let ended = tool_call_update_notification(session_id, &id, None, "completed", made);
            return Some(ended.to_string());
        }
        if allow {
            self.asked[at].allowed = true;
            return None;
        }
        let id = self.asked.remove(at).id;
        Some(tool_call_update_notification(session_id, &id, None, "failed", None).to_string())
    }

    /// Ends the steps of the calls that `update` shows to be over: their
    /// sub-agent does something else now, or has ended itself. How such a call
    /// went is not told, only that it is over.
    fn moved_on(&mut self, session_id: &str, update: &AcUpdate) -> Vec<String> {
        let AcUpdate::Tool(activity) = update else {
            return Vec::new();
        };
        let (label, doing) = match activity {
            ToolActivity::SubagentProgress {
                label,
                last_tool,
                last_title,
                ..
            } => (label, Some((last_tool.as_deref(), last_title))),
            ToolActivity::SubagentFinished { label, .. } => (label, None),
            _ => return Vec::new(),
        };
        self.end_asked(session_id, |asked| {
            let still = doing.is_some_and(|(tool, title)| {
                tool == Some(asked.doing.0.as_str()) && *title == asked.doing.1
            });
            asked.agent == *label && !still
        })
    }

    fn end_asked(&mut self, session_id: &str, over: impl Fn(&Asked) -> bool) -> Vec<String> {
        let (ended, open) = std::mem::take(&mut self.asked)
            .into_iter()
            .partition(|asked: &Asked| asked.allowed && over(asked));
        self.asked = open;
        ended
            .iter()
            .map(|a| tool_call_update_notification(session_id, &a.id, None, "completed", None))
            .map(|line| line.to_string())
            .collect()
    }

    /// The lines on what the run waits for, after `delta`.
    fn waited(&mut self, session_id: &str, update: &AcUpdate) -> Vec<String> {
        let AcUpdate::Delta(delta) = update else {
            return Vec::new();
        };
        let mut never = Vec::new();
        let told = self.waits.follow(delta, Instant::now(), &mut never);
        let mut lines = self.never_started(session_id, never);
        lines.extend(self.paused(session_id, told));
        lines
    }

    /// The line for the call that has been written for a while now.
    fn long_written(&mut self, session_id: &str) -> Option<String> {
        let writing = self.waits.take_due(Instant::now())?;
        let id = self.start(&writing.name, Some(&writing.call_id));
        let step = self.steps.being_written(&writing.name);
        Some(tool_call_notification(session_id, &id, &step, "pending").to_string())
    }

    /// Ends what only said that the run waits.
    fn end_waits(&mut self, session_id: &str) -> Vec<String> {
        let (never, told) = self.waits.end();
        let mut lines = self.never_started(session_id, never);
        lines.extend(self.paused(session_id, told));
        lines
    }

    fn never_started(&mut self, session_id: &str, calls: Vec<String>) -> Vec<String> {
        let ids = calls.iter().filter_map(|call| self.by_call_id.remove(call));
        ids.map(|id| tool_call_update_notification(session_id, &id, None, "failed", None))
            .map(|line| line.to_string())
            .collect()
    }

    fn paused(&mut self, session_id: &str, told: Told) -> Option<String> {
        let line = match told {
            Told::Nothing => return None,
            Told::GoesOn => {
                let id = self.pause.take()?;
                tool_call_update_notification(session_id, &id, None, "completed", None)
            }
            Told::Pause(title) => match &self.pause {
                Some(id) => {
                    let title = Some(title.as_str());
                    tool_call_update_notification(session_id, id, title, "in_progress", None)
                }
                None => {
                    let id = self.fresh();
                    let step = Step::plain(title, "other");
                    self.pause = Some(id.clone());
                    tool_call_notification(session_id, &id, &step, "in_progress")
                }
            },
        };
        Some(line.to_string())
    }

    fn fresh(&mut self) -> String {
        self.counter += 1;
        format!("call-{}", self.counter)
    }

    fn start(&mut self, name: &str, call_id: Option<&str>) -> String {
        let id = self.fresh();
        match call_id {
            Some(call_id) => {
                self.by_call_id.insert(call_id.to_string(), id.clone());
            }
            None => self
                .open
                .entry(name.to_string())
                .or_default()
                .push_back(id.clone()),
        }
        id
    }

    fn finish(&mut self, name: &str, call_id: Option<&str>) -> String {
        let started = match call_id {
            Some(call_id) => self.by_call_id.remove(call_id),
            None => self.open.get_mut(name).and_then(VecDeque::pop_front),
        };
        started.unwrap_or_else(|| self.fresh())
    }
}

fn status_for(is_error: bool) -> &'static str {
    if is_error {
        "failed"
    } else {
        "completed"
    }
}

/// Frame one engine update as a `session/update` line for `session_id`.
/// Tool completions reuse the start's `call-<n>` id from `tools`.
pub fn update_to_line(
    update: &AcUpdate,
    session_id: &str,
    tools: &mut ToolCallIds,
) -> Option<String> {
    match update {
        AcUpdate::Delta(StreamDelta::Text(t)) if !t.is_empty() => {
            Some(chunk_notification(session_id, "agent_message_chunk", t).to_string())
        }
        AcUpdate::Delta(StreamDelta::Reasoning(t)) if !t.is_empty() => {
            Some(chunk_notification(session_id, "agent_thought_chunk", t).to_string())
        }
        AcUpdate::Delta(_) => None,
        AcUpdate::Tool(ToolActivity::Start {
            name,
            call_id,
            arguments,
        }) => {
            let step = tools.steps.step(name, arguments.as_ref());
            if tools.waits.starts(call_id.as_deref()) {
                let id = tools.by_call_id.get(call_id.as_deref()?)?;
                let mut started =
                    tool_call_update_notification(session_id, id, None, "in_progress", None);
                step.put_into(&mut started["params"]["update"]);
                return Some(started.to_string());
            }
            let id = tools.start(name, call_id.as_deref());
            Some(tool_call_notification(session_id, &id, &step, "in_progress").to_string())
        }
        AcUpdate::Tool(done @ ToolActivity::Done { .. }) => {
            ended_line(done, &Changed::default(), session_id, tools)
        }
        AcUpdate::Ended { done, changes } => ended_line(done, changes, session_id, tools),
        // Sub-agent state changes and background completions have no ACP
        // counterpart yet; the row itself is updated by Progress/Finished.
        AcUpdate::Tool(ToolActivity::SubagentState { .. })
        | AcUpdate::Tool(ToolActivity::BackgroundFinished { .. })
        | AcUpdate::Tool(ToolActivity::Job { .. } | ToolActivity::Screen { .. }) => None,
        AcUpdate::Tool(ToolActivity::SubagentStarted { id, label, .. }) => Some(
            tool_call_notification(
                session_id,
                id,
                &Step::plain(format!("subagent: {label}"), "think"),
                "in_progress",
            )
            .to_string(),
        ),
        AcUpdate::Tool(ToolActivity::SubagentProgress {
            id,
            turns,
            tokens,
            last_tool,
            ..
        }) => {
            let note = match last_tool {
                Some(tool) => format!("turn {turns} · {tokens} tok · {tool}"),
                None => format!("turn {turns} · {tokens} tok"),
            };
            Some(
                tool_call_update_notification(session_id, id, Some(&note), "in_progress", None)
                    .to_string(),
            )
        }
        AcUpdate::Tool(ToolActivity::SubagentFinished {
            id,
            tokens,
            turns,
            is_error,
            ..
        }) => Some(
            tool_call_update_notification(
                session_id,
                id,
                Some(&format!("{turns} turns · {tokens} tok")),
                status_for(*is_error),
                None,
            )
            .to_string(),
        ),
    }
}

/// The line for the end of a tool call, with what came of it.
fn ended_line(
    done: &ToolActivity,
    changes: &Changed,
    session_id: &str,
    tools: &mut ToolCallIds,
) -> Option<String> {
    let ToolActivity::Done {
        name,
        is_error,
        call_id,
        output,
        ..
    } = done
    else {
        return None;
    };
    let id = tools.finish(name, call_id.as_deref());
    let (texts, names) = (&changes.texts, &changes.names);
    let content = acp_changes::content(&tools.steps, name, *is_error, output.as_deref(), texts);
    let told = content
        .iter()
        .flat_map(|content| content.as_array())
        .flatten();
    let told = told.filter(|part| part["type"] == "diff").count();
    let status = status_for(*is_error);
    let mut line = tool_call_update_notification(session_id, &id, None, status, content);
    if let Some(meta) = names.meta(told, &tools.steps) {
        line["params"]["update"]["_meta"] = meta;
    }
    Some(line.to_string())
}

/// One message of a conversation that is told again. `n` tells it apart from
/// the one next to it.
fn told_again(session_id: &str, kind: &str, n: usize, content: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {"sessionUpdate": kind, "messageId": n.to_string(), "content": content}
        }
    })
    .to_string()
}

/// The conversation of a session as `session/update` lines, which a client
/// gets before the answer to `session/load`: what was asked, said and called.
/// What a rewind left is out, and so is what the user ran for themselves only
/// (`!!`). A call that never ended has failed.
/// Without `draws` the blocks of an answer are told as markdown.
pub fn replay_lines(
    events: &[SessionEvent],
    session_id: &str,
    steps: Steps,
    draws: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut tools = ToolCallIds::telling(steps, Plan::of(events));
    let mut open: Vec<ToolCall> = Vec::new();
    let mut closing = teumi_types::closing::ClosingCheck::default();
    // What the files held before the calls of this turn, in the order in which
    // those ran.
    let mut before: Vec<(&str, Option<String>)> = Vec::new();
    let cwd = tools.steps.cwd.clone();
    // The files of the command or the sweep that runs, which has no text left.
    let mut names = Names::default();
    let done = |call: &ToolCall, is_error, output, changes: Changed| AcUpdate::Ended {
        done: ToolActivity::Done {
            name: call.name.clone(),
            is_error,
            bytes: 0,
            call_id: Some(call.id.clone()),
            output,
        },
        changes,
    };
    let text = |text: &str| json!({"type": "text", "text": text});
    for (n, event) in teumi_types::branch::live_events(events).iter().enumerate() {
        let user = |content| told_again(session_id, "user_message_chunk", n, content);
        // "All is well" to a closing check is no answer: the one before it is.
        if closing.read(event) {
            continue;
        }
        match event {
            SessionEvent::Task {
                text: task,
                attachments,
            } => {
                lines.push(user(text(task)));
                lines.extend(attachments.iter().map(|attachment| match attachment {
                    Attachment::Image { media_type, data } => {
                        user(json!({"type": "image", "mimeType": media_type, "data": data}))
                    }
                    Attachment::Document { name, .. } => user(text(&format!("[{name}]"))),
                }));
            }
            SessionEvent::UserShell {
                command,
                output,
                private: false,
                ..
            } => lines.push(user(text(&format!("! {command}\n{output}")))),
            SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
                before.clear();
                if !message.content.is_empty() {
                    let content = teumi_types::goal::without_claim(&message.content);
                    let said = match draws {
                        true => text(&content),
                        false => text(&teumi_view::gen_ui::plain(&content)),
                    };
                    lines.push(told_again(session_id, "agent_message_chunk", n, said));
                }
                for call in &message.tool_calls {
                    let start = AcUpdate::Tool(ToolActivity::Start {
                        name: call.name.clone(),
                        call_id: Some(call.id.clone()),
                        arguments: Some(call.arguments.clone()),
                    });
                    lines.extend(update_to_line(&start, session_id, &mut tools));
                    open.push(call.clone());
                }
            }
            SessionEvent::ToolResult { call_id, outcome } => {
                if let Some(at) = open.iter().position(|call| call.id == *call_id) {
                    let call = open.remove(at);
                    let change = match outcome.is_error {
                        true => None,
                        false => change_then(&call.name, &call.arguments, &cwd, &mut before),
                    };
                    let output = Some(outcome.content.clone());
                    let own = matches!(call.name.as_str(), "write" | "edit" | "edit_lines");
                    let failed = outcome.is_error && call.name == "replace";
                    let named = std::mem::take(&mut names);
                    let changes = Changed {
                        texts: change.into_iter().collect(),
                        names: if own || failed {
                            Names::default()
                        } else {
                            named
                        },
                    };
                    let end = done(&call, outcome.is_error, output, changes);
                    lines.extend(update_to_line(&end, session_id, &mut tools));
                }
            }
            SessionEvent::Checkpoint { .. } => {
                before.extend(held_before(event));
                names.add(event);
            }
            _ => {}
        }
    }
    for call in &open {
        let end = done(call, true, None, Changed::default());
        lines.extend(update_to_line(&end, session_id, &mut tools));
    }
    lines.extend(tools.plan_line(session_id));
    lines
}

/// Shared state between the run loop and the engine sinks: which prompt run
/// is active, the ordered event queue, and the open
/// permission requests.
pub(crate) struct AcpHub {
    events: mpsc::UnboundedSender<RunEvent>,
    /// The run that goes on, and its folder.
    active: Mutex<Option<(u64, PathBuf)>>,
    changes: Changes,
    run_ids: AtomicU64,
    permission_ids: AtomicU64,
    pending_permissions: Mutex<HashMap<u64, std_mpsc::Sender<Answer>>>,
    /// How long a question waits that only a person may answer.
    person_wait: Option<Duration>,
}

/// The answer to a permission request.
type Answer = Result<(), ApprovalDenial>;

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl AcpHub {
    /// The hub plus the receiver the run loop drains, in order.
    pub(crate) fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<RunEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let hub = Self {
            events,
            active: Mutex::new(None),
            changes: Changes::default(),
            run_ids: AtomicU64::new(1),
            permission_ids: AtomicU64::new(1),
            pending_permissions: Mutex::new(HashMap::new()),
            person_wait: teumi_server::hub::default_approval_timeout(),
        };
        (Arc::new(hub), rx)
    }

    /// Engine sinks wired to this hub (approvals, streamed deltas, tool
    /// activity). Events fired while no prompt is running are dropped.
    pub(crate) fn sinks(self: &Arc<Self>) -> AgentSinks {
        let approver_hub = Arc::clone(self);
        let delta_hub = Arc::clone(self);
        let tool_hub = Arc::clone(self);
        let file_hub = Arc::clone(self);
        AgentSinks {
            approver: Some(Arc::new(move |ask: &teumi_core::ApprovalAsk<'_>| {
                approver_hub.request_permission(ask)
            })),
            on_delta: Some(Arc::new(move |d: StreamDelta| {
                delta_hub.emit(AcUpdate::Delta(d));
            })),
            on_tool_event: Some(Arc::new(move |t: ToolActivity| {
                tool_hub.tool(t);
            })),
            on_checkpoint: Some(Arc::new(move |event: &SessionEvent| {
                file_hub.changes.checkpoint(event);
            })),
        }
    }

    fn next_run_id(&self) -> u64 {
        self.run_ids.fetch_add(1, Ordering::Relaxed)
    }

    fn begin_run(&self, run: u64, cwd: PathBuf) {
        self.changes.clear();
        *locked(&self.active) = Some((run, cwd));
    }

    fn end_run(&self) {
        *locked(&self.active) = None;
    }

    /// The run that goes on, if one does.
    fn run(&self) -> Option<u64> {
        locked(&self.active).as_ref().map(|(run, _)| *run)
    }

    fn tool(&self, activity: ToolActivity) {
        let cwd = locked(&self.active).as_ref().map(|(_, cwd)| cwd.clone());
        let changes = match cwd {
            Some(cwd) => self.changes.follow(&activity, &cwd),
            None => return,
        };
        self.emit(match changes.texts.is_empty() && changes.names.is_empty() {
            true => AcUpdate::Tool(activity),
            false => AcUpdate::Ended {
                done: activity,
                changes,
            },
        });
    }

    fn emit(&self, update: AcUpdate) {
        if let Some(run) = self.run() {
            let _ = self.events.send(RunEvent::Update { run, update });
        }
    }

    /// Engine approver: queue the permission request in the ordered stream,
    /// then park until the editor answers. The session is the run's own.
    fn request_permission(&self, ask: &teumi_core::ApprovalAsk<'_>) -> bool {
        let Some(run) = self.run() else {
            return false;
        };
        let request_id = self.permission_ids.fetch_add(1, Ordering::Relaxed);
        let (respond, receive) = std_mpsc::channel();
        locked(&self.pending_permissions).insert(request_id, respond);
        let wait = ask.instructions.and(self.person_wait);
        // The work is done, and the answer stands there already.
        let lesson = ask.call.name == teumi_core::lessons::ASK;
        let wait = wait.map(|wait| {
            if lesson {
                wait.min(teumi_core::lessons::WAIT)
            } else {
                wait
            }
        });
        let _ = self.events.send(RunEvent::Ask {
            run,
            request_id,
            call: ask.call.clone(),
            agent: ask.agent.map(str::to_string),
            instructions: ask
                .instructions
                .cloned()
                .map(|write| Guarded { write, wait }),
        });
        // Park the engine task until the editor answers (or the run is
        // cancelled, which denies it).
        let answer = tokio::task::block_in_place(|| {
            if let Some(wait) = wait {
                match receive.recv_timeout(wait) {
                    Ok(answer) => return answer,
                    // An answer that comes at this very moment counts: it took
                    // the request out first.
                    Err(_)
                        if locked(&self.pending_permissions)
                            .remove(&request_id)
                            .is_some() =>
                    {
                        let _ = self.events.send(RunEvent::TimedOut { run, request_id });
                        return Err(ApprovalDenial::TimedOut);
                    }
                    Err(_) => {}
                }
            }
            receive.recv().unwrap_or(Err(ApprovalDenial::Denied))
        });
        answer.map_err(teumi_core::note_approval_denial).is_ok()
    }

    fn answer_permission(&self, request_id: u64, answer: Answer) {
        if let Some(respond) = locked(&self.pending_permissions).remove(&request_id) {
            let _ = respond.send(answer);
        }
    }

    fn deny_pending_permissions(&self) {
        for (_, respond) in locked(&self.pending_permissions).drain() {
            let _ = respond.send(Err(ApprovalDenial::Denied));
        }
    }
}

/// An ACP session: the Teumi session plus a per-session Engine clone whose
/// working_dir follows the editor-supplied cwd.
struct AcSession {
    /// The Teumi session, which is saved from its first prompt on.
    id: SessionId,
    engine: teumi_core::Engine,
    /// Its client's MCP servers. The engine has their tools.
    servers: Vec<McpStart>,
    /// The plan between two prompts. A running one has it.
    plan: Plan,
    /// What the client changed. The engine is under it.
    settings: Settings,
    /// Its first prompt got somewhere, so it is saved.
    said: bool,
    /// Gone with the session, which ends what goes on beside it.
    open: watch::Sender<()>,
}

impl AcSession {
    fn save_settings(&mut self) {
        if self.said {
            self.settings.save(&self.engine, self.id);
        }
    }
}

/// The prompt run the loop is waiting on.
struct Running {
    run: u64,
    session_id: String,
    request_id: Value,
    task: tokio::task::JoinHandle<()>,
    tools: ToolCallIds,
    /// How many pictures the prompt brought.
    pictures: usize,
    words: Words,
}

/// What a prompt came to.
enum Outcome {
    Ran(teumi_core::RunSummary),
    /// It was `/compact`: what to tell of it.
    Compacted(String),
}

/// A finished run: (run id, outcome).
type Done = (u64, teumi_core::Result<Outcome>);

/// The loop's state. Owns the single stdout queue and all session bookkeeping.
struct Server {
    write: mpsc::UnboundedSender<String>,
    base: teumi_core::Engine,
    launch_dir: PathBuf,
    hub: Arc<AcpHub>,
    sessions: HashMap<String, AcSession>,
    running: Option<Running>,
    done: mpsc::UnboundedSender<Done>,
    /// The client puts questions about instruction files before a person.
    shows_instruction_writes: bool,
    /// The client draws the blocks of an answer (see [`UI_BLOCKS`]).
    draws: bool,
    /// The approval mode is a flag of this run: it goes before a saved one.
    mode_flagged: bool,
}

/// How often a word that waits is looked after.
const TAKEN_CHECK: Duration = Duration::from_millis(100);

impl Server {
    fn words_wait(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.words.waiting())
    }

    /// When the client is told that the model writes a long call.
    fn long_written_at(&self) -> Option<Instant> {
        self.running.as_ref()?.tools.waits.due()
    }

    fn tell_long_written(&mut self) {
        let running = self.running.as_mut();
        let line = running.and_then(|r| r.tools.long_written(&r.session_id));
        self.send_all(line.into_iter().collect());
    }

    fn reply(&self, line: String) {
        let _ = self.write.send(line);
    }

    fn send_all(&self, lines: Vec<String>) {
        lines.into_iter().for_each(|line| self.reply(line));
    }

    fn reply_err(&self, id: Option<Value>, code: i64, message: &str) {
        self.reply(json_error(id, code, message));
    }

    /// The folder of the request and its MCP servers, or what is wrong.
    fn setup(&self, params: &Value) -> Result<(PathBuf, Vec<McpStart>), String> {
        let cwd = session_cwd(params, &self.launch_dir);
        let servers = acp_servers::of(params, &cwd)?;
        Ok((cwd, servers))
    }

    fn new_session(&mut self, id: Option<Value>, params: &Value) {
        let (cwd, servers) = match self.setup(params) {
            Ok(setup) => setup,
            Err(why) => return self.reply_err(id, -32602, &why),
        };
        let session = SessionId::new_v4();
        let mut engine = session_engine(&self.base, cwd, servers.clone());
        let mut settings = Settings::default();
        settings.rule(&mut engine);
        let acp = session.to_string();
        let result = session_result(&acp, &settings, &engine);
        self.reply(json_response(id, result));
        let entry = AcSession {
            id: session,
            engine,
            servers,
            plan: Plan::default(),
            settings,
            said: false,
            open: watch::Sender::new(()),
        };
        self.sessions.insert(acp, entry);
    }

    /// Goes on with a session of this process or a saved one. The client is
    /// told the conversation first, as the protocol wants it.
    async fn load_session(&mut self, id: Option<Value>, params: &Value) {
        let Some(acp) = session_load_id(params) else {
            return self.reply_err(id, -32602, "missing sessionId");
        };
        let (cwd, servers) = match self.setup(params) {
            Ok(setup) => setup,
            Err(why) => return self.reply_err(id, -32602, &why),
        };
        if self.running.as_ref().is_some_and(|r| r.session_id == acp) {
            return self.reply_err(id, -32000, "a prompt is running in this session");
        }
        let missing = |why: &str| {
            json!({
                "jsonrpc": "2.0", "id": id.clone().unwrap_or(Value::Null),
                "error": {
                    "code": -32002,
                    "message": format!("no saved session {acp}: {why}"),
                    "data": {"sessionId": acp}
                }
            })
            .to_string()
        };
        let Ok(session) = acp.parse::<SessionId>() else {
            return self.reply(missing("that is no session id of Teumi"));
        };
        let events = match self.base.store.load(session).await {
            Ok(events) if !events.is_empty() => events,
            // Started here, and nothing was said in it yet.
            _ if self.sessions.contains_key(&acp) => Vec::new(),
            Ok(_) => return self.reply(missing("nothing was said in it")),
            Err(error) => return self.reply(missing(&error.to_string())),
        };
        let mut engine = session_engine(&self.base, cwd, servers.clone());
        for line in replay_lines(&events, &acp, Steps::of(&engine), self.draws) {
            self.reply(line);
        }
        // One of this process goes on with what the client changed in it.
        let before = self.sessions.get(&acp).map(|s| s.settings.clone());
        let mut settings = before.unwrap_or_default();
        settings.rule(&mut engine);
        // It asks as it did before, unless this run was told otherwise.
        let saved = self.base.store.saved_approval_mode(session);
        if let Some(saved) = saved.filter(|_| !self.mode_flagged) {
            let approvals = &mut engine.config.approvals;
            approvals.mode = approvals.mode.stricter(saved);
        }
        // And it goes on planning. A flag says how much is asked, not that the plan is over.
        if self.base.store.saved_plan_state(session).planning {
            engine.config.phase = teumi_types::Phase::Plan;
        }
        let result = session_result(&acp, &settings, &engine);
        self.reply(json_response(id, result));
        let entry = AcSession {
            id: session,
            engine,
            servers,
            plan: Plan::of(&events),
            settings,
            said: !events.is_empty(),
            open: watch::Sender::new(()),
        };
        self.sessions.insert(acp, entry);
    }

    /// Route one inbound JSON-RPC message.
    async fn on_message(&mut self, message: Value) {
        let id = message.get("id").cloned();
        let Some(method) = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            // A response to one of our requests: permission decisions route
            // by id.
            if let Some(request_id) = id.as_ref().and_then(Value::as_u64) {
                let allow = parse_permission_response(&message);
                if let Some(running) = self.running.as_mut() {
                    let (session, tools) = (&running.session_id, &mut running.tools);
                    if let Some(line) = tools.answered(session, request_id, allow) {
                        let _ = self.write.send(line);
                    }
                }
                let answer = allow.then_some(()).ok_or(ApprovalDenial::Denied);
                self.hub.answer_permission(request_id, answer);
            }
            return;
        };
        let params = message["params"].clone();
        match method.as_str() {
            "initialize" => {
                self.shows_instruction_writes = shows_instruction_writes(&params);
                self.draws = params["clientCapabilities"]["_meta"][UI_BLOCKS] == true;
                self.reply(json_response(id, route_initialize(&params)));
            }
            "session/load" => self.load_session(id, &params).await,
            "session/new" => self.new_session(id, &params),
            "session/set_mode" => match self.set(&params, "mode", &params["modeId"]) {
                Ok(_) => self.reply(json_response(id, json!({}))),
                Err(why) => self.reply_err(id, -32602, &why),
            },
            "session/set_config_option" => {
                let option = params["configId"].as_str().unwrap_or_default();
                match self.set(&params, option, &params["value"]) {
                    Ok(all) => self.reply(json_response(id, json!({"configOptions": all}))),
                    Err(why) => self.reply_err(id, -32602, &why),
                }
            }
            "session/close" => {
                let session_id = params.get("sessionId").and_then(Value::as_str);
                let session_id = session_id.unwrap_or_default();
                self.cancel(session_id);
                // Its MCP servers stop with its engine.
                match self.sessions.remove(session_id) {
                    Some(_) => self.reply(json_response(id, json!({}))),
                    None => self.reply_err(id, -32002, "unknown sessionId"),
                }
            }
            "session/prompt" => self.prompt(id, &params),
            "session/cancel" => {
                // A notification: no response is written for it.
                if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
                    self.cancel(session_id);
                }
            }
            other if other.strip_prefix('_') == Some(STEER) => self.steer(id, &params),
            other if other.strip_prefix('_') == Some(SIDE_QUESTION) => {
                self.side_question(id, &params);
            }
            _ => {
                if id.is_some() {
                    self.reply_err(id, -32601, "method not found");
                }
            }
        }
    }

    /// Changes one setting of a session, for a running prompt as well, and
    /// tells the client. The answer is all of the session's options.
    fn set(&mut self, params: &Value, option: &str, value: &Value) -> Result<Value, String> {
        let session_id = params["sessionId"].as_str().unwrap_or_default();
        let session = self.sessions.get_mut(session_id);
        let session = session.ok_or_else(|| format!("unknown sessionId: {session_id}"))?;
        let (settings, engine) = (&mut session.settings, &session.engine);
        settings.set_option(engine, option, value)?;
        let mode = (option == "mode").then(|| settings.mode_id(engine));
        let options = settings.options(engine);
        session.save_settings();
        if let Some(mode) = mode {
            let update = json!({"sessionUpdate": "current_mode_update", "currentModeId": mode});
            self.reply(update_notification(session_id, update).to_string());
        }
        let update = json!({"sessionUpdate": "config_option_update", "configOptions": options});
        self.reply(update_notification(session_id, update).to_string());
        Ok(options)
    }

    fn prompt(&mut self, id: Option<Value>, params: &Value) {
        let Some(session_id) = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return self.reply_err(id, -32602, "missing sessionId");
        };
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return self.reply_err(id, -32602, &format!("unknown sessionId: {session_id}"));
        };
        let (task, pictures) = match acp_prompt::read(params) {
            Ok(prompt) => prompt,
            Err(why) => return self.reply_err(id, -32602, &why),
        };
        if self.running.is_some() {
            return self.reply_err(id, -32000, "a prompt is already running");
        }
        // Which goal is set, and its end, are the session's to say.
        let store = &session.engine.store;
        let told = match teumi_types::goal::parse_command(&task) {
            Some(GoalCommand::Show) => Some(teumi_types::goal::shown(
                store.saved_goal(session.id).as_deref(),
            )),
            Some(GoalCommand::Clear) => match store.save_goal(session.id, None) {
                Ok(()) => Some(teumi_types::goal::CLEARED.to_string()),
                Err(error) => return self.reply_err(id, -32000, &error.to_string()),
            },
            _ => None,
        };
        if let Some(note) = told {
            let note = chunk_notification(&session_id, "agent_message_chunk", &note);
            self.reply(note.to_string());
            return self.reply(json_response(id, json!({"stopReason": "end_turn"})));
        }
        let focus = pictures.is_empty().then(|| compact_focus(&task)).flatten();
        if focus.is_some() && !session.said {
            let note = "nothing to compact: nothing was said yet";
            let note = chunk_notification(&session_id, "agent_message_chunk", note);
            self.reply(note.to_string());
            return self.reply(json_response(id, json!({"stopReason": "end_turn"})));
        }
        acp_servers::again(&session.servers, session.engine.tools.mcp());
        let plan = std::mem::take(&mut session.plan);
        let mut tools = ToolCallIds::telling(Steps::of(&session.engine), plan);
        tools.plain = (!self.draws).then(PlainStream::default);
        let words = Words::default();
        let count = pictures.len();
        let (id_of_session, engine) = (session.id, session.engine.clone());
        let (run, handle) = match focus {
            Some(focus) => self.compact(id_of_session, engine, focus.to_string()),
            None => self.start(id_of_session, engine, &words, task, pictures),
        };
        self.running = Some(Running {
            run,
            session_id,
            request_id: id.unwrap_or(Value::Null),
            task: handle,
            tools,
            pictures: count,
            words,
        });
    }

    /// Starts a run of the engine. The caller keeps what it returns in
    /// [`Self::running`].
    fn start(
        &self,
        session: SessionId,
        mut engine: teumi_core::Engine,
        words: &Words,
        task: String,
        pictures: Vec<Attachment>,
    ) -> (u64, tokio::task::JoinHandle<()>) {
        engine.config.ask_for_instructions = self.shows_instruction_writes;
        engine.config.guard_instructions = true;
        // A yes has to be a person's here too. Without one it only counts.
        if let Some(lessons) = &mut engine.config.lessons {
            lessons.ask &= self.shows_instruction_writes;
        }
        words.reach(&mut engine);
        let run = self.hub.next_run_id();
        self.hub.begin_run(run, engine.config.working_dir.clone());
        let done = self.done.clone();
        let handle = tokio::spawn(async move {
            let outcome = engine.run_task_in(session, &task, pictures).await;
            let _ = done.send((run, outcome.map(Outcome::Ran)));
        });
        (run, handle)
    }

    /// Sums up the conversation so far. It takes the place of a run, so no
    /// prompt gets between, and a cancel stops it with nothing changed.
    fn compact(
        &self,
        session: SessionId,
        engine: teumi_core::Engine,
        focus: String,
    ) -> (u64, tokio::task::JoinHandle<()>) {
        let run = self.hub.next_run_id();
        self.hub.begin_run(run, engine.config.working_dir.clone());
        let done = self.done.clone();
        let handle = tokio::spawn(async move {
            let focus = Some(focus.as_str()).filter(|focus| !focus.is_empty());
            let outcome = engine.compact_session(session, focus).await;
            let outcome = outcome.map(|outcome| Outcome::Compacted(outcome.note));
            let _ = done.send((run, outcome));
        });
        (run, handle)
    }

    /// A word for the prompt that is running. Its answer comes with
    /// [`Self::tell_taken`], or when the prompt ends.
    fn steer(&mut self, id: Option<Value>, params: &Value) {
        let session_id = params["sessionId"].as_str().unwrap_or_default();
        if !self.sessions.contains_key(session_id) {
            return self.reply_err(id, -32602, &format!("unknown sessionId: {session_id}"));
        }
        let word = match acp_steer::word(params) {
            Ok(word) => word,
            Err(why) => return self.reply_err(id, -32602, &why),
        };
        match self.running.as_mut() {
            Some(running) if running.session_id == session_id => running.words.add(id, word),
            _ => self.became(vec![id], IDLE),
        }
    }

    /// Answers the requests of words that `outcome` became of.
    fn became(&self, requests: Vec<Option<Value>>, outcome: &str) {
        for request in requests.into_iter().flatten() {
            let outcome = acp_steer::outcome(outcome);
            self.reply(json_response(Some(request), outcome));
        }
    }

    fn tell_taken(&mut self) {
        if let Some(running) = self.running.as_mut() {
            let taken = running.words.taken();
            self.became(taken, DELIVERED);
        }
    }

    /// Answers a question from the conversation as it stands, which it leaves
    /// alone. A prompt that is running goes on meanwhile.
    fn side_question(&self, id: Option<Value>, params: &Value) {
        if id.is_none() {
            return;
        }
        let session_id = params["sessionId"].as_str().unwrap_or_default();
        let Some(session) = self.sessions.get(session_id) else {
            return self.reply_err(id, -32602, &format!("unknown sessionId: {session_id}"));
        };
        if !session.said {
            return self.reply_err(id, -32000, "nothing was said in this session yet");
        }
        let (question, earlier) = match acp_steer::question(params) {
            Ok(question) => question,
            Err(why) => return self.reply_err(id, -32602, &why),
        };
        let mut open = session.open.subscribe();
        let (session, engine) = (session.id, session.engine.clone());
        // Neither the end of the server nor of the session waits for it.
        let write = self.write.downgrade();
        tokio::spawn(async move {
            let answer = tokio::select! {
                answer = engine.side_question(session, &earlier, &question) => answer,
                _ = open.changed() => Err(teumi_core::Error::Session("it was closed".into())),
            };
            let line = match answer {
                Ok(answer) => json_response(id, json!({"answer": answer})),
                Err(error) => json_error(id, -32000, &error.to_string()),
            };
            if let Some(write) = write.upgrade() {
                let _ = write.send(line);
            }
        });
    }

    /// Write one engine event for the running prompt. Events from any other
    /// run (a cancelled or finished one) are dropped.
    fn on_event(&mut self, event: RunEvent) {
        if let (RunEvent::Update { run, .. }, Some(running)) = (&event, self.running.as_mut()) {
            if *run == running.run {
                running.words.started();
            }
        }
        self.tell_taken();
        let Some(running) = self.running.as_mut() else {
            return;
        };
        match event {
            RunEvent::Update { run, update } if run == running.run => {
                if let Some(session) = self.sessions.get_mut(&running.session_id) {
                    session.said = true;
                    session.save_settings();
                }
                let (session, tools) = (&running.session_id, &mut running.tools);
                let mut lines = tools.moved_on(session, &update);
                lines.extend(tools.waited(session, &update));
                let said = tools.said(&update);
                let said =
                    said.map(|text| chunk_notification(session, "agent_message_chunk", &text));
                lines.extend(said.map(|line| line.to_string()));
                if !matches!(update, AcUpdate::Delta(StreamDelta::Text(_))) {
                    lines.extend(update_to_line(&update, session, tools));
                }
                lines.extend(tools.planned(session, &update));
                self.send_all(lines);
            }
            RunEvent::Ask {
                run,
                request_id,
                call,
                agent,
                instructions,
            } if run == running.run => {
                let (session, tools) = (&running.session_id, &mut running.tools);
                let agent = agent.as_deref();
                match tools.ask(session, request_id, &call, agent, instructions.as_ref()) {
                    Some(lines) => self.send_all(lines),
                    None => {
                        let answer = Err(ApprovalDenial::NotShown);
                        self.hub.answer_permission(request_id, answer);
                    }
                }
            }
            RunEvent::TimedOut { run, request_id } if run == running.run => {
                let (session, tools) = (&running.session_id, &mut running.tools);
                let ended = tools.answered(session, request_id, false);
                let method = "$/cancel_request";
                let params = json!({"requestId": request_id});
                let over = json!({"jsonrpc": "2.0", "method": method, "params": params});
                self.reply(over.to_string());
                self.send_all(ended.into_iter().collect());
            }
            _ => {}
        }
    }

    fn on_done(&mut self, done: Done, events: &mut mpsc::UnboundedReceiver<RunEvent>) {
        let (run, outcome) = done;
        // A cancelled run was already answered; its late completion is ignored.
        if self.running.as_ref().map(|r| r.run) != Some(run) {
            return;
        }
        // Everything the run emitted was queued before it finished: write it
        // all before the response so the editor sees text and tools first.
        while let Ok(event) = events.try_recv() {
            self.on_event(event);
        }
        let Some(mut running) = self.running.take() else {
            return;
        };
        if let Some(rest) = running.tools.unsaid() {
            let rest = chunk_notification(&running.session_id, "agent_message_chunk", &rest);
            self.reply(rest.to_string());
        }
        self.send_all(running.tools.end_asked(&running.session_id, |_| true));
        self.send_all(running.tools.end_waits(&running.session_id));
        if outcome.is_ok() {
            running.words.started();
        }
        self.became(running.words.taken(), DELIVERED);
        self.hub.end_run();
        if let Ok(outcome) = &outcome {
            let pictures = std::mem::take(&mut running.pictures);
            let note = match outcome {
                Outcome::Ran(summary) => acp_prompt::unseen(pictures, &summary.models_used),
                Outcome::Compacted(note) => Some(note.clone()),
            };
            if let Some(note) = note {
                let kind = "agent_message_chunk";
                let note = chunk_notification(&running.session_id, kind, &note);
                self.reply(note.to_string());
            }
            // A word that came after the run last looked: the prompt goes on
            // with it.
            let session = self.sessions.get(&running.session_id);
            let session = session.map(|s| (s.id, s.engine.clone()));
            if let Some((id, engine)) = session {
                if let Some(word) = running.words.missed() {
                    let (run, task) = self.start(id, engine, &running.words, word, Vec::new());
                    (running.run, running.task) = (run, task);
                    self.running = Some(running);
                    return;
                }
            }
            // The turn ends as any other, and the text says that it waits for
            // the user. ACP has no stop reason for a stuck agent or the spend
            // cap, and clients show its `max_tokens` as a failed turn.
            let stopped = match outcome {
                Outcome::Ran(run) => match &run.goal {
                    Some(end) => Some(teumi_types::goal::end_note(end)),
                    None => teumi_view::stop_note(run.stop_label, run.turns),
                },
                Outcome::Compacted(_) => None,
            };
            if let Some(note) = stopped {
                let note = format!("\n\n{note}");
                let note = chunk_notification(&running.session_id, "agent_message_chunk", &note);
                self.reply(note.to_string());
            }
        }
        // The run before went well: that is the answer, and the word goes back.
        let unstarted = running.words.unstarted();
        self.became(running.words.drop_rest(), DROPPED);
        self.keep_plan(&mut running);
        match outcome {
            Err(e) if !unstarted => {
                self.reply(json_error(Some(running.request_id), -32000, &e.to_string()));
            }
            _ => self.reply(json_response(
                Some(running.request_id),
                json!({"stopReason": stop_reason_to_acp(teumi_core::StopReason::EndTurn)}),
            )),
        }
    }

    /// Stop the running prompt, if any: deny its open permissions (so a parked
    /// approver returns), abort the task, and clear the active run.
    fn stop_running(&mut self) -> Option<Running> {
        let mut running = self.running.take()?;
        self.hub.deny_pending_permissions();
        running.task.abort();
        self.hub.end_run();
        // One that was taken up just now may not be saved yet: better told
        // twice than lost.
        self.became(running.words.drop_rest(), DROPPED);
        self.send_all(running.tools.end_waits(&running.session_id));
        self.keep_plan(&mut running);
        Some(running)
    }

    /// The next prompt of the session goes on with the plan of this one.
    fn keep_plan(&mut self, running: &mut Running) {
        if let Some(session) = self.sessions.get_mut(&running.session_id) {
            session.plan = std::mem::take(&mut running.tools.plan).at_rest();
            session.said = true;
            session.save_settings();
        }
    }

    fn cancel(&mut self, session_id: &str) {
        let is_running = self
            .running
            .as_ref()
            .is_some_and(|r| r.session_id == session_id);
        if !is_running {
            return;
        }
        if let Some(running) = self.stop_running() {
            self.reply(json_response(
                Some(running.request_id),
                json!({"stopReason": "cancelled"}),
            ));
        }
    }
}

/// Run the ACP server over `input`/`output` (Phase 5d X1). Production passes
/// stdin/stdout; tests pass in-memory pipes. An ACP session is the Teumi session
/// of the same id: `session/new` hands the id out, the first `session/prompt`
/// saves the session under it (one that nothing was said in is not listed),
/// and later prompts go on with it, in this process or another.
///
/// Approvals: mutating tools in Ask mode raise `session/request_permission`
/// against the editor (allow/deny once) — the safety gate survives the
/// interface change, per PLAN §3.5.
pub(crate) async fn serve<R, W>(
    input: R,
    output: W,
    base: teumi_core::Engine,
    launch_dir: PathBuf,
    hub: Arc<AcpHub>,
    mut events: mpsc::UnboundedReceiver<RunEvent>,
    mode_flagged: bool,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // Single writer: every emission (responses, errors, updates, permission
    // requests) is queued here in order and written as it arrives.
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::BufWriter::new(output);
        while let Some(line) = write_rx.recv().await {
            if out.write_all(line.as_bytes()).await.is_err()
                || out.write_all(b"\n").await.is_err()
                || out.flush().await.is_err()
            {
                break;
            }
        }
    });

    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Done>();
    let mut server = Server {
        write: write_tx,
        base,
        launch_dir,
        hub,
        sessions: HashMap::new(),
        running: None,
        done: done_tx,
        shows_instruction_writes: false,
        draws: false,
        mode_flagged,
    };
    let mut lines = input.lines();

    loop {
        let written = server.long_written_at().unwrap_or_else(Instant::now);
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                if let Some(message) = parse_message(&line) {
                    server.on_message(message).await;
                }
            }
            Some(event) = events.recv() => server.on_event(event),
            Some(done) = done_rx.recv() => server.on_done(done, &mut events),
            // The run says nothing of its own when it takes up a word.
            _ = tokio::time::sleep(TAKEN_CHECK), if server.words_wait() => server.tell_taken(),
            _ = tokio::time::sleep_until(written), if server.long_written_at().is_some() => {
                server.tell_long_written();
            }
        }
    }

    // Input closed: stop any prompt still running, then let the writer drain.
    let _ = server.stop_running();
    drop(server);
    let _ = writer.await;
    Ok(())
}

/// `teumi acp`: the agent is built from the same CLI config as every other
/// front end, with the editor as the approver.
pub(crate) async fn run_acp(cli: &Cli, cfg: &config::Config) -> anyhow::Result<()> {
    // In the background, as in the app: an editor gives up on an agent that
    // does not answer while a server is slow or hung.
    let mcp = begin_mcp_servers(cfg, &cli.working_dir);
    let (hub, events) = AcpHub::new();
    let mut agent = build_agent_with(
        cli,
        cfg,
        true, // the editor is the approver
        hub.sinks(),
        &mcp,
    )?;
    // An editor has its own permission prompt, and its user expects it: the
    // default yolo does not apply here. A chosen mode (flag or config) does.
    let approvals = &mut agent.engine.config.approvals;
    if approvals.mode_defaulted {
        approvals.mode = approvals.mode.stricter(teumi_core::ApprovalMode::Ask);
    }
    serve(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        agent.engine,
        cli.working_dir.clone(),
        hub,
        events,
        cli.approval_flag().is_some(),
    )
    .await
}

fn json_response(id: Option<Value>, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id.unwrap_or(json!(null)), "result": result}).to_string()
}

fn json_error(id: Option<Value>, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0", "id": id.unwrap_or(json!(null)),
        "error": {"code": code, "message": message}
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    mod compact;
    mod drawings;
    mod settings;
    mod steer;
    mod waits;

    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::time::{Duration, Instant};
    use teumi_core::testing::{InMemoryStore, MockProvider, StaticSelector};
    use teumi_core::{
        ApprovalMode, ApprovalPolicy, ModelProvider, StopReason, ToolCall, TurnRequest,
        TurnResponse, Usage,
    };
    use tokio::io::{BufReader, DuplexStream, Lines};

    #[test]
    fn initialize_reports_v1_capabilities() {
        let result = route_initialize(&json!({}));
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
    }

    #[test]
    fn session_new_extracts_cwd() {
        let cwd = session_new_cwd(&json!({"cwd": "/tmp/project", "mcpServers": []}));
        assert_eq!(cwd, Some(std::path::PathBuf::from("/tmp/project")));
        assert_eq!(session_new_cwd(&json!({})), None);
    }

    #[test]
    fn session_cwd_uses_real_param_dirs_and_falls_back() {
        // A cwd that exists on disk wins; a missing/absent one falls back
        // to the launch dir (never a silently broken working dir).
        let real = tempfile::tempdir().unwrap();
        let params = json!({"cwd": real.path().to_str().unwrap()});
        assert_eq!(
            session_cwd(&params, std::path::Path::new("/launch")),
            real.path()
        );
        assert_eq!(
            session_cwd(
                &json!({"cwd": "/nonexistent"}),
                std::path::Path::new("/launch")
            ),
            std::path::Path::new("/launch")
        );
        assert_eq!(
            session_cwd(&json!({}), std::path::Path::new("/launch")),
            std::path::Path::new("/launch")
        );
    }

    #[test]
    fn load_session_parses_and_advertises() {
        let result = route_initialize(&json!({}));
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            session_load_id(&json!({"sessionId": "abc"})),
            Some("abc".into())
        );
        assert_eq!(session_load_id(&json!({})), None);
    }

    #[test]
    fn permission_requests_and_outcomes() {
        let request = permission_request(
            "s1",
            "call-1",
            &Step::plain("echo hi".into(), "execute"),
            None,
            42,
        );
        assert_eq!(request["id"], 42);
        assert_eq!(request["method"], "session/request_permission");
        assert_eq!(request["params"]["options"][0]["kind"], "allow_once");
        // The id the client echoes back is the one the parser accepts.
        let options = &request["params"]["options"];
        assert_eq!(options[0]["optionId"], "allow");
        assert_eq!(options[1]["optionId"], "deny");
        assert!(
            options[0].get("id").is_none(),
            "the schema has no `id` field"
        );
        let answer =
            json!({"outcome": {"outcome": "selected", "optionId": options[0]["optionId"]}});
        assert!(parse_permission_response(&answer));

        assert!(parse_permission_response(&json!({
            "outcome": {"outcome": "selected", "optionId": "allow"}
        })));
        assert!(!parse_permission_response(&json!({
            "outcome": {"outcome": "selected", "optionId": "deny"}
        })));
        assert!(!parse_permission_response(&json!({
            "outcome": {"outcome": "cancelled"}
        })));
        assert!(!parse_permission_response(&json!({})));
    }

    #[test]
    fn updates_map_to_notifications() {
        let mut tools = ToolCallIds::default();
        let chunk = update_to_line(
            &AcUpdate::Delta(StreamDelta::Text("hello".into())),
            "s1",
            &mut tools,
        )
        .unwrap();
        assert!(chunk.contains("agent_message_chunk"));
        assert!(chunk.contains("hello"));

        let tool = update_to_line(
            &AcUpdate::Tool(ToolActivity::Start {
                arguments: None,
                call_id: None,
                name: "bash".into(),
            }),
            "s1",
            &mut tools,
        )
        .unwrap();
        assert!(tool.contains("tool_call"));
        assert!(tool.contains("in_progress"));
    }

    #[test]
    fn overlapping_calls_pair_by_call_id_not_name() {
        // Two parallel calls to the same tool finish in reverse order. Name
        // FIFO would hand the first completion the first start's id; the
        // call id must give each completion its own start's id.
        let mut tools = ToolCallIds::default();
        let start = |call_id: &str| {
            AcUpdate::Tool(ToolActivity::Start {
                arguments: None,
                name: "read".into(),
                call_id: Some(call_id.into()),
            })
        };
        let done = |call_id: &str, bytes: usize| {
            AcUpdate::Tool(ToolActivity::Done {
                name: "read".into(),
                is_error: false,
                bytes,
                call_id: Some(call_id.into()),
                output: None,
            })
        };
        let frame = |update: &AcUpdate, tools: &mut ToolCallIds| -> Value {
            serde_json::from_str(&update_to_line(update, "s1", tools).unwrap()).unwrap()
        };
        let start_a = frame(&start("toolu_a"), &mut tools);
        let start_b = frame(&start("toolu_b"), &mut tools);
        let id_a = start_a["params"]["update"]["toolCallId"].clone();
        let id_b = start_b["params"]["update"]["toolCallId"].clone();
        assert_ne!(id_a, id_b);

        // B finishes first, then A.
        let finish_b = frame(&done("toolu_b", 1), &mut tools);
        let finish_a = frame(&done("toolu_a", 2), &mut tools);
        assert_eq!(finish_b["params"]["update"]["toolCallId"], id_b);
        assert_eq!(finish_a["params"]["update"]["toolCallId"], id_a);
        assert_eq!(finish_a["params"]["update"]["status"], "completed");
    }

    #[test]
    fn nameless_call_ids_fall_back_to_name_fifo() {
        // Activity from an older peer (no call id) still pairs by name.
        let mut tools = ToolCallIds::default();
        let start: Value = serde_json::from_str(
            &update_to_line(
                &AcUpdate::Tool(ToolActivity::Start {
                    arguments: None,
                    name: "bash".into(),
                    call_id: None,
                }),
                "s1",
                &mut tools,
            )
            .unwrap(),
        )
        .unwrap();
        let done: Value = serde_json::from_str(
            &update_to_line(
                &AcUpdate::Tool(ToolActivity::Done {
                    name: "bash".into(),
                    is_error: true,
                    bytes: 1,
                    call_id: None,
                    output: None,
                }),
                "s1",
                &mut tools,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            &done["params"]["update"]["toolCallId"],
            &start["params"]["update"]["toolCallId"]
        );
        assert_eq!(done["params"]["update"]["status"], "failed");
    }

    #[test]
    fn tool_completion_reuses_the_start_id() {
        let mut tools = ToolCallIds::default();
        let start: Value = serde_json::from_str(
            &update_to_line(
                &AcUpdate::Tool(ToolActivity::Start {
                    arguments: None,
                    call_id: None,
                    name: "write".into(),
                }),
                "s1",
                &mut tools,
            )
            .unwrap(),
        )
        .unwrap();
        let done: Value = serde_json::from_str(
            &update_to_line(
                &AcUpdate::Tool(ToolActivity::Done {
                    call_id: None,
                    name: "write".into(),
                    is_error: false,
                    bytes: 3,
                    output: None,
                }),
                "s1",
                &mut tools,
            )
            .unwrap(),
        )
        .unwrap();
        let start_id = &start["params"]["update"]["toolCallId"];
        assert_eq!(start_id, "call-1");
        assert_eq!(
            done["params"]["update"]["sessionUpdate"],
            "tool_call_update"
        );
        assert_eq!(&done["params"]["update"]["toolCallId"], start_id);
        assert_eq!(done["params"]["update"]["status"], "completed");
    }

    /// A provider whose turn is held open until the test opens the gate. It
    /// can stream one text delta first. A gate that never opens fails the
    /// turn after 10 seconds, so a broken test cannot hang.
    struct HeldProvider {
        text: Option<String>,
        gate: Arc<tokio::sync::Notify>,
    }

    impl HeldProvider {
        async fn finish(&self) -> teumi_core::Result<TurnResponse> {
            if tokio::time::timeout(Duration::from_secs(10), self.gate.notified())
                .await
                .is_err()
            {
                return Err(teumi_core::Error::Provider {
                    provider: "held".into(),
                    message: "gate never opened".into(),
                });
            }
            Ok(TurnResponse {
                text: self.text.clone().unwrap_or_default(),
                tool_calls: Vec::new(),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_input_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
                provider_blocks: Vec::new(),
            })
        }
    }

    // Hand-written `#[async_trait]` expansion: teumi-cli has no async-trait
    // dependency.
    impl ModelProvider for HeldProvider {
        fn id(&self) -> &str {
            "mock"
        }

        fn turn<'life0, 'async_trait>(
            &'life0 self,
            _request: Arc<TurnRequest>,
        ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move { self.finish().await })
        }

        fn turn_streaming<'life0, 'async_trait>(
            &'life0 self,
            _request: Arc<TurnRequest>,
            tx: mpsc::UnboundedSender<StreamDelta>,
        ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                if let Some(text) = &self.text {
                    let _ = tx.send(StreamDelta::Text(text.clone()));
                }
                self.finish().await
            })
        }
    }

    /// An engine on `provider` with the hub's sinks and the approval `mode`.
    fn test_engine<P: ModelProvider + 'static>(
        provider: P,
        sinks: AgentSinks,
        tools: teumi_core::ToolRegistry,
        mode: ApprovalMode,
    ) -> teumi_core::Engine {
        let config = teumi_core::EngineConfig {
            approver: sinks.approver,
            on_delta: sinks.on_delta,
            on_tool_event: sinks.on_tool_event,
            on_checkpoint: sinks.on_checkpoint,
            approvals: ApprovalPolicy {
                mode,
                non_interactive: mode == ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            ..teumi_core::EngineConfig::default()
        };
        teumi_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers: [(
                "mock".to_string(),
                Arc::new(provider) as Arc<dyn ModelProvider>,
            )]
            .into_iter()
            .collect(),
            tools: Arc::new(tools),
            store: Arc::new(InMemoryStore::default()),
            config,
        }
    }

    /// The server running on in-memory pipes, driven by the test as the editor.
    struct Harness {
        to_server: DuplexStream,
        from_server: Lines<BufReader<DuplexStream>>,
    }

    fn spawn_server<P: ModelProvider + 'static>(
        provider: P,
        tools: teumi_core::ToolRegistry,
        launch_dir: &std::path::Path,
    ) -> Harness {
        spawn_server_in(provider, tools, launch_dir, ApprovalMode::ApproveAll)
    }

    fn spawn_server_in<P: ModelProvider + 'static>(
        provider: P,
        tools: teumi_core::ToolRegistry,
        launch_dir: &std::path::Path,
        mode: ApprovalMode,
    ) -> Harness {
        let engine = |sinks| test_engine(provider, sinks, tools, mode);
        spawn_engine(engine, launch_dir, true)
    }

    fn spawn_engine(
        engine: impl FnOnce(AgentSinks) -> teumi_core::Engine,
        launch_dir: &std::path::Path,
        mode_flagged: bool,
    ) -> Harness {
        use tokio::io::AsyncBufReadExt as _;
        let (hub, events) = AcpHub::new();
        let engine = engine(hub.sinks());
        let (to_server, server_in) = tokio::io::duplex(1 << 16);
        let (server_out, from_server) = tokio::io::duplex(1 << 16);
        // The server task is detached: each test ends by closing its input or cancelling.
        tokio::spawn(serve(
            BufReader::new(server_in),
            server_out,
            engine,
            launch_dir.to_path_buf(),
            hub,
            events,
            mode_flagged,
        ));
        Harness {
            to_server,
            from_server: BufReader::new(from_server).lines(),
        }
    }

    impl Harness {
        async fn send(&mut self, message: Value) {
            let mut line = message.to_string();
            line.push('\n');
            self.to_server.write_all(line.as_bytes()).await.unwrap();
        }

        /// The next message the server writes. Panics after 10 seconds of silence.
        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.from_server.next_line())
                .await
                .expect("server went silent")
                .expect("read stdout")
                .expect("server closed stdout");
            serde_json::from_str(&line).expect("valid JSON line")
        }

        /// Messages up to the response to request `id`, which is returned too.
        async fn until_response(&mut self, id: u64) -> (Value, Vec<Value>) {
            let mut seen = Vec::new();
            loop {
                let message = self.next().await;
                if message.get("method").is_none() && message.get("id") == Some(&json!(id)) {
                    return (message, seen);
                }
                seen.push(message);
            }
        }

        async fn new_session(&mut self, cwd: &std::path::Path) -> String {
            self.send(json!({
                "jsonrpc": "2.0", "id": 1, "method": "session/new",
                "params": {"cwd": cwd.to_str().unwrap(), "mcpServers": []}
            }))
            .await;
            let (response, _) = self.until_response(1).await;
            response["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_string()
        }
    }

    fn prompt(id: u64, session: &str, text: &str) -> Value {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": session, "prompt": [{"type": "text", "text": text}]}
        })
    }

    fn update_kind(message: &Value) -> Option<&str> {
        message
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_stops_a_running_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = HeldProvider {
            text: None,
            gate: Arc::clone(&gate),
        };
        let mut server = spawn_server(provider, teumi_core::ToolRegistry::new(), dir.path());
        let session = server.new_session(dir.path()).await;

        let started = Instant::now();
        server.send(prompt(2, &session, "a long task")).await;
        // Messages are handled in order, so the cancel lands on the running prompt.
        server
            .send(json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session}
            }))
            .await;
        let (response, _) = server.until_response(2).await;
        assert_eq!(response["result"]["stopReason"], "cancelled");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "cancel must not wait for the held turn to time out"
        );
        assert!(
            response.get("error").is_none(),
            "a cancelled prompt is a result, not an error: {response}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_call_completion_carries_the_start_id() {
        let dir = tempfile::tempdir().unwrap();
        let provider = MockProvider::new()
            .then_response(TurnResponse {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "write".into(),
                    arguments: json!({"path": "a.txt", "content": "x"}),
                }],
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_input_tokens: 0,
                },
                stop_reason: StopReason::ToolUse,
                provider_blocks: Vec::new(),
            })
            .then_text("done");
        let mut tools = teumi_core::ToolRegistry::new();
        tools.register(Arc::new(teumi_tools::WriteTool));
        let mut server = spawn_server(provider, tools, dir.path());
        let session = server.new_session(dir.path()).await;

        server.send(prompt(2, &session, "write a file")).await;
        let (response, updates) = server.until_response(2).await;
        assert_eq!(response["result"]["stopReason"], "end_turn");

        let starts: Vec<&Value> = updates
            .iter()
            .filter(|u| update_kind(u) == Some("tool_call"))
            .collect();
        let finishes: Vec<&Value> = updates
            .iter()
            .filter(|u| update_kind(u) == Some("tool_call_update"))
            .collect();
        assert_eq!(starts.len(), 1, "one start: {updates:?}");
        assert_eq!(finishes.len(), 1, "one completion: {updates:?}");
        let start_id = &starts[0]["params"]["update"]["toolCallId"];
        assert_eq!(&finishes[0]["params"]["update"]["toolCallId"], start_id);
        assert_eq!(finishes[0]["params"]["update"]["status"], "completed");
        assert!(dir.path().join("a.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_session_is_a_json_rpc_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = spawn_server(
            MockProvider::new().then_text("unused"),
            teumi_core::ToolRegistry::new(),
            dir.path(),
        );
        server.send(prompt(7, "no-such-session", "hi")).await;
        let (response, _) = server.until_response(7).await;
        assert_eq!(response["error"]["code"], -32602);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no-such-session"),
            "{response}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_text_is_written_before_the_run_ends() {
        // The provider streams one chunk, then waits for the editor to
        // acknowledge it. If the chunk were held until the run ended, the
        // gate would time out and the prompt would fail instead of end_turn.
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = HeldProvider {
            text: Some("partial answer".into()),
            gate: Arc::clone(&gate),
        };
        let mut server = spawn_server(provider, teumi_core::ToolRegistry::new(), dir.path());
        let session = server.new_session(dir.path()).await;

        server.send(prompt(3, &session, "stream")).await;
        loop {
            let message = server.next().await;
            assert!(
                message.get("id") != Some(&json!(3)) || message.get("method").is_some(),
                "the prompt finished before its text was written: {message}"
            );
            if message
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("partial answer")
            {
                break;
            }
        }
        gate.notify_one();
        let (response, _) = server.until_response(3).await;
        assert_eq!(response["result"]["stopReason"], "end_turn");
    }

    fn calls(calls: &[(&str, &str, Value)]) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: calls
                .iter()
                .map(|(id, name, arguments)| ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: arguments.clone(),
                })
                .collect(),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn file_tools() -> teumi_core::ToolRegistry {
        let mut tools = teumi_core::ToolRegistry::new();
        tools.register(Arc::new(teumi_tools::ReadTool));
        tools.register(Arc::new(teumi_tools::WriteTool));
        tools.register(Arc::new(teumi_tools::EditTool));
        tools.register(Arc::new(teumi_tools::BashTool));
        tools
    }

    /// Answers each question with `allow(command)`; the questions and the
    /// other messages up to the response to request `id`.
    async fn answer_all(
        server: &mut Harness,
        id: u64,
        allow: impl Fn(&str) -> bool,
    ) -> (Vec<Value>, Vec<Value>) {
        let (mut asked, mut updates) = (Vec::new(), Vec::new());
        loop {
            let message = server.next().await;
            if message["method"] == "session/request_permission" {
                let call = message["params"]["toolCall"].clone();
                let command = call["rawInput"]["command"].as_str().unwrap_or("");
                let option = if allow(command) { "allow" } else { "deny" };
                let outcome = json!({"outcome": {"outcome": "selected", "optionId": option}});
                server
                    .send(json!({"jsonrpc": "2.0", "id": message["id"], "result": outcome}))
                    .await;
                asked.push(call);
            } else if message.get("method").is_none() && message["id"] == json!(id) {
                assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
                return (asked, updates);
            } else {
                updates.push(message["params"]["update"].clone());
            }
        }
    }

    fn of_kind<'a>(updates: &'a [Value], kind: &str) -> Vec<&'a Value> {
        let of = |u: &&Value| u["sessionUpdate"] == kind;
        updates.iter().filter(of).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_of_two_commands_is_asked_about_as_its_own_step() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        // A step that asks nothing comes first: the first question is about
        // the second step.
        let provider = MockProvider::new()
            .then_response(calls(&[
                ("c1", "read", json!({"path": "a.txt"})),
                ("c2", "bash", json!({"command": "touch one"})),
                ("c3", "bash", json!({"command": "touch two"})),
            ]))
            .then_text("done");
        let mut server = spawn_server_in(provider, file_tools(), dir.path(), ApprovalMode::Ask);
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "go")).await;
        let (asked, updates) = answer_all(&mut server, 2, |command| command == "touch two").await;

        let starts = of_kind(&updates, "tool_call");
        let titles: Vec<&Value> = starts.iter().map(|s| &s["title"]).collect();
        assert_eq!(titles, ["Read a.txt", "touch one", "touch two"]);
        let kinds: Vec<&Value> = starts.iter().map(|s| &s["kind"]).collect();
        assert_eq!(kinds, ["read", "execute", "execute"]);
        assert_eq!(
            starts[0]["locations"][0]["path"],
            json!(dir.path().join("a.txt"))
        );

        // Each question is its step, word for word: a client that shows it
        // in the place of the step changes nothing.
        assert_eq!(asked.len(), 2);
        for (question, step) in asked.iter().zip(&starts[1..]) {
            for field in ["toolCallId", "title", "kind", "rawInput"] {
                assert_eq!(question[field], step[field], "{field}");
            }
            assert!(question.get("status").is_none());
        }
        assert_eq!(asked[0]["rawInput"], json!({"command": "touch one"}));

        // The answer goes to the command it was given for.
        assert!(!dir.path().join("one").exists());
        assert!(dir.path().join("two").exists());
        let ends = of_kind(&updates, "tool_call_update");
        let end_of = |step: &Value| {
            let of = |end: &&&Value| end["toolCallId"] == step["toolCallId"];
            ends.iter().find(of).unwrap()["status"].clone()
        };
        assert_eq!(end_of(starts[1]), "failed");
        assert_eq!(end_of(starts[2]), "completed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_in_a_command_reaches_the_command_and_not_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let key = format!("sk-ant-{}", "FAKE0fake1".repeat(4));
        let command = format!("mkdir {key}");
        let provider = MockProvider::new()
            .then_response(calls(&[("c1", "bash", json!({"command": command}))]))
            .then_text("done");
        let mut server = spawn_server_in(provider, file_tools(), dir.path(), ApprovalMode::Ask);
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "go")).await;
        let (asked, updates) = answer_all(&mut server, 2, |_| true).await;
        assert_eq!(asked[0]["title"], "mkdir [hidden key]");
        let told = format!("{asked:?} {updates:?}");
        assert!(!told.contains("FAKE"), "{told}");
        assert!(dir.path().join(&key).is_dir());

        // Nor when the conversation is told again.
        server
            .send(json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/load",
                "params": {"sessionId": session, "cwd": dir.path(), "mcpServers": []}
            }))
            .await;
        let (_, again) = server.until_response(3).await;
        let told = format!("{again:?}");
        assert!(told.contains("mkdir [hidden key]"), "{told}");
        assert!(!told.contains("FAKE"), "{told}");
    }

    /// Each step ends with what it printed and what it changed, in the one
    /// message that ends it: a client looks at none after that.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_step_ends_with_its_result_and_its_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let edit = json!({"path": "a.txt", "old_string": "two", "new_string": "2"});
        let provider = MockProvider::new()
            .then_response(calls(&[
                ("c1", "read", json!({"path": "a.txt"})),
                ("c2", "edit", edit),
                ("c3", "write", json!({"path": "b.txt", "content": "new\n"})),
                ("c4", "bash", json!({"command": "echo out; ls missing"})),
                ("c5", "bash", json!({"command": "echo four >> a.txt"})),
                ("c6", "write", json!({"path": "no.txt", "content": "x"})),
            ]))
            .then_text("done");
        let mut server = spawn_server_in(provider, file_tools(), dir.path(), ApprovalMode::Ask);
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "go")).await;
        let mut asked = 0;
        let (questions, updates) = {
            let answers = std::cell::RefCell::new(&mut asked);
            answer_all(&mut server, 2, |_| {
                **answers.borrow_mut() += 1;
                **answers.borrow() != 5
            })
            .await
        };
        assert_eq!(asked, 5);
        assert!(!dir.path().join("no.txt").exists());

        let ends = of_kind(&updates, "tool_call_update");
        let of = |n: usize| {
            let id = json!(format!("call-{n}"));
            let mut ends = ends.iter().filter(|end| end["toolCallId"] == id);
            let end = *ends.next().unwrap();
            assert!(ends.next().is_none(), "one end: {updates:?}");
            for field in ["title", "kind", "locations", "rawInput"] {
                assert!(end.get(field).is_none(), "{field}");
            }
            (end["status"].as_str().unwrap(), &end["content"])
        };
        let diff = |path: &std::path::Path, old: Option<&str>, new: &str| {
            let mut diff = json!({"type": "diff", "path": path, "newText": new});
            if let Some(old) = old {
                diff["oldText"] = json!(old);
            }
            diff
        };
        let text =
            |text: &str| json!({"type": "content", "content": {"type": "text", "text": text}});
        assert_eq!(of(1), ("completed", &Value::Null));
        let edited = json!([diff(&file, Some("one\ntwo\nthree\n"), "one\n2\nthree\n")]);
        assert_eq!(of(2), ("completed", &edited));
        // The question showed the same change.
        assert_eq!(questions[0]["content"], edited);
        let written = json!([diff(&dir.path().join("b.txt"), None, "new\n")]);
        assert_eq!(of(3), ("completed", &written));
        assert_eq!(questions[1]["content"], written);
        let (status, failed) = of(4);
        let printed = failed[0]["content"]["text"].as_str().unwrap();
        assert_eq!((status, failed.as_array().unwrap().len()), ("failed", 1));
        assert!(
            printed.contains("out\n") && printed.contains("missing"),
            "{printed}"
        );
        assert!(printed.contains("\nexit code: "), "{printed}");
        let more = diff(&file, Some("one\n2\nthree\n"), "one\n2\nthree\nfour\n");
        assert_eq!(of(5), ("completed", &json!([more])));
        let (status, refused) = of(6);
        assert_eq!((status, &refused[0]["type"]), ("failed", &json!("content")));

        // Told again, it is the same, but for what a command changed: the
        // log has that as text.
        server
            .send(json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/load",
                "params": {"sessionId": session, "cwd": dir.path(), "mcpServers": []}
            }))
            .await;
        let (_, again) = server.until_response(3).await;
        let again: Vec<Value> = again
            .iter()
            .map(|m| m["params"]["update"].clone())
            .filter(|u| u["sessionUpdate"] == "tool_call_update")
            .collect();
        assert_eq!(again.len(), 6);
        for (n, end) in again.iter().enumerate().filter(|(n, _)| *n != 4) {
            assert_eq!(
                (end["status"].as_str().unwrap(), &end["content"]),
                of(n + 1)
            );
        }
        assert_eq!(
            again[4]["content"][0],
            text("files changed by this command:\na.txt:4 (+1 -0)\n+ four")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_that_changed_many_files_names_them_all() {
        let dir = tempfile::tempdir().unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status();
        assert!(git.unwrap().success());
        let many = "for n in $(seq 1 30); do echo x > file_$n.txt; done";
        let provider = MockProvider::new()
            .then_response(calls(&[("c1", "bash", json!({"command": many}))]))
            .then_text("done");
        let mut server = spawn_server_in(provider, file_tools(), dir.path(), ApprovalMode::Ask);
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "go")).await;
        let (_, updates) = answer_all(&mut server, 2, |_| true).await;
        server
            .send(json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/load",
                "params": {"sessionId": session, "cwd": dir.path(), "mcpServers": []}
            }))
            .await;
        let (_, again) = server.until_response(3).await;
        let again: Vec<Value> = again
            .iter()
            .map(|m| m["params"]["update"].clone())
            .collect();
        for (updates, texts) in [(updates, 20), (again, 0)] {
            let ends = of_kind(&updates, "tool_call_update");
            let end = ends.last().unwrap();
            let content = end["content"].as_array().unwrap();
            let told = content.iter().filter(|part| part["type"] == "diff");
            assert_eq!(told.count(), texts);
            let named = &end["_meta"][acp_changes::FILES];
            let files = named["files"].as_array().unwrap();
            assert_eq!((files.len(), &named["more"]), (30, &json!(0)));
            assert!(files.contains(&json!({"path": "file_30.txt", "new": true})));
        }
    }

    /// Thinks aloud before each turn of its script, and keeps what it was sent.
    struct Thinking {
        script: MockProvider,
        sent: Arc<Mutex<Vec<Arc<TurnRequest>>>>,
    }

    impl ModelProvider for Thinking {
        fn id(&self) -> &str {
            "mock"
        }

        fn turn<'life0, 'async_trait>(
            &'life0 self,
            request: Arc<TurnRequest>,
        ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            self.script.turn(request)
        }

        fn turn_streaming<'life0, 'async_trait>(
            &'life0 self,
            request: Arc<TurnRequest>,
            tx: mpsc::UnboundedSender<StreamDelta>,
        ) -> Pin<Box<dyn Future<Output = teumi_core::Result<TurnResponse>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            self.sent.lock().unwrap().push(Arc::clone(&request));
            let _ = tx.send(StreamDelta::Reasoning("Let me look.".into()));
            self.script.turn_streaming(request, tx)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn thinking_a_plan_and_a_picture_come_through() {
        let dir = tempfile::tempdir().unwrap();
        let items = json!([
            {"text": "Look", "done_criteria": "seen", "status": "active"},
            {"text": "Say", "done_criteria": "said"},
        ]);
        let update = json!({"op": "update", "index": 0, "status": "done"});
        let script = MockProvider::new()
            .then_response(calls(&[(
                "c1",
                "plan",
                json!({"op": "set", "items": items}),
            )]))
            .then_text("a cat")
            .then_response(calls(&[("c2", "plan", update)]))
            .then_text("done");
        let sent = Arc::new(Mutex::new(Vec::new()));
        let provider = Thinking {
            script,
            sent: Arc::clone(&sent),
        };
        let mut tools = file_tools();
        tools.register(Arc::new(teumi_tools::PlanTool));
        let mut server = spawn_server(provider, tools, dir.path());
        let session = server.new_session(dir.path()).await;
        let updates = |messages: Vec<Value>| -> Vec<Value> {
            let of = |m: &Value| m["params"]["update"].clone();
            messages.iter().map(of).collect()
        };

        // A picture and no words.
        let data = teumi_core::b64::encode(&[0x89, b'P', b'N', b'G', 0]);
        let picture = json!({"type": "image", "mimeType": "image/png", "data": data});
        server
            .send(json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                "params": {"sessionId": session, "prompt": [picture]}
            }))
            .await;
        let (response, first) = server.until_response(2).await;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        let first = updates(first);
        let task = sent.lock().unwrap()[0].messages.last().unwrap().clone();
        assert_eq!(task.content, "See the attached picture.");
        assert!(
            matches!(&task.attachments[..], [Attachment::Image { data: got, .. }] if *got == data)
        );

        let thoughts = of_kind(&first, "agent_thought_chunk");
        assert_eq!(thoughts[0]["content"]["text"], "Let me look.");
        let states = |update: &Value| -> Vec<String> {
            let entries = update["entries"].as_array().unwrap();
            let state = |e: &Value| format!("{} {}", e["content"], e["status"]).replace('"', "");
            entries.iter().map(state).collect()
        };
        let plans = of_kind(&first, "plan");
        assert_eq!(plans.len(), 1);
        assert_eq!(states(plans[0]), ["Look in_progress", "Say pending"]);
        // The model of this test is not one that reads pictures.
        let said: String = of_kind(&first, "agent_message_chunk")
            .iter()
            .map(|chunk| chunk["content"]["text"].as_str().unwrap())
            .collect();
        assert!(said.starts_with("a cat\n\nNote: "), "{said}");
        assert!(
            said.contains("whether mock-model can read pictures"),
            "{said}"
        );

        // The next prompt goes on with the plan, and has no picture to speak of.
        server.send(prompt(3, &session, "go on")).await;
        let (_, second) = server.until_response(3).await;
        let second = updates(second);
        let plans = of_kind(&second, "plan");
        assert_eq!(states(plans[0]), ["Look completed", "Say pending"]);
        assert!(!format!("{second:?}").contains("Note: "));

        // So does a client that loads the session.
        server
            .send(json!({
                "jsonrpc": "2.0", "id": 4, "method": "session/load",
                "params": {"sessionId": session, "cwd": dir.path(), "mcpServers": []}
            }))
            .await;
        let (_, again) = server.until_response(4).await;
        let again = updates(again);
        assert_eq!(again[1]["content"]["type"], "image");
        assert_eq!(
            states(again.last().unwrap()),
            ["Look completed", "Say pending"]
        );
    }

    /// `cat > file <<EOF` is served by the write tool, which asks under an id
    /// of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_served_by_a_file_tool_asks_in_the_commands_step() {
        let dir = tempfile::tempdir().unwrap();
        let command = "cat > new.txt <<'EOF'\nhello\nEOF";
        let provider = MockProvider::new()
            .then_response(calls(&[("c1", "bash", json!({"command": command}))]))
            .then_text("done");
        let mut server = spawn_server_in(provider, file_tools(), dir.path(), ApprovalMode::Ask);
        let session = server.new_session(dir.path()).await;
        server.send(prompt(2, &session, "go")).await;
        let (asked, updates) = answer_all(&mut server, 2, |_| true).await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0]["title"], "Write new.txt");
        let starts = of_kind(&updates, "tool_call");
        assert_eq!(starts.len(), 1, "{updates:?}");
        assert_eq!(asked[0]["toolCallId"], starts[0]["toolCallId"]);
        assert!(dir.path().join("new.txt").exists());
    }

    /// The parent hears of a sub-agent's own calls only by its progress, so
    /// the question brings a step along and the progress ends it.
    #[test]
    fn a_sub_agents_question_has_a_step_that_ends() {
        let mut tools = ToolCallIds::default();
        let call = |command: &str| ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": command}),
        };
        // The main run has a call of the same id at work.
        let main = AcUpdate::Tool(ToolActivity::Start {
            name: "delegate".into(),
            call_id: Some("c1".into()),
            arguments: Some(json!({"task": "look"})),
        });
        update_to_line(&main, "s1", &mut tools).unwrap();
        let lines = tools.ask("s1", 1, &call("make a"), Some("explore"), None);
        let lines = lines.unwrap();
        let lines: Vec<Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let step = &lines[0]["params"]["update"];
        assert_eq!(
            (&step["toolCallId"], &step["title"]),
            (&json!("call-2"), &json!("[explore] make a"))
        );
        assert_eq!(lines[1]["params"]["toolCall"]["toolCallId"], "call-2");

        let progress = |doing: Option<&str>| {
            AcUpdate::Tool(ToolActivity::SubagentProgress {
                id: "s".into(),
                label: "explore".into(),
                turns: 1,
                tokens: 1,
                last_tool: Some(doing.map_or("thinking", |_| "bash").into()),
                last_title: doing.map(Into::into),
                session_id: None,
            })
        };
        // Not before the answer, not while it runs, and then once.
        assert!(tools.moved_on("s1", &progress(None)).is_empty());
        assert_eq!(tools.answered("s1", 1, true), None);
        assert!(tools.moved_on("s1", &progress(Some("make a"))).is_empty());
        let ended = tools.moved_on("s1", &progress(None));
        assert_eq!(ended.len(), 1);
        assert!(ended[0].contains("call-2") && ended[0].contains("completed"));
        assert!(tools.moved_on("s1", &progress(None)).is_empty());

        tools.ask("s1", 2, &call("make b"), Some("explore"), None);
        let refused = tools.answered("s1", 2, false).unwrap();
        assert!(refused.contains("call-3") && refused.contains("failed"));
    }
}
