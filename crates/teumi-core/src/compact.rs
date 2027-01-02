//! Compaction support — LEDGER X2 (PLAN.md §4.10).
//!
//! Pure, deterministic helpers for the engine's autocompaction step: the
//! stable summarizer system prompt, a deterministic rendering of the
//! transcript-to-summarize, and a byte cap for the model's summary. Plus
//! [`split_older_tail`], the shared boundary rule that decides what is
//! "older" (summarized) versus "recent tail" (kept verbatim) — used both when
//! a compaction runs and when a session is reconstructed from its event log.

use crate::{Role, SessionEvent};
use std::borrow::Cow;

/// The stable summarizer system prompt (X2). Terse on purpose: it is the
/// system prompt of every compaction call, and its fixed output shape
/// (TASK / DECISIONS / EDITS / OPEN ITEMS) keeps compact states load-bearing
/// and comparable across runs. Must stay well under 512 estimated tokens
/// (asserted in the tests below).
pub fn summarizer_prompt() -> &'static str {
    "\
You compress a coding-agent transcript into a compact state for later turns.
Input: a rendered transcript. Output: EXACTLY these four sections, nothing else:

TASK: the user's goal, one line (their own messages are kept beside this)
DECISIONS: key choices and constraints, one line each
EDITS: files changed / actions taken, one line each
OPEN ITEMS: unfinished work and next steps, one line each

Rules: at most 1500 tokens total. Telegraphic style; no prose, no markdown, no \
restated tool output. Keep exact file paths, identifiers, commands that work \
and what was learned about the code, so that nothing has to be looked up \
again. Never invent facts not present in the transcript."
}

/// [`summarizer_prompt`] as a last message of the conversation it is about,
/// where the model still has its own instructions and tools.
pub fn summary_ask() -> String {
    let shape = summarizer_prompt().replace(
        "Input: a rendered transcript.",
        "Input: the conversation above.",
    );
    format!(
        "[harness] The conversation is getting long. Your reply to this message replaces \
         everything above it except the last few messages. Do not go on with the work and call \
         no tool: write the compact state and nothing else.\n\n{shape}"
    )
}

/// Whether a request asks for a compact state, in either of the two ways.
pub(crate) fn asks_for_summary(request: &crate::TurnRequest) -> bool {
    request.system.starts_with(summarizer_prompt())
        || request
            .messages
            .last()
            .is_some_and(|m| m.content == summary_ask())
}

/// Whether a reply is a compact state, not the work going on.
pub fn has_shape(text: &str) -> bool {
    text.contains("TASK") && text.contains("OPEN ITEMS")
}

/// The most characters of a `/compact <focus>` the summarizer is given.
const FOCUS_MAX_CHARS: usize = 500;

/// [`summarizer_prompt`] with the user's focus after it, when there is one.
/// The fixed part leads, so its shape rules hold either way.
pub fn summarizer_prompt_for(focus: Option<&str>) -> String {
    let base = summarizer_prompt();
    match focus.map(str::trim).filter(|text| !text.is_empty()) {
        None => base.to_string(),
        Some(focus) => {
            let focus: String = focus.chars().take(FOCUS_MAX_CHARS).collect();
            format!(
                "{base}\n\nThe user asked for this focus. Keep every fact about it, in the same \
                 four sections, and shorten the rest first:\n{focus}"
            )
        }
    }
}

/// Render the transcript-to-summarize deterministically (X2): every
/// transcript-bearing event EXCEPT the last `skip_last_messages` items, in
/// event order.
///
/// Rendering rules:
/// - `Task` → `[TASK] …`, `Message` → `[USER]`/`[ASSISTANT]` plus one
///   `[TOOL_CALL …]` line per tool call, `ToolResult` → `[TOOL_RESULT …]`.
/// - `ModelSelected`/`Usage` carry no transcript content and are skipped.
/// - A prior `Compaction` event renders as a `[COMPACTED]` line so its state
///   folds into the new summary (compaction of a compaction is lossless).
///
/// The tail boundary follows [`split_older_tail`], so the rendered portion
/// never ends by orphaning a tool result away from its assistant message.
pub fn older_transcript_text(events: &[SessionEvent], skip_last_messages: usize) -> String {
    let (older, _) = split_older_tail(events, skip_last_messages);
    render_events(older.into_iter(), false)
}

/// Cap on the text handed to the summarizer (A7). A single compaction input
/// larger than this is elided in the middle rather than sent whole: the
/// summarizer is a cheap model with a finite window, and a request it
/// rejects fails the run.
pub const SUMMARIZER_INPUT_MAX_BYTES: usize = 400_000;

