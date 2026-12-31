//! What fills a session's context (`/context`), and dropping old tool output
//! from it without a model call (`/context drop`).
//!
//! Dropping never deletes: it appends [`SessionEvent::OutputDropped`] with
//! the ids of the calls whose output goes. The transcript still shows the
//! output, the model gets [`DROPPED_OUTPUT`] in its place.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::engine::{estimate_context_tokens, resumed_transcript};
use crate::{estimate_tokens, Engine, Message, Result, Role, SessionEvent, SessionId, ToolSpec};

/// What the model reads where output was dropped.
pub const DROPPED_OUTPUT: &str =
    "[output dropped to save context; run the call again if you need it]";
/// The newest results stay: the agent is still working with them.
const KEEP_RESULTS: usize = 5;
/// A result smaller than this is not worth a gap in the conversation.
const DROP_FROM_TOKENS: u64 = 100;
/// Tools whose output is an instruction or an answer, not something to look
/// up again.
const KEEP_TOOLS: &[&str] = &["skill", "ask_user", "delegate"];
/// Tools named one by one in the breakdown; the rest are one row.
const TOOL_ROWS: usize = 6;

/// One row of the breakdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextPart {
    pub label: String,
    pub tokens: u64,
}

/// What the next request carries. Token counts are estimates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextUse {
    /// The same number the context meter shows.
    pub used: u64,
    pub window: u64,
    /// The system prompt, by section, then the tools' definitions.
    pub fixed: Vec<ContextPart>,
    pub conversation: Vec<ContextPart>,
    pub droppable: OldOutput,
}

/// The output `/context drop` takes out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OldOutput {
    pub call_ids: Vec<String>,
    pub tokens: u64,
}

/// `events` as the model reads them: output that was dropped is replaced.
pub(crate) fn without_dropped(events: Cow<'_, [SessionEvent]>) -> Cow<'_, [SessionEvent]> {
    let dropped: HashSet<String> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::OutputDropped { call_ids } => Some(call_ids),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect();
    if dropped.is_empty() {
        return events;
    }
    let mut events = events.into_owned();
    for event in &mut events {
        if let SessionEvent::ToolResult { call_id, outcome } = event {
            if dropped.contains(call_id) {
                outcome.content = DROPPED_OUTPUT.to_string();
            }
        }
    }
    Cow::Owned(events)
}

/// The name of the tool behind each call.
fn tool_names(transcript: &[Message]) -> HashMap<&str, &str> {
    transcript
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect()
}

fn old_output(transcript: &[Message]) -> OldOutput {
    let names = tool_names(transcript);
    let results: Vec<(&str, &Message)> = transcript
        .iter()
        .filter_map(|message| Some((message.tool_call_id.as_deref()?, message)))
        .collect();
    let left = estimate_tokens(DROPPED_OUTPUT);
    let mut out = OldOutput::default();
    for (id, message) in &results[..results.len().saturating_sub(KEEP_RESULTS)] {
        let tokens = estimate_tokens(&message.content);
        let keep = names.get(id).is_some_and(|name| KEEP_TOOLS.contains(name));
        if !keep && tokens >= DROP_FROM_TOKENS {
            out.call_ids.push(id.to_string());
            out.tokens += tokens - left;
        }
    }
    out
}

fn part(label: impl Into<String>, tokens: u64) -> ContextPart {
    ContextPart {
        label: label.into(),
        tokens,
    }
}

/// Built-in tools in one row, and one row for each MCP server.
fn tool_parts(tools: &[ToolSpec]) -> Vec<ContextPart> {
    let mut built_in = (0, 0);
    let mut servers: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for tool in tools {
        let row = tool
            .name
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"))
            .map_or(&mut built_in, |(server, _)| {
                servers.entry(server).or_default()
            });
        row.0 += 1;
        row.1 += serde_json::to_string(tool).map_or(0, |json| estimate_tokens(&json));
    }
    let mut out = vec![part(format!("{} built-in tools", built_in.0), built_in.1)];
    for (server, (count, tokens)) in servers {
        out.push(part(
            format!("{count} tools of MCP server {server}"),
            tokens,
        ));
    }
    out
}

fn conversation_parts(transcript: &[Message]) -> Vec<ContextPart> {
    let names = tool_names(transcript);
    let (mut yours, mut summary, mut answers, mut calls) = (0, 0, 0, 0);
    let mut results: HashMap<&str, u64> = HashMap::new();
    for message in transcript {
        let all = estimate_context_tokens("", &[], std::slice::from_ref(message))
            - estimate_context_tokens("", &[], &[]);
        match message.role {
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                *results
                    .entry(names.get(id).unwrap_or(&"other"))
                    .or_default() += all;
            }
            Role::Assistant => {
                let text = estimate_tokens(&message.content);
                answers += text;
                calls += all - text;
            }
            _ if message.content.starts_with(crate::engine::COMPACTED_LABEL) => summary += all,
            _ => yours += all,
        }
    }
    let mut out = vec![
        part("summary of earlier work", summary),
        part("your messages", yours),
        part("answers", answers),
        part("tool calls", calls),
    ];
    let mut results: Vec<(&str, u64)> = results.into_iter().collect();
    results.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let rest: u64 = results
        .iter()
        .skip(TOOL_ROWS)
        .map(|(_, tokens)| tokens)
        .sum();
    out.extend(
        results
            .iter()
            .take(TOOL_ROWS)
            .map(|(name, tokens)| part(format!("output of {name}"), *tokens)),
    );
    out.push(part("output of other tools", rest));
    out.retain(|row| row.tokens > 0);
    out
}