/// The text for the NEXT compaction (A7): only what the previous compaction
/// did not already cover. The previous compact state leads as one
/// `[COMPACTED]` line, followed by the events that have moved from the
/// verbatim tail into the older portion since then. Without a previous
/// compaction this is exactly [`older_transcript_text`].
///
/// Re-rendering the whole log on every compaction (the old behavior) made
/// the summarizer request grow with total session length until the cheap
/// model rejected it, and cost quadratic tokens on the way there. The result
/// is capped at [`SUMMARIZER_INPUT_MAX_BYTES`] by eliding the middle.
pub fn incremental_transcript_text(events: &[SessionEvent], skip_last_messages: usize) -> String {
    let last = events
        .iter()
        .rposition(|event| matches!(event, SessionEvent::Compaction { .. }));
    let text = match last {
        None => older_transcript_text(events, skip_last_messages),
        Some(idx) => {
            let SessionEvent::Compaction {
                summary,
                summarized_events,
            } = &events[idx]
            else {
                unreachable!("rposition matched a Compaction event");
            };
            // What the previous compaction summarized: the older portion of
            // the log as it stood when that compaction was appended.
            let start = compaction_boundary(&events[..idx], *summarized_events, skip_last_messages);
            let (older, _) = split_older_tail(events, skip_last_messages);
            let mut out = String::new();
            push_line(&mut out, &format!("[COMPACTED] {summary}"));
            // `older` is a prefix of `events`; the new material is the part
            // of it past the previous boundary. Earlier compaction events in
            // that range are skipped: their state is in `summary` already.
            let fresh = render_events(older.into_iter().skip(start), true);
            out.push_str(&fresh);
            out
        }
    };
    elide_middle(&text, SUMMARIZER_INPUT_MAX_BYTES)
}

/// Keep the head and the tail of `text` within `max_bytes`, replacing the
/// middle with a marker. Cuts land on char boundaries.
fn elide_middle(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = "\n[... middle of the transcript elided to fit the summarizer ...]\n";
    let keep = max_bytes.saturating_sub(marker.len()) / 2;
    let mut head_end = keep.min(text.len());
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - keep.min(text.len());
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

/// Render events with the rules documented on [`older_transcript_text`].
/// `skip_compactions` drops `Compaction` events (used when their state is
/// already represented by a leading `[COMPACTED]` line).
fn render_events<'a>(
    events: impl Iterator<Item = &'a SessionEvent>,
    skip_compactions: bool,
) -> String {
    let mut out = String::new();
    for event in events {
        match event {
            SessionEvent::TurnTrace { .. } => {}
            SessionEvent::Task { text, attachments } => {
                push_line(&mut out, &format!("[TASK] {text}"));
                for attachment in attachments {
                    if let crate::Attachment::Document { name, .. } = attachment {
                        push_line(&mut out, &format!("[ATTACHED DOCUMENT] {name}"));
                    }
                }
            }
            SessionEvent::UserShell {
                command,
                output,
                private,
                ..
            } => {
                // A private `!!` command never reaches the summarizer.
                if !private {
                    push_line(
                        &mut out,
                        &format!(
                            "[USER] {}",
                            crate::engine::user_shell_transcript(command, output)
                        ),
                    );
                }
            }
            SessionEvent::Plan { items } => {
                // The latest plan survives compaction as its status table
                // (the run's tracked state must not vanish mid-goal).
                for item in items {
                    push_line(
                        &mut out,
                        &format!(
                            "[PLAN] {} {} - {}",
                            item.status, item.text, item.done_criteria
                        ),
                    );
                }
            }
            SessionEvent::Message { message, .. } => {
                if !message.content.trim().is_empty() {
                    let tag = match message.role {
                        Role::User => "[USER]",
                        Role::Assistant => "[ASSISTANT]",
                        Role::Tool => "[TOOL]",
                    };
                    push_line(&mut out, &format!("{tag} {}", message.content));
                }
                for call in &message.tool_calls {
                    let args =
                        serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string());
                    push_line(
                        &mut out,
                        &format!("[TOOL_CALL id={} name={}] {args}", call.id, call.name),
                    );
                }
            }
            SessionEvent::ToolResult { call_id, outcome } => {
                let marker = if outcome.is_error { " (error)" } else { "" };
                push_line(
                    &mut out,
                    &format!("[TOOL_RESULT id={call_id}]{marker} {}", outcome.content),
                );
            }
            SessionEvent::Compaction { summary, .. } => {
                if !skip_compactions {
                    push_line(&mut out, &format!("[COMPACTED] {summary}"));
                }
            }
            // What the model must know of files the user put back, and of the
            // folder it is in.
            SessionEvent::Rewound { note, .. } | SessionEvent::Moved { note, .. } => {
                if !note.is_empty() {
                    push_line(&mut out, &format!("[USER] {note}"));
                }
            }
            // Checkpoints carry no transcript content the summarizer needs —
            // the file state they protect is reflected in tool results.
            SessionEvent::Checkpoint { .. }
            | SessionEvent::ModelSelected { .. }
            | SessionEvent::Review { .. }
            | SessionEvent::HandedOff { .. }
            | SessionEvent::ToolStarted { .. }
            | SessionEvent::Steered {}
            | SessionEvent::CommandStarted { .. }
            // A team stage note is display-only, never summarizer input.
            | SessionEvent::Progress { .. }
            | SessionEvent::Changes { .. }
            | SessionEvent::OutputDropped { .. }
            | SessionEvent::LongMessagesCut { .. }
            | SessionEvent::Usage { .. } => {}
        }
    }
    out
}

/// Split session events into `(older, tail)` at the compaction boundary.
///
/// "Transcript items" are the `Task`/`Message`/`ToolResult` events — the ones
/// that carry conversation content. The tail is the last `skip_last_messages`
/// items; everything before the boundary is the older portion. Non-transcript
/// events (`ModelSelected`/`Usage`/`Compaction`) ride along on whichever side
/// of the boundary they fall.
///
/// Orphan rule: the verbatim tail must not BEGIN with a `ToolResult` whose
/// owning assistant message falls in the summarized portion (providers reject
/// a tool result with no preceding tool call). Leading tail tool results are
/// therefore folded into the older portion — their content is preserved in
/// the summary instead of being replayed verbatim.
pub fn split_older_tail(
    events: &[SessionEvent],
    skip_last_messages: usize,
) -> (Vec<&SessionEvent>, Vec<&SessionEvent>) {
    let items: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| is_transcript_item(event))
        .map(|(idx, _)| idx)
        .collect();
    let n = items.len();
    let mut tail_len = skip_last_messages.min(n);
    while tail_len > 0 && matches!(events[items[n - tail_len]], SessionEvent::ToolResult { .. }) {
        tail_len -= 1;
    }
    let boundary = if tail_len == 0 {
        events.len()
    } else {
        items[n - tail_len]
    };
    (
        events[..boundary].iter().collect(),
        events[boundary..].iter().collect(),
    )
}

/// Where the verbatim tail of an earlier compaction began: the index into
/// `events` (the log before that `Compaction` event) of the first event the
/// compaction did NOT summarize. The event's own `summarized_events` count
/// decides, so a `tail_messages` setting changed since then cannot move the
/// boundary (items would be replayed twice, or dropped). `skip_last_messages`
/// is the fallback rule for a count that does not fit this log.
pub fn compaction_boundary(
    events: &[SessionEvent],
    summarized_events: u32,
    skip_last_messages: usize,
) -> usize {
    recorded_boundary(events, summarized_events)
        .unwrap_or_else(|| split_older_tail(events, skip_last_messages).0.len())
}

/// The boundary a `Compaction` event's `summarized_events` count names, or
/// `None` when the count cannot be this log's: zero or saturated, more items
/// than the log holds, or a tail that would begin with a tool result (the
/// split rule never leaves one there).
fn recorded_boundary(events: &[SessionEvent], summarized_events: u32) -> Option<usize> {
    if summarized_events == 0 || summarized_events == u32::MAX {
        return None;
    }
    let summarized = usize::try_from(summarized_events).ok()?;
    let mut items = events
        .iter()
        .enumerate()
        .filter(|(_, event)| is_transcript_item(event))
        .map(|(idx, _)| idx);
    // The last summarized item must exist.
    items.nth(summarized - 1)?;
    match items.next() {
        // Everything was summarized: no verbatim tail.
        None => Some(events.len()),
        Some(first_tail) if matches!(events[first_tail], SessionEvent::ToolResult { .. }) => None,
        Some(first_tail) => Some(first_tail),
    }
}

/// Whether the event carries transcript content (counts toward the tail).
fn is_transcript_item(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Task { .. }
            | SessionEvent::Message { .. }
            | SessionEvent::ToolResult { .. }
            | SessionEvent::UserShell { private: false, .. }
    )
}

/// Bytes of the user's own messages kept word for word beside a summary.
const USER_WORDS_MAX_BYTES: usize = 24_000;
/// No part of a message shorter than this is kept: it says too little.
const USER_WORDS_MIN_BYTES: usize = 400;