impl Engine {
    /// What fills the context of the session's next request. `None` for a
    /// session that has not started: only what every request carries.
    pub async fn context_use(&self, session_id: Option<SessionId>) -> Result<ContextUse> {
        let transcript = match session_id {
            Some(id) => {
                let events = self.rewound_events(id).await?;
                resumed_transcript(&events, self.config.compaction.tail_messages)
            }
            None => Vec::new(),
        };
        let tools = self.tools.specs_prompt();
        let sections = self.system_sections(session_id, false, &tools);
        let mut fixed: Vec<ContextPart> = sections
            .iter()
            .map(|(label, text)| part(*label, estimate_tokens(text)))
            .filter(|row| row.tokens > 0)
            .collect();
        fixed.extend(tool_parts(&tools));
        let system: String = sections.into_iter().map(|(_, text)| text).collect();
        let used = estimate_context_tokens(&system, &tools, &transcript);
        Ok(ContextUse {
            used,
            window: self.context_window(used),
            fixed,
            conversation: conversation_parts(&transcript),
            droppable: old_output(&transcript),
        })
    }

    /// `/context drop`: takes old tool output out of what the model reads.
    /// `None` when there is none worth it. The caller makes sure that no run
    /// is active, as for [`Engine::compact_session`].
    pub async fn drop_old_output(&self, session_id: SessionId) -> Result<Option<OldOutput>> {
        if let Some(refusal) =
            crate::handoff::run_refusal(session_id, &self.store.load(session_id).await?)
        {
            return Err(crate::Error::Session(refusal));
        }
        let events = self.rewound_events(session_id).await?;
        let old = old_output(&resumed_transcript(
            &events,
            self.config.compaction.tail_messages,
        ));
        if old.call_ids.is_empty() {
            return Ok(None);
        }
        let event = SessionEvent::OutputDropped {
            call_ids: old.call_ids.clone(),
        };
        self.store.append(session_id, &event).await?;
        Ok(Some(old))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolCall, ToolOutcome};

    fn call(id: &str, tool: &str, output: &str) -> [SessionEvent; 2] {
        let mut message = Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: id.into(),
            name: tool.into(),
            arguments: serde_json::json!({}),
        }];
        [
            SessionEvent::Message {
                parent_id: None,
                message,
            },
            SessionEvent::ToolResult {
                call_id: id.into(),
                outcome: ToolOutcome::ok(output),
            },
        ]
    }

    fn log() -> Vec<SessionEvent> {
        let big = "line of output\n".repeat(200);
        let mut events = vec![SessionEvent::Task {
            text: "go".into(),
            attachments: Vec::new(),
        }];
        events.extend(call("a", "bash", &big));
        events.extend(call("b", "skill", &big));
        events.extend(call("c", "read", "short"));
        for id in ["d", "e", "f", "g", "h"] {
            events.extend(call(id, "read", &big));
        }
        events
    }

    #[test]
    fn only_old_large_output_goes_and_the_model_is_told() {
        let mut events = log();
        let old = old_output(&resumed_transcript(&events, 8));
        assert_eq!(
            old.call_ids,
            ["a"],
            "not a skill, a short one or the newest"
        );
        assert!(old.tokens > 500);

        events.push(SessionEvent::OutputDropped {
            call_ids: old.call_ids.clone(),
        });
        let read = without_dropped(Cow::Borrowed(&events));
        let transcript = resumed_transcript(&read, 8);
        let contents: Vec<&str> = transcript
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(contents[0], DROPPED_OUTPUT);
        assert!(contents[1].starts_with("line of output"));
        assert!(old_output(&transcript).call_ids.is_empty(), "nothing twice");
        assert!(matches!(
            without_dropped(Cow::Borrowed(&log())),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn the_rows_add_up_to_the_conversation() {
        let transcript = resumed_transcript(&log(), 8);
        let rows = conversation_parts(&transcript);
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "your messages",
                "tool calls",
                "output of read",
                "output of bash",
                "output of skill"
            ]
        );
        let all: u64 = rows.iter().map(|row| row.tokens).sum();
        let empty = estimate_context_tokens("", &[], &[]);
        assert_eq!(all, estimate_context_tokens("", &[], &transcript) - empty);
    }
}