/// What the user wrote in the summarized events, word for word ("" without
/// any). A summary has one line for the task, and the details of a long one
/// are what the work is checked against at the end. The log has every
/// message, so nothing is lost however often a session is compacted. The
/// newest come first when not all fit: they say what counts now.
pub fn user_words(older: &[SessionEvent]) -> String {
    let mut room = USER_WORDS_MAX_BYTES;
    let mut kept: Vec<String> = Vec::new();
    let mut left_out = 0;
    for event in older.iter().rev() {
        let SessionEvent::Task { text, .. } = event else {
            continue;
        };
        let text = text.trim();
        // The harness wakes a session with a task of its own.
        if text.is_empty() || text.starts_with(teumi_types::JOB_NOTICE_PREFIX) {
            continue;
        }
        if left_out > 0 || (text.len() > room && room < USER_WORDS_MIN_BYTES) {
            left_out += 1;
            continue;
        }
        let part = middle_cut(text, room);
        room = room.saturating_sub(part.len());
        kept.push(part);
    }
    if kept.is_empty() {
        return String::new();
    }
    kept.reverse();
    let earlier = if left_out > 0 {
        format!(" ({left_out} earlier ones are left out)")
    } else {
        String::new()
    };
    format!(
        "\n\nThe user's messages so far, word for word, oldest first{earlier}. The work is held \
         to these, not to the summary:\n<user_messages>\n{}\n</user_messages>",
        kept.join("\n---\n")
    )
}

/// `text` within about `max` bytes, its middle left out.
fn middle_cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let head = slice_char_boundary(text, max / 2);
    let mut start = text.len() - max / 2;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "{head}\n[... {} bytes of this message left out ...]\n{}",
        start - head.len(),
        &text[start..]
    )
}

/// A message of the user longer than this has something pasted in it: hardly
/// anybody types 700 words into a chat.
const LONG_MESSAGE_BYTES: usize = 4_000;
/// What stays of each end of one: people write before a paste, and after it.
const LONG_MESSAGE_END_BYTES: usize = 1_000;

/// The user's long messages that the model has answered, whole.
pub(crate) fn long_messages(events: &[SessionEvent]) -> Vec<&str> {
    let answered = answered(events);
    let long = events[..answered].iter().filter_map(|event| match event {
        SessionEvent::Task { text, .. } if text.len() > LONG_MESSAGE_BYTES => Some(text.as_str()),
        _ => None,
    });
    long.collect()
}

/// How many of `events` come before the model's last answer.
fn answered(events: &[SessionEvent]) -> usize {
    let answer = |event: &SessionEvent| matches!(event, SessionEvent::Message { message, .. } if message.role == Role::Assistant);
    events.iter().rposition(answer).unwrap_or(0)
}

/// The file that keeps a long message, in the folder of its session.
pub(crate) fn message_file(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    format!("message-{}.txt", &digest[..12])
}

/// `events` as the model reads them: the long messages from before the user's
/// last `/compact` are cut ([`SessionEvent::LongMessagesCut`]).
pub(crate) fn with_long_messages_cut(events: Cow<'_, [SessionEvent]>) -> Cow<'_, [SessionEvent]> {
    let cut = events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, event)| match event {
            SessionEvent::LongMessagesCut { folder } => Some((at, folder.clone())),
            _ => None,
        });
    let Some((at, folder)) = cut else {
        return events;
    };
    let before = answered(&events[..at]);
    let mut events = events.into_owned();
    for event in &mut events[..before] {
        if let SessionEvent::Task { text, .. } = event {
            if text.len() > LONG_MESSAGE_BYTES {
                *text = cut_message(text, folder.as_deref());
            }
        }
    }
    Cow::Owned(events)
}

fn cut_message(text: &str, folder: Option<&str>) -> String {
    let head = slice_char_boundary(text, LONG_MESSAGE_END_BYTES);
    let mut start = text.len() - LONG_MESSAGE_END_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let left_out = start - head.len();
    let whole = match folder {
        Some(folder) => {
            let file = std::path::Path::new(folder).join(message_file(text));
            format!(
                "the whole message is in {}: read what you need of it there",
                file.display()
            )
        }
        None => "ask the user when you need it".to_string(),
    };
    format!(
        "{head}\n[... {left_out} bytes of this message left out when the user had the chat \
         summed up; {whole} ...]\n{}",
        &text[start..]
    )
}

/// Marker appended by [`cap_summary`] when truncation occurs.
const TRUNCATION_MARKER: &str = "…[truncated]";

/// Cap `s` at `max_bytes`, truncating on a char boundary with a
/// `…[truncated]` marker (X2). A string within the cap is returned unchanged;
/// the capped result (marker included) never exceeds `max_bytes` unless the
/// cap is smaller than the marker itself, in which case the bare truncation
/// is returned.
pub fn cap_summary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= TRUNCATION_MARKER.len() {
        // No room for the marker; return the bare char-boundary truncation.
        return slice_char_boundary(s, max_bytes).to_string();
    }
    let keep = max_bytes - TRUNCATION_MARKER.len();
    let mut out = slice_char_boundary(s, keep).to_string();
    out.push_str(TRUNCATION_MARKER);
    out
}

/// What stands in for a summary that came back empty: the task, and the end
/// of the text that was to be summarized.
pub fn stand_in_summary(task: &str, older_text: &str, max_bytes: usize) -> String {
    let head = cap_summary(&format!("TASK: {task}"), max_bytes / 4);
    let label = "\nNo summary could be written. The end of the earlier work, as it was:\n";
    let room = max_bytes.saturating_sub(head.len() + label.len());
    let mut start = older_text.len().saturating_sub(room);
    while !older_text.is_char_boundary(start) {
        start += 1;
    }
    format!("{head}{label}{}", &older_text[start..])
}

/// Slice `s` to at most `max` bytes without splitting a UTF-8 code point.
fn slice_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate_tokens;
    use crate::{Message, Role, ToolCall, ToolOutcome, Usage};
    use serde_json::json;

    fn task_event(text: &str) -> SessionEvent {
        SessionEvent::Task {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn the_users_messages_are_kept_word_for_word() {
        let spec = "Add `--strict`.\n- exit 2 on a bad flag\n- keep the order".to_string();
        let wake = format!("{} finished] Continue.", teumi_types::JOB_NOTICE_PREFIX);
        let events = [
            task_event(&spec),
            user_event("harness text"),
            assistant_call_event("c1"),
            tool_result_event("c1"),
            task_event(&wake),
            task_event("make that exit 3"),
        ];
        let words = user_words(&events);
        assert!(
            words.contains(&format!(">\n{spec}\n---\nmake that exit 3\n<")),
            "{words}"
        );
        assert!(!words.contains("harness text") && !words.contains("Continue"));
        assert_eq!(user_words(&events[1..4]), "");
    }

    #[test]
    fn long_messages_are_cut_and_the_newest_are_kept() {
        let long = format!("start {} end", "é".repeat(USER_WORDS_MAX_BYTES));
        let words = user_words(&[task_event(&long), task_event("newest")]);
        assert!(words.len() < USER_WORDS_MAX_BYTES + 500, "{}", words.len());
        for part in [
            "start ",
            "bytes of this message left out",
            " end\n---\nnewest",
        ] {
            assert!(words.contains(part), "{part}");
        }
        let many: Vec<_> = (0..400)
            .map(|n| task_event(&format!("message {n} {}", "x".repeat(100))))
            .collect();
        let words = user_words(&many);
        assert!(words.contains("message 399 ") && !words.contains("message 0 "));
        assert!(words.contains("earlier ones are left out"), "{words}");
        assert!(words.len() < USER_WORDS_MAX_BYTES + 1_500);
    }

    fn user_event(text: &str) -> SessionEvent {
        SessionEvent::Message {
            parent_id: None,
            message: Message::user(text),
        }
    }

    fn assistant_call_event(id: &str) -> SessionEvent {
        let mut message = Message::assistant("working on it");
        message.tool_calls = vec![ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: json!({"path": "a.rs"}),
        }];
        SessionEvent::Message {
            parent_id: None,
            message,
        }
    }

    fn tool_result_event(id: &str) -> SessionEvent {
        SessionEvent::ToolResult {
            call_id: id.into(),
            outcome: ToolOutcome::ok("ok"),
        }
    }

    /// items: [task, user, assistant(c1), tool(c1), user2] with accounting
    /// events interleaved; mirrors a real engine event log.
    fn sample_events() -> Vec<SessionEvent> {
        vec![
            task_event("fix it"),
            user_event("please"),
            SessionEvent::ModelSelected {
                model: "mock-model".into(),
                reason: "static test selector".into(),
                action: None,
                context_tokens: None,
            },
            SessionEvent::Usage {
                model: "mock-model".into(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                    cached_input_tokens: 0,
                },
            },
            assistant_call_event("c1"),
            tool_result_event("c1"),
            user_event("thanks"),
        ]
    }

    #[test]
    fn provider_blocks_change_neither_boundary_nor_summary_input() {
        // H7b-2: blocks ride with their message and die with it at
        // compaction. The boundary and the rendered summary input are the
        // same with and without blocks, so rewind and compaction indices hold.
        let plain = sample_events();
        let mut with_blocks = sample_events();
        for event in &mut with_blocks {
            if let SessionEvent::Message { message, .. } = event {
                if message.role == Role::Assistant {
                    message.provider_blocks.push(crate::ProviderBlock {
                        provider: "anthropic".into(),
                        api: "messages".into(),
                        kind: "thinking".into(),
                        index: 0,
                        payload: json!({
                            "type": "thinking",
                            "thinking": "secret reasoning",
                            "signature": "SIG-DO-NOT-SUMMARIZE"
                        }),
                        account: None,
                    });
                }
            }
        }
        for skip in 0..=plain.len() {
            let (older_a, tail_a) = split_older_tail(&plain, skip);
            let (older_b, tail_b) = split_older_tail(&with_blocks, skip);
            assert_eq!(older_a.len(), older_b.len(), "older count at skip {skip}");
            assert_eq!(tail_a.len(), tail_b.len(), "tail count at skip {skip}");
        }
        assert_eq!(
            older_transcript_text(&plain, 1),
            older_transcript_text(&with_blocks, 1)
        );
        assert!(!older_transcript_text(&with_blocks, 0).contains("SIG-DO-NOT-SUMMARIZE"));
    }

    #[test]
    fn handed_off_fact_leaves_compaction_boundary_unchanged() {
        let base = sample_events();
        let mut with_fact = base.clone();
        with_fact.push(SessionEvent::HandedOff {
            to: None,
            at: teumi_types::Timestamp::now(),
            carrier_ref: "refs/heads/modron/handoff/x".into(),
        });
        assert!(!is_transcript_item(with_fact.last().unwrap()));
        let (older, tail) = split_older_tail(&base, 2);
        let (older_fact, tail_fact) = split_older_tail(&with_fact, 2);
        // The boundary is unchanged. The fact lands in the tail slice as one
        // more non-transcript event; no transcript item moves.
        assert_eq!(older.len(), older_fact.len());
        assert_eq!(tail.len() + 1, tail_fact.len());
        assert!(
            tail_fact.iter().filter(|e| is_transcript_item(e)).count()
                == tail.iter().filter(|e| is_transcript_item(e)).count()
        );
        assert_eq!(
            older_transcript_text(&base, 2),
            older_transcript_text(&with_fact, 2)
        );
    }

    #[test]
    fn summarizer_prompt_is_terse_and_stable() {
        let prompt = summarizer_prompt();
        assert_eq!(
            prompt,
            summarizer_prompt(),
            "prompt must be a stable constant"
        );
        for section in ["TASK:", "DECISIONS:", "EDITS:", "OPEN ITEMS:"] {
            assert!(prompt.contains(section), "missing section {section}");
        }
        let tokens = estimate_tokens(prompt);
        assert!(
            tokens < 512,
            "summarizer prompt too expensive: {tokens} tokens"
        );
    }

    #[test]
    fn the_ask_after_a_conversation_keeps_the_shape_rules() {
        let ask = summary_ask();
        assert!(ask.contains("Input: the conversation above."), "{ask}");
        assert!(!ask.contains("rendered transcript"), "{ask}");
        assert!(ask.contains("OPEN ITEMS: unfinished work"), "{ask}");
        assert!(has_shape(
            "TASK: x\nDECISIONS: y\nEDITS: z\nOPEN ITEMS: none"
        ));
        assert!(!has_shape("I'll run the tests next."));
    }

    #[test]
    fn a_focus_follows_the_fixed_prompt_and_is_capped() {
        assert_eq!(summarizer_prompt_for(None), summarizer_prompt());
        assert_eq!(summarizer_prompt_for(Some("  ")), summarizer_prompt());
        let focused = summarizer_prompt_for(Some(" the retry bug "));
        assert!(focused.starts_with(summarizer_prompt()));
        assert!(focused.ends_with("\nthe retry bug"), "{focused}");
        let long = summarizer_prompt_for(Some(&"x".repeat(10_000)));
        assert!(estimate_tokens(&long) < 512);
    }

    #[test]
    fn progress_notes_are_not_compaction_input() {
        // A team stage note between every event changes neither the summarizer
        // text nor where the older/tail split falls.
        let plain = sample_events();
        let mut noted = Vec::new();
        for event in &plain {
            noted.push(event.clone());
            noted.push(SessionEvent::Progress {
                text: "round 1 started: 2 item(s)".into(),
            });
        }
        for skip in [0, 1, 3] {
            assert_eq!(
                older_transcript_text(&noted, skip),
                older_transcript_text(&plain, skip),
                "skip {skip}"
            );
            // The split keeps notes on whichever side they fall; what matters
            // is that the conversation events land on the same sides.
            let conversation = |events: &[&SessionEvent]| -> usize {
                events
                    .iter()
                    .filter(|e| !matches!(e, SessionEvent::Progress { .. }))
                    .count()
            };
            let (older_noted, tail_noted) = split_older_tail(&noted, skip);
            let (older_plain, tail_plain) = split_older_tail(&plain, skip);
            assert_eq!(conversation(&older_noted), conversation(&older_plain));
            assert_eq!(conversation(&tail_noted), conversation(&tail_plain));
        }
    }

    #[test]
    fn older_transcript_renders_deterministically_and_skips_tail() {
        let events = sample_events();
        // Tail = last 3 items [assistant(c1), tool(c1), user2]; older = task + user.
        let text = older_transcript_text(&events, 3);
        assert_eq!(text, "[TASK] fix it\n[USER] please\n");

        // Accounting events are never rendered wherever they fall.
        assert!(!text.contains("mock-model"));
        assert!(!text.contains("input_tokens"));
    }

    #[test]
    fn older_transcript_renders_tool_calls_and_results() {
        let events = vec![
            task_event("t"),
            assistant_call_event("c9"),
            tool_result_event("c9"),
        ];
        assert_eq!(
            older_transcript_text(&events, 0),
            "[TASK] t\n\
             [ASSISTANT] working on it\n\
             [TOOL_CALL id=c9 name=read] {\"path\":\"a.rs\"}\n\
             [TOOL_RESULT id=c9] ok\n"
        );
    }

    #[test]
    fn older_transcript_folds_orphan_tail_tool_results() {
        // tail_messages = 1 would leave only the tool result in the tail; it
        // must be folded into the summarized portion instead (orphan rule).
        let events = vec![
            task_event("t"),
            assistant_call_event("c9"),
            tool_result_event("c9"),
        ];
        let (older, tail) = split_older_tail(&events, 1);
        assert_eq!(older.len(), 3);
        assert!(tail.is_empty());
        assert!(older_transcript_text(&events, 1).contains("[TOOL_RESULT id=c9]"));
    }

    #[test]
    fn older_transcript_skip_beyond_all_items_leaves_nothing_older() {
        let events = sample_events();
        // A skip larger than the item count means everything is recent tail:
        // nothing older remains to summarize (the engine skips the
        // compaction call in that case).
        assert_eq!(older_transcript_text(&events, 100), "");

        // skip = 0 renders every transcript item, in order.
        let text = older_transcript_text(&events, 0);
        assert!(text.contains("[TASK] fix it"));
        assert!(text.contains("[USER] please"));
        assert!(text.contains("[ASSISTANT] working on it"));
        assert!(text.contains("[TOOL_RESULT id=c1]"));
        assert!(text.contains("[USER] thanks"));
        // Accounting events are skipped wherever they fall.
        assert!(!text.contains("mock-model"));
        assert!(!text.contains("input_tokens"));
    }

    #[test]
    fn older_transcript_includes_prior_compaction_marker() {
        let mut events = sample_events();
        events.push(SessionEvent::Compaction {
            summary: "earlier state".into(),
            summarized_events: 2,
        });
        let text = older_transcript_text(&events, 0);
        assert!(text.contains("[COMPACTED] earlier state\n"));
    }

    #[test]
    fn empty_transcript_renders_empty() {
        assert_eq!(older_transcript_text(&[], 6), "");
        let events = vec![
            SessionEvent::ModelSelected {
                model: "m".into(),
                reason: "r".into(),
                action: None,
                context_tokens: None,
            },
            SessionEvent::Usage {
                model: "m".into(),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_input_tokens: 0,
                },
            },
        ];
        assert_eq!(older_transcript_text(&events, 0), "");
    }

    #[test]
    fn a_stand_in_summary_keeps_the_task_and_the_end() {
        let older = format!("{}END", "é".repeat(5_000));
        let text = stand_in_summary("fix the limiter", &older, 1_000);
        assert!(text.len() <= 1_000, "{}", text.len());
        assert!(text.starts_with("TASK: fix the limiter\n"), "{text}");
        assert!(text.ends_with("éEND"), "{text}");
    }

    #[test]
    fn cap_summary_passes_short_strings_through() {
        assert_eq!(cap_summary("hello", 100), "hello");
        assert_eq!(cap_summary("", 10), "");
        // Exactly at the cap is not over it.
        assert_eq!(cap_summary("abcde", 5), "abcde");
    }

    #[test]
    fn cap_summary_truncates_with_marker_at_byte_cap() {
        let long = "a".repeat(500);
        let capped = cap_summary(&long, 100);
        assert!(
            capped.len() <= 100,
            "capped length {} exceeds cap",
            capped.len()
        );
        assert!(capped.ends_with(TRUNCATION_MARKER));
        assert!(capped.starts_with(&"a".repeat(100 - TRUNCATION_MARKER.len())));
    }

    #[test]
    fn cap_summary_never_splits_a_code_point() {
        // 2 bytes per char; a naive byte cut would split one mid-sequence.
        let long = "é".repeat(200); // 400 bytes
        let capped = cap_summary(&long, 99);
        assert!(capped.len() <= 99);
        assert!(capped.ends_with(TRUNCATION_MARKER));
        let body = capped.trim_end_matches(TRUNCATION_MARKER);
        assert!(
            body.chars().all(|c| c == 'é'),
            "char boundary must hold: {body:?}"
        );
    }

    #[test]
    fn cap_summary_tiny_cap_returns_bare_truncation() {
        // Cap smaller than the marker: bare truncation, still within the cap.
        let capped = cap_summary("é".repeat(50).as_str(), 3);
        assert!(capped.len() <= 3);
        assert!(capped.chars().all(|c| c == 'é'));
    }

    #[test]
    fn incremental_text_without_a_prior_compaction_is_the_full_older_text() {
        let events = sample_events();
        assert_eq!(
            incremental_transcript_text(&events, 2),
            older_transcript_text(&events, 2)
        );
    }

    #[test]
    fn incremental_text_covers_only_what_the_last_compaction_did_not() {
        // Ten user turns, compact (tail 2), then six more turns.
        let mut events: Vec<SessionEvent> =
            (0..10).map(|i| user_event(&format!("early-{i}"))).collect();
        events.push(SessionEvent::Compaction {
            summary: "STATE-ONE".into(),
            summarized_events: 8,
        });
        events.extend((0..6).map(|i| user_event(&format!("late-{i}"))));

        let text = incremental_transcript_text(&events, 2);
        // The previous state leads; what it already covered is not re-read.
        assert!(text.starts_with("[COMPACTED] STATE-ONE\n"), "{text}");
        for i in 0..8 {
            assert!(
                !text.contains(&format!("early-{i}")),
                "early-{i} re-rendered: {text}"
            );
        }
        // The two turns that were the verbatim tail back then, plus the new
        // turns that have left the tail since, are the fresh material.
        for kept in ["early-8", "early-9", "late-0", "late-1", "late-2", "late-3"] {
            assert!(text.contains(kept), "{kept} missing: {text}");
        }
        // The current tail stays verbatim, so it is not summarized.
        assert!(
            !text.contains("late-4") && !text.contains("late-5"),
            "{text}"
        );
        // The compaction event itself is not rendered twice.
        assert_eq!(text.matches("[COMPACTED]").count(), 1, "{text}");
    }

    #[test]
    fn incremental_text_stays_bounded_across_many_compactions() {
        // Simulate a long session: every 20 turns a compaction is appended.
        let mut events: Vec<SessionEvent> = Vec::new();
        let mut sizes = Vec::new();
        for round in 0..12 {
            events.extend(
                (0..20).map(|i| user_event(&format!("round-{round}-turn-{i} {}", "x".repeat(200)))),
            );
            let text = incremental_transcript_text(&events, 4);
            sizes.push(text.len());
            events.push(SessionEvent::Compaction {
                summary: format!("STATE-{round}"),
                summarized_events: 0,
            });
        }
        // Old behavior grew linearly with the log; now every round after the
        // first renders about one round of turns.
        let first = sizes[1];
        let last = *sizes.last().unwrap();
        assert!(last <= first + 64, "summarizer input grew: {sizes:?}");
    }

    #[test]
    fn oversized_summarizer_input_is_elided_in_the_middle_on_char_boundaries() {
        let text = format!("HEAD{}TAIL", "\u{e9}".repeat(300_000));
        let cut = elide_middle(&text, 10_000);
        assert!(cut.len() <= 10_000, "{}", cut.len());
        assert!(cut.starts_with("HEAD") && cut.ends_with("TAIL"));
        assert!(cut.contains("middle of the transcript elided"));
        assert_eq!(elide_middle("short", 10_000), "short");
    }
    /// C9: the boundary of an earlier compaction comes from its recorded
    /// count, whatever `tail_messages` is now.
    #[test]
    fn compaction_boundary_follows_the_recorded_count() {
        let task = |t: &str| SessionEvent::Task {
            text: t.into(),
            attachments: Vec::new(),
        };
        let usage = SessionEvent::Usage {
            model: "m".into(),
            usage: Default::default(),
        };
        let result = SessionEvent::ToolResult {
            call_id: "c1".into(),
            outcome: crate::ToolOutcome::ok("out"),
        };
        // Items at 0, 2, 3; a tool result at 4.
        let events = vec![task("a"), usage, task("b"), task("c"), result];
        // Two items were summarized: the tail began at index 3, with any
        // tail setting.
        for tail in [0, 1, 3, 10] {
            assert_eq!(compaction_boundary(&events, 2, tail), 3);
        }
        // All four summarized: no tail.
        assert_eq!(compaction_boundary(&events, 4, 1), events.len());
        // Counts that cannot be this log's fall back to the tail rule: zero,
        // saturated, more than the log holds, and a tail that would start
        // on a tool result.
        let by_rule = |tail: usize| split_older_tail(&events, tail).0.len();
        for count in [0, u32::MAX, 5, 3] {
            assert_eq!(
                compaction_boundary(&events, count, 2),
                by_rule(2),
                "{count}"
            );
        }
    }
}
