//! Agent loop — LEDGER item C1.
//!
//! `Engine` (struct frozen in lib.rs) owns the loop: assemble context →
//! select model → `provider.turn` → dispatch tool calls → repeat until the
//! model stops calling tools, `max_turns` is reached, or the budget governor
//! trips. Every event is appended to the `SessionStore` as it happens, so a
//! crashed run still leaves a usable transcript.

use crate::bitmap_compact;
use crate::budget::BudgetGovernor;
use crate::compact;
use crate::context;
use crate::fsguard;
use crate::goal;
use crate::hooks;
use crate::instruction_guard::{By, Change, Guard, Seen, Watch};
use crate::instructions::ProposedWrite;
use crate::leftover;
use crate::lessons;
use crate::other_agents;
use crate::parallel::{self, CallClass};
use crate::permissions::{RuleEffect, RuleSet, Verdict};
use crate::plan_review::{self, PlanReview};
use crate::review;
use crate::rewind::{Before, PriorFile};
use crate::speculative;
use crate::stuck;
use crate::{
    estimate_tokens, judge, ActionKind, ApprovalMode, CompactOutcome, ContextGauge, Engine, Error,
    JudgeMode, Message, ModelChoice, ModelProvider, Phase, Result, Role, RunSummary, SelectRequest,
    SessionEvent, SessionId, StopReason, StreamDelta, ToolActivity, ToolCall, ToolCtx, ToolOutcome,
    ToolSpec, TurnRequest, TurnResponse, Usage, UserShellOutcome,
};
use std::collections::HashSet;
use std::sync::Arc;
use teumi_types::closing::{is_short_ack, ClosingCheck, SELF_CHECK_PREFIX, SPEC_CHECK_PREFIX};
use teumi_types::goal::{Claim, GoalCommand, GoalEnd};
use teumi_types::{ReviewVerdict, APPROVED_PLAN_TASK};

mod goal_rounds;
mod last_look;
mod plan_rounds;

/// Output-token ask for a provider turn when neither
/// `EngineConfig::max_output_tokens` nor `EngineConfig::output_limit_lookup`
/// names one for the model (see [`Engine::output_cap`]).
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8192;

/// One provider turn with nobody watching the deltas (a headless run, the
/// reviewer, an escalation, a compaction summary).
///
/// It still goes over the provider's streaming transport. The blocking
/// transport has one total deadline per request (two minutes), and a
/// reasoning model can need longer than that for a single response: the
/// request then times out, is sent again from the start and billed again,
/// and can fail the run. A stream has no total deadline, only an idle
/// timeout between chunks, so a slow but live response completes.
async fn turn_unobserved(
    provider: &Arc<dyn ModelProvider>,
    request: Arc<TurnRequest>,
) -> Result<TurnResponse> {
    // The receiver is closed before the call: nothing piles up in it.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();
    drop(rx);
    provider.turn_streaming(request, tx).await
}

/// The approval-gated tool class (A1, decision D1): these change system state
/// or run model-supplied commands, so they need an explicit approval outside
/// `ApproveAll`. Every tool whose name starts with `mcp__` is gated too (see
/// [`is_gated`]). `remember` and the read-only tools stay ungated.
///
/// Every new tool needs an explicit gated/ungated decision here: a tool that
/// is not added to this list runs without approval.
const MUTATING_TOOLS: [&str; 12] = [
    // Commits a worktree and merges it into the user's branch.
    "merge_worktree",
    "webfetch",
    "web_search",
    "bash",
    "write",
    "edit",
    "edit_lines",
    "replace",
    "verify",
    "diagnostics",
    "interact",
    "delegate",
];

/// The file-mutating subset of the approval-gated class. Finish-gate arming
/// and pre-mutation checkpoints key off this list, not [`MUTATING_TOOLS`]:
/// widening the approval gate must not change their behavior.
const FILE_MUTATING_TOOLS: [&str; 6] = ["bash", "write", "edit", "edit_lines", "replace", "verify"];

/// Whether an executed call changed (or may have changed) workspace files:
/// the write tools always; `bash` only when its result carries a
/// changed-files section, or it succeeded and its command may write
/// (`review::bash_may_mutate`). `verify` counts only when it failed.
fn call_mutates_files(call: &ToolCall, outcome: &ToolOutcome) -> bool {
    match call.name.as_str() {
        "write" | "edit" | "edit_lines" => true,
        // A sweep that only previewed, or was refused (count guard, no
        // match), wrote nothing.
        "replace" => {
            call.arguments.get("dry_run").and_then(|v| v.as_bool()) != Some(true)
                && (!outcome.is_error || outcome.content.starts_with("replaced"))
        }
        // A failing verify leaves the run owing a passing one; a passing
        // verify (or none at all) changes nothing.
        "verify" => outcome.is_error,
        "bash" => {
            // A command that failed and left no changed-files section did
            // not get far enough to count (the model's own failing
            // ad-hoc script must not cancel a passing check).
            // A file its heredoc wrote stays written when a later part fails.
            outcome.content.contains("files changed by this command:")
                || outcome.content.starts_with(WRITE_HINT)
                || (!outcome.is_error
                    && call
                        .arguments
                        .get("command")
                        .and_then(|c| c.as_str())
                        .is_none_or(review::bash_may_mutate))
        }
        _ => false,
    }
}

/// Whether a call says that it changed a project file. Stricter than
/// [`call_mutates_files`]: a script that only may have written did not.
fn call_changed_files(call: &ToolCall, outcome: &ToolOutcome) -> bool {
    match call.name.as_str() {
        "bash" => {
            outcome.content.contains("files changed by this command:")
                || outcome.content.starts_with(WRITE_HINT)
        }
        "verify" => false,
        _ => !outcome.is_error && call_mutates_files(call, outcome),
    }
}

/// One small file write, nothing delegated, and a task that names no check:
/// there is nothing to re-check that the model did not just type, so a forced
/// turn would only re-read the file. A run that started a check of its own is
/// not that case.
fn one_small_write(task: &str, state: &RunLoopState) -> bool {
    let checks = |command: &String| review::is_verification_command(command);
    state.file_mutations == 1
        && state.only_small_writes
        && !state.delegated_work
        && !task_names_a_check(task)
        && !state.run_facts.commands.iter().any(checks)
}

/// Whether a call says that it changed a file of code: a note or a cache that
/// goes leaves what was tried as it was.
fn call_changed_code(call: &ToolCall, outcome: &ToolOutcome) -> bool {
    if !call_changed_files(call, outcome) {
        return false;
    }
    if call.name != "bash" {
        let path = call.arguments.get("path").and_then(|path| path.as_str());
        return path.is_none_or(crate::corners::is_code);
    }
    // `src/a.rs:12 (+1 -1)`, with the lines of the change below it.
    let listed = outcome
        .content
        .rsplit_once("files changed by this command:\n");
    listed.is_none_or(|(_, listed)| {
        listed.lines().any(|line| {
            let path = line.rsplit_once(" (").map_or(line, |(path, _)| path);
            let path = match path.rsplit_once(':') {
                Some((path, at)) if at.parse::<usize>().is_ok() => path,
                _ => path,
            };
            let row = line.starts_with(['-', '+']);
            !row && crate::corners::is_code(path) || line.ends_with(" more files changed")
        })
    })
}

/// Tools known to leave workspace files alone. A speculative read computed
/// mid-stream stays valid only while every call before it in the turn is one
/// of these: `mcp__*`, `interact`, `delegate`, `merge_worktree` and any tool
/// added later may write files, so an unknown tool invalidates (the cost is
/// one re-run of a cheap read, never a stale result).
const WORKSPACE_READ_ONLY_TOOLS: [&str; 6] = [
    "read",
    "grep",
    "glob",
    "plan",
    "memory_search",
    "tool_search",
];

/// More tools that only look, for the stuck check. One that is on neither list
/// may change things, so each new call of it counts as progress.
const LOOKING_TOOLS: [&str; 7] = [
    "read_minified",
    "webfetch",
    "web_search",
    "diagnostics",
    "verify",
    "skill",
    "explore",
];

/// Whether a call of this tool may leave something behind.
fn may_change(name: &str) -> bool {
    !LOOKING_TOOLS.contains(&name) && !WORKSPACE_READ_ONLY_TOOLS.contains(&name)
}

/// Results for the calls of the last answer that have none, because a crash or
/// a stop cut them off. None once the conversation went on after that answer
/// ([`prune_unanswered_tool_calls`] drops such calls), and none for the calls
/// of a rewound or shortened part.
fn results_of_cut_off_calls(events: &[SessionEvent]) -> Vec<SessionEvent> {
    let last = events.iter().rposition(|event| match event {
        SessionEvent::ToolResult { .. } | SessionEvent::UserShell { .. } => false,
        SessionEvent::Rewound { .. } | SessionEvent::Compaction { .. } => true,
        event => is_transcript_item(event),
    });
    let Some(at) = last else { return Vec::new() };
    let SessionEvent::Message { message, .. } = &events[at] else {
        return Vec::new();
    };
    let (mut answered, mut started) = (HashSet::new(), HashSet::new());
    for event in &events[at + 1..] {
        match event {
            SessionEvent::ToolResult { call_id, .. } => answered.insert(call_id),
            SessionEvent::ToolStarted { call_id } => started.insert(call_id),
            _ => false,
        };
    }
    // Only a version that notes starts tells by their absence that a call
    // never began. A session goes from one version to another and back, so
    // the newest trace counts: it is that of the turn with the calls.
    let made_by = events.iter().rev().find_map(|event| match event {
        SessionEvent::TurnTrace {
            harness_version, ..
        } => Some(harness_version),
        _ => None,
    });
    let noted = match made_by {
        _ if !started.is_empty() => true,
        Some(version) => {
            version == env!("CARGO_PKG_VERSION")
                || teumi_types::update::parse_version(version) > Some(NOTES_NO_STARTS)
        }
        None => (events.iter()).any(|e| matches!(e, SessionEvent::ToolStarted { .. })),
    };
    let cut_off = message.tool_calls.iter();
    let cut_off = cut_off.filter(|call| !answered.contains(&call.id));
    cut_off
        .map(|call| {
            let may_have_run = may_change(&call.name) && (started.contains(&call.id) || !noted);
            SessionEvent::ToolResult {
                call_id: call.id.clone(),
                outcome: ToolOutcome::err(match may_have_run {
                    true => CUT_OFF_AT_WORK,
                    false => CUT_OFF_BEFORE,
                }),
            }
        })
        .collect()
}

/// The last release that did not note when a call begins.
const NOTES_NO_STARTS: (u64, u64, u64) = (0, 1, 21);

const CUT_OFF_AT_WORK: &str = "This call was cut off before its result was saved. It may have \
    done some or all of its work. Look at how things stand before you run it again.";
const CUT_OFF_BEFORE: &str = "This call was cut off before it gave a result. It changed nothing.";

/// What a call was for, as the stuck check sees it.
pub(crate) fn kind_of(session: SessionId, call: &ToolCall, outcome: &ToolOutcome) -> stuck::Kind {
    let text = |key: &str| call.arguments.get(key).and_then(|v| v.as_str());
    let wall = tool_timing_of(0, call, outcome).map_or(0, |timing| timing.wall_us);
    let long = u128::from(wall) >= stuck::A_WAIT.as_micros();
    let at_job = |text: &str| {
        let mut running = crate::jobs::running(session).into_iter();
        running.any(|job| text.contains(&job.log))
    };
    match call.name.as_str() {
        "bash" if text("command").is_some_and(|c| (long && stuck::waits(c)) || at_job(c)) => {
            return stuck::Kind::Wait { long };
        }
        "read" if text("path").is_some_and(at_job) => return stuck::Kind::Wait { long },
        "interact" if text("action") == Some("capture") => return stuck::Kind::Wait { long },
        "delegate_status" | "board" => return stuck::Kind::Wait { long },
        _ => {}
    }
    let changed = match call.name.as_str() {
        "bash" => call_mutates_files(call, outcome),
        _ if outcome.is_error => false,
        "write" | "edit" | "edit_lines" | "replace" => call_mutates_files(call, outcome),
        // A tool of an MCP server, a sub-agent: nobody knows.
        name => !LOOKING_TOOLS.contains(&name) && !WORKSPACE_READ_ONLY_TOOLS.contains(&name),
    };
    match changed {
        true => stuck::Kind::Change,
        false => stuck::Kind::Look,
    }
}

/// For each call of a turn, whether a speculative result computed
/// mid-stream (before any of the turn's calls ran) may still stand in for
/// it: only while every call before it is known to leave files alone.
/// Otherwise `[edit X, read X]`, or an MCP tool, `interact`, `delegate` or
/// `merge_worktree` followed by a read, would reuse the old content.
fn speculation_validity(tool_calls: &[ToolCall]) -> Vec<bool> {
    let mut may_have_written = false;
    tool_calls
        .iter()
        .map(|call| {
            let ok = !may_have_written;
            if !WORKSPACE_READ_ONLY_TOOLS.contains(&call.name.as_str()) {
                may_have_written = true;
            }
            ok
        })
        .collect()
}

/// Largest single write the finish gate calls small (see
/// [`is_small_file_write`]).
const SMALL_WRITE_MAX_LINES: usize = 40;
const SMALL_WRITE_MAX_BYTES: usize = 2000;

/// Whether a mutating call is one small file write: a `write` of the whole
/// file or a single-site `edit`, whose new text is at most
/// [`SMALL_WRITE_MAX_LINES`] lines and [`SMALL_WRITE_MAX_BYTES`] bytes.
/// `bash`, `replace`, `edit_lines` and a `replace_all` edit never count: what
/// they changed is not bounded by their arguments.
fn is_small_file_write(call: &ToolCall) -> bool {
    let text = match call.name.as_str() {
        "write" => call.arguments.get("content"),
        "edit" if call.arguments.get("replace_all").and_then(|v| v.as_bool()) != Some(true) => {
            call.arguments.get("new_string")
        }
        _ => None,
    };
    text.and_then(|v| v.as_str()).is_some_and(|text| {
        text.len() <= SMALL_WRITE_MAX_BYTES && text.lines().count() <= SMALL_WRITE_MAX_LINES
    })
}

/// Whether the task text asks for a check of the work (run the tests, make
/// sure it builds, verify the port). Substring match on purpose: a false hit
/// only keeps the self-check turn.
fn task_names_a_check(task: &str) -> bool {
    const CHECK_WORDS: [&str; 13] = [
        "test",
        "verif",
        "check",
        "build",
        "compile",
        "lint",
        "run",
        "make sure",
        "ensure",
        "confirm",
        "validate",
        "pass",
        "work",
    ];
    let lower = task.to_lowercase();
    CHECK_WORDS.iter().any(|word| lower.contains(word))
}

/// Whether `task` is one question and nothing else: it opens with a question
/// word and is a single sentence. "Can you ...?" is a request.
fn is_plain_question(task: &str) -> bool {
    const OPENERS: [&str; 21] = [
        "how", "what", "what's", "why", "where", "which", "who", "whose", "when", "is", "are",
        "was", "were", "does", "do", "did", "has", "have", "how's", "where's", "who's",
    ];
    let task = task.trim();
    let Some(asked) = task.strip_suffix('?') else {
        return false;
    };
    let opener = asked.split([' ', ',']).next().unwrap_or_default();
    OPENERS.contains(&opener.to_lowercase().replace('\u{2019}', "'").as_str())
        && !asked.contains(['?', '!', ';', '\n'])
        && !asked.contains(". ")
        && !asked.contains(": ")
}

/// Answers of the model since the chat was last summed up.
fn turns_since_compaction(events: &[SessionEvent]) -> u32 {
    let answers = events
        .iter()
        .rev()
        .take_while(|event| !matches!(event, SessionEvent::Compaction { .. }))
        .filter(|event| {
            matches!(event, SessionEvent::Message { message, .. } if message.role == Role::Assistant)
        });
    u32::try_from(answers.count()).unwrap_or(u32::MAX)
}

/// Plan-only turns in a row (every tool call of the turn is `plan`) before
/// the plan result carries [`PLAN_CHURN_NUDGE`].
const PLAN_ONLY_TURNS_BEFORE_NUDGE: u32 = 2;
/// Most nudges one run appends: a model that ignores three is not helped by
/// a fourth.
const MAX_PLAN_NUDGES: u32 = 3;
/// Appended to the last `plan` result of a plan-only turn once the streak
/// reaches [`PLAN_ONLY_TURNS_BEFORE_NUDGE`].
const PLAN_CHURN_NUDGE: &str = "\n[harness] The last turns only edited the plan. Do the work now, \
and send plan updates in the same turn as the tool calls that do it.";

/// The images the compact state carries: those of the newest summarized task
/// that came with any, so the picture the work is about stays in view.
/// Documents are named instead (see [`summarized_documents`]).
fn summarized_images(older: &[SessionEvent]) -> Vec<crate::Attachment> {
    // Messages of the user since the model last answered.
    let mut unanswered = 0;
    for event in older.iter().rev().filter(|e| is_transcript_item(e)) {
        match event {
            SessionEvent::Task { attachments, .. } => {
                let images: Vec<_> = attachments.iter().filter(|a| is_image(a)).collect();
                if !images.is_empty() && unanswered <= RESENDS {
                    return images.into_iter().cloned().collect();
                }
                unanswered += 1;
            }
            SessionEvent::UserShell { .. } => unanswered += 1,
            SessionEvent::Message { message, .. } if message.role == Role::User => {
                unanswered += usize::from(!teumi_types::is_plan_note(&message.content));
            }
            _ => unanswered = 0,
        }
    }
    Vec::new()
}

/// Documents named after a summary at most, newest first.
const MAX_NAMED_DOCUMENTS: usize = 20;

/// The line on the compact state that names the documents of the summarized
/// messages ("" without any). Their text can be long, and shrinking the
/// context is the point of the compaction, so the model reads one again
/// (the `read` tool, [`crate::document_in`]) only when it needs it.
fn summarized_documents(older: &[SessionEvent]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for attachment in older.iter().rev().flat_map(|event| match event {
        SessionEvent::Task { attachments, .. } => attachments.as_slice(),
        _ => &[],
    }) {
        if let crate::Attachment::Document { name, .. } = attachment {
            if names.len() < MAX_NAMED_DOCUMENTS && !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        return String::new();
    }
    let paths: Vec<String> = names
        .iter()
        .map(|name| format!("{}{name}", crate::ATTACHMENT_PATH))
        .collect();
    format!(
        "\n\nThe user attached these documents earlier. Their text is not repeated here; use \
         `read` with the path as written when you need it: {}",
        paths.join(", ")
    )
}

fn is_image(attachment: &crate::Attachment) -> bool {
    matches!(attachment, crate::Attachment::Image { .. })
}

/// What stands in a message for pictures [`limit_images`] took out of it.
const IMAGE_LEFT_OUT: &str = "[a picture was attached here; it is not sent again]";

/// Earlier pictures one request carries at most, newest first. A picture
/// stays in the conversation from the message it came with on, and providers
/// refuse a request that is too large or, past 20 pictures, too detailed.
const MAX_IMAGES: usize = 20;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// How many more messages of the user a picture goes out with when the model
/// never answered the one it came with. The first may be a "try again" after
/// a lost connection. A picture that the provider refuses must not stay in
/// every request from then on, or the session could not go on.
const RESENDS: usize = 1;

/// Takes earlier pictures out of a request where they do not fit
/// ([`MAX_IMAGES`]), were not answered ([`RESENDS`]), or where the `model`
/// may not read any: some providers refuse the whole request for one. With
/// `own_images` the current task brought pictures of its own, and those go
/// out in any case.
pub(crate) fn limit_images(messages: &mut [Message], model: &str, own_images: bool) {
    let sees = bitmap_compact::vision_capable(model);
    let shown = limit_tool_pictures(messages, sees);
    let mut own = own_images;
    let (mut count, mut bytes, mut unanswered) = (shown, 0, 0);
    for message in messages.iter_mut().rev() {
        if message.role != Role::User {
            unanswered = 0;
            continue;
        }
        if teumi_types::is_plan_note(&message.content) {
            continue;
        }
        // The compact state's pictures were looked at when it was built.
        let answered = unanswered <= RESENDS || message.content.starts_with(COMPACTED_LABEL);
        unanswered += 1;
        let sizes = message.attachments.iter().filter_map(|a| match a {
            crate::Attachment::Image { data, .. } => Some(data.len()),
            crate::Attachment::Document { .. } => None,
        });
        let (images, size) = sizes.fold((0, 0), |(n, sum), len| (n + 1, sum + len));
        if images == 0 {
            continue;
        }
        if std::mem::take(&mut own) {
            (count, bytes) = (count + images, bytes + size);
            continue;
        }
        let fits = count + images <= MAX_IMAGES && bytes + size <= MAX_IMAGE_BYTES;
        if sees && answered && fits {
            (count, bytes) = (count + images, bytes + size);
            continue;
        }
        message.attachments.retain(|a| !is_image(a));
        message.content = format!("{IMAGE_LEFT_OUT}\n{}", message.content);
    }
}

/// What stands in a result for a picture that is no longer sent.
const OLD_PICTURE: &str = "[the picture that came with this is no longer shown: take a new one]";
/// The same where the model gets none.
const NO_PICTURES: &str =
    "[a picture came with this, which this model is not shown: ask the tool for text]";

/// Pictures returned by tools that one request carries at most, and how many
/// are left when there were more. Each is a few thousand tokens in every
/// request from then on, mostly read from the cache; taking one out has all
/// behind it read afresh. So they go many at a time, and seldom.
const MAX_TOOL_PICTURES: usize = 16;
const KEPT_TOOL_PICTURES: usize = 4;

/// Takes the older pictures that tools returned out of a request. Which ones
/// depends on their number alone, so the next requests have the same start;
/// only pictures too big for one request go before. How many are still shown.
fn limit_tool_pictures(messages: &mut [Message], sees: bool) -> usize {
    let size = |a: &crate::Attachment| match a {
        crate::Attachment::Image { data, .. } => data.len(),
        crate::Attachment::Document { .. } => 0,
    };
    let pictures = |m: &Message| {
        let sizes = m.attachments.iter().filter(|a| is_image(a)).map(size);
        match m.role {
            Role::Tool => sizes.fold((0, 0), |(n, sum), len| (n + 1, sum + len)),
            _ => (0, 0),
        }
    };
    let add = |(n, size), (more, len)| (n + more, size + len);
    let (all, mut bytes): (usize, usize) = messages.iter().map(pictures).fold((0, 0), add);
    let step = MAX_TOOL_PICTURES - KEPT_TOOL_PICTURES;
    let out = match sees {
        true => all.saturating_sub(MAX_TOOL_PICTURES).div_ceil(step) * step,
        false => all,
    };
    let mut gone = 0;
    for message in messages.iter_mut() {
        let (here, len) = pictures(message);
        if here == 0 {
            continue;
        }
        if gone >= out && bytes <= MAX_IMAGE_BYTES {
            break;
        }
        (gone, bytes) = (gone + here, bytes - len);
        message.attachments.retain(|a| !is_image(a));
        let why = if sees { OLD_PICTURE } else { NO_PICTURES };
        message.content = format!("{why}\n{}", message.content);
    }
    all - gone
}

/// The `timing` object the engine stamps into a tool outcome's `meta`
/// (G7): microseconds the harness spent on the call, without approval
/// waits, and microseconds the tool reported waiting on a child or IO.
fn stamp_timing(outcome: &mut ToolOutcome, wall: std::time::Duration) {
    let wall_us = u64::try_from(wall.as_micros()).unwrap_or(u64::MAX);
    let mut meta = match outcome.meta.take() {
        Some(serde_json::Value::Object(map)) => map,
        Some(other) => {
            let mut map = serde_json::Map::new();
            map.insert("tool_meta".into(), other);
            map
        }
        None => serde_json::Map::new(),
    };
    let wait_us = meta
        .get("wait_us")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .min(wall_us);
    meta.insert(
        "timing".into(),
        serde_json::json!({"wall_us": wall_us, "wait_us": wait_us}),
    );
    outcome.meta = Some(serde_json::Value::Object(meta));
}

/// Adds harness time (hooks) to a stamped timing.
fn add_wall(outcome: &mut ToolOutcome, extra: std::time::Duration) {
    let extra_us = u64::try_from(extra.as_micros()).unwrap_or(u64::MAX);
    if extra_us == 0 {
        return;
    }
    if let Some(timing) = outcome
        .meta
        .as_mut()
        .and_then(|m| m.get_mut("timing"))
        .and_then(|t| t.as_object_mut())
    {
        let wall = timing
            .get("wall_us")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        timing.insert("wall_us".into(), (wall.saturating_add(extra_us)).into());
    }
}

/// Reads the stamped timing back as a trace row.
fn tool_timing_of(
    turn: u32,
    call: &ToolCall,
    outcome: &ToolOutcome,
) -> Option<teumi_types::ToolTiming> {
    let timing = outcome.meta.as_ref()?.get("timing")?;
    let wall_us = timing.get("wall_us")?.as_u64()?;
    let wait_us = timing.get("wait_us")?.as_u64()?;
    Some(teumi_types::ToolTiming {
        turn,
        tool: call.name.clone(),
        wall_us,
        wait_us,
        overhead_us: wall_us.saturating_sub(wait_us),
    })
}

/// What became of an intercepted bash command.
enum Served {
    /// The file tool ran in its place; this is the bash call's result.
    Done((ToolOutcome, bool)),
    /// Refuse with the redirect's message.
    Refuse,
    /// Let the command run and prefix its result with a hint line.
    RunWithHint(&'static str),
}

const READ_HINT: &str = "served by `read`; prefer the read tool";
const WRITE_HINT: &str = "served by `write`; prefer the write tool";
const BESIDE_A_CHANGE: &str = "\nnote: a command marked `independent` ran at the same time and \
    changed project files. Run this again if its result depends on them.";
const REST_NOT_RUN: &str = "\nThe commands after this write did not run.";
const EDIT_HINT: &str =
    "ran as written; prefer the `edit` tool for in-place edits (it shows a diff)";

/// Accumulate provider-reported usage into a run total. Counts come from
/// the provider (possibly hostile or buggy), so every field saturates
/// instead of wrapping (release) or panicking (debug).
fn add_usage(total: &mut Usage, delta: &Usage) {
    total.input_tokens = total.input_tokens.saturating_add(delta.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(delta.output_tokens);
    total.cached_input_tokens = total
        .cached_input_tokens
        .saturating_add(delta.cached_input_tokens);
}

/// True when `message` starts with the canonical HTTP-layer status prefix
/// `HTTP <code>` followed by a space or `:` (the shape
/// `teumi-providers` produces as `HTTP <status>: <snippet>`). Anything else,
/// including a provider body that merely mentions the code, is not a match.
fn has_http_status_prefix(message: &str, code: &str) -> bool {
    message
        .strip_prefix("HTTP ")
        .and_then(|rest| rest.strip_prefix(code))
        .is_some_and(|tail| tail.starts_with(' ') || tail.starts_with(':'))
}

/// Whether a tool call needs approval before it runs (A1, D1): any name in
/// [`MUTATING_TOOLS`] or any `mcp__`-prefixed tool.
fn is_gated(name: &str) -> bool {
    MUTATING_TOOLS.contains(&name) || name.starts_with("mcp__")
}

/// How the phase line reads in Plan phase, with a plan and without one, and
/// how it reads after that phase is over.
const PLAN_PHASE_LINE: &str = "Phase: plan (read-only).";
const PLAN_PHASE_ASK: &str =
    "This session is in plan phase (read-only). Look up in the project whatever it can answer. \
     Then ask the user everything else the work depends on, all in one message that ends with a \
     form: as many questions as it needs, each with the answer you would pick first. That pick \
     leaves what people see or use today as it is, unless the user asked for a change there. Ask \
     only where the answer changes what is built. Write each in plain English that is clear to someone \
     who has not read the code: say what differs for them, not which function; no file names, no \
     jargon. With questions open, stop there. With none, \
     end by recording the plan with the plan tool: name the files, decide what the builder would \
     have to decide, and give each step a done criterion that a command or an output can prove; \
     for what people see or use, one from the running program. When the plan reaches more than a \
     few files, open your last message with its shape: a small file tree or call tree in a code \
     block, a few words a line.";
const BUILD_PHASE_LINE: &str = "Phase: build (the read-only plan phase is over).";
/// Follows it when the planning ended in questions and the user went on
/// without a plan. The plan that is then recorded gets its review.
const NO_PLAN_LINE: &str =
    "No plan was recorded. Before you change anything, record it with the plan tool. A question \
     of yours that got no answer is settled by what the user did ask for: what nobody asked to \
     change stays as it is today. Put what you settled that way into the steps, and name it in \
     your last message.";

/// After this many turns the model is shown an unchanged plan again.
const PLAN_REPEAT_TURNS: usize = 12;

/// The plan as the model is shown it (H2a): `Current plan:` plus one
/// `[status] text` line per item (with the done criteria when present), then
/// the phase line in Plan phase, or after it (`planned`). `None` when there
/// is nothing to say (Build phase with no plan).
fn plan_note(
    phase: Phase,
    planned: bool,
    plan: Option<&[teumi_types::PlanItem]>,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    // One that is done was made for something else.
    let has_plan = !goal::open_steps(plan).is_empty();
    if let Some(items) = plan.filter(|items| !items.is_empty()) {
        lines.push("Current plan:".to_string());
        for item in items {
            let mut line = format!("[{}] {}", item.status, item.text);
            if !item.done_criteria.trim().is_empty() {
                line.push_str(&format!(" (done: {})", item.done_criteria.trim()));
            }
            lines.push(line);
        }
    }
    if phase == Phase::Plan {
        if has_plan {
            lines.push(PLAN_PHASE_LINE.to_string());
        } else {
            lines.push(PLAN_PHASE_ASK.to_string());
        }
    } else if planned {
        lines.push(BUILD_PHASE_LINE.to_string());
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Byte cap for a user-issued command's output kept in the transcript. The
/// bash tool already caps its own output at the same size (teumi-tools
/// MAX_BYTES); this bounds whatever reaches the log.
const USER_SHELL_MAX_BYTES: usize = 10 * 1024;

/// Keep the TAIL of a `!` output over the cap (errors land at the end),
/// head-marked, never splitting a UTF-8 character.
fn cap_user_shell_output(text: &str) -> String {
    if text.len() <= USER_SHELL_MAX_BYTES {
        return text.to_string();
    }
    let mut start = text.len() - USER_SHELL_MAX_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("... (output truncated)\n{}", &text[start..])
}

/// The transcript text a user-issued command leaves behind. It is a user
/// message on the next turn, labelled so the model can tell it was typed by
/// the user rather than issued as a tool call.
pub fn user_shell_transcript(command: &str, output: &str) -> String {
    format!(
        "Shell command run by the user with `!` (not a model tool call):\n$ {command}\n{output}"
    )
}

/// The approval policy's verdict on one tool name, before any prompt (A5).
/// Model-issued calls and harness-initiated calls (the finish gate's verify)
/// both go through [`Engine::admission`], so the rules live in one place.
enum Admission {
    /// Runs without asking: ungated, allow-listed, or ApproveAll.
    Run,
    /// Needs an interactive decision: Ask mode with an approver installed.
    Ask,
    /// Refused outright; the payload is the error the model (or the gate)
    /// sees.
    Refused(String),
}

/// The tool result for a call an interactive approver said no to. Unlike
/// [`approval_block_hint`] (no approver at all: a non-interactive run), a
/// person was asked here, so the message names what actually happened.
fn approver_denial_message(reason: Option<crate::ApprovalDenial>) -> String {
    match reason {
        Some(crate::ApprovalDenial::TimedOut) => {
            "approval request timed out (no answer from the user)".to_string()
        }
        _ => "denied by the user".to_string(),
    }
}

/// The block message for an approval mode that will not run a gated call.
fn approval_block_hint(mode: ApprovalMode) -> String {
    match mode {
        ApprovalMode::Deny => "blocked by approval mode: deny".to_string(),
        _ => "blocked by approval mode: ask (non-interactive run — rerun with \
              --approve-all to allow mutating tools)"
            .to_string(),
    }
}

/// How the checks of the model go about a count, a limit or a list that
/// somebody wrote down. An author who makes up a case for a rule reads the
/// rule the way the code does; with its sentence beside the case, the two can
/// be told apart.
const STATED_RULES: &str = "Where the request, a spec or a doc comment states a count, a limit or \
     a list, write its sentence beside each answer you expect, and take the answer from that \
     sentence, not from the code. Try none, one and one too many. A list holds what it names, \
     nothing you added.";

/// What a check takes out for [`STATED_RULES`] may be what somebody wants,
/// so the answer after a fix says that it is gone.
const NAME_EXTRAS: &str = "If you took out something useful because a list does not name it, say \
     so there in one line.";

/// The injected self-check. With a plan of this run it goes by the plan's own
/// criteria, which nothing else compares with what was done.
fn self_check_message(ours: bool, plan: Option<&[teumi_types::PlanItem]>) -> String {
    let plan = plan.filter(|plan| ours && !plan.is_empty());
    let criteria = plan.map_or_else(String::new, |plan| {
        format!(
            " Then each step of the plan: which command or output of this run shows its criterion?\n{}",
            goal::plan_lines(plan)
        )
    });
    format!(
        "{SELF_CHECK_PREFIX} silently re-check the ORIGINAL request against the work: file paths, \
         exact names, passwords, ports, config locations and formats, expected content. \
         {STATED_RULES}{criteria} Then ask yourself what is not done, what was never run, and what \
         works only for the cases of a test. Use tools only if something is unverified. If nothing \
         is missing, reply with ONE short line (no table, no list, no recap). Else do what is \
         missing, and reply with your whole summary again, that included; what you cannot do, name \
         there. {NAME_EXTRAS}"
    )
}

/// The question about steps of the plan that are still open at the end.
fn open_steps_message(open: &[&teumi_types::PlanItem]) -> String {
    let steps: String = open
        .iter()
        .map(|item| format!("- {}\n", item.text))
        .collect();
    format!(
        "{SELF_CHECK_PREFIX} these steps of your plan are still open:\n{steps}Do what is missing. \
         Mark a step done with the plan tool once you have seen what its criterion asks for, and \
         one that is not to be done now as blocked. If you did or left out anything, reply with \
         your whole summary again, that included. If only the marks were missing, reply with ONE \
         short line."
    )
}

/// Turns the spec-check needs left: write the script, run it, reply.
const SPEC_CHECK_MIN_TURNS: u32 = 3;

/// The injected spec-check instruction (kept short: it is sent once).
fn spec_check_message(
    dir: &std::path::Path,
    files: &[(String, String, bool)],
    suite_passed: bool,
) -> String {
    let suite = if suite_passed {
        "A suite passed since the last edit: do not run it again. \
         After a fix, only the tests it can reach."
    } else {
        "Run no suite again that passed since the last edit."
    };
    let mut text = format!(
        "{SPEC_CHECK_PREFIX} list at most 8 concrete rules the spec or doc comment states that the \
         visible tests do not exercise (ordering, ties, error positions and types, limits, \
         round-trips, edge inputs). {STATED_RULES} Assert each in a throwaway script written with \
         bash into {} (outside the repo; never in test dirs), run it, and fix the code for any \
         failure. {suite} Reply with ONE line: \
         `spec checks: N rules, all pass`, or, after a fix, your whole summary again with it. \
         {NAME_EXTRAS}",
        dir.display()
    );
    // A checklist of the files whose doc comments state rules, delegated
    // ones first: a checker given the spec as a checklist finds far more
    // (arXiv 2607.06636), and a lead left to choose checks its own files
    // and skips the partner's.
    if !files.is_empty() {
        let list: Vec<String> = files
            .iter()
            .take(SPEC_CHECK_MAX_FILES)
            .map(|(path, why, delegated)| {
                if *delegated {
                    format!("{path} (partner's edit; {why})")
                } else {
                    format!("{path} ({why})")
                }
            })
            .collect();
        text.push_str(&format!(
            " Spend those rules on these files, at least one each, the partner's first: {}.",
            list.join(", ")
        ));
    }
    text
}

/// Most files the spec check names in its checklist (one rule each, within
/// the 8 rules the instruction asks for).
const SPEC_CHECK_MAX_FILES: usize = 8;

/// Files of each side (delegated, the lead's own) the spec check scans
/// before the other side's remainder.
const SPEC_SHARE: usize = 8;

/// Held while a checkpoint reads the log length and appends.
static CHECKPOINT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A checkpoint's path, prior content and "not captured" flag.
type PriorEvent = (String, Option<String>, bool);

/// The checkpoints for `files`, without those outside `working_dir`.
fn prior_events(working_dir: &std::path::Path, files: Vec<PriorFile>) -> Result<Vec<PriorEvent>> {
    let base = std::fs::canonicalize(working_dir)
        .map_err(|e| Error::Session(format!("the project folder is not readable: {e}")))?;
    let mut events = Vec::new();
    for file in files {
        let Some(path) = resolve_inside(&base, &file.path.to_string_lossy()) else {
            continue;
        };
        let path = path.strip_prefix(&base).unwrap_or(&path);
        let (prior, uncaptured) = match file.before {
            Before::Absent => (None, false),
            Before::Content(bytes) if bytes.len() as u64 <= SNAPSHOT_CAP => {
                (Some(crate::b64::encode(&bytes)), false)
            }
            Before::Content(_) | Before::Unknown => (None, true),
        };
        events.push((path.to_string_lossy().into_owned(), prior, uncaptured));
    }
    Ok(events)
}

/// Largest file whose prior bytes a checkpoint captures (D8).
const SNAPSHOT_CAP: u64 = 256 * 1024;

/// The state of a file before a checkpointed mutation (D8).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PriorState {
    /// The file did not exist: rewind deletes what the tool creates.
    Absent,
    /// The file's bytes, base64-encoded: rewind restores them.
    Captured(String),
    /// The file exists but cannot be captured (not a regular file, over the
    /// cap, or unreadable): rewind refuses and changes nothing.
    Uncaptured,
}

/// Decide a file's prior state. The file type and size are checked with
/// `symlink_metadata` BEFORE any read, so a FIFO, device or huge file is
/// never opened for content.
pub(crate) fn prior_state(path: &std::path::Path) -> PriorState {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PriorState::Absent,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot stat file for checkpoint");
            return PriorState::Uncaptured;
        }
    };
    if !meta.file_type().is_file() {
        tracing::warn!(path = %path.display(), "checkpoint skipped: not a regular file");
        return PriorState::Uncaptured;
    }
    if meta.len() > SNAPSHOT_CAP {
        tracing::warn!(
            path = %path.display(),
            bytes = meta.len(),
            "file exceeds 256KB checkpoint cap — rewind cannot restore it"
        );
        return PriorState::Uncaptured;
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() as u64 <= SNAPSHOT_CAP => {
            PriorState::Captured(crate::b64::encode(&bytes))
        }
        Ok(_) => PriorState::Uncaptured,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot read file for checkpoint");
            PriorState::Uncaptured
        }
    }
}

/// Resolve a tool's `path` argument to the real location it would touch,
/// following symlinks on the part that exists. Returns `None` unless that
/// location is inside `working_dir` (A3). The `..` components are resolved
/// by the kernel through the existing prefix, never folded lexically, so a
/// symlink followed by `..` cannot make a path look inside.
pub(crate) fn resolve_inside(
    working_dir: &std::path::Path,
    path: &str,
) -> Option<std::path::PathBuf> {
    use std::path::{Component, Path, PathBuf};
    let base = std::fs::canonicalize(working_dir).ok()?;
    let raw = Path::new(path);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base.join(raw)
    };
    // Walk up to the longest existing ancestor. Components that do not
    // exist yet must be plain names: a `..` in that tail is refused.
    let mut existing: &Path = joined.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        match existing.components().next_back() {
            Some(Component::Normal(name)) => tail.push(name.to_os_string()),
            _ => return None,
        }
        existing = existing.parent()?;
    }
    let mut resolved: PathBuf = std::fs::canonicalize(existing).ok()?;
    for name in tail.iter().rev() {
        resolved.push(name);
    }
    resolved.starts_with(&base).then_some(resolved)
}

/// The events a resumed run may see: after a rewind ([`rewind_range`]),
/// without the tool output that was dropped (`/context drop`), and with the
/// long messages cut that `/compact` cut.
fn rewind_view<'a>(
    events: &'a [SessionEvent],
    cut: Option<u64>,
    end: Option<u64>,
    earlier: &[(u64, u64)],
) -> std::borrow::Cow<'a, [SessionEvent]> {
    let events = rewind_range(events, cut, end, earlier);
    compact::with_long_messages_cut(crate::context_use::without_dropped(events))
}

/// The events a resumed run may see after a rewind. No cut: everything.
/// Cut only: `events[..cut]`. Cut and end: `events[..cut]` followed by
/// `events[end..]`, i.e. only the abandoned range `[cut, end)` is skipped.
fn rewind_range<'a>(
    events: &'a [SessionEvent],
    cut: Option<u64>,
    end: Option<u64>,
    earlier: &[(u64, u64)],
) -> std::borrow::Cow<'a, [SessionEvent]> {
    use std::borrow::Cow;
    let len = events.len();
    let clamp = |v: u64| usize::try_from(v).unwrap_or(usize::MAX).min(len);
    // Every abandoned range as [start, end) in event indices. The current
    // marker without an end keeps the old meaning: drop to the log end.
    let mut ranges: Vec<(usize, usize)> = earlier
        .iter()
        .map(|&(start, end)| (clamp(start), clamp(end)))
        .collect();
    if let Some(cut) = cut {
        let start = clamp(cut);
        ranges.push((start, end.map_or(len, clamp).max(start)));
    }
    ranges.retain(|&(start, end)| start < end);
    // `/rewind`s are in the log itself (see `teumi_types::branch`).
    if let Some(mut on) = teumi_types::branch::live_flags(events) {
        for (start, end) in ranges {
            on[start..end].fill(false);
        }
        return Cow::Owned(teumi_types::branch::keep(events, &on));
    }
    match ranges.as_slice() {
        [] => Cow::Borrowed(events),
        // One range reaching the log end: a plain prefix, no copy.
        [(start, end)] if *end == len => Cow::Borrowed(&events[..*start]),
        _ => Cow::Owned(
            events
                .iter()
                .enumerate()
                .filter(|(idx, _)| !ranges.iter().any(|&(s, e)| (s..e).contains(idx)))
                .map(|(_, event)| event.clone())
                .collect(),
        ),
    }
}

/// A model id from a config string (`roles`, `review_model`,
/// `escalate_on_check_failure`): a bare model id, or `provider::model` naming
/// the provider explicitly. The double colon is the separator because single
/// colons and slashes occur inside real model ids (`llama3:8b`,
/// `anthropic/claude-x`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelRef<'a> {
    Bare(&'a str),
    Explicit { provider: &'a str, model: &'a str },
}

/// Parse a config model string. Empty parts are rejected, never guessed.
pub(crate) fn parse_model_ref(spec: &str) -> std::result::Result<ModelRef<'_>, String> {
    match spec.split_once("::") {
        None if spec.is_empty() => Err("the model id is empty".into()),
        None => Ok(ModelRef::Bare(spec)),
        Some((provider, model)) if provider.is_empty() || model.is_empty() => Err(format!(
            "`{spec}` needs both a provider and a model around `::`"
        )),
        Some((provider, model)) => Ok(ModelRef::Explicit { provider, model }),
    }
}

/// The model part of a config string: what is sent on the wire and recorded.
fn model_part(spec: &str) -> &str {
    match parse_model_ref(spec) {
        Ok(ModelRef::Explicit { model, .. }) => model,
        _ => spec,
    }
}

/// Log a configuration warning once per process: a role that cannot resolve
/// would otherwise warn on every turn.
fn warn_once(key: String, message: String) {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.insert(key) {
        tracing::warn!("{message}");
    }
}

/// One reviewer outcome ready to record (H4b): the verdict and findings the
/// reviewer gave, or `Skipped` when the review could not run.
struct ReviewedDiff {
    verdict: ReviewVerdict,
    findings: Vec<teumi_types::Finding>,
    model: String,
}

impl ReviewedDiff {
    fn skipped(model: String) -> Self {
        Self {
            verdict: ReviewVerdict::Skipped,
            findings: Vec::new(),
            model,
        }
    }
}

/// Reviewer diff cap (H4a): stdout beyond this many bytes is cut and a
/// truncation marker is appended before the diff reaches the reviewer.
const REVIEW_DIFF_MAX_BYTES: usize = 60 * 1024;

/// Wall-clock bound on the `git diff` call that feeds the reviewer (H4a).
const REVIEW_DIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Cap a diff at [`REVIEW_DIFF_MAX_BYTES`] on a char boundary, with a marker.
/// Token ceiling for one independent review run, and the least that makes a
/// review worth starting.
const INDEPENDENT_REVIEW_MAX_TOKENS: u64 = 150_000;
const INDEPENDENT_REVIEW_MIN_TOKENS: u64 = 8_000;
/// Model turns an independent review may take.
const INDEPENDENT_REVIEW_MAX_TURNS: u32 = 12;
/// What a run's independent review looks at.
enum ReviewScope {
    /// The whole diff.
    Full,
    /// Only these files (what delegated work changed).
    Files(Vec<String>),
}

/// The same limits for the scoped review of delegated work
/// (`independent = "delegated"`): a few files, so a smaller run.
const DELEGATED_REVIEW_MAX_TOKENS: u64 = 60_000;
const DELEGATED_REVIEW_MAX_TURNS: u32 = 8;
/// Changed files whose top doc comment goes to the reviewer.
const INDEPENDENT_REVIEW_DOC_FILES: usize = 12;

/// Read up to `max` bytes of a regular file under `dir`. Never follows a
/// symlink and refuses any path that leaves `dir`.
pub(crate) fn read_confined_text(dir: &std::path::Path, rel: &str, max: usize) -> Option<String> {
    use std::io::Read as _;
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|p| p == "..") {
        return None;
    }
    let path = dir.join(rel);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let inside = path
        .canonicalize()
        .ok()
        .zip(dir.canonicalize().ok())
        .is_some_and(|(p, d)| p.starts_with(d));
    if !inside {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .ok()?
        .take(max as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn truncate_review_diff(mut text: String) -> String {
    if text.len() <= REVIEW_DIFF_MAX_BYTES {
        return text;
    }
    let mut end = REVIEW_DIFF_MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("\n[diff truncated at 60 KB]");
    text
}

/// Upper bound on the untracked-path listing read (a pathological repo must
/// not buffer an unbounded list). Over it, the new files are left out.
const REVIEW_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Run `git args` in `dir` and read its stdout. `None` when git cannot run
/// or exits non-zero. Output past `cap` bytes stops the producer and returns
/// `cap + 1` bytes, so the caller can tell the output was cut.
/// Stdout is read incrementally so a huge output is never buffered whole.
///
/// A `git` that waits on a drive that does not answer is given up after
/// [`REVIEW_DIFF_TIMEOUT`].
pub(crate) async fn git_stdout(
    dir: &std::path::Path,
    args: &[&str],
    cap: usize,
) -> Option<Vec<u8>> {
    folder_answers(dir).await.ok()?;
    tokio::time::timeout(REVIEW_DIFF_TIMEOUT, git_stdout_unbounded(dir, args, cap))
        .await
        .ok()?
}

/// Whether `dir` answers. Starting a process in a folder that does not
/// blocks the calling thread until it does, so this comes first.
async fn folder_answers(dir: &std::path::Path) -> std::result::Result<(), fsguard::Stalled> {
    let folder = dir.to_path_buf();
    fsguard::run(dir, fsguard::CHECK_LIMIT, move || {
        let _ = std::fs::metadata(folder);
    })
    .await
}

async fn git_stdout_unbounded(dir: &std::path::Path, args: &[&str], cap: usize) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut child = tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    stdout
        .take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .await
        .ok()?;
    if buf.len() > cap {
        let _ = child.kill().await;
    } else {
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
    }
    Some(buf)
}

/// Read one untracked path for the reviewer (H4b). Never follows a symlink:
/// the metadata is taken with `symlink_metadata`, content is read only for a
/// regular file whose canonical path is inside the working dir and that is
/// within the size limit. Anything else is returned unread.
fn read_untracked(dir: &std::path::Path, path: String) -> review::UntrackedFile {
    let full = dir.join(&path);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return review::UntrackedFile {
            path,
            bytes: 0,
            content: None,
        };
    };
    let bytes = meta.len();
    let inside = match (std::fs::canonicalize(&full), std::fs::canonicalize(dir)) {
        (Ok(file), Ok(base)) => file.starts_with(base),
        _ => false,
    };
    let content = (meta.file_type().is_file() && inside && bytes <= review::NEW_FILE_MAX_BYTES)
        .then(|| std::fs::read(&full).ok())
        .flatten();
    review::UntrackedFile {
        path,
        bytes,
        content,
    }
}

/// The working-tree diff the reviewer sees (H4a, H4b): `git diff --no-color
/// HEAD` (plain `git diff` when HEAD does not exist) followed by unified
/// new-file diffs for untracked files. `None` when git cannot run or the
/// directory is not a repository, or when the 15 s budget runs out. The
/// combined text is capped at [`REVIEW_DIFF_MAX_BYTES`]; tracked changes come
/// first, so a cut always falls in the new-file section.
/// `git rev-parse HEAD` in `dir`, or `None` outside git or before the
/// first commit.
async fn git_head(dir: &std::path::Path) -> Option<String> {
    let out = git_stdout(dir, &["rev-parse", "--verify", "-q", "HEAD"], 256).await?;
    let head = String::from_utf8_lossy(&out).trim().to_string();
    (!head.is_empty()).then_some(head)
}

/// Files the commits since `head` changed (empty when HEAD has not moved):
/// how a branches-mode partner's merged work is seen.
async fn committed_paths_since(dir: &std::path::Path, head: &str) -> Vec<String> {
    match git_head(dir).await {
        Some(now) if now != head => {}
        _ => return Vec::new(),
    }
    let range = format!("{head}..HEAD");
    git_stdout(dir, &["diff", "--name-only", &range], REVIEW_LIST_MAX_BYTES)
        .await
        .map(|out| {
            String::from_utf8_lossy(&out)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

async fn git_diff_text(dir: &std::path::Path) -> Option<String> {
    working_diff(dir, REVIEW_DIFF_MAX_BYTES)
        .await
        .map(truncate_review_diff)
}

/// [`git_diff_text`] without its marker: about `cap` bytes of tracked changes,
/// then the new files.
pub(crate) async fn working_diff(dir: &std::path::Path, cap: usize) -> Option<String> {
    let read = async {
        let tracked = match git_stdout(dir, &["diff", "--no-color", "HEAD"], cap).await {
            Some(text) => text,
            // No HEAD yet (a repository without commits): plain diff.
            None => git_stdout(dir, &["diff", "--no-color"], cap).await?,
        };
        let mut text = String::from_utf8_lossy(&tracked).into_owned();
        let base = dir.to_path_buf();
        let excludes = fsguard::run_within(dir, REVIEW_DIFF_TIMEOUT, move || {
            fsguard::git_excludes(&base)
        })
        .await
        .ok()?;
        let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
        args.extend(excludes.iter().map(String::as_str));
        let listing = git_stdout(dir, &args, REVIEW_LIST_MAX_BYTES)
            .await
            .unwrap_or_default();
        if listing.len() <= REVIEW_LIST_MAX_BYTES {
            let paths: Vec<String> = listing
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect();
            let (paths, left_out) = review::select_untracked(paths);
            let base = dir.to_path_buf();
            let files: Vec<review::UntrackedFile> =
                fsguard::run_within(dir, REVIEW_DIFF_TIMEOUT, move || {
                    paths
                        .into_iter()
                        .map(|path| read_untracked(&base, path))
                        .collect()
                })
                .await
                .ok()?;
            let section = review::render_new_files(&files, left_out);
            if !section.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&section);
            }
        }
        Some(text)
    };
    tokio::time::timeout(REVIEW_DIFF_TIMEOUT, read).await.ok()?
}

/// Finish-gate bound: verification feedback rounds before the run may end
/// without passing verification (StaminaBench: gains plateau after 3-5
/// retries; 2 keeps the worst case tight).
const MAX_VERIFY_ROUNDS: u32 = 2;

/// How many times per run a response cut off by the output cap is answered
/// with [`OUTPUT_CAP_NUDGE`] instead of ending the run.
const MAX_OUTPUT_CAP_ROUNDS: u32 = 3;

/// Stands in for the text of a response that the output cap cut off before
/// any text was produced.
const OUTPUT_CAP_EMPTY: &str = "[no output: the response was cut off by the output token limit]";

/// Sent as a user message after a response that hit the output token cap.
const OUTPUT_CAP_NUDGE: &str = "Your last response was cut off by the output token limit before \
     it finished, so none of its tool calls ran. Continue from where you stopped. Think briefly, \
     and keep each tool call small: write a large file in several steps (create it, then append \
     or edit) instead of one call.";

/// An answer whose first part, `before`, the output cap cut off: both parts,
/// or `text` alone when it says all of it again. Whitespace stands between
/// them, by which a client knows the two messages in the run's answer and
/// does not show it a second time.
fn with_cut_off(before: &str, text: &str) -> String {
    let before = before.trim_end();
    if before.is_empty() || text.contains(before.trim_start()) {
        return text.to_string();
    }
    format!("{before}\n{}", text.trim_start())
}

/// System-prompt addendum for the escalation turn (verify-failure
/// escalation): one appended block, not a rebuilt prompt, so the escalated
/// model sees the same identity/tool contract the run used and only the
/// mission changes. Byte-stable: tests match on it, and its presence in a
/// captured request is what marks a turn as the escalation.
const ESCALATION_SYSTEM_ADDENDUM: &str = "\n\nVERIFICATION ESCALATION: the \
run's automated verification failed and the normal feedback rounds were \
exhausted. You are the escalation reviewer: re-read the ORIGINAL task and \
re-check EVERY concrete requirement it names (file paths, exact names, \
passwords, ports, config file locations and formats, expected content) \
against the evidence in this conversation. Your next message REPLACES the \
run's final answer — correct any mismatch you find and state plainly \
anything you cannot confirm.";

/// Room for the compact state itself (PLAN.md §4.10): the prompt asks for
/// 1500 tokens at most, and the summary is byte-capped again before it is
/// persisted. [`Engine::answer_room`] adds the room to think.
const COMPACTION_ANSWER_TOKENS: u32 = 3_000;

/// Room to think beside a short answer.
const THINKING_ROOM_TOKENS: u32 = 16_000;

/// Characters of the task used as the session title.
const TITLE_MAX_CHARS: usize = 60;

// ---------------------------------------------------------------------------
// Run-loop phase types (2026-11-12 audit): the per-run mutable locals the
// turn loop and its helpers previously shared as ~15 loose locals plus five
// separate `&mut` parameters are gathered into [`RunLoopState`]; the loop
// body is split into route / execute / dispatch / finalize phases.
// ---------------------------------------------------------------------------

/// Routing decision for one turn — the output of the route/decide phase
/// ([`Engine::route_turn`]) and the input to the execute-turn phase.
struct TurnRoute {
    choice: ModelChoice,
    context_tokens: u64,
    action: ActionKind,
}

/// One completed provider turn plus the bookkeeping its caller needs:
/// accounting inputs (model, provider id, start instant) and the
/// speculative mid-stream results the dispatch reuses.
struct CompletedTurn {
    response: TurnResponse,
    model: String,
    provider_id: String,
    /// When this turn's provider call started (the TurnTrace latency).
    started: std::time::Instant,
    /// Speculative results computed during THIS turn's stream, keyed by
    /// (tool, exact wire args).
    speculative: std::collections::HashMap<String, ToolOutcome>,
}

/// What a run knows of the goal it works toward.
#[derive(Default)]
struct GoalWork {
    text: String,
    /// The model claimed it since it was last told that something is open.
    claimed: bool,
    /// Times the model ended its turn before the goal was met.
    rounds: u32,
    /// Those in a row that changed no file, and the count of changes at the
    /// last one.
    idle: u32,
    mark: (u32, usize),
    /// What the last check found open.
    open: Vec<String>,
}

impl GoalWork {
    fn new(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }

    /// Counts one more round. `Some` when there is no next one.
    fn next_round(&mut self, mark: (u32, usize), most: u32) -> Option<GoalEnd> {
        self.rounds += 1;
        self.idle = match mark == self.mark {
            true => self.idle + 1,
            false => 0,
        };
        self.mark = mark;
        if self.idle >= goal::MAX_IDLE_ROUNDS {
            return Some(GoalEnd::NoProgress(self.idle));
        }
        (self.rounds >= most).then(|| GoalEnd::Rounds(self.rounds, self.open.clone()))
    }
}

/// Per-run mutable state for one [`Engine::run_loop`] execution.
struct RunLoopState {
    /// Conversation so far: rebuilt by compaction, extended by every
    /// assistant message and tool result.
    transcript: Vec<Message>,
    /// What the run was asked for: the last message it began with.
    prompt: Arc<str>,
    /// The model's own turns, without the reviewers' that `turns` counts too.
    own_turns: u32,
    /// The last message that sent the model on ([`Engine::send_on`]), and its
    /// turns before that.
    sent_on: Option<(Arc<str>, u32)>,
    /// The provider refused a prompt of this run as too long.
    long_prompt_refused: bool,
    /// Cumulative reported-usage budget for the whole run.
    governor: BudgetGovernor,
    turns: u32,
    tool_calls_executed: u32,
    /// The log's length when the run began.
    log_start: Option<u64>,
    /// Provider-reported ground-truth usage totals for the run summary.
    total: Usage,
    models_used: Vec<String>,
    /// The run's final answer: annotated by the finish gate's give-up note,
    /// replaced by the escalation turn on success.
    answer: String,
    /// Main turns of the chat completed since the last compaction, those of
    /// earlier runs too (the compaction call itself is not a turn).
    turns_since_compaction: u32,
    /// The chat was summed up, and the system prompt is still the one from
    /// before.
    summed_up: bool,
    // Phase 13: memory ids this run surfaced via memory_search — folded
    // back into the usefulness ledger when the run completes.
    memory_hits: Vec<String>,
    spend_usd: f64,
    /// Finish-gate state: whether a mutating tool was dispatched this
    /// run, and how many verification rounds have been spent.
    mutated_this_run: bool,
    /// A call said that it changed a project file; see [`call_changed_files`].
    wrote_files: bool,
    verify_rounds: u32,
    /// Responses cut off by the output cap that were answered with a nudge.
    output_cap_rounds: u32,
    /// The text of an answer that the output cap cut off, until the response
    /// that goes on from it: the run's answer is both ([`with_cut_off`]).
    cut_off: String,
    /// Whether the finish gate already injected its self-check turn. The
    /// self-check runs at most once per run.
    self_check_sent: bool,
    /// Set when the self-check message is injected, cleared by the next
    /// provider turn. Only that turn is non-fatal on a provider error (keep
    /// the answer); a provider error on any later turn propagates (A6).
    self_check_turn_pending: bool,
    /// The closing check that goes on (self-check, shortcuts or spec check).
    /// Until its reply comes, the run's answer stays the one before it; what
    /// the reply does to that answer is [`ClosingCheck::answer`]'s to say.
    closing: ClosingCheck,
    /// Whether the run was sent back to its shortcuts (once per run).
    corners_sent: bool,
    /// What Teumi's own look settled, so that no other check asks.
    look: last_look::Look,
    /// Whether the spec-check turn was already injected (once per run).
    spec_check_sent: bool,
    /// Open from the spec-check injection until the reply that carries no
    /// tool calls: scratch-only tool calls do not re-arm the finish gate.
    spec_check_open: bool,
    /// Tier fallback (remote-control hardening): once an auth failure
    /// promotes the run to a tier's fallback model, every later turn
    /// uses the fallback directly (the dead primary would 401 again
    /// each turn). `(primary model, fallback selection)`.
    run_tier_override: Option<(String, ModelChoice)>,
    /// Whether the most recent dispatch turn ENDED with a passing
    /// `verify` call — the model's own evidence satisfies the gate.
    last_dispatch_ended_with_passing_verify: bool,
    /// Whether a file-mutating tool actually ran this run. Unlike
    /// `mutated_this_run` (the finish gate's pending-verification flag) it
    /// is never cleared: the reviewer pass keys off it.
    ran_file_mutation: bool,
    /// A `delegate` call ran this run (pair mode partner work). Its edits
    /// land in the same working tree, so the end-of-run independent review
    /// sees them in the diff and counts them as changed files.
    delegated_work: bool,
    /// Files a `delegate` call changed this run (`independent = "delegated"`),
    /// found by comparing the diff before and after each call.
    delegated_files: Vec<String>,
    /// The one delegation steer (`[pair] policy = "auto"`) has been sent.
    delegation_steered: bool,
    /// What the user added while the run was going on: with the task it is
    /// what the model is chosen by.
    added: String,
    /// What the async decision model said about the task and `added`; the
    /// outer `None` = not asked yet.
    verdict: Option<Option<crate::RouteVerdict>>,
    /// Whether a passing test/check/build bash command ran after the last
    /// file mutation this run. The self-check turn is skipped then: the
    /// model already showed its evidence.
    passing_check_since_mutation: bool,
    /// File-mutating calls that ran this run, and whether every one of them
    /// was a small file write ([`is_small_file_write`]). One small write
    /// with no check named in the task skips the self-check turn.
    file_mutations: u32,
    only_small_writes: bool,
    /// Turns in a row whose tool calls were all `plan`, and how many churn
    /// nudges this run has appended (see [`PLAN_CHURN_NUDGE`]).
    plan_only_turns: u32,
    plan_nudges: u32,
    /// What the run did so far, to notice that it goes round in circles, and
    /// what the latest turn says about that.
    watch: stuck::Watch,
    stuck: Option<stuck::Advice>,
    /// Counts the commands that cannot work here, over the chats.
    lessons: lessons::Watch,
    /// This run's task came with pictures (see [`limit_images`]).
    own_images: bool,
    job_marks: std::collections::HashMap<String, u32>,
    /// The "your background commands stop with this run" note was sent.
    warned_unfinished_jobs: Vec<String>,
    /// Facts for the cheap claim checks on the final answer (H4b): bash
    /// commands that ran and the outcome of the last verify run.
    run_facts: review::RunFacts,
    /// Reviewer feedback rounds spent this run (NeedsFix findings fed back).
    review_feedback_rounds: u32,
    /// Why the loop ended (`end_turn` / `max_turns` / `spend_cap` /
    /// `budget_exhausted` / `stuck`) — the terminal TurnTrace's failure label.
    stop_label: &'static str,
    /// Harness overhead of each tool call this run made, for the terminal
    /// trace record (G7).
    tool_timings: Vec<teumi_types::ToolTiming>,
    /// The run's current plan (H2a): the latest `Plan` event, loaded at run
    /// start and refreshed after any turn whose tools included `plan`. It
    /// feeds [`Engine::show_plan`].
    current_plan: Option<Vec<teumi_types::PlanItem>>,
    /// The plan was written in this run, or this run builds an approved one.
    plan_is_ours: bool,
    /// The plan phase is over and ended without a plan.
    plan_missing: bool,
    /// What the user wrote of the work, without the plan made for it.
    own_words: String,
    /// The plan of this run was reviewed ([`plan_review`]), or need not be.
    plan_reviewed: bool,
    /// The run was asked about the steps it left open (once per run).
    open_steps_sent: bool,
    /// The goal the run works toward ([`goal`]), and how that ended.
    goal: Option<GoalWork>,
    goal_end: Option<GoalEnd>,
    /// The provider and request of the latest model turn: what the cache
    /// keep-warm replays while that turn's tools run.
    warm_request: Option<(Arc<dyn ModelProvider>, Arc<TurnRequest>)>,
    /// The replays of `warm_request`, from the moment it was sent until the
    /// next one goes out (see [`KeepWarm`]).
    warm: Option<KeepWarm>,
    /// When `warm_request` or a replay of it was last sent.
    cache_used: Arc<std::sync::Mutex<std::time::Instant>>,
}

/// How the ask of a delegated child's limit status turn begins
/// ([`EngineConfig::limit_check_in`]). The ask followed by an assistant reply
/// in the child's log means the child checked in with its lead.
pub const LIMIT_CHECK_IN_ASK: &str = "[limit check-in] ";

/// How long a compaction counts on a prompt cache that nothing keeps warm
/// (the shortest a provider keeps one is five minutes), and what it adds to
/// the pace of the replays when something does.
const CACHE_LASTS: std::time::Duration = std::time::Duration::from_secs(4 * 60);
const CACHE_SLACK: std::time::Duration = std::time::Duration::from_secs(30);

/// Who serves the prompt cache a keep-warm replay refreshes.
const KEEP_WARM_PROVIDER: &str = "anthropic";

/// How often one request is replayed at most. A replay reads the prefix for
/// a tenth to a twentieth of the input price and a lost cache writes it
/// again for 1.25 times that price, so past a dozen (48 minutes) waiting
/// on, for a user who is away say, would cost more than the loss.
const KEEP_WARM_MAX_REPLAYS: usize = 12;

/// Replays of a turn's request from the moment it is sent until the next
/// one (see [`EngineConfig::keep_warm`]). The provider counts a cache
/// entry's lifetime from the START of the last request that used it, so a
/// long answer eats it up just as a long tool does. Dropping it stops the
/// replays, so an early return or a cancelled run never leaves one behind.
struct KeepWarm {
    task: tokio::task::JoinHandle<()>,
    spent: Arc<std::sync::Mutex<Vec<Usage>>>,
    model: String,
}

impl KeepWarm {
    /// Start replaying `request` every `every` on `provider`, from the
    /// first `every` on. `used` is told of each replay.
    fn start(
        provider: Arc<dyn ModelProvider>,
        request: &TurnRequest,
        every: std::time::Duration,
        used: Arc<std::sync::Mutex<std::time::Instant>>,
    ) -> Self {
        let replay = Arc::new(TurnRequest {
            max_tokens: 1,
            ..request.clone()
        });
        let spent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&spent);
        let task = tokio::spawn(async move {
            for _ in 0..KEEP_WARM_MAX_REPLAYS {
                tokio::time::sleep(every).await;
                let sent = std::time::Instant::now();
                match provider.turn(Arc::clone(&replay)).await {
                    Ok(response) => {
                        if let Ok(mut used) = used.lock() {
                            *used = sent;
                        }
                        tracing::info!(
                            model = %replay.model,
                            cached = response.usage.cached_input_tokens,
                            "cache keep-warm replay"
                        );
                        if let Ok(mut spent) = sink.lock() {
                            spent.push(response.usage);
                        }
                    }
                    // A failed replay only costs the cache; stop trying.
                    Err(err) => {
                        tracing::info!(error = %err, "cache keep-warm replay failed; stopping");
                        return;
                    }
                }
            }
        });
        Self {
            task,
            spent,
            model: request.model.clone(),
        }
    }

    /// Stop replaying and hand back what each finished replay used.
    fn stop(self) -> (String, Vec<Usage>) {
        self.task.abort();
        let spent = self
            .spent
            .lock()
            .map(|mut s| std::mem::take(&mut *s))
            .unwrap_or_default();
        (self.model.clone(), spent)
    }
}

impl Drop for KeepWarm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RunLoopState {
    fn place(&self) -> crate::RunPlace {
        crate::RunPlace {
            prompt: Arc::clone(&self.prompt),
            turns: self.own_turns,
            sent_on: self
                .sent_on
                .as_ref()
                .map(|(text, at)| (Arc::clone(text), self.own_turns - at)),
        }
    }

    fn new(transcript: Vec<Message>, max_total_tokens: u64) -> Self {
        let prompt = transcript.last().map_or("", |task| task.content.as_str());
        let own_images = transcript
            .last()
            .is_some_and(|task| task.attachments.iter().any(is_image));
        Self {
            prompt: prompt.into(),
            own_turns: 0,
            sent_on: None,
            transcript,
            governor: BudgetGovernor::new(max_total_tokens),
            turns: 0,
            tool_calls_executed: 0,
            log_start: None,
            total: Usage::default(),
            models_used: Vec::new(),
            answer: String::new(),
            turns_since_compaction: 0,
            summed_up: false,
            memory_hits: Vec::new(),
            spend_usd: 0.0,
            mutated_this_run: false,
            wrote_files: false,
            verify_rounds: 0,
            output_cap_rounds: 0,
            cut_off: String::new(),
            self_check_sent: false,
            self_check_turn_pending: false,
            long_prompt_refused: false,
            closing: ClosingCheck::default(),
            corners_sent: false,
            look: last_look::Look::default(),
            spec_check_sent: false,
            spec_check_open: false,
            run_tier_override: None,
            last_dispatch_ended_with_passing_verify: false,
            ran_file_mutation: false,
            delegated_work: false,
            delegated_files: Vec::new(),
            delegation_steered: false,
            added: String::new(),
            verdict: None,
            run_facts: review::RunFacts::default(),
            passing_check_since_mutation: false,
            file_mutations: 0,
            only_small_writes: true,
            plan_only_turns: 0,
            plan_nudges: 0,
            watch: stuck::Watch::default(),
            stuck: None,
            lessons: lessons::Watch::off(),
            own_images,
            job_marks: Default::default(),
            warned_unfinished_jobs: Vec::new(),
            review_feedback_rounds: 0,
            stop_label: "end_turn",
            tool_timings: Vec::new(),
            current_plan: None,
            plan_is_ours: false,
            plan_missing: false,
            own_words: String::new(),
            plan_reviewed: false,
            open_steps_sent: false,
            goal: None,
            goal_end: None,
            warm_request: None,
            warm: None,
            cache_used: Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
        }
    }
}

impl Engine {
    /// Run `task` to completion and return a summary.
    ///
    /// Per turn: assemble the system prompt (config override or the budgeted
    /// default, plus AGENTS.md/CLAUDE.md memory), pre-flight the context
    /// estimate against the per-turn input cap ([`crate::Error::Budget`] on
    /// violation), route via the selector (`ActionKind::Chat` on the first
    /// turn, then derived from the last tool call), call the provider, append
    /// `ModelSelected`/`Usage`/`Message`/`ToolResult` events to the store, and
    /// execute every tool call through the registry.
    ///
    /// Stops cleanly when the model stops requesting tools, when `max_turns`
    /// is reached, or when cumulative reported usage passes
    /// `max_total_tokens`. Tool failures (unknown tool, tool crash) become
    /// error `ToolOutcome`s the model can react to instead of aborting the run.
    pub async fn run_task(&self, task: &str) -> Result<RunSummary> {
        self.run_task_with_attachments(task, Vec::new()).await
    }

    /// Run a task with multimodal attachments (Phase 7): images and
    /// documents ride on the first user message.
    pub async fn run_task_with_attachments(
        &self,
        task: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Result<RunSummary> {
        self.start_task(None, task, attachments).await
    }

    /// Run a task in the session `id`, which a client has the id of from the
    /// start: it goes on when there is a conversation, and begins with this
    /// task when there is none.
    pub async fn run_task_in(
        &self,
        id: SessionId,
        task: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Result<RunSummary> {
        match self.has_events(id).await {
            true => {
                self.run_task_resuming_with_attachments(id, task, attachments)
                    .await
            }
            false => self.start_task(Some(id), task, attachments).await,
        }
    }

    /// Whether anything was said in the session `id`.
    pub(crate) async fn has_events(&self, id: SessionId) -> bool {
        self.store.event_count(id).await.is_ok_and(|n| n > 0)
    }

    /// A task in a new session: `id`, or one with an id of its own.
    async fn start_task(
        &self,
        id: Option<SessionId>,
        task: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Result<RunSummary> {
        if task.trim().is_empty() {
            return Err(Error::Config(
                "empty task".into(),
                "pass a non-empty task string".into(),
            ));
        }

        // `/team [N] <task>` runs team mode (V3) instead of one turn.
        if let Some(team) = crate::team::parse_command(task) {
            let (opts, goal) = team.map_err(|message| {
                Error::Config(message, "usage: /team [N] <task>, N from 1 to 5".into())
            })?;
            return self.run_team_in(id, &goal, opts).await;
        }
        // A `/<name>` task naming a project command or a skill is expanded
        // here, so every client that submits the line gets it (V1).
        let expanded = self.expand_command(task).await;
        let task = expanded.as_deref().unwrap_or(task);
        self.check_goal_command(task)?;
        let title = session_title(task);
        let meta = match id {
            Some(id) => self.store.create_session_as(id, &title).await?,
            None => self.store.create_session(&title).await?,
        };
        self.store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: task.to_string(),
                    attachments: attachments.clone(),
                },
            )
            .await?;
        self.take_goal(meta.id, task);
        let transcript = vec![Message::user_with_attachments(task, attachments)];
        self.run_loop(meta.id, task, transcript, None, 0).await
    }

    /// Continue an existing session in the SAME session id (LEDGER L1
    /// `--resume`): the transcript is reconstructed from the store's event
    /// log, `task` is appended as a new user message (and `Task` event), and
    /// the loop runs on. Events keep accumulating in one JSONL log, so the
    /// session stays resumable again afterwards.
    ///
    /// Transcript reconstruction: `Task` events become user messages,
    /// `Message` events are replayed as-is, `ToolResult` events become
    /// `Role::Tool` messages with their `call_id`; `ModelSelected`/`Usage`
    /// events carry no transcript content. Compaction-aware: everything
    /// before the LAST `Compaction` event collapses into that event's
    /// compact-state message (plus the verbatim tail that was never
    /// summarized — the same boundary rule the compaction step used), so a
    /// resumed session continues from the compacted context, not the full
    /// history (see [`reconstruct_transcript`]).
    pub async fn run_task_resuming(&self, session_id: SessionId, task: &str) -> Result<RunSummary> {
        self.run_task_resuming_with_attachments(session_id, task, Vec::new())
            .await
    }

    /// Continue a session with multimodal attachments (Phase 14 image
    /// paste): the attachments ride on the new user message.
    pub async fn run_task_resuming_with_attachments(
        &self,
        session_id: SessionId,
        task: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Result<RunSummary> {
        if task.trim().is_empty() {
            return Err(Error::Config(
                "empty task".into(),
                "pass a non-empty task string".into(),
            ));
        }

        let mut events = self.store.load(session_id).await?;
        // A session handed off to another host takes no more runs here,
        // team runs included.
        if let Some(refusal) = crate::handoff::run_refusal(session_id, &events) {
            return Err(Error::Session(refusal));
        }
        if let Some(team) = crate::team::parse_command(task) {
            let (opts, goal) = team.map_err(|message| {
                Error::Config(message, "usage: /team [N] <task>, N from 1 to 5".into())
            })?;
            return self.run_team_in(Some(session_id), &goal, opts).await;
        }
        let expanded = self.expand_command(task).await;
        let task = expanded.as_deref().unwrap_or(task);
        self.check_goal_command(task)?;
        self.take_goal(session_id, task);
        if events.is_empty() {
            return Err(Error::Session(format!(
                "session {session_id} has no events — nothing to resume; \
                 check the id against `teumi --resume <id>` of a completed run"
            )));
        }
        self.settle_cut_off_calls(session_id, &mut events).await?;
        events.extend(self.tell_folder(session_id, &events).await?);
        // Rewind support (C2): when `resume_from_event` is set, events after
        // that index stay in the append-only log but never re-enter context.
        // With `resume_skip_end` only the abandoned range `[cut, end)` is
        // dropped, so work appended after the rewind survives later resumes.
        let kept = rewind_view(
            &events,
            self.config.resume_from_event,
            self.config.resume_skip_end,
            &self.config.resume_skip_ranges,
        );
        let sliced: &[SessionEvent] = &kept;
        // Every resume goes through the prune, not only rewind resumes: an
        // interrupt mid-tool leaves an assistant tool_use with no result in
        // the log, and both provider APIs reject that (cycle-2 audit H1).
        // The cut (if any) lands before abandoned results, so the same
        // rewrite also trims a rewind tail.
        let mut transcript = resumed_transcript(sliced, self.config.compaction.tail_messages);
        // The run's starting plan comes from the same (rewound) events the
        // transcript was rebuilt from (the prune never touches a plan).
        let initial_plan = latest_plan(sliced).filter(|items| !items.is_empty());
        let mut asked = Vec::new();
        if let Some(notice) = leftover::notice(&leftover::leftovers(&events)) {
            let message = Message::user(notice);
            transcript.push(message.clone());
            asked.push(SessionEvent::Message {
                parent_id: None,
                message,
            });
        }
        asked.push(SessionEvent::Task {
            text: task.to_string(),
            attachments: attachments.clone(),
        });
        self.store.append_batch(session_id, &asked).await?;
        transcript.push(Message::user_with_attachments(task, attachments));
        let answered = turns_since_compaction(sliced);
        self.run_loop(session_id, task, transcript, initial_plan, answered)
            .await
    }

    /// Shared turn loop for fresh and resumed runs. `task` is the current
    /// user instruction (used for routing heuristics); `transcript` starts
    /// with that instruction as its last message.
    ///
    /// Phase shape (2026-11-12 audit): each iteration routes/decides
    /// ([`Self::route_turn`]), executes one provider turn
    /// ([`Self::execute_provider_turn`]), then either dispatches tool calls
    /// ([`Self::dispatch_turn_tools`]) or runs the finish gate inline;
    /// [`Self::finalize_run`] closes the run. Per-run mutable state lives in
    /// [`RunLoopState`].
    async fn run_loop(
        &self,
        session_id: SessionId,
        task: &str,
        transcript: Vec<Message>,
        initial_plan: Option<Vec<teumi_types::PlanItem>>,
        turns_since_compaction: u32,
    ) -> Result<RunSummary> {
        // H3c: the run is live until this guard drops, on every exit path.
        let _run = crate::run_scope().begin(session_id);
        let _jobs = crate::jobs::RunJobs::new(session_id, self.config.jobs_outlive_run);
        if let Err(error) = self.store.take_over(session_id).await {
            tracing::warn!(session = %session_id, %error, "a sub-agent's session stays one");
        }
        self.keep_folder(session_id);
        // Read first: what joins in between counts as new at the next turn.
        let mut mcp_revision = self.tools.mcp().revision();
        let mut tool_specs = self.tools.specs_prompt();
        let mut system = self.system_prompt(session_id, true, &tool_specs).await?;
        // Cache-discipline audit key: one hash over the exact wire prefix
        // (system + tool specs) — a change across turns means prefix
        // instability (cache busts), visible in TurnTrace records.
        let mut prompt_hash = prompt_wire_hash(&system, &tool_specs);
        let mut state = RunLoopState::new(transcript, self.config.max_total_tokens);
        state.log_start = self.store.event_count(session_id).await.ok();
        state.lessons = lessons::Watch::start(&self.config, session_id);
        crate::rules::start(session_id);
        if self.config.weighted_budget {
            state.governor = BudgetGovernor::new_weighted(self.config.max_total_tokens);
        }
        state.current_plan = initial_plan;
        state.turns_since_compaction = turns_since_compaction;
        // G8: a lead run starts a fresh board (a partner's run keeps its seat).
        if let Some(intercom) = self.config.intercom.as_ref().filter(|i| i.seat.is_none()) {
            intercom
                .hub
                .begin_run(Some(session_id), &self.config.working_dir);
        }
        self.run_session_start_hook(session_id).await;
        let request = self.request_behind(session_id, task, &mut state).await?;
        // What the closing checks and the reviewers are told was asked for.
        let asked = request.as_str();
        state.goal = self.goal_of(session_id, task);
        if plan_review::is_command(task)
            && !self
                .review_plan_by_hand(session_id, task, &mut state)
                .await?
        {
            return self.finalize_run(session_id, &mut state).await;
        }

        loop {
            if state.turns >= self.config.max_turns {
                tracing::warn!(
                    turns = state.turns,
                    max = self.config.max_turns,
                    "stopping: max_turns reached"
                );
                state.stop_label = "max_turns";
                break;
            }

            // Held by the user (`/pause`): nothing new starts until released.
            self.config.pause.wait().await;

            // Steer inbox: messages typed while the run was active become
            // user messages between model turns, before the next route.
            let said = state.transcript.len();
            self.drain_steer_inbox(session_id, &mut state).await?;
            if state.transcript.len() > said {
                state.watch = stuck::Watch::default();
            }
            let said = state.transcript.len();
            self.drain_job_notices(session_id, &mut state).await?;
            self.inject_board_digest(session_id, &mut state).await?;
            if state.transcript.len() > said {
                state.watch.told();
            }

            // The tools of an MCP server that became ready since the last turn.
            let revision = self.tools.mcp().revision();
            if revision != mcp_revision {
                mcp_revision = revision;
                tool_specs = self.tools.specs_prompt();
                system = self.system_prompt(session_id, true, &tool_specs).await?;
                prompt_hash = prompt_wire_hash(&system, &tool_specs);
            }

            // Route FIRST (Phase 5i): the selected model's context window
            // (from ModelChoice) is the compaction trigger — a 128k-window
            // free model must compact at 0.8×128k even when the cap is higher.
            let route = self
                .route_turn(session_id, task, &system, &tool_specs, &mut state)
                .await?;
            // Summed up: it hears of what changed in the files at its start.
            if std::mem::take(&mut state.summed_up) {
                system = self.system_prompt(session_id, true, &tool_specs).await?;
                prompt_hash = prompt_wire_hash(&system, &tool_specs);
            }

            // Loop-external turn state: `None` = self-check short-circuit
            // (the outer run loop ends with the preserved answer).
            let Some(mut turn) = self
                .execute_provider_turn(session_id, &system, &tool_specs, &route, &mut state)
                .await?
            else {
                break;
            };
            state.turns += 1;
            state.own_turns += 1;
            // A response cut off by the output cap never runs its tool
            // calls: the last one is incomplete, and a call recorded but
            // not answered would make the next request invalid.
            let output_capped = turn.response.stop_reason == StopReason::MaxTokens;
            // With a whole call behind it, the text was at its end.
            let text_cut_off = output_capped && turn.response.tool_calls.is_empty();
            if output_capped {
                turn.response.tool_calls.clear();
                // A thinking block may be what was cut off.
                turn.response.provider_blocks.clear();
                if turn.response.text.trim().is_empty() {
                    // Never an empty assistant message: providers refuse
                    // one, and an empty final answer would hide the cause.
                    turn.response.text = OUTPUT_CAP_EMPTY.to_string();
                }
            }

            // Usage: provider-reported ground truth, never estimates.
            state.governor.feed_turn(turn.response.usage);
            add_usage(&mut state.total, &turn.response.usage);
            if !state.models_used.contains(&turn.model) {
                state.models_used.push(turn.model.clone());
            }
            let turn_cost = self.turn_cost_usd(&turn.model, &turn.response.usage);
            state.spend_usd += turn_cost;
            let trace = SessionEvent::TurnTrace {
                turn: state.turns,
                harness_version: env!("CARGO_PKG_VERSION").to_string(),
                provider: turn.provider_id.clone(),
                model: turn.model.clone(),
                prompt_hash: Some(prompt_hash.clone()),
                latency_ms: Some(turn.started.elapsed().as_millis() as u64),
                cost_usd: Some(turn_cost),
                usage: Some(turn.response.usage),
                verifier: None,
                failure_label: None,
                tool_timings: Vec::new(),
            };

            // Record the assistant message (text and/or tool calls) before
            // any early exit: the turn is billed, so it must be in the log
            // even when the spend cap below stops the run. A tool call left
            // by that stop is told as one that changed nothing on resume.
            let assistant = Message {
                role: Role::Assistant,
                content: turn.response.text.clone(),
                tool_calls: turn.response.tool_calls.clone(),
                tool_call_id: None,
                attachments: Vec::new(),
                provider_blocks: turn.response.provider_blocks.clone(),
            };
            let spent = SessionEvent::Usage {
                model: turn.model.clone(),
                usage: turn.response.usage,
            };
            let answer = SessionEvent::Message {
                parent_id: None,
                message: assistant.clone(),
            };
            // One write: a crash leaves all of a paid answer or none of it.
            self.store
                .append_batch(session_id, &[spent, trace, answer])
                .await?;
            state.transcript.push(assistant);
            let replied = turn.response.tool_calls.is_empty() && !output_capped;
            if replied {
                state.spec_check_open = false;
            }
            let before = std::mem::take(&mut state.cut_off);
            let said = match text_cut_off || replied {
                true => with_cut_off(&before, &turn.response.text),
                false => turn.response.text.clone(),
            };
            if text_cut_off {
                state.cut_off = match turn.response.text == OUTPUT_CAP_EMPTY {
                    true => before,
                    false => said.clone(),
                };
            }
            if !state.closing.is_open() {
                state.answer = said;
            } else if replied {
                let closing = std::mem::take(&mut state.closing);
                state.answer = closing.answer(&state.answer, &said);
            }

            self.count_background_spend(session_id, &mut state);
            // USD spend cap (A3): computed from provider-reported usage and
            // the injected price lookup — an honest estimate, checked after
            // the turn so the turn's real usage is what trips it.
            if let Some(cap) = self.config.max_cost_usd {
                if state.spend_usd > cap {
                    tracing::error!(
                        spend = format!("${:.4}", state.spend_usd),
                        cap = format!("${cap:.4}"),
                        "stopping: USD spend cap exceeded"
                    );
                    // The capped turn's own text is the run's final answer;
                    // keep it (not the previous turn's) ahead of the note.
                    state.answer = format!(
                        "{}\n\n[stopped: USD spend cap exceeded — spent ~${:.4} of ${cap:.4} cap]",
                        state.answer, state.spend_usd
                    )
                    .trim()
                    .to_string();
                    state.stop_label = "spend_cap";
                    self.run_turn_end_hook(
                        session_id,
                        state.turns,
                        &turn.model,
                        turn.response.usage,
                        turn.response.tool_calls.len(),
                    )
                    .await;
                    break;
                }
            }

            // Output cap: the model ran out of output tokens mid-response
            // (often all of them spent reasoning, or one very large write).
            // Ending the run here would report a truncated or empty answer
            // as the result, so the model is told what happened and the
            // loop goes on, a bounded number of times per run.
            if output_capped
                && state.output_cap_rounds < MAX_OUTPUT_CAP_ROUNDS
                && state.turns < self.config.max_turns
            {
                state.output_cap_rounds += 1;
                tracing::warn!(
                    round = state.output_cap_rounds,
                    "response hit the output token cap; asking the model to continue"
                );
                let nudge = Message::user(OUTPUT_CAP_NUDGE);
                self.store
                    .append(
                        session_id,
                        &SessionEvent::Message {
                            parent_id: None,
                            message: nudge.clone(),
                        },
                    )
                    .await?;
                state.transcript.push(nudge);
                continue;
            }

            if turn.response.stop_reason != StopReason::ToolUse
                || turn.response.tool_calls.is_empty()
            {
                self.run_turn_end_hook(
                    session_id,
                    state.turns,
                    &turn.model,
                    turn.response.usage,
                    turn.response.tool_calls.len(),
                )
                .await;
                // A plan is reviewed before anybody is asked to approve it.
                if self.config.phase() == Phase::Plan
                    && self.plan_review_round(session_id, &mut state).await?
                {
                    continue;
                }
                // Work that goes on needs no closing checks yet.
                if replied
                    && self
                        .goal_goes_on(session_id, &turn.response.text, &mut state)
                        .await?
                {
                    continue;
                }
                // First what a look at the change shows, so that the checks
                // below see the work as it will stay.
                if self.look_round(session_id, asked, &mut state).await?
                    || self.corners_round(session_id, &mut state).await?
                    || self.open_steps_round(session_id, &mut state).await?
                    || self.answer_rule_round(session_id, &mut state).await?
                {
                    continue;
                }
                // Finish gate (harness-enforced verification): a run that
                // dispatched mutating tools must show verify evidence
                // before it may end — outcome-only scoring hides unverified
                // work (AgentLens: 94.3% of lucky passes lack it). Arms
                // only when a `verify` tool is registered (i.e. [verify]
                // configured); failures feed the output back verbatim and
                // continue — StaminaBench's retry-with-test-feedback loop,
                // bounded to MAX_VERIFY_ROUNDS per run.
                if !self.run_finish_gate(session_id, asked, &mut state).await? {
                    // Steer guard: a message typed during this run that is
                    // still waiting keeps the run going (the next iteration
                    // drains it and the model answers). Checked before the
                    // escalation so the escalation's one-shot bound holds.
                    if self.steer_pending() || crate::jobs::has_notices(session_id) {
                        continue;
                    }
                    if self.warn_unfinished_jobs(session_id, &mut state).await? {
                        continue;
                    }
                    // Spec-check turn (G4, opt-in): spec-driven runs verify
                    // the spec rules the visible tests miss with a scratch
                    // script, unless the reviewer will cover them.
                    if self.spec_check_round(session_id, asked, &mut state).await? {
                        continue;
                    }
                    if self.large_round(session_id, asked, &mut state).await? {
                        continue;
                    }
                    // Independent reviewer (H4a, opt-in): one tool-less
                    // review of the diff at normal completion. NeedsFix
                    // findings feed back and the loop continues; the
                    // escalation below always exits, so it stays one-shot.
                    if self.review_round(session_id, asked, &mut state).await? {
                        continue;
                    }
                    // Last, so that the reviewer of the goal sees the work
                    // as it stays.
                    if self.goal_check(session_id, asked, &mut state).await? {
                        continue;
                    }
                    // The work is done and answered. Words typed in place of
                    // an answer to this question go on with the run.
                    self.offer_lesson(&mut state).await;
                    if self.steer_pending() {
                        continue;
                    }
                    // Escalation (ONE per run): the gate just exhausted its
                    // feedback rounds with verification still failing (the
                    // same two conditions its give-up note keys on) and the
                    // config names an escalation model. The escalated turn's
                    // answer replaces `answer` on success; any failure is
                    // swallowed inside (warn) and the give-up note survives.
                    // The bound needs no counter: this branch always exits
                    // the loop below, so the site — and thus the escalation
                    // — can fire at most once per run (a resume grants a
                    // fresh bound, like the gate rounds). Max-turns headroom
                    // is required: the persisted handoff message must not
                    // promise a re-check the loop can no longer service.
                    if state.mutated_this_run
                        && state.verify_rounds >= MAX_VERIFY_ROUNDS
                        && state.turns < self.config.max_turns
                        && self.config.escalate_on_check_failure.is_some()
                    {
                        if let Err(err) = self
                            .run_escalation_turn(session_id, task, &system, &mut state)
                            .await
                        {
                            // Store-level failures degrade too: a completed
                            // run with the old answer beats losing it to an
                            // escalation bookkeeping error.
                            tracing::warn!(
                                error = %err,
                                "escalation turn failed; keeping the pre-escalation answer"
                            );
                        }
                    }
                    break;
                }
                continue;
            }

            // Dispatch the tool calls (gate arming, hook pipeline, result
            // bookkeeping — see [`Self::dispatch_turn_tools`]).
            self.dispatch_turn_tools(
                session_id,
                &turn.response.tool_calls,
                &turn.model,
                &turn.speculative,
                &mut state,
            )
            .await?;
            self.run_turn_end_hook(
                session_id,
                state.turns,
                &turn.model,
                turn.response.usage,
                turn.response.tool_calls.len(),
            )
            .await;
            // A `plan` write this turn replaces the current plan: re-read it
            // from the log so the next turn's tail shows the new value.
            if turn.response.tool_calls.iter().any(|c| c.name == "plan") {
                state.current_plan = self.load_current_plan(session_id).await?;
                state.plan_is_ours = true;
                // In the build phase the work starts right after the plan.
                if self.config.phase() == Phase::Build {
                    self.plan_review_round(session_id, &mut state).await?;
                }
            }

            // A main turn completed: it counts toward the compaction
            // min-interval (the compaction call itself is not a turn).
            state.turns_since_compaction += 1;

            if state.governor.exceeded() {
                tracing::warn!(
                    cumulative = state.governor.cumulative(),
                    cap = self.config.max_total_tokens,
                    "stopping: cumulative token budget exceeded"
                );
                state.stop_label = "budget_exhausted";
                break;
            }
            if self.stuck_round(session_id, &mut state).await? {
                state.stop_label = "stuck";
                break;
            }
        }

        self.charge_keep_warm(session_id, &mut state).await?;
        if state.spec_check_sent {
            // The throwaway spec-check script lives outside the workspace;
            // remove it with the run.
            let _ = std::fs::remove_dir_all(Self::spec_scratch_dir(session_id));
        }
        let at_limit = matches!(state.stop_label, "max_turns" | "budget_exhausted");
        if state.stop_label == "stuck" || (self.config.limit_check_in && at_limit) {
            self.limit_status_turn(session_id, task, &system, &tool_specs, &mut state)
                .await?;
        }
        self.finalize_run(session_id, &mut state).await
    }

    /// After a turn that left the run going round in circles
    /// (`stuck_check`, see [`stuck`]): ask the agent about it once, as one
    /// more message at the end of its conversation. `true` when it was asked
    /// and nothing came of it, so the run has to stop for the user.
    async fn stuck_round(&self, session_id: SessionId, state: &mut RunLoopState) -> Result<bool> {
        let Some(advice) = state.stuck.take() else {
            return Ok(false);
        };
        // Something new is on its way to it, or the run ends by itself now.
        if self.steer_pending()
            || crate::jobs::has_notices(session_id)
            || state.turns >= self.config.max_turns
        {
            // It was not asked, so the next time is the first.
            state.watch = stuck::Watch::default();
            return Ok(false);
        }
        match advice {
            stuck::Advice::Ask(finding) => {
                tracing::info!(turn = state.turns, "stuck check: asking the agent");
                self.push_harness_message(session_id, finding.question(), state)
                    .await?;
                Ok(false)
            }
            stuck::Advice::Pause(_) => {
                tracing::warn!(turn = state.turns, "stuck check: stopping the run");
                Ok(true)
            }
        }
    }

    /// A delegated child stopped at its turn or token limit (see
    /// [`EngineConfig::limit_check_in`]): one more turn asks it for a short
    /// status, which replaces the run's answer so the lead learns what is
    /// done and what is left. A run that the stuck check stops is asked what
    /// it needs from the user in the same way.
    ///
    /// The request carries the run's own tool specs
    /// (the transcript holds tool calls and results, and the specs are the
    /// first prompt-cache segment); any tool call in the reply is dropped,
    /// unrun. The ask and the reply are logged like any message, so a later
    /// resume of this session continues after them; the ask starts with
    /// [`LIMIT_CHECK_IN_ASK`], which marks that the check-in happened.
    /// Best-effort: a provider failure keeps the last answer and writes no
    /// marker. Store errors propagate. The spend cap is checked afterwards
    /// as after any turn.
    async fn limit_status_turn(
        &self,
        session_id: SessionId,
        task: &str,
        system: &str,
        tool_specs: &[ToolSpec],
        state: &mut RunLoopState,
    ) -> Result<()> {
        let limit = if state.stop_label == "max_turns" {
            format!("your turn limit ({} turns)", self.config.max_turns)
        } else {
            format!(
                "your token budget ({} weighted tokens)",
                self.config.max_total_tokens
            )
        };
        let status = format!(
            "{LIMIT_CHECK_IN_ASK}You reached {limit} and must stop now; your lead decides whether you continue. \
             Without calling tools, reply in under 120 words:\n\
             Done: what you finished (files, checks that pass).\n\
             Left: what remains, as concrete next steps.\n\
             State: anything half-done the next step must know (a failing test, an edit in progress)."
        );
        let ask = Message::user(match state.stop_label {
            "stuck" => format!("{}{}", stuck::PREFIX, stuck::LAST_WORDS),
            _ => status,
        });
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: ask.clone(),
                },
            )
            .await?;
        state.transcript.push(ask);
        // The model of the run's last turn, whatever chose it (the router, a
        // role, an auth fallback): it is the one the session shows, and its
        // cache holds this prompt.
        let (provider, model) = match &state.warm_request {
            Some((provider, request)) => (Arc::clone(provider), request.model.clone()),
            None => self.resolve_provider(&self.selector.select(&SelectRequest {
                task: task.to_string(),
                action: ActionKind::Chat,
                context_tokens: estimate_context_tokens(system, &[], &state.transcript),
                budget_remaining_usd: None,
            }))?,
        };
        let messages = self.turn_messages(state, &model);
        let request = Arc::new(TurnRequest {
            model: model.clone(),
            system: system.to_string(),
            messages,
            // The run's own specs, unchanged: the request stays valid for a
            // transcript with tool calls and reads the same cached prefix.
            // The request type has no `tool_choice`, so a tool call in the
            // reply is dropped below instead of prevented.
            tools: tool_specs.to_vec(),
            max_tokens: self.output_cap(&model),
            effort: self.config.effort(),
            reasoning_summary: self.config.reasoning_summary,
            uncached_tail: 0,
            place: Some(state.place()),
        });
        // Whoever watches the run sees these words like all others.
        let response = match self.config.on_delta.clone() {
            Some(sink) => {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();
                let forwarder = speculative::spawn_forwarder(sink, rx);
                let response = provider.turn_streaming(request, tx).await;
                let _ = forwarder.await;
                response
            }
            None => turn_unobserved(&provider, request).await,
        };
        let response = match response {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(error = %err, "limit status turn failed; keeping the last answer");
                return Ok(());
            }
        };
        state.turns += 1;
        state.governor.feed_turn(response.usage);
        add_usage(&mut state.total, &response.usage);
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage: response.usage,
                },
            )
            .await?;
        if !state.models_used.contains(&model) {
            state.models_used.push(model.clone());
        }
        let turn_cost = self.turn_cost_usd(&model, &response.usage);
        state.spend_usd += turn_cost;
        self.store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: provider.id().to_string(),
                    model: model.clone(),
                    prompt_hash: None,
                    latency_ms: None,
                    cost_usd: Some(turn_cost),
                    usage: Some(response.usage),
                    verifier: None,
                    failure_label: None,
                    tool_timings: Vec::new(),
                },
            )
            .await?;
        // A tool call in the reply is never run; its signed reasoning
        // blocks go with it so the logged message stays replayable.
        let dropped_calls = !response.tool_calls.is_empty();
        let assistant = Message {
            role: Role::Assistant,
            content: response.text.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
            provider_blocks: if dropped_calls {
                Vec::new()
            } else {
                response.provider_blocks.clone()
            },
        };
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: assistant.clone(),
                },
            )
            .await?;
        state.transcript.push(assistant);
        if !response.text.trim().is_empty() {
            state.answer = response.text;
        }
        // The same USD spend cap as after a main-loop turn.
        if let Some(cap) = self.config.max_cost_usd {
            if state.spend_usd > cap {
                state.answer = format!(
                    "{}\n\n[stopped: USD spend cap exceeded — spent ~${:.4} of ${cap:.4} cap]",
                    state.answer, state.spend_usd
                )
                .trim()
                .to_string();
                state.stop_label = "spend_cap";
            }
        }
        Ok(())
    }

    /// The session's current plan: the latest `Plan` event, `None` when no
    /// non-empty plan has been recorded.
    async fn load_current_plan(
        &self,
        session_id: SessionId,
    ) -> Result<Option<Vec<teumi_types::PlanItem>>> {
        let events = self.rewound_events(session_id).await?;
        Ok(latest_plan(&events).filter(|items| !items.is_empty()))
    }

    /// The messages for one model turn: the transcript, which only grows.
    /// What has to reach the model beside it is appended to it first
    /// ([`Self::show_plan`]), never put into one request and left out of the
    /// next: Claude's thinking is bound to the exact conversation before it,
    /// and each block written after such a passing message would be refused
    /// or dropped as soon as the message is gone.
    fn turn_messages(&self, state: &RunLoopState, model: &str) -> Vec<Message> {
        let mut messages = state.transcript.clone();
        limit_images(&mut messages, model, state.own_images);
        messages
    }

    /// Show the model its plan (H2a), the phase and the MCP servers still
    /// starting: one user message at the end of the conversation, whenever
    /// that text differs from what it was last shown, and again after
    /// [`PLAN_REPEAT_TURNS`] turns so that a long run keeps it in view.
    /// What it was last shown is read from the transcript itself, so a
    /// resumed, rewound or compacted session needs no bookkeeping.
    async fn show_plan(&self, session_id: SessionId, state: &mut RunLoopState) -> Result<()> {
        let planned = state.transcript.iter().any(|m| {
            m.role == Role::User
                && teumi_types::is_plan_note(&m.content)
                && (m.content.contains(PLAN_PHASE_LINE) || m.content.contains(PLAN_PHASE_ASK))
        });
        // Who has no plan tool, like a reader of the plan, is not told to plan.
        let phase = match self.tools.get("plan") {
            Some(_) => self.config.phase(),
            None => Phase::Build,
        };
        let plan = plan_note(phase, planned, state.current_plan.as_deref());
        // Stays until there is one: the note itself ends the plan phase.
        state.plan_missing = phase == Phase::Build
            && !state.plan_is_ours
            && (state.plan_missing
                || (goal::open_steps(state.current_plan.as_deref()).is_empty()
                    && plan_rounds::leaves_plan_phase(&state.transcript)));
        let missing = state.plan_missing.then(|| NO_PLAN_LINE.to_string());
        let lines = plan.into_iter().chain(missing);
        let lines: Vec<String> = lines.chain(self.starting_servers()).collect();
        if lines.is_empty() {
            return Ok(());
        }
        let text = lines.join("\n");
        let mut turns = 0;
        for message in state.transcript.iter().rev() {
            match message.role {
                Role::Assistant => turns += 1,
                Role::User if teumi_types::is_plan_note(&message.content) => {
                    if message.content == text && turns < PLAN_REPEAT_TURNS {
                        return Ok(());
                    }
                    break;
                }
                _ => {}
            }
        }
        self.push_harness_message(session_id, text, state).await
    }

    /// What the model is told while MCP servers are still starting, so that it
    /// does not take a tool that comes in a moment for one that is not there.
    fn starting_servers(&self) -> Option<String> {
        let starting = self.tools.starting_mcp();
        (!starting.is_empty() && self.tools.get("tool_search").is_some()).then(|| {
            format!(
                "(MCP servers still starting: {}. Their tools join by themselves; go on without \
                 them, and only if the task needs one, tool_search waits for it.)",
                starting.join(", ")
            )
        })
    }

    /// True when a steer message is queued for the active run.
    fn steer_pending(&self) -> bool {
        self.config
            .steer
            .as_ref()
            .is_some_and(|inbox| !inbox.is_empty())
    }

    /// Append every queued steer message, oldest first, as a `Task` event
    /// and a user message on the run's transcript (see [`SteerInbox`]).
    async fn drain_steer_inbox(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let Some(inbox) = self.config.steer.as_ref() else {
            return Ok(());
        };
        let mut taken = Vec::new();
        for text in inbox.drain() {
            let text = self.expand_command(&text).await.unwrap_or(text);
            if let Some(GoalCommand::Set(goal)) = teumi_types::goal::parse_command(&text) {
                self.take_goal(session_id, &text);
                state.goal = Some(GoalWork::new(goal));
                state.goal_end = None;
            }
            state.transcript.push(Message::user(text.clone()));
            state.added.push('\n');
            state.added.push_str(&text);
            state.verdict = None;
            let attachments = Vec::new();
            taken.extend([
                SessionEvent::Task { text, attachments },
                SessionEvent::Steered {},
            ]);
        }
        // One write: they stop waiting (`SessionStore::saved_waiting`) with
        // the first one that is in the log.
        if !taken.is_empty() {
            // What comes next answers the user, not a closing check.
            state.closing = ClosingCheck::default();
            state.cut_off.clear();
            self.store.append_batch(session_id, &taken).await?;
        }
        Ok(())
    }

    /// Tell the model about background commands that ended since its last
    /// turn, one user message each (persisted as a harness message, not a
    /// `Task`: the user typed nothing). A check that passed in the
    /// background is evidence like a foreground one, when no file changed
    /// since it started.
    async fn drain_job_notices(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<()> {
        for notice in crate::jobs::take_notices(session_id) {
            let unchanged = state
                .job_marks
                .remove(&notice.id)
                .is_some_and(|mark| mark == state.file_mutations);
            if unchanged && review::is_verification_command(&notice.command) {
                let ok = notice.state == teumi_types::JobState::Exited { code: Some(0) };
                state.passing_check_since_mutation =
                    review::verification_passed(&notice.command, &notice.tail, !ok);
            }
            self.push_harness_message(session_id, notice.text, state)
                .await?;
        }
        Ok(())
    }

    /// Once per command: a run that ends takes its background commands with it
    /// (see `jobs_outlive_run`), so say so while the model can still wait.
    async fn warn_unfinished_jobs(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        if self.config.jobs_outlive_run {
            return Ok(false);
        }
        let mut running = crate::jobs::running(session_id);
        running.retain(|job| !state.warned_unfinished_jobs.contains(&job.id));
        if running.is_empty() || state.turns >= self.config.max_turns {
            return Ok(false);
        }
        let ids = running.iter().map(|job| job.id.clone());
        state.warned_unfinished_jobs.extend(ids);
        self.push_harness_message(session_id, crate::jobs::unfinished_text(&running), state)
            .await?;
        Ok(true)
    }

    /// Append a user message the harness wrote to the log and the transcript.
    async fn push_harness_message(
        &self,
        session_id: SessionId,
        text: String,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let message = Message::user(text);
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: message.clone(),
                },
            )
            .await?;
        state.transcript.push(message);
        Ok(())
    }

    /// [`Self::push_harness_message`] with more work for the model.
    async fn send_on(
        &self,
        session_id: SessionId,
        text: String,
        state: &mut RunLoopState,
    ) -> Result<()> {
        state.sent_on = Some((text.as_str().into(), state.own_turns));
        self.push_harness_message(session_id, text, state).await
    }

    /// G8: before a lead turn, one compact digest of what the partners put on
    /// the run board since the last one (claims, blockers, questions and
    /// proposals) becomes a user message. Nothing new, nothing sent.
    async fn inject_board_digest(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let Some(intercom) = self.config.intercom.as_ref().filter(|i| i.seat.is_none()) else {
            return Ok(());
        };
        let Some(text) = intercom
            .hub
            .existing(Some(session_id))
            .and_then(|board| board.digest())
        else {
            return Ok(());
        };
        self.push_harness_message(session_id, text, state).await
    }

    /// Route/decide phase of one loop iteration (Phase 5i): estimate the
    /// context, select the model, maybe compact first — the selected
    /// model's context window is the compaction trigger — pre-flight the
    /// budget cap against that window, and consult the async decision
    /// model. No session events are emitted here (compaction's own
    /// excepted); the next provider turn appends `ModelSelected`.
    async fn route_turn(
        &self,
        session_id: SessionId,
        task: &str,
        system: &str,
        tool_specs: &[ToolSpec],
        state: &mut RunLoopState,
    ) -> Result<TurnRoute> {
        let mut context_tokens = estimate_context_tokens(system, tool_specs, &state.transcript);
        let action = if state.turns == 0 {
            ActionKind::Chat
        } else {
            derive_action(&state.transcript)
        };
        let words = format!("{task}{}", state.added);
        let mut choice = self.selector.select_step(&SelectRequest {
            task: words.clone(),
            action,
            context_tokens,
            budget_remaining_usd: self
                .config
                .max_cost_usd
                .map(|cap| (cap - state.spend_usd).max(0.0)),
        });
        choice = self.with_role(choice, self.plan_role(), "plan");
        let effective_cap = self.input_cap(&choice, state.long_prompt_refused);

        // Autocompaction (PLAN.md §4.10): before a turn, under context
        // pressure and past the min-interval,
        // summarize the older transcript. Runs before the pre-flight
        // budget check so a compaction can rescue an over-cap context.
        // The current selection is the model taking the NEXT turn —
        // passed in so the bitmap attachment can be gated on its
        // vision capability.
        if self.should_compact_with_cap(state.turns_since_compaction, context_tokens, effective_cap)
            && self
                .compact_run(session_id, task, &choice.model, state)
                .await?
        {
            context_tokens = estimate_context_tokens(system, tool_specs, &state.transcript);
            // The context changed materially: re-route once.
            choice = self.selector.select_step(&SelectRequest {
                task: words.clone(),
                action,
                context_tokens,
                budget_remaining_usd: self
                    .config
                    .max_cost_usd
                    .map(|cap| (cap - state.spend_usd).max(0.0)),
            });
            choice = self.with_role(choice, self.plan_role(), "plan");
        }

        // Pre-flight budget check on the assembled context, against the
        // effective cap (the model's window when known).
        state
            .governor
            .check_input_with_cap(context_tokens, effective_cap)?;

        // Async decision model (Phase-3b M1): consulted per JudgeMode, once
        // for what the user said: its verdict holds for all steps.
        // A verdict re-queries the sync selector with the mapped action —
        // tier config, overrides, and budget rules stay in one place.
        if let Some((router, mode)) = &self.config.async_router {
            let consult = match mode {
                JudgeMode::Always => true,
                JudgeMode::Ambiguous => !choice.confident,
            };
            if consult && state.verdict.is_none() {
                state.verdict = Some(router.route(&words, action).await);
            }
            if let Some(Some(verdict)) = state.verdict {
                let synthetic = SelectRequest {
                    task: words,
                    action: judge::verdict_action(verdict),
                    context_tokens,
                    budget_remaining_usd: self
                        .config
                        .max_cost_usd
                        .map(|cap| (cap - state.spend_usd).max(0.0)),
                };
                let mut re = self.selector.select(&synthetic);
                re.reason = format!("async-router: {verdict:?} → {}", re.reason);
                choice = self.with_role(re, self.plan_role(), "plan");
            }
        }
        Ok(TurnRoute {
            choice,
            context_tokens,
            action,
        })
    }

    /// Execute-turn phase: resolve the provider per the route (with the
    /// tier-fallback retry ONCE on auth-class failures), drive the provider
    /// call — streaming, with the speculative driver armed when the config
    /// allows it — and classify the outcome:
    ///
    /// - `Ok(Some(turn))` — a completed turn with its accounting inputs and
    ///   the speculative mid-stream results for the dispatch,
    /// - `Ok(None)` — self-check short-circuit: the outer run loop ends
    ///   with the preserved answer,
    /// - `Err(e)` — the run fails (after the memory-ledger failure signal).
    async fn execute_provider_turn(
        &self,
        session_id: SessionId,
        system: &str,
        tool_specs: &[ToolSpec],
        route: &TurnRoute,
        state: &mut RunLoopState,
    ) -> Result<Option<CompletedTurn>> {
        // Tier fallback: a run-level override (an earlier turn's auth
        // failure promoted this model) applies immediately; otherwise
        // the selector's choice stands. The fallback flag mirrors the
        // override so a fresh primary failure can still be retried on
        // a candidate.
        let mut fallback: Option<ModelChoice> = match &state.run_tier_override {
            // A model somebody picked is asked itself, also when it was refused before.
            _ if self.config.live.model().is_some() => None,
            Some((primary, fb)) if *primary == route.choice.model => Some(fb.clone()),
            _ => None,
        };
        let mut attempted_fallback = fallback.is_some();
        // Consume the self-check marker: only THIS provider turn may swallow
        // a failure (A6). Set by the finish gate just before this turn.
        let self_check_turn = std::mem::take(&mut state.self_check_turn_pending);
        // Loop-external turn state: None = self-check short-circuit
        // (the outer run loop ends with the preserved answer).
        let mut turn_outcome: Option<(TurnResponse, String, String)> = None;
        #[allow(unused_assignments)]
        let mut turn_started = std::time::Instant::now();
        // Speculative results computed during THIS turn's stream.
        let mut speculative: std::collections::HashMap<String, ToolOutcome> =
            std::collections::HashMap::new();
        loop {
            let active = fallback.clone().unwrap_or_else(|| route.choice.clone());
            let (provider, model) = self.resolve_provider(&active)?;

            self.store
                .append(
                    session_id,
                    &SessionEvent::ModelSelected {
                        model: model.clone(),
                        reason: active.reason.clone(),
                        action: Some(format!("{:?}", route.action)),
                        context_tokens: Some(route.context_tokens),
                    },
                )
                .await?;

            // Shared by Arc: retries/escalation re-send it without
            // re-cloning the transcript.
            self.show_plan(session_id, state).await?;
            self.show_goal(session_id, state).await?;
            let messages = self.turn_messages(state, &model);
            let request = std::sync::Arc::new(TurnRequest {
                model: model.clone(),
                system: system.to_string(),
                messages,
                tools: tool_specs.to_vec(),
                max_tokens: self.output_cap(&model),
                effort: self.config.effort(),
                reasoning_summary: self.config.reasoning_summary,
                uncached_tail: 0,
                place: Some(state.place()),
            });
            self.charge_keep_warm(session_id, state).await?;
            state.warm_request = Some((Arc::clone(&provider), Arc::clone(&request)));
            state.cache_used = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
            state.warm = self.start_keep_warm(state);
            tracing::info!(
                turn = state.turns + 1,
                provider = provider.id(),
                model = %model,
                "turn start"
            );
            // Streaming dispatch (Phase-1c I1): when a delta sink is
            // configured, drive the provider through `turn_streaming` and
            // forward deltas as they arrive (providers without an SSE
            // implementation yield one Text delta via the trait default).
            turn_started = std::time::Instant::now();
            speculative.clear();
            // A closing check that only confirms is not shown as an answer.
            let held = (state.closing.may_confirm() && !state.answer.trim().is_empty())
                .then(|| self.config.on_delta.clone().map(speculative::Held::new))
                .flatten();
            let sink = held.as_ref().map(speculative::Held::sink);
            let sink = sink.or_else(|| self.config.on_delta.clone());
            // The line that claims a goal is for the harness.
            let sink = match state.goal {
                Some(_) => sink.map(speculative::without_claim),
                None => sink,
            };
            let response = match sink {
                Some(sink) => {
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();
                    // Speculative driver: forwards deltas to the sink,
                    // and when the provider completes a tool-call item
                    // mid-stream, immediately executes idempotent reads
                    // so the dispatch below can reuse the result instead
                    // of re-running the tool. Gated OFF when any observer
                    // or gate would be bypassed: pre_tool/post_tool
                    // hooks, the on_tool_event sink, and the --deny list
                    // all must keep seeing every execution
                    // ([`speculative::allowed_for`]).
                    // The driver runs read-only tools before the gate sees
                    // them, so it is disarmed whenever any permission rule
                    // exists: a rule's `ask`/`deny` must never be bypassed by
                    // a speculative read.
                    if speculative::allowed_for(&self.config)
                        && self.config.approvals.rules == RuleSet::default()
                    {
                        let driver = speculative::SpeculativeDriver::spawn(
                            Arc::new(self.clone()),
                            session_id,
                            sink,
                            rx,
                        );
                        let result = provider.turn_streaming(request, tx).await;
                        speculative.extend(driver.shutdown().await);
                        result
                    } else {
                        // Plain forwarder: speculation disabled (hooks,
                        // event sink, or deny list present).
                        let forwarder = speculative::spawn_forwarder(sink, rx);
                        let result = provider.turn_streaming(request, tx).await;
                        let _ = forwarder.await;
                        result
                    }
                }
                None => turn_unobserved(&provider, request).await,
            };
            if let Some(held) = held {
                let confirmed = response.as_ref().is_ok_and(|r| {
                    r.stop_reason != StopReason::MaxTokens
                        && r.tool_calls.is_empty()
                        && is_short_ack(&r.text)
                });
                held.end(!confirmed);
            }
            match response {
                Ok(r) => {
                    turn_outcome = Some((r, model, provider.id().to_string()));
                    break;
                }
                Err(e) => {
                    // The self-check turn is an ENHANCEMENT: if the
                    // provider fails on the turn right after the self-check
                    // message, keep the pre-check answer and end the run —
                    // never destroy completed work for the bonus turn. A
                    // failure on any later turn is a real error (A6).
                    if self_check_turn && !state.answer.is_empty() {
                        tracing::warn!(
                            error = %e,
                            "self-check turn failed; keeping the pre-check answer"
                        );
                        break;
                    }
                    // A prompt the provider finds too long (an account may
                    // allow less than the model's window): shorten the
                    // history and ask again, ONCE a run, in place of ending
                    // it. Nothing was streamed yet.
                    if !state.long_prompt_refused
                        && self.config.compaction.enabled
                        && Self::is_prompt_too_long(&e)
                    {
                        state.long_prompt_refused = true;
                        tracing::warn!(error = %e, "prompt refused as too long; compacting");
                        let task = Arc::clone(&state.prompt);
                        if self.compact_run(session_id, &task, &model, state).await? {
                            continue;
                        }
                    }
                    // Auth-class failure on a tier's primary: retry ONCE
                    // on the tier's fallback candidate (a dead token on
                    // one provider must not take a tier another signed-in
                    // provider serves). Auth failures precede streaming,
                    // so nothing is re-emitted.
                    if !attempted_fallback {
                        if let Some(fb) =
                            self.tier_fallback_after_auth_failure(&model, &provider, &e)
                        {
                            tracing::warn!(
                                from = %model,
                                to = %fb.model,
                                to_provider = %fb.provider,
                                error = %e,
                                "auth failure — falling back to the tier fallback model"
                            );
                            attempted_fallback = true;
                            fallback = Some(fb.clone());
                            state.run_tier_override = Some((model, fb));
                            continue;
                        }
                    }
                    // Phase 13 completion (2026-11-11): a FAILED run
                    // is a failure signal for the memories it surfaced
                    // — the ledger learns from both outcomes, not just
                    // successes.
                    if !state.memory_hits.is_empty() {
                        if let Some(root) = &self.config.memory_root {
                            if let Ok(store) = crate::memory::MemoryStore::for_workspace(
                                root,
                                &self.config.working_dir,
                            ) {
                                store.record_outcome(&state.memory_hits, false);
                            }
                        }
                    }
                    return Err(e);
                }
            }
        }
        let Some((response, model, provider_id)) = turn_outcome else {
            // Self-check short-circuit: the outer run loop ends with
            // the preserved answer.
            return Ok(None);
        };
        Ok(Some(CompletedTurn {
            response,
            model,
            provider_id,
            started: turn_started,
            speculative,
        }))
    }

    /// Dispatch phase: arm the finish gate when a mutating call was
    /// requested, execute every tool call through the hook pipeline
    /// (concurrently when all read-only), and bookkeep each result —
    /// delegated spend, `ToolResult` events, transcript tool messages,
    /// memory hits, verify evidence.
    /// Start the cache keep-warm for the request about to be sent, when it
    /// is on and the turn's provider keeps a prompt cache.
    fn start_keep_warm(&self, state: &RunLoopState) -> Option<KeepWarm> {
        let every = self.config.keep_warm.filter(|d| !d.is_zero())?;
        let (provider, request) = state.warm_request.as_ref()?;
        (provider.id() == KEEP_WARM_PROVIDER).then(|| {
            let used = Arc::clone(&state.cache_used);
            KeepWarm::start(Arc::clone(provider), request, every, used)
        })
    }

    /// The request the next turn would make, for a compaction to put its ask
    /// after: everything before the ask is then read from the prompt cache.
    /// `None` when that is not to be expected: no turn yet, a provider that
    /// reported no cached token so far, or a cache that has run out by now.
    fn live_turn(&self, state: &RunLoopState) -> Option<(Arc<dyn ModelProvider>, TurnRequest)> {
        let (provider, last) = state.warm_request.as_ref()?;
        let lasts = self.config.keep_warm.unwrap_or(CACHE_LASTS) + CACHE_SLACK;
        if state.total.cached_input_tokens == 0
            || state.long_prompt_refused
            || state.cache_used.lock().ok()?.elapsed() > lasts
        {
            return None;
        }
        let mut messages = state.transcript.clone();
        limit_images(&mut messages, &last.model, state.own_images);
        let request = TurnRequest {
            messages,
            ..TurnRequest::clone(last)
        };
        Some((Arc::clone(provider), request))
    }

    /// Stop the keep-warm and charge its replays to the run, at the
    /// replayed model's price, like any other turn of that model.
    async fn charge_keep_warm(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let Some(warm) = state.warm.take() else {
            return Ok(());
        };
        let (model, spent) = warm.stop();
        for usage in spent {
            state.governor.feed_turn(usage);
            add_usage(&mut state.total, &usage);
            state.spend_usd += self.turn_cost_usd(&model, &usage);
            self.store
                .append(
                    session_id,
                    &SessionEvent::Usage {
                        model: model.clone(),
                        usage,
                    },
                )
                .await?;
        }
        Ok(())
    }

    /// Adds what this session's background children spent to the run, once per
    /// child, as soon as it has settled. Their usage is in the log already:
    /// the child's own task writes it, so it counts without a run too.
    fn count_background_spend(&self, session_id: SessionId, state: &mut RunLoopState) {
        let mut children = self
            .config
            .background_subagents
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for child in children.values_mut().filter(|c| c.lead == Some(session_id)) {
            if let Some(spent) = child.uncharged.take() {
                add_usage(&mut state.total, &spent.usage);
                state.spend_usd += spent.spend_usd;
            }
        }
    }

    /// The engine handle a tool (or a review) spawns children through: this
    /// engine, with the run's spend so far recorded, so a child's USD cap is
    /// what is left of the run's cap (see [`EngineConfig::spent_usd`]).
    fn spawn_handle(&self, state: &RunLoopState) -> Engine {
        let mut handle = self.clone();
        handle.config.spent_usd = state.spend_usd;
        handle
    }

    /// How a call may overlap with its neighbours (see [`parallel`]).
    /// Read-only calls overlap freely; `write`/`edit`/`edit_lines`, and a
    /// `replace` aimed at one file, overlap with calls on OTHER files.
    /// A shell command overlaps by what its words say it does (see
    /// [`crate::shell_class`]). Prompting calls, other shell commands,
    /// `verify`, a directory-wide `replace` and any shell command or mutation
    /// while a `pre_tool`/`post_tool` hook is configured (a hook may assume
    /// one call at a time) run alone.
    ///
    /// Resolving a path asks the file system. When that does not answer, the
    /// call runs on its own terms: a read overlaps, a mutation runs alone.
    async fn parallel_class(&self, call: &ToolCall, prompts: bool) -> CallClass {
        if prompts {
            return CallClass::Barrier;
        }
        let name = call.name.as_str();
        if !FILE_MUTATING_TOOLS.contains(&name) {
            return match (name, call.arguments.get("path").and_then(|v| v.as_str())) {
                ("read", Some(path)) => self
                    .resolve_for_plan(path)
                    .await
                    .map_or(CallClass::ReadOpaque, |(path, _)| CallClass::ReadFile(path)),
                _ => CallClass::ReadOpaque,
            };
        }
        let hooked = self.config.hooks.pre_tool.is_some() || self.config.hooks.post_tool.is_some();
        // Without an id its start and end are paired by name.
        if name == "bash" && !hooked && !call.id.is_empty() {
            let command = call.arguments.get("command").and_then(|c| c.as_str());
            let background = call.arguments.get("background").and_then(|b| b.as_bool());
            return match command {
                // It returns at once, and `wait` may follow.
                _ if background == Some(true) => CallClass::Barrier,
                Some(command) => {
                    let vouched = call.arguments.get("independent").and_then(|v| v.as_bool());
                    let served = self.bash_interception(&call.arguments);
                    match (vouched, served) {
                        // A heredoc or an edit in place writes a project file.
                        (Some(true), None | Some(crate::bash_intercept::Redirect::Read)) => {
                            crate::shell_class::independent(command)
                        }
                        _ => crate::shell_class::shell_class(command),
                    }
                }
                None => CallClass::Barrier,
            };
        }
        if hooked || !matches!(name, "write" | "edit" | "edit_lines" | "replace") {
            return CallClass::Barrier;
        }
        let Some(path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return CallClass::Barrier;
        };
        let Some((resolved, is_file)) = self.resolve_for_plan(path).await else {
            return CallClass::Barrier;
        };
        // A sweep is one-file only when it names a file; a directory (or no
        // path) searches an unknown set.
        if name == "replace" && !is_file {
            return CallClass::Barrier;
        }
        CallClass::WriteFile(resolved)
    }

    /// [`crate::delegation::scan_contract_files`] in the working dir; nothing
    /// when it does not answer.
    async fn scan_contract_files(
        &self,
        paths: Vec<String>,
    ) -> Vec<crate::delegation::ContractFlag> {
        let dir = self.config.working_dir.clone();
        fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
            crate::delegation::scan_contract_files(&dir, &paths)
        })
        .await
        .unwrap_or_default()
    }

    /// [`resolve_inside`] for the wave planner, and whether the path is a
    /// file. `None` also when the file system takes its time: the plan does
    /// without, and the tool call itself, which the user can see, does the
    /// waiting.
    async fn resolve_for_plan(&self, path: &str) -> Option<(std::path::PathBuf, bool)> {
        const PLAN_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
        let (dir, raw) = (self.config.working_dir.clone(), path.to_string());
        fsguard::run_within(&dir.join(path), PLAN_LIMIT, move || {
            resolve_inside(&dir, &raw).map(|resolved| {
                let is_file = resolved.is_file();
                (resolved, is_file)
            })
        })
        .await
        .ok()
        .flatten()
    }

    async fn dispatch_turn_tools(
        &self,
        session_id: SessionId,
        tool_calls: &[ToolCall],
        model: &str,
        speculative: &std::collections::HashMap<String, ToolOutcome>,
        state: &mut RunLoopState,
    ) -> Result<()> {
        // Dispatch tool calls; each result enters the transcript. Hooks
        // (H1) wrap execution: pre_tool may veto before the tool runs,
        // post_tool observes after. Hook-spawn errors fail closed.
        // Checkpoints (C1, A3) capture the prior content of files that
        // write/edit are about to mutate; they are recorded inside
        // `execute_tool` after the approval gate allows the call, in every
        // approval mode, so a refused call records nothing.
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: Some(Arc::new(self.spawn_handle(state))),
            session_id: Some(session_id),
        };
        // Phase 4: when every call in the turn is read-only, they run
        // concurrently (order-preserving — the transcript is identical to
        // the sequential case, only faster). Mutating calls stay
        // sequential: checkpoints and approval gating are order-sensitive.
        // Gated calls (A1) also stay sequential: approval prompts must not
        // interleave.
        // A gated call only forces the sequential path when it would
        // actually prompt; under ApproveAll or an allow-list entry it keeps
        // the concurrency it had before the gate widened (parallel
        // delegates).
        // A rule verdict decides first: `ask` prompts even for an ungated
        // tool, `allow` never prompts. With no verdict, the gate rules apply.
        let prompts = |call: &ToolCall| {
            let screen = || self.tools.get(&call.name)?.screen();
            if self.instruction_target(call).is_some() || screen().is_some() {
                return true;
            }
            match self
                .config
                .approvals
                .rules
                .evaluate(&call.name, &call.arguments)
                .map(|v| v.effect)
            {
                Some(RuleEffect::Ask) => return true,
                Some(RuleEffect::Allow) => return false,
                Some(RuleEffect::Deny) | None => {}
            }
            // A delegate prompts only when admission says it must ask; the
            // Ask-mode un-throttle (H3b) lets several start concurrently.
            // Refused delegates keep the sequential path, as before.
            if call.name == "delegate" {
                return !matches!(
                    self.admission_for_call(session_id, &call.name, &call.arguments),
                    Admission::Run
                );
            }
            is_gated(&call.name)
                && self.config.approval_mode() != ApprovalMode::ApproveAll
                && !self.config.approvals.allow.iter().any(|a| a == &call.name)
        };
        let speculation_ok = speculation_validity(tool_calls);
        // `independent = "delegated"` and `spec_checks`: the diff before a
        // delegate call, to tell afterwards which files that call changed.
        let diff_before = if (self.config.review_gate_active().is_some()
            || self.config.spec_checks != crate::SpecChecks::Off)
            && tool_calls.iter().any(|c| c.name == "delegate")
        {
            Some(self.raw_review_diff().await)
        } else {
            None
        };
        // `[pair] intercom = "branches"` merges a partner's work as a commit,
        // which leaves the working-tree diff: note HEAD to see it.
        let head_before = match diff_before {
            Some(_) => git_head(&self.config.working_dir).await,
            None => None,
        };
        // Waves (see `parallel`): neighbours that cannot affect each other
        // run concurrently, everything else runs in order. Results stay in
        // call order either way.
        let prompting: Vec<bool> = tool_calls.iter().map(&prompts).collect();
        let classes: Vec<CallClass> = futures::future::join_all(
            tool_calls
                .iter()
                .zip(prompting)
                .map(|(call, prompts)| self.parallel_class(call, prompts)),
        )
        .await;
        let mut dispatched: Vec<(ToolOutcome, bool)> = Vec::with_capacity(tool_calls.len());
        let waves = parallel::plan_waves(&classes);
        let plan_only = tool_calls.iter().all(|call| call.name == "plan");
        for &(start, end) in &waves {
            // A result is saved as soon as its call ends: a crash in a longer
            // neighbour or a later call must not take it along. One that may
            // still get a remark waits for it.
            let remarks = plan_only
                || (end - start > 1 && classes[start..end].contains(&CallClass::Independent));
            let run = |at: usize| {
                let (call, ok, ctx) = (&tool_calls[at], speculation_ok[at], &ctx);
                async move {
                    let (outcome, ran) = self
                        .dispatch_tool_call(session_id, call, ctx, speculative, ok)
                        .await;
                    if !remarks {
                        self.save_result(session_id, call, &outcome).await?;
                    }
                    Ok::<_, Error>((outcome, ran))
                }
            };
            for result in futures::future::join_all((start..end).map(run)).await {
                dispatched.push(result?);
            }
            if !remarks || plan_only {
                continue;
            }
            // The model's word that a command changes no project file is checked
            // once it has run: what ran beside it may have seen half of a change.
            let changed = (start..end).find(|at| {
                let (outcome, _) = &dispatched[*at];
                classes[*at] == CallClass::Independent
                    && outcome.content.contains("files changed by this command:")
            });
            for at in start..end {
                let (call, (outcome, _)) = (&tool_calls[at], &mut dispatched[at]);
                if changed.is_some_and(|changed| changed != at) && call.name == "bash" {
                    outcome.content.push_str(BESIDE_A_CHANGE);
                }
                self.save_result(session_id, call, outcome).await?;
            }
        }
        // A mutating call arms the finish gate only once it actually ran
        // (A5): a call refused by deny/approval, vetoed by a hook, or
        // stopped at the checkpoint never touched the workspace, so it
        // must not make the run owe verification. A bash call mutates only
        // when it may write (see `call_mutates_files`); reads and test runs
        // never arm the gate.
        if tool_calls.iter().zip(&dispatched).any(|(c, (o, ran))| {
            *ran && call_mutates_files(c, o) && !self.spec_scratch_only(state, c, o)
        }) {
            state.mutated_this_run = true;
            state.ran_file_mutation = true;
        }
        // Claim-check facts (H4b): bash commands that actually ran, and the
        // outcome of each verify call that actually ran. The passing-check
        // flag follows the call order: a mutation clears it, a passing
        // check sets it, a failing check clears it; a failing ad-hoc
        // command changes nothing.
        let mut delegate_ran = false;
        for (at, (call, (outcome, ran))) in tool_calls.iter().zip(&dispatched).enumerate() {
            self.count_mistakes(call, outcome, *ran, state);
            if !*ran {
                continue;
            }
            // A command that ran beside one that wrote files says nothing
            // about the files as they are now.
            let beside_a_write = || {
                let wave = waves
                    .iter()
                    .find(|(start, end)| (*start..*end).contains(&at));
                wave.is_some_and(|&(start, end)| {
                    (start..end).any(|other| {
                        let (outcome, ran) = &dispatched[other];
                        other != at && *ran && call_mutates_files(&tool_calls[other], outcome)
                    })
                })
            };
            if call.name == "delegate" && !outcome.is_error {
                state.delegated_work = true;
                delegate_ran = true;
            }
            if call_mutates_files(call, outcome) && !self.spec_scratch_only(state, call, outcome) {
                state.passing_check_since_mutation = false;
                state
                    .run_facts
                    .ran
                    .iter_mut()
                    .for_each(|ran| ran.current = false);
                state.file_mutations += 1;
                state.only_small_writes &= is_small_file_write(call);
                if call_changed_files(call, outcome) {
                    state.wrote_files = true;
                    state.closing.changed();
                }
            }
            if call_changed_code(call, outcome) {
                let ran = state.run_facts.ran.iter_mut();
                ran.for_each(|ran| ran.code_same = false);
            }
            // Still running in the background: no result to judge yet.
            let job = outcome
                .meta
                .as_ref()
                .and_then(|meta| meta.get("job"))
                .and_then(|job| job.as_str());
            if let Some(job) = job {
                state
                    .job_marks
                    .insert(job.to_string(), state.file_mutations);
            }
            match call.name.as_str() {
                "bash" => {
                    if let Some(command) = call.arguments.get("command").and_then(|c| c.as_str()) {
                        state.run_facts.commands.push(command.to_string());
                        if job.is_none() {
                            state.run_facts.ran.push(review::RanCommand {
                                command: command.to_string(),
                                ok: !outcome.is_error,
                                current: true,
                                code_same: !beside_a_write(),
                                wrote_code: call_changed_code(call, outcome),
                            });
                        }
                        if job.is_none() && review::is_verification_command(command) {
                            state.passing_check_since_mutation = review::verification_passed(
                                command,
                                &outcome.content,
                                outcome.is_error,
                            ) && !beside_a_write();
                        }
                    }
                }
                "verify" => {
                    state.run_facts.verify_ran = true;
                    state.run_facts.verify_passed = Some(!outcome.is_error);
                    state.run_facts.ran.push(review::RanCommand {
                        command: "the project's verify command".into(),
                        ok: !outcome.is_error,
                        current: true,
                        code_same: true,
                        wrote_code: false,
                    });
                }
                _ => {}
            }
        }
        if let (true, Some(before)) = (delegate_ran, diff_before.as_deref()) {
            let after = self.raw_review_diff().await;
            let mut changed = review::newly_changed_paths(before, &after);
            if let Some(head) = head_before.as_deref() {
                changed.extend(committed_paths_since(&self.config.working_dir, head).await);
            }
            if !changed.is_empty() {
                state.closing.changed();
                state.lessons.changed();
            }
            for path in changed {
                if !state.delegated_files.contains(&path) {
                    state.delegated_files.push(path);
                }
            }
        }
        let mut outcomes: Vec<ToolOutcome> =
            dispatched.into_iter().map(|(outcome, _)| outcome).collect();
        if self.config.stuck_check {
            // The first turn after a compaction (see `turns_since_compaction`).
            if state.turns_since_compaction == 0 && state.turns > 1 {
                state.watch.compacted();
            }
            let seen = tool_calls.iter().zip(&outcomes);
            let seen = seen.map(|(call, out)| (call, out, kind_of(session_id, call, out)));
            state.stuck = state.watch.turn(seen);
        }
        // Plan upkeep guard: a turn that only edited the plan did no work.
        // After a short streak of them the plan result says so, a bounded
        // number of times per run. Not in the plan phase, where writing the
        // plan is the work.
        if self.config.phase() != Phase::Plan
            && !tool_calls.is_empty()
            && tool_calls.iter().all(|call| call.name == "plan")
        {
            state.plan_only_turns += 1;
            if state.plan_only_turns >= PLAN_ONLY_TURNS_BEFORE_NUDGE
                && state.plan_nudges < MAX_PLAN_NUDGES
            {
                if let Some(last) = outcomes.last_mut() {
                    last.content.push_str(PLAN_CHURN_NUDGE);
                    state.plan_nudges += 1;
                }
            }
        } else {
            state.plan_only_turns = 0;
        }
        state.last_dispatch_ended_with_passing_verify = tool_calls
            .last()
            .map(|c| c.name == "verify")
            .unwrap_or(false)
            && outcomes.last().map(|o| !o.is_error).unwrap_or(false);

        for (call, outcome) in tool_calls.iter().zip(&outcomes) {
            if let Some(timing) = tool_timing_of(state.turns, call, outcome) {
                state.tool_timings.push(timing);
            }
            tracing::info!(
                tool = %call.name,
                error = outcome.is_error,
                result_bytes = outcome.content.len(),
                "tool done"
            );
            if let Some(ids) = outcome
                .meta
                .as_ref()
                .and_then(|m| m.get("memory_hits"))
                .and_then(|v| v.as_array())
            {
                state
                    .memory_hits
                    .extend(ids.iter().filter_map(|i| i.as_str().map(String::from)));
            }
            // Delegated spend (Phase 5c A2): usage spent behind a tool's
            // interface (a `delegate` or `explore` child) joins the run
            // totals, the event log and the USD spend, but NOT this run's
            // token cap: each child is bounded by its own budget and turn
            // cap, and a child's spend must never stop the lead before it
            // reads that child's result (a paused partner's check-in).
            if let Some(usage) = outcome.usage {
                // The child priced its own turns at its own models; only a
                // tool that reports no spend is charged at this turn's model.
                let meta = outcome.meta.as_ref();
                let child_spend = meta
                    .and_then(|m| m.get("delegated_spend_usd"))
                    .and_then(|v| v.as_f64());
                state.spend_usd += match child_spend {
                    Some(usd) if usd.is_finite() && usd >= 0.0 => usd,
                    _ => self.turn_cost_usd(model, &usage),
                };
                add_usage(&mut state.total, &usage);
            }
            if plan_only {
                self.save_result(session_id, call, outcome).await?;
            }
            state
                .transcript
                .push(Message::tool_result(call.id.clone(), outcome));
            state.tool_calls_executed += 1;
        }
        self.steer_toward_delegation(session_id, tool_calls, &outcomes, state)
            .await?;
        Ok(())
    }

    /// Tells [`lessons`] of a call that came to its end.
    fn count_mistakes(
        &self,
        call: &ToolCall,
        outcome: &ToolOutcome,
        ran: bool,
        state: &mut RunLoopState,
    ) {
        let changed = ran && call_changed_files(call, outcome);
        let goes_on = outcome
            .meta
            .as_ref()
            .is_some_and(|m| m.get("job").is_some());
        let command = call.arguments.get("command").and_then(|c| c.as_str());
        let command = command.filter(|_| call.name == "bash" && !goes_on);
        if changed && !command.is_some_and(lessons::only_tests) {
            state.lessons.changed();
        }
        if let Some(command) = command {
            let text = &outcome.content;
            state.lessons.saw(command, text, outcome.is_error, ran);
        }
    }

    /// Asks the user whether the fix of a mistake that comes back is saved for
    /// the next chats. Each yes is for one lesson, whatever the run may do.
    async fn offer_lesson(&self, state: &mut RunLoopState) {
        let asks = self.config.lessons.as_ref().is_some_and(|l| l.ask)
            && self.config.phase() != Phase::Plan
            && state.stop_label == "end_turn";
        let Some(approver) = self.config.approver.as_ref().filter(|_| asks) else {
            return;
        };
        let Some(offer) = state.lessons.offer() else {
            return;
        };
        let call = ToolCall {
            id: format!("lesson-{}", uuid::Uuid::new_v4()),
            name: lessons::ASK.into(),
            arguments: offer.arguments(),
        };
        let _ = crate::take_approval_denial();
        let yes = approver(&crate::ApprovalAsk {
            call: &call,
            agent: None,
            // It steers the chats to come as `AGENTS.md` does, so a client puts
            // it before a person as it does such a change.
            instructions: Some(&offer.as_write()),
        });
        let answer = match (yes, crate::take_approval_denial()) {
            (true, _) => lessons::Answer::Yes,
            (false, Some(crate::ApprovalDenial::NotShown)) => return,
            (false, Some(crate::ApprovalDenial::TimedOut)) => lessons::Answer::None,
            (false, _) => {
                // A run that is stopped says no to everything that waits, and
                // ends here. That is no answer.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                match self.steer_pending() {
                    true => lessons::Answer::None,
                    false => lessons::Answer::No,
                }
            }
        };
        if let Err(error) = state.lessons.answer(&offer, answer) {
            tracing::warn!(%error, "the lesson was not saved");
        }
    }

    /// Saves what a call came to, with what a child of it spent.
    async fn save_result(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        outcome: &ToolOutcome,
    ) -> Result<()> {
        let result = SessionEvent::ToolResult {
            call_id: call.id.clone(),
            outcome: outcome.clone(),
        };
        let Some(usage) = outcome.usage else {
            return self.store.append(session_id, &result).await;
        };
        let child_model = outcome
            .meta
            .as_ref()
            .and_then(|m| m.get("delegated_model"))
            .and_then(|v| v.as_str())
            .filter(|m| !m.is_empty());
        let model = match child_model {
            Some(child) => format!("subagent ({}: {child})", call.name),
            None => format!("subagent ({})", call.name),
        };
        let spent = SessionEvent::Usage { model, usage };
        self.store.append_batch(session_id, &[spent, result]).await
    }

    /// Gives the calls that a crash or a stop cut off a result, so the model
    /// hears of them ([`results_of_cut_off_calls`]). Only for a session with
    /// no run in it, and never for what a rewind took back.
    async fn settle_cut_off_calls(
        &self,
        session_id: SessionId,
        events: &mut Vec<SessionEvent>,
    ) -> Result<()> {
        let kept = match self.config.resume_from_event {
            None => 0,
            Some(_) => self
                .config
                .resume_skip_end
                .map_or(usize::MAX, |end| end as usize),
        };
        let cut_off = results_of_cut_off_calls(events.get(kept..).unwrap_or_default());
        if !cut_off.is_empty() {
            self.store.append_batch(session_id, &cut_off).await?;
            events.extend(cut_off);
        }
        Ok(())
    }

    /// `[pair] policy = "auto"`: once per run, when this turn's tool output
    /// shows enough independent units, append one user message suggesting a
    /// parallel `delegate` batch. Silent outside pair mode (no policy, or no
    /// `delegate` tool), after the lead has already delegated, and after the
    /// first steer.
    async fn steer_toward_delegation(
        &self,
        session_id: SessionId,
        tool_calls: &[ToolCall],
        outcomes: &[ToolOutcome],
        state: &mut RunLoopState,
    ) -> Result<()> {
        let Some(policy) = self.config.delegation_policy.as_ref() else {
            return Ok(());
        };
        if state.delegation_steered || state.delegated_work || self.tools.get("delegate").is_none()
        {
            return Ok(());
        }
        let observations: Vec<crate::delegation::Observation<'_>> = tool_calls
            .iter()
            .zip(outcomes)
            .map(|(call, outcome)| crate::delegation::Observation {
                tool: call.name.as_str(),
                command: call.arguments.get("command").and_then(|c| c.as_str()),
                output: outcome.content.as_str(),
            })
            .collect();
        let signals = crate::delegation::extract_signals(&observations);
        // Spec-aware routing: which of the candidate files carry contracts.
        let contracts = if signals.units() > 0 && signals.units() >= policy.min_units {
            let tokens = crate::delegation::path_tokens(&signals.failing_units.join("\n"));
            self.scan_contract_files(tokens).await
        } else {
            Vec::new()
        };
        let Some(text) =
            crate::delegation::steer_message(&signals, policy.min_units, &policy.agent, &contracts)
        else {
            return Ok(());
        };
        state.delegation_steered = true;
        tracing::info!(
            units = signals.units(),
            "delegation policy: steering the lead toward a batch"
        );
        let message = Message::user(text);
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: message.clone(),
                },
            )
            .await?;
        state.transcript.push(message);
        Ok(())
    }

    /// Finalize phase (post-loop): the success signal for the memories this
    /// run surfaced, the terminal trace record with the stop label, and the
    /// run summary.
    async fn finalize_run(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<RunSummary> {
        // Waited for: a process that ends next would cut it short.
        crate::screen::end(session_id).await;
        self.count_background_spend(session_id, state);
        // Phase 13 self-improving memory: a completed run is a success
        // signal for every memory it surfaced. (Failures currently go
        // unrecorded — an errored run returns Err before this point.)
        if !state.memory_hits.is_empty() {
            if let Some(root) = &self.config.memory_root {
                if let Ok(store) =
                    crate::memory::MemoryStore::for_workspace(root, &self.config.working_dir)
                {
                    store.record_outcome(&state.memory_hits, true);
                }
            }
        }

        self.tell_changes(session_id, state).await;
        self.settle_goal(session_id, state).await;

        // Terminal trace record: the run's stop label lands in the log
        // (replay/audit material — the minimal-trace-record contract).
        let _ = self
            .store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: String::new(),
                    model: String::new(),
                    prompt_hash: None,
                    latency_ms: None,
                    cost_usd: None,
                    usage: None,
                    verifier: None,
                    failure_label: Some(state.stop_label.to_string()),
                    tool_timings: std::mem::take(&mut state.tool_timings),
                },
            )
            .await;
        Ok(RunSummary {
            session_id,
            answer: std::mem::take(&mut state.answer),
            turns: state.turns,
            tool_calls: state.tool_calls_executed,
            usage: std::mem::take(&mut state.total),
            models_used: std::mem::take(&mut state.models_used),
            stop_label: state.stop_label,
            goal: state.goal_end.take(),
        })
    }

    /// Appends what the run changed on disk. For people alone: a failure
    /// costs the run nothing.
    async fn tell_changes(&self, session_id: SessionId, state: &RunLoopState) {
        let Some(start) = state.log_start else { return };
        if state.tool_calls_executed == 0 || self.config.subagent_depth > 0 {
            return;
        }
        let Ok(mut events) = self.store.load(session_id).await else {
            return;
        };
        let start = usize::try_from(start)
            .unwrap_or(usize::MAX)
            .min(events.len());
        events.drain(..start);
        events.retain(|event| matches!(event, SessionEvent::Checkpoint { .. }));
        if events.is_empty() {
            return;
        }
        let (dir, secrets) = (self.config.working_dir.clone(), self.config.secrets.clone());
        let look = fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
            crate::turn_changes::of_run(&events, &dir, &secrets)
        });
        match look.await {
            Ok(files) if !files.is_empty() => {
                let event = SessionEvent::Changes { files };
                if let Err(error) = self.store.append(session_id, &event).await {
                    tracing::warn!(session = %session_id, %error, "the turn's changes are not kept");
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(session = %session_id, %error, "no diff of the turn"),
        }
    }

    /// Output-token cap for a turn on `model`: the config override when
    /// set, else the model's own limit from the injected
    /// [`OutputLimitLookup`](crate::OutputLimitLookup), else
    /// [`DEFAULT_MAX_OUTPUT_TOKENS`]. A zero from either source is ignored
    /// (providers reject a zero cap).
    pub(crate) fn output_cap(&self, model: &str) -> u32 {
        self.config
            .max_output_tokens
            .filter(|cap| *cap > 0)
            .or_else(|| {
                self.config
                    .output_limit_lookup
                    .as_ref()
                    .and_then(|lookup| lookup(model))
                    .filter(|cap| *cap > 0)
            })
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
    }

    /// `max_tokens` for a request beside the turns that wants a short answer
    /// of `answer` tokens. A model that always thinks counts its thinking
    /// against the same limit, and with no room for it the answer comes back
    /// empty or cut off, without an error. The prompt is what keeps the
    /// answer short.
    pub(crate) fn answer_room(&self, model: &str, answer: u32) -> u32 {
        (answer + THINKING_ROOM_TOKENS).min(self.output_cap(model))
    }

    /// Cost of one turn in USD from provider-reported usage and the injected
    /// [`PriceLookup`](crate::PriceLookup). No lookup or unknown model → $0
    /// (warned once per run from the caller's perspective is the CLI's job;
    /// here it is silent to avoid log spam).
    pub(crate) fn turn_cost_usd(&self, model: &str, usage: &Usage) -> f64 {
        let Some(lookup) = self.config.price_lookup.as_ref() else {
            return 0.0;
        };
        lookup(model).map_or(0.0, |price| crate::usage_cost_usd(price, usage))
    }

    /// [`Self::assemble_system`], for a working dir that may not answer: it
    /// reads the project's instruction files.
    ///
    /// `begins`: the chat keeps what it reads now (see [`crate::first_read`]).
    async fn system_prompt(
        &self,
        session: SessionId,
        begins: bool,
        tools: &[ToolSpec],
    ) -> Result<String> {
        let (engine, tools) = (self.clone(), tools.to_vec());
        fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
            engine.assemble_system(Some(session), begins, &tools)
        })
        .await
        .map_err(|stalled| Error::Other(stalled.into()))
    }

    /// The task behind a typed `/<name>`: a project command
    /// (`.claude/commands/<name>.md`) first, then a skill. `None` for any
    /// other task, and when the files do not answer.
    async fn expand_command(&self, task: &str) -> Option<String> {
        // Teumi's own commands that reach the engine as typed.
        let own = plan_review::is_command(task) || teumi_types::goal::parse_command(task).is_some();
        if own || !task.trim_start().starts_with('/') {
            return None;
        }
        let (dir, task) = (self.config.working_dir.clone(), task.to_string());
        let skills = self.config.skills.clone();
        let tools = Arc::clone(&self.tools);
        fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
            // Written for another agent, it may name what is called something
            // else here. A skill's note stands inside its block.
            let command = context::expand_project_command(&dir, skills.home(), &task);
            let command = command.map(|text| {
                let note = other_agents::note(&text, &tools);
                text + &note
            });
            let note = |text: &str| other_agents::note(text, &tools);
            command.or_else(|| skills.expand_command(&dir, &task, note))
        })
        .await
        .ok()
        .flatten()
    }

    /// System prompt for the whole run: `config.system` if the caller set one,
    /// otherwise the budgeted default from [`context::build_system_prompt`].
    /// AGENTS.md/CLAUDE.md memory from the working directory is appended in
    /// both cases, and — when `config.memory_root` is set (Phase-1a lead
    /// amendment) — the workspace's user-memory section on top of it
    /// ([`context::with_user_memory`]). Stable prefix: assembled once, reused
    /// across turns, and of the memories the same text in every run of a chat
    /// ([`crate::first_read`]); an empty/missing memory contributes nothing,
    /// so the prompt is byte-identical to the memory-less assembly then.
    pub(crate) fn assemble_system(
        &self,
        session: Option<SessionId>,
        begins: bool,
        tools: &[ToolSpec],
    ) -> String {
        self.system_sections(session, begins, tools)
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    /// [`Self::assemble_system`] in its parts, in order, each with a label
    /// for `/context`; a part that is not there is empty.
    pub(crate) fn system_sections(
        &self,
        session: Option<SessionId>,
        begins: bool,
        tools: &[ToolSpec],
    ) -> Vec<(&'static str, String)> {
        let config = &self.config;
        let told = crate::first_read::of(session, begins, config);
        let dir = &config.working_dir;
        let mut out = vec![(
            "Teumi's instructions",
            if config.system.is_empty() {
                context::build_system_prompt(tools, "")
            } else {
                config.system.clone()
            },
        )];
        let titled = |title: &str, text: &str| match text.trim() {
            "" => String::new(),
            text => format!("\n\n{title}{text}"),
        };
        out.push(("agent role", titled("## Your role\n", &config.role_prompt)));
        let style = config.style.as_ref().map(|style| style.section());
        out.push((
            "output style",
            style.map_or_else(String::new, |section| format!("\n\n{section}")),
        ));
        out.push(("AGENTS.md or CLAUDE.md", told.instructions.clone()));
        // Other agents' rule files (.cursor/rules, copilot, GEMINI.md,
        // .windsurfrules): text only, capped, empty when none exist (V1).
        out.push(("other rule files", context::project_rules_section(dir)));
        // Skills index (Phase 4): names + descriptions only; the model loads
        // a body via the `skill` tool when it wants the workflow.
        out.push((
            "skills list",
            match config.skills.index(dir) {
                index if index.is_empty() => String::new(),
                index => format!(
                    "\n\n## Skills\n{index}\nCall the `skill` tool to load full instructions before following one."
                ),
            },
        ));
        // Their names only: which run, and which are missing, so that the
        // model says so and does not look for another way to them.
        let servers = match tools.iter().any(|spec| spec.name == "tool_search") {
            true => self.tools.mcp().servers(),
            false => Vec::new(),
        };
        out.push((
            "MCP servers",
            other_agents::servers_section(&servers, |server| {
                let mine = |spec: &ToolSpec| crate::mcp_set::is_of(&spec.name, server);
                tools.iter().any(mine)
            }),
        ));
        out.push(("names of secrets", config.secrets.section()));
        // Subagents (first-class delegation): the named agents `delegate`
        // can start, with their one-line descriptions, so the model can
        // pick one. Only when the tool is registered.
        out.push((
            "agents list",
            match self.tools.get("delegate") {
                Some(_) => context::agents_section(&config.personas),
                None => String::new(),
            },
        ));
        out.push(("remembered about this project", told.project.clone()));
        out.push(("remembered about you", told.global.clone()));
        out
    }

    /// Resolve (provider, model) for a selector choice, falling back to the
    /// configured defaults when the selector names an unregistered provider.
    /// Auth-class provider failure: the request never reached the model
    /// (dead token, revoked grant, bad key), so retrying on another
    /// provider cannot duplicate streamed output. Message-shape based —
    /// providers format status + provider error bodies into `message`.
    fn is_auth_failure(error: &Error) -> bool {
        match error {
            Error::Provider { message, .. } => {
                if has_http_status_prefix(message, "401") || has_http_status_prefix(message, "403")
                {
                    return true;
                }
                let m = message.to_ascii_lowercase();
                [
                    "unauthorized",
                    "revoked",
                    "invalid_grant",
                    "authentication_error",
                    "invalid api key",
                    "invalid_api_key",
                ]
                .iter()
                .any(|needle| m.contains(needle))
            }
            _ => false,
        }
    }

    /// The provider refused the request because the prompt is too long. By
    /// the wording, like [`Self::is_auth_failure`]: every provider words it
    /// its own way.
    fn is_prompt_too_long(error: &Error) -> bool {
        let Error::Provider { message, .. } = error else {
            return false;
        };
        let m = message.to_ascii_lowercase();
        [
            "prompt is too long",
            "input is too long",
            "long context",
            "maximum context length",
            "context_length_exceeded",
            "exceeds the context window",
            "exceeds the maximum number of tokens",
        ]
        .iter()
        .any(|needle| m.contains(needle))
    }

    /// The first same-tier fallback candidate on a different, registered
    /// provider — only when `failed_model` is a tier's primary and the
    /// error is auth-class.
    fn tier_fallback_after_auth_failure(
        &self,
        failed_model: &str,
        failed: &Arc<dyn ModelProvider>,
        error: &Error,
    ) -> Option<ModelChoice> {
        if !Self::is_auth_failure(error) {
            return None;
        }
        // A refused key of a model somebody picked is an error to show, never a
        // reason to answer with another one.
        if self.config.live.model().is_some() {
            return None;
        }
        let fallbacks = self.config.tier_fallbacks.as_ref()?;
        let tier_list = if fallbacks
            .cheap
            .first()
            .is_some_and(|(m, _)| m == failed_model)
        {
            ("cheap", &fallbacks.cheap)
        } else if fallbacks
            .strong
            .first()
            .is_some_and(|(m, _)| m == failed_model)
        {
            ("strong", &fallbacks.strong)
        } else {
            return None;
        };
        tier_list
            .1
            .iter()
            .skip(1)
            // Compared by instance: `id()` names the wire format, which Google,
            // Z.ai and others share.
            .find(|(_, provider)| {
                self.providers
                    .get(provider)
                    .is_some_and(|candidate| !Arc::ptr_eq(candidate, failed))
            })
            .map(|(model, provider)| ModelChoice {
                model: model.clone(),
                provider: provider.clone(),
                reason: format!(
                    "tier fallback ({}): {failed_model} failed auth on {}",
                    tier_list.0,
                    failed.id()
                ),
                confident: true,
                context_window: None,
            })
    }

    /// Resolve a configured model role (H7c) onto `base` (a selector choice
    /// whose provider is kept): the role's model id swapped in, resolved
    /// through [`Self::resolve_provider`] exactly like the escalation and
    /// reviewer turns. `None` (with one warning) when the id does not resolve
    /// to itself, so the caller keeps today's routing.
    pub(crate) fn role_choice(
        &self,
        base: crate::ModelChoice,
        model: &str,
        role: &str,
    ) -> Option<crate::ModelChoice> {
        // The provider that serves the role's model (explicit `provider::`,
        // then the catalog lookup, then the router's provider).
        let (provider, wire_model) = self.resolve_model_ref(model, &base.provider)?;
        let mut choice = base;
        choice.provider = provider;
        choice.model = wire_model.clone();
        choice.reason = format!("role {role}: {model}");
        choice.confident = true;
        // The role's model has its own window, which the router's choice
        // does not know: leave it unset so the global cap applies.
        choice.context_window = None;
        match self.resolve_provider(&choice) {
            Ok((_, resolved)) if resolved == wire_model => Some(choice),
            _ => {
                tracing::warn!(
                    role,
                    model,
                    "model role did not resolve; falling back to default routing"
                );
                None
            }
        }
    }

    /// The provider serving a model id named by a config setting: the
    /// `provider_lookup` answer only when that provider is registered in
    /// `self.providers`, otherwise `fallback_provider` (the selector's
    /// provider for the turn, as before the lookup existed).
    fn resolve_model_provider(&self, model: &str, fallback_provider: &str) -> String {
        let looked_up = self
            .config
            .provider_lookup
            .as_ref()
            .and_then(|lookup| lookup(model));
        match looked_up {
            Some(provider) if self.providers.contains_key(&provider) => provider,
            Some(provider) => {
                tracing::debug!(
                    model,
                    provider = %provider,
                    "catalog provider is not registered; keeping the turn's provider"
                );
                fallback_provider.to_string()
            }
            None => fallback_provider.to_string(),
        }
    }

    /// Resolve a config model string to `(provider, wire model)`. An explicit
    /// `provider::model` wins when that provider is registered; an
    /// unregistered one is warned about once and the model part resolves as
    /// a bare id. `None` for an unparsable string (warned once): the caller
    /// treats the setting as unresolved.
    pub(crate) fn resolve_model_ref(
        &self,
        spec: &str,
        fallback_provider: &str,
    ) -> Option<(String, String)> {
        let model = match parse_model_ref(spec) {
            Ok(ModelRef::Explicit { provider, model }) if self.providers.contains_key(provider) => {
                return Some((provider.to_string(), model.to_string()));
            }
            Ok(ModelRef::Explicit { provider, model }) => {
                warn_once(
                    format!("unregistered:{spec}"),
                    format!(
                        "model `{spec}` names provider `{provider}`, which is not registered; using the routed provider"
                    ),
                );
                model
            }
            Ok(ModelRef::Bare(model)) => model,
            Err(why) => {
                warn_once(
                    format!("invalid:{spec}"),
                    format!("invalid model setting: {why}"),
                );
                return None;
            }
        };
        Some((
            self.resolve_model_provider(model, fallback_provider),
            model.to_string(),
        ))
    }

    /// Apply a role to a routed `choice` unless the selector is a pin (H7c
    /// precedence: pin > role > router). Returns `choice` unchanged when the
    /// role is unset or does not resolve.
    pub(crate) fn with_role(
        &self,
        choice: crate::ModelChoice,
        role_model: Option<&str>,
        role: &str,
    ) -> crate::ModelChoice {
        match role_model {
            Some(model) if !self.selector.pinned() => self
                .role_choice(choice.clone(), model, role)
                .unwrap_or(choice),
            _ => choice,
        }
    }

    /// The `(model, provider)` the next turn starts on, for the status
    /// surface: what the selector is fixed to, or the plan role in the plan
    /// phase, after the same provider resolution a turn applies. `None` when
    /// the router chooses turn by turn. Computed, never stored: a stored
    /// label drifts from where requests go.
    pub fn next_model(&self) -> Option<(String, String)> {
        let fixed = self.selector.fixed().map(|(model, provider)| ModelChoice {
            model,
            provider,
            reason: String::new(),
            confident: true,
            context_window: None,
        });
        let base = fixed.clone().unwrap_or_else(|| ModelChoice {
            model: self.config.default_model.clone(),
            provider: self.config.default_provider.clone(),
            reason: String::new(),
            confident: true,
            context_window: None,
        });
        let choice = match self.plan_role().filter(|_| !self.selector.pinned()) {
            Some(role) => self.role_choice(base, role, "plan").or(fixed)?,
            None => fixed?,
        };
        if !self.providers.contains_key(&choice.provider)
            && self.providers.contains_key(&self.config.default_provider)
        {
            return Some((
                self.config.default_model.clone(),
                self.config.default_provider.clone(),
            ));
        }
        Some((choice.model, choice.provider))
    }

    /// The `plan` role, live only while the run phase is `plan`.
    fn plan_role(&self) -> Option<&str> {
        if self.config.phase() == Phase::Plan {
            self.config.roles.plan.as_deref()
        } else {
            None
        }
    }

    /// The `critic` role as a reviewer (H7c): one review round on the role's
    /// model when no explicit `reviewer` is configured. Unresolvable = `None`
    /// (today's behaviour: no reviewer).
    pub(crate) fn critic_reviewer(&self, task: &str) -> Option<crate::ReviewerConfig> {
        let model = self.config.roles.critic.clone()?;
        let base = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens: estimate_tokens(task),
            budget_remaining_usd: None,
        });
        self.role_choice(base, &model, "critic")?;
        Some(crate::ReviewerConfig {
            model,
            max_rounds: 1,
        })
    }

    pub(crate) fn resolve_provider(
        &self,
        choice: &ModelChoice,
    ) -> Result<(Arc<dyn ModelProvider>, String)> {
        if let Some(provider) = self.providers.get(&choice.provider) {
            return Ok((provider.clone(), choice.model.clone()));
        }
        if let Some(provider) = self.providers.get(&self.config.default_provider) {
            tracing::debug!(
                requested = %choice.provider,
                fallback = %self.config.default_provider,
                "selector chose an unregistered provider; using default"
            );
            return Ok((provider.clone(), self.config.default_model.clone()));
        }
        // Reached from a `/model` (or persona) pick whose provider has no
        // key or sign-in on this machine: say so in the user's terms and
        // name the way out, not the engine's internals.
        Err(Error::Config(
            format!("{} is not set up (no API key or sign-in)", choice.provider),
            format!(
                "add one with /auth {}, or pick another model with /model",
                choice.provider
            ),
        ))
    }

    /// Execute one tool call through the registry, converting hard failures
    /// (unknown tool, tool crash) into error outcomes so the model can react
    /// instead of the run dying. Gated tools ([`is_gated`]) pass the
    /// approval gate first (A1): anything short of `ApproveAll` blocks the
    /// execution and hands the model an error outcome it can adapt to.
    /// Build the pre-mutation `Checkpoint` event for a tool call (C1): only
    /// `write`/`edit` are checkpointed here (`bash` and merges record theirs
    /// when they end, see [`Self::record_prior_files`]). `event_index` is the log position the following
    /// `ToolResult` will occupy, computed from a fresh store load so the
    /// count stays correct across compactions and resumes.
    async fn checkpoint_for(
        &self,
        session_id: SessionId,
        call: &ToolCall,
    ) -> Result<Option<SessionEvent>> {
        if !matches!(call.name.as_str(), "write" | "edit" | "edit_lines") {
            return Ok(None);
        }
        let Some(path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(None);
        };
        self.checkpoint_event(session_id, path).await
    }

    /// The pre-mutation snapshot of one path, or `None` when it resolves
    /// outside the working dir.
    async fn checkpoint_event(
        &self,
        session_id: SessionId,
        path: &str,
    ) -> Result<Option<SessionEvent>> {
        // Only paths that resolve inside the working dir are checkpointed
        // (A3): anything else records nothing.
        let (dir, raw) = (self.config.working_dir.clone(), path.to_string());
        let prior = fsguard::run(&dir.join(path), fsguard::CHECK_LIMIT, move || {
            resolve_inside(&dir, &raw).map(|resolved| prior_state(&resolved))
        })
        .await
        .map_err(|stalled| Error::Other(stalled.into()))?;
        let Some(prior) = prior else {
            tracing::warn!(path = %path, "checkpoint skipped: path resolves outside the working dir");
            return Ok(None);
        };
        let (prior_content_b64, uncaptured) = match prior {
            PriorState::Absent => (None, false),
            PriorState::Captured(encoded) => (Some(encoded), false),
            PriorState::Uncaptured => (None, true),
        };
        // event_count, not load: this runs per mutating tool call, and a
        // full log parse per call compounds over a write-heavy run (2026-11-12
        // audit perf fix).
        let event_index = self.store.event_count(session_id).await? + 1;
        Ok(Some(SessionEvent::Checkpoint {
            path: path.to_string(),
            prior_content_b64,
            event_index,
            uncaptured,
        }))
    }

    /// Record the pre-mutation checkpoint for an allowed call (A3). Called
    /// from `execute_tool` only after the deny and approval gates pass, so a
    /// refused call records nothing. A tool that finds its own file set
    /// (`replace`) gets one checkpoint per file it will rewrite.
    ///
    /// Serialized process-wide: the checkpoint's `event_index` is the log
    /// length plus one, so two calls running in parallel (different files in
    /// one turn) must not read the length before the other has appended.
    async fn record_checkpoint(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
    ) -> Result<()> {
        // Ask for the file once before taking the lock: a drive that does not
        // answer must not hold up every other session's checkpoints.
        if let ("write" | "edit" | "edit_lines", Some(path)) = (
            call.name.as_str(),
            call.arguments.get("path").and_then(|v| v.as_str()),
        ) {
            let file = self.config.working_dir.join(path);
            let asked = file.clone();
            fsguard::run(&file, fsguard::CHECK_LIMIT, move || {
                let _ = std::fs::symlink_metadata(asked);
            })
            .await
            .map_err(|stalled| Error::Other(stalled.into()))?;
        }
        let _guard = CHECKPOINT_LOCK.lock().await;
        if call.name == "replace" {
            let paths = match self.tools.get("replace") {
                Some(tool) => tool.checkpoint_paths(&call.arguments, ctx).await,
                None => None,
            };
            for path in paths.unwrap_or_default() {
                if let Some(checkpoint) = self.checkpoint_event(session_id, &path).await? {
                    self.keep_checkpoint(session_id, &checkpoint).await?;
                }
            }
            return Ok(());
        }
        if let Some(checkpoint) = self.checkpoint_for(session_id, call).await? {
            self.keep_checkpoint(session_id, &checkpoint).await?;
        }
        Ok(())
    }

    /// Append a checkpoint, and show it to whoever follows them.
    async fn keep_checkpoint(&self, session_id: SessionId, event: &SessionEvent) -> Result<()> {
        self.store.append(session_id, event).await?;
        if let Some(sink) = self.config.on_checkpoint.as_ref() {
            sink(event);
        }
        Ok(())
    }

    /// Record what files held before a step that is already done: a shell
    /// command or a merge, whose files are known only afterwards. All of
    /// them carry the log position of the step's `ToolResult`, so `teumi
    /// rewind` puts them back together. Best effort: a file outside the
    /// working dir is left out, one whose content is not known is recorded
    /// as such.
    pub async fn record_prior_files(
        &self,
        session_id: SessionId,
        files: Vec<PriorFile>,
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        // Paths are resolved before the lock is taken: see
        // `record_checkpoint`.
        let dir = self.config.working_dir.clone();
        let events =
            fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
                prior_events(&dir, files)
            })
            .await
            .map_err(|stalled| Error::Other(stalled.into()))??;
        let _guard = CHECKPOINT_LOCK.lock().await;
        let event_index = self.store.event_count(session_id).await? + events.len() as u64;
        for (path, prior_content_b64, uncaptured) in events {
            let event = SessionEvent::Checkpoint {
                path,
                prior_content_b64,
                event_index,
                uncaptured,
            };
            self.keep_checkpoint(session_id, &event).await?;
        }
        Ok(())
    }

    /// Benchmark hook for `teumi bench tools`: records the checkpoint an
    /// `edit` of `path` would, through the same code path.
    #[doc(hidden)]
    pub async fn bench_checkpoint(&self, session_id: SessionId, path: &str) -> Result<()> {
        let call = ToolCall {
            id: "bench".into(),
            name: "edit".into(),
            arguments: serde_json::json!({ "path": path }),
        };
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: None,
            session_id: Some(session_id),
        };
        self.record_checkpoint(session_id, &call, &ctx).await
    }

    /// Observe-only `session_start` hook, run once per run before the first
    /// route. A no-op unless configured; never fails the run.
    async fn run_session_start_hook(&self, session_id: SessionId) {
        if let Some(cmd) = self.config.hooks.session_start.as_deref() {
            hooks::run_session_start_hook(
                cmd,
                &session_id.to_string(),
                &self.config.working_dir.display().to_string(),
            )
            .await;
        }
    }

    /// Observe-only `turn_end` hook, run once per model turn after its tools
    /// are dispatched (or after the provider turn when it requested none). A
    /// no-op unless configured; never fails the run and holds no lock.
    async fn run_turn_end_hook(
        &self,
        session_id: SessionId,
        turn: u32,
        model: &str,
        usage: Usage,
        tool_calls: usize,
    ) {
        if let Some(cmd) = self.config.hooks.turn_end.as_deref() {
            let session = session_id.to_string();
            let working = self.config.working_dir.display().to_string();
            hooks::run_turn_end_hook(
                cmd,
                hooks::TurnEndFacts {
                    session_id: &session,
                    working_dir: &working,
                    turn,
                    model,
                    tool_calls: u32::try_from(tool_calls).unwrap_or(u32::MAX),
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                },
            )
            .await;
        }
    }

    /// Dispatch one tool call through the hook pipeline (H1): a `pre_tool`
    /// hook may veto the call (its stderr tail becomes the model-visible
    /// error, fail-closed on hook infrastructure errors), then the tool
    /// executes (which includes the approval gate), then `post_tool`
    /// observes — its failures are logged, never blocking. Note: hooks run
    /// *before* the approval gate inside the tool execution; a vetoed call
    /// never reaches it.
    async fn execute_tool_with_hooks(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        user_typed: bool,
    ) -> Result<(ToolOutcome, bool)> {
        let hook_envs = |exit: Option<u8>| {
            let mut envs: Vec<(String, String)> = vec![
                ("TEUMI_TOOL_NAME".to_string(), call.name.clone()),
                (
                    "TEUMI_TOOL_ARGS".to_string(),
                    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string()),
                ),
                ("TEUMI_SESSION_ID".to_string(), session_id.to_string()),
            ];
            if let Some(code) = exit {
                envs.push(("TEUMI_TOOL_EXIT_CODE".to_string(), code.to_string()));
            }
            envs
        };

        // The user's own `!command` is theirs to judge.
        if !user_typed {
            let (dir, home) = (&self.config.working_dir, self.config.skills.home());
            if let Some(rule) = crate::rules::refuse(session_id, call, dir, home) {
                return Ok((ToolOutcome::err(rule), false));
            }
        }

        let mut hook_time = std::time::Duration::ZERO;
        if let Some(pre) = self.config.hooks.pre_tool.clone() {
            let hook_started = std::time::Instant::now();
            let outcome = hooks::run_hook(&pre, &hook_envs(None), hooks::HOOK_TIMEOUT).await?;
            hook_time += hook_started.elapsed();
            if outcome.blocked {
                return Ok((
                    ToolOutcome::err(format!("blocked by pre_tool hook: {}", outcome.message)),
                    false,
                ));
            }
        }

        // An empty provider id cannot pair start and completion, so it is
        // reported as `None` and consumers fall back to name pairing.
        let call_id = (!call.id.is_empty()).then(|| call.id.clone());
        if let Some(sink) = self.config.on_tool_event.as_ref() {
            sink(ToolActivity::Start {
                name: call.name.clone(),
                call_id: call_id.clone(),
                arguments: Some(call.arguments.clone()),
            });
        }
        let work = self.execute_tool(session_id, call, ctx, user_typed);
        let (mut executed, ran) = crate::live_output::within(&call.id, work).await;
        // Hook time is harness time too (it already ran or will run below).
        add_wall(&mut executed, hook_time);
        if let Some(sink) = self.config.on_tool_event.as_ref() {
            sink(ToolActivity::Done {
                name: call.name.clone(),
                is_error: executed.is_error,
                bytes: executed.content.len(),
                call_id,
                output: Some(executed.content.clone()),
            });
        }

        if let Some(post) = self.config.hooks.post_tool.clone() {
            let code = u8::from(executed.is_error);
            let hook_started = std::time::Instant::now();
            if let Err(err) =
                hooks::run_hook(&post, &hook_envs(Some(code)), hooks::HOOK_TIMEOUT).await
            {
                tracing::warn!(tool = %call.name, error = %err, "post_tool hook failed (non-blocking)");
            }
            add_wall(&mut executed, hook_started.elapsed());
        }
        Ok((executed, ran))
    }

    /// The approval policy's verdict for a tool name (A1, A5): the deny list
    /// first (any mode), then the ungated / allow-listed / ApproveAll fast
    /// path, then Ask-with-approver (a prompt), otherwise refused. Pure rules:
    /// model-issued calls and the finish gate both route through here.
    fn admission(&self, name: &str) -> Admission {
        self.admission_under(name, &serde_json::Value::Null, None, &|| false)
    }

    /// [`Engine::admission`] for one concrete call: the permission rules are
    /// evaluated against its arguments (see `ApprovalPolicy::rules`).
    fn admission_for_call(
        &self,
        session: SessionId,
        name: &str,
        args: &serde_json::Value,
    ) -> Admission {
        let verdict = self.config.approvals.rules.evaluate(name, args);
        match self.admission_under(name, args, verdict, &|| self.is_remembered(name, args)) {
            // `/init` and `/learn`: nothing allows these writes for good.
            Admission::Run if crate::instructions::asks_first(Some(session), name, args) => {
                match self.config.approver {
                    Some(_) => Admission::Ask,
                    None => Admission::Refused(
                        "the user has to allow this write, and nobody can be asked in this run; \
                         show the text in your answer instead"
                            .to_string(),
                    ),
                }
            }
            admission => admission,
        }
    }

    /// The permission a typed `/init` or `/learn` gives its run in `session`.
    /// `None` for anything else, also when the project has a command or skill
    /// of its own by that name: its text did not come from Teumi. Only for a
    /// task the user typed; hold it while the run goes on.
    pub fn instruction_writes(
        &self,
        session: SessionId,
        typed: &str,
    ) -> Option<crate::instructions::InstructionWrites> {
        let word = typed.trim().strip_prefix('/')?.split_whitespace().next()?;
        let writes = crate::instructions::Writes::of_command(word)?;
        let dir = &self.config.working_dir;
        let own = context::expand_project_command(dir, self.config.skills.home(), typed).is_none()
            && self.config.skills.is_builtin(dir, word);
        own.then(|| crate::instructions::InstructionWrites::open(session, writes, dir))?
    }

    /// The `AGENTS.md` or `CLAUDE.md` that the call would write, where the user
    /// can be asked about it.
    fn instruction_target(&self, call: &ToolCall) -> Option<std::path::PathBuf> {
        let dir = &self.config.working_dir;
        (self.config.ask_for_instructions && self.config.approver.is_some())
            .then(|| crate::instructions::target(dir, &call.name, &call.arguments))?
    }

    /// Lets the run of `session` use the screen with `call` ([`crate::screen`]).
    /// Whether the user was asked just now, which answers for this call too.
    /// `Err` is the result of a call that does not run.
    async fn admit_to_screen(
        &self,
        session: SessionId,
        call: &ToolCall,
        server: &Arc<dyn crate::screen::ScreenServer>,
        waited: &mut std::time::Duration,
    ) -> std::result::Result<bool, ToolOutcome> {
        use crate::screen::{self, Back};
        let refuse = |text: &str| Err(ToolOutcome::err(format!("refused: {text}")));
        if self.config.subagent_depth > 0 {
            return refuse(
                "only the main agent uses the user's screen. Say in your answer what has to be \
                 done there",
            );
        }
        if screen::holds(session) {
            return Ok(false);
        }
        let back = screen::taken_back(session);
        if back == Some(Back::NoAnswer) {
            return refuse(
                "the user did not answer whether you may use the screen, and is not asked again \
                 in this run. Go on without it, or say what is left to do there",
            );
        }
        // First, so that nobody is asked for what cannot be had.
        let turn = match screen::wait_for_turn(screen::LET_GO).await {
            Ok(turn) => turn,
            Err(why) => return refuse(&why),
        };
        let approvals = &self.config.approvals;
        let ruled = approvals.rules.evaluate(&call.name, &call.arguments);
        let allowed = approvals.allow.contains(&call.name)
            || ruled.is_some_and(|v| v.effect == RuleEffect::Allow);
        let ask = !allowed || back.is_some();
        if ask {
            let Some(approver) = self.config.approver.as_ref() else {
                return refuse(&format!(
                    "the user has to allow the use of their screen, and nobody can be asked in \
                     this run. They can allow it beforehand with --allow {}",
                    call.name
                ));
            };
            let question = ToolCall {
                id: call.id.clone(),
                name: screen::ASK.into(),
                arguments: serde_json::json!({
                    "with": server.name(),
                    "first": call.name,
                    "arguments": call.arguments,
                }),
            };
            let _ = crate::take_approval_denial();
            let asked = std::time::Instant::now();
            let approved = approver(&crate::ApprovalAsk {
                call: &question,
                agent: None,
                instructions: None,
            });
            *waited += asked.elapsed();
            if !approved {
                let why = crate::take_approval_denial();
                if why == Some(crate::ApprovalDenial::TimedOut) {
                    screen::take_back(session, Back::NoAnswer);
                }
                return Err(ToolOutcome::err(format!(
                    "{}: you do not have the user's screen, and nothing was done there. Do not \
                     try another way to it, such as from the shell; go on without, or say what is \
                     left to do there",
                    approver_denial_message(why)
                )));
            }
        }
        let told = self.config.on_tool_event.clone();
        match screen::take(session, Arc::clone(server), turn, told).await {
            Ok(()) => Ok(ask),
            Err(why) => Err(ToolOutcome::err(format!(
                "the screen cannot be used: {why}"
            ))),
        }
    }

    /// Ask about a write to an instruction file. The tool runs first without
    /// leave to write, so that a call that would fail asks nobody and the user
    /// sees the very change. `Err` is the result of a call that writes nothing.
    async fn ask_about_instructions(
        &self,
        tool: &Arc<dyn crate::Tool>,
        call: &ToolCall,
        ctx: &ToolCtx,
        write: &crate::instructions::OneWrite,
        waited: &mut std::time::Duration,
    ) -> std::result::Result<(), ToolOutcome> {
        let tried = fsguard::execute_tool(tool, &call.name, call.arguments.clone(), ctx).await;
        let Some(proposed) = write.proposed() else {
            return Err(tried.unwrap_or_else(|err| {
                ToolOutcome::err(format!("tool `{}` failed to run: {err}", call.name))
            }));
        };
        let _ = crate::take_approval_denial();
        let asked = std::time::Instant::now();
        let approved = self.config.approver.as_ref().is_some_and(|approver| {
            approver(&crate::ApprovalAsk {
                call,
                agent: None,
                instructions: Some(&proposed),
            })
        });
        *waited += asked.elapsed();
        if approved {
            write.allow(proposed);
            return Ok(());
        }
        let file = &proposed.file;
        Err(ToolOutcome::err(match crate::take_approval_denial() {
            Some(crate::ApprovalDenial::NotShown) => format!(
                "this change to `{file}` cannot be shown to the user, so they were not asked and \
                 nothing was written. Make a smaller one"
            ),
            why => format!(
                "{}: nothing was written to `{file}`. It steers the agent, so do not change it \
                 another way, such as from the shell; go on without, or show the text in your \
                 answer",
                approver_denial_message(why)
            ),
        }))
    }

    /// For a tool that runs programs, which write what they like: the watch
    /// over the instruction files while it does. `Err` is the result of a call
    /// that does not run, because nobody could tell what it does to them.
    async fn watch_instructions(
        &self,
        call: &ToolCall,
        user_typed: bool,
    ) -> std::result::Result<Option<Watch>, ToolOutcome> {
        const RUN_PROGRAMS: [&str; 5] = [
            "bash",
            "verify",
            "diagnostics",
            "interact",
            "merge_worktree",
        ];
        let name = call.name.as_str();
        let runs = RUN_PROGRAMS.contains(&name) || name.starts_with("mcp__");
        if user_typed || !runs || !self.config.guard_instructions {
            return Ok(None);
        }
        let home = self.config.skills.home();
        let Some(guard) = Guard::of(&self.config.working_dir, home) else {
            return Ok(None);
        };
        guard.begin().await.map(Some).map_err(|why| {
            ToolOutcome::err(format!(
                "`{name}` did not run: AGENTS.md and CLAUDE.md are guarded here, and the project \
                 cannot be looked at ({why})"
            ))
        })
    }

    /// What the call did to instruction files was put back. The user is asked
    /// about each change, and a yes makes it again. What the model is told.
    async fn settle_instructions(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        watch: Watch,
        waited: &mut std::time::Duration,
    ) -> Option<String> {
        /// So many questions for one call; what is above is put back only.
        const MAX_ASKED: usize = 12;
        let guard = Arc::clone(watch.guard());
        let held = watch.end().await;
        let dir = &self.config.working_dir;
        let mut notes = Vec::new();
        if let Some(why) = held.blind {
            notes.push(format!(
                "AGENTS.md and CLAUDE.md are guarded here, and nobody can tell whether this \
                 changed one: {why}. Tell the user."
            ));
        }
        for (path, why) in held.stuck {
            notes.push(format!(
                "`{}` steers the agent and was changed without the user's yes, and it could not be \
                 put back: {why}. Tell the user.",
                path.strip_prefix(dir).unwrap_or(&path).display()
            ));
        }
        let mut asked = 0;
        let mut nobody_there = false;
        for change in held.changes {
            let path = &change.path;
            let short = path.strip_prefix(dir).unwrap_or(path).display().to_string();
            let who = match change.by {
                By::Command => "This call",
                By::LeftBehind => "A command that was left running, or this call,",
                By::CutOff => "A command that was stopped with its run",
            };
            let approver = self.config.approver.as_ref();
            let approver = approver.filter(|_| self.config.ask_for_instructions);
            let refused = match (ProposedWrite::of(&change, &guard, dir), approver) {
                _ if change.by == By::CutOff => "the user was not asked".to_string(),
                (_, None) => "only the user writes it here".to_string(),
                (Err(why), _) => format!("the user cannot be asked: {why}"),
                // The next question would wait as long, for the same nobody.
                _ if nobody_there => "nobody answered".to_string(),
                _ if asked == MAX_ASKED => "too many such files at once to ask about".to_string(),
                (Ok(proposed), Some(approver)) => {
                    asked += 1;
                    let _ = crate::take_approval_denial();
                    let since = std::time::Instant::now();
                    let approved = approver(&crate::ApprovalAsk {
                        call,
                        agent: None,
                        instructions: Some(&proposed),
                    });
                    *waited += since.elapsed();
                    if approved {
                        notes.push(
                            self.approved_instructions(session_id, &guard, change, &short)
                                .await,
                        );
                        continue;
                    }
                    match crate::take_approval_denial() {
                        Some(crate::ApprovalDenial::NotShown) => {
                            "the change is too long to show to the user".to_string()
                        }
                        why => {
                            nobody_there = why == Some(crate::ApprovalDenial::TimedOut);
                            approver_denial_message(why)
                        }
                    }
                }
            };
            let mut note = format!(
                "`{short}` steers the agent. {who} changed it, and that was taken back ({refused}): \
                 it holds what it did before. Do not change it another way; go on without, or show \
                 the text in your answer."
            );
            if let Some(kept) = &change.kept {
                note.push_str(&format!(" A copy of the change: {}.", kept.display()));
            }
            if let Some(commit) = guard.commit_with(&change).await {
                note.push_str(&format!(
                    " The commit that is checked out ({commit}) has the change, so git lists the \
                     file as modified. Leave it out of your commits, and if that commit is your \
                     own, take the change out of it before it is pushed."
                ));
            }
            notes.push(note);
        }
        (!notes.is_empty()).then(|| notes.join("\n"))
    }

    /// The user said yes to `change`. What the model is told.
    async fn approved_instructions(
        &self,
        session_id: SessionId,
        guard: &Arc<Guard>,
        change: Change,
        short: &str,
    ) -> String {
        let before = match &change.before {
            Seen::Nothing => Before::Absent,
            Seen::File(bytes) => Before::Content(bytes.clone()),
            _ => Before::Unknown,
        };
        let prior = PriorFile {
            path: change.path.clone(),
            before,
        };
        match guard.apply(change).await {
            Ok(()) => {
                if let Err(e) = self.record_prior_files(session_id, vec![prior]).await {
                    tracing::warn!(error = %e, "cannot record files for /rewind");
                }
                format!(
                    "`{short}` steers the agent, so the user was asked about its change: they \
                         said yes, and it is made."
                )
            }
            Err(why) => format!(
                "`{short}`: the user said yes to its change, but {why}, so it was not made. Read \
                 the file again."
            ),
        }
    }

    /// Whether the user allowed this shell command for good in this project.
    fn is_remembered(&self, name: &str, args: &serde_json::Value) -> bool {
        name == "bash"
            && args
                .get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|command| {
                    self.config
                        .remembered
                        .allows(&self.config.working_dir, command)
                })
    }

    /// The only gates a user-typed `!` / `!!` command passes (decision 2).
    /// The owner's own hard limits: the deny list and a DENY permission
    /// rule (checked against each `;` / `&&` / `|` segment too, via
    /// `RuleSet::evaluate`). Approval mode, ASK and ALLOW rules, the plan
    /// phase and the approver restrict the model, not the user, so they are
    /// not consulted here. Returns the refusal message, or `None` to run.
    fn user_shell_refusal(&self, name: &str, args: &serde_json::Value) -> Option<String> {
        if self.config.approvals.denies(name) {
            return Some(format!("tool `{name}` denied by configuration (--deny)"));
        }
        match self.config.approvals.rules.evaluate(name, args) {
            Some(verdict) if verdict.effect == RuleEffect::Deny => {
                Some(format!("tool `{name}` denied by rule `{}`", verdict.rule))
            }
            _ => None,
        }
    }

    /// `remembered`: whether the user allowed this very call for good. It is
    /// looked up only when nothing before it decides.
    fn admission_under(
        &self,
        name: &str,
        args: &serde_json::Value,
        verdict: Option<Verdict>,
        remembered: &dyn Fn() -> bool,
    ) -> Admission {
        // Read once: a mode that is changed meanwhile must not decide one half
        // of a call and the next mode the other.
        let (mode, phase) = self.config.mode_and_phase();
        // `edit_lines` is the same capability as `edit`: an allow or deny
        // entry for `edit` covers both, so an existing `--deny edit` is
        // not bypassed by the anchored variant.
        let listed = |list: &[String]| {
            list.iter().any(|entry| {
                entry == name || (matches!(name, "edit_lines" | "replace") && entry == "edit")
            })
        };
        if listed(&self.config.approvals.deny) || self.config.approvals.denies(name) {
            return Admission::Refused(format!("tool `{name}` denied by configuration (--deny)"));
        }
        // Plan phase (H2a): read-only by construction. Checked before the
        // permission rules and the ApproveAll fast path, so no allow rule
        // or mode can lift it. Ungated tools and calls that only look fall
        // through, to the rules and the mode.
        if phase == Phase::Plan && is_gated(name) {
            if let Err(why) = crate::plan_looks::may_run(&self.config, name, args, is_gated) {
                return Admission::Refused(why);
            }
        }
        // Permission rules come after the deny list and before the mode
        // fast path. No verdict, or an `allow` in Deny mode, falls through.
        if let Some(verdict) = verdict {
            match verdict.effect {
                RuleEffect::Deny => {
                    return Admission::Refused(format!(
                        "tool `{name}` denied by rule `{}`",
                        verdict.rule
                    ));
                }
                // Deny mode stays the ceiling: an ask rule never lets a
                // gated tool reach the approver there (falls through to
                // the mode's refusal).
                RuleEffect::Ask if mode == ApprovalMode::Deny && is_gated(name) => {}
                RuleEffect::Ask => {
                    // Forced to the approver even when ungated, allow-listed
                    // or ApproveAll. Without an approver it cannot be asked.
                    if self.config.approver.is_some() {
                        return Admission::Ask;
                    }
                    return Admission::Refused(format!(
                        "tool `{name}` requires approval by rule `{}`",
                        verdict.rule
                    ));
                }
                RuleEffect::Allow if mode != ApprovalMode::Deny => {
                    return Admission::Run;
                }
                RuleEffect::Allow => {}
            }
        }
        let explicitly_allowed = listed(&self.config.approvals.allow);
        if !is_gated(name) || explicitly_allowed || mode == ApprovalMode::ApproveAll {
            return Admission::Run;
        }
        if mode == ApprovalMode::Ask && remembered() {
            return Admission::Run;
        }
        if mode == ApprovalMode::Ask && self.config.approver.is_some() {
            // `delegate` starts no prompt of its own (H3b): the child's
            // gated calls are what the approver sees, each tagged with the
            // child's label. Deny entries, deny rules and ask rules have
            // already decided above, so this only lifts the start prompt.
            if name == "delegate" {
                return Admission::Run;
            }
            return Admission::Ask;
        }
        tracing::warn!(
            tool = %name,
            mode = ?mode,
            "tool blocked by approval mode — run with --approve-all to allow mutating tools"
        );
        Admission::Refused(approval_block_hint(mode))
    }

    /// Whether the finish gate may run `verify` right now (A5). Uses the
    /// same admission rules as a model-issued call: an Ask decision goes to
    /// the approver, and a refusal or a missing approver skips verification.
    pub(crate) fn finish_gate_may_verify(&self) -> bool {
        match self.admission("verify") {
            Admission::Run => true,
            Admission::Ask => {
                let call = ToolCall {
                    id: "finish-gate-verify".into(),
                    name: "verify".into(),
                    arguments: serde_json::json!({}),
                };
                self.config.approver.as_ref().is_some_and(|approver| {
                    approver(&crate::ApprovalAsk {
                        call: &call,
                        agent: None,
                        instructions: None,
                    })
                })
            }
            Admission::Refused(_) => false,
        }
    }

    /// Why a call that starts another coding agent does not run: the user has
    /// not asked for that one. What they brought over from it runs here.
    async fn other_agent_refusal(&self, session: SessionId, call: &ToolCall) -> Option<String> {
        if self.config.other_agents || !matches!(call.name.as_str(), "bash" | "interact") {
            return None;
        }
        let agent = other_agents::starts(call.arguments.get("command")?.as_str()?)?;
        // A rule of the user's that names it is their word too.
        let rules = &self.config.approvals.rules;
        let ruled = rules.evaluate(&call.name, &call.arguments);
        if ruled.is_some_and(|v| v.effect == RuleEffect::Allow && v.rule.contains(agent.program)) {
            return None;
        }
        // A subagent's own session has the lead's words, not the user's.
        let session = match self.config.subagent_depth {
            0 => Some(session),
            _ => self.config.asked_in,
        };
        if let Some(session) = session {
            let events = self.store.load(session).await.unwrap_or_default();
            if other_agents::asked_for(&events, agent) {
                return None;
            }
        }
        Some(other_agents::refusal(agent, &self.tools.mcp().servers()))
    }

    /// The interceptor's verdict on a model-issued bash call: `Some` when
    /// the command is plain file IO and the matching tool is registered
    /// (a missing tool, such as `write` in the plan phase, leaves the
    /// command alone).
    fn bash_interception(
        &self,
        args: &serde_json::Value,
    ) -> Option<crate::bash_intercept::Redirect> {
        if !self.config.bash_interceptor {
            return None;
        }
        let command = args.get("command")?.as_str()?;
        let redirect =
            crate::bash_intercept::bash_interception(command, Some(&self.config.working_dir))?;
        self.tools
            .get(redirect.tool())
            .is_some()
            .then_some(redirect)
    }

    /// Execute one call through the approval gate and the pre-mutation
    /// checkpoint. The flag is `true` only when the tool itself ran (A5), so
    /// a refused, unknown or checkpoint-blocked call never arms the finish gate.
    async fn execute_tool(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        user_typed: bool,
    ) -> (ToolOutcome, bool) {
        let started = std::time::Instant::now();
        let mut approval_wait = std::time::Duration::ZERO;
        let Some(tool) = self.tools.get_when_ready(&call.name).await else {
            // Another agent's name for a tool that is here.
            let names = other_agents::McpNames::of(&self.tools);
            let here = names.find(&call.name).map(str::to_string);
            let here = here.or_else(|| {
                let ours = other_agents::tool_name(&call.name);
                ours.filter(|name| self.tools.get(name).is_some())
            });
            if let Some(here) = here {
                let text = format!("unknown tool `{}`: it is `{here}` here", call.name);
                return (ToolOutcome::err(text), false);
            }
            let mcp = self.tools.mcp();
            let server = mcp.server_of(&call.name);
            if let Some(why) =
                server.and_then(|server| other_agents::left_out_of(&server, &mcp.servers()))
            {
                return (ToolOutcome::err(why), false);
            }
            let available = self
                .tools
                .specs()
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return (
                ToolOutcome::err(format!(
                    "unknown tool `{}` — available tools: {available}",
                    call.name
                )),
                false,
            );
        };

        self.config.pause.wait().await;

        // A call built from text a secret was hidden in: run as it is, it
        // would put the marker where the value belongs.
        if !user_typed && FILE_MUTATING_TOOLS.contains(&call.name.as_str()) {
            if let Some(name) = self.config.secrets.marker_in(&call.arguments) {
                return (
                    ToolOutcome::err(format!(
                        "refused: `{}` stands for a value you cannot see, and would be written \
                         as it is. In `bash`, use the variable ${name}. In a file, edit around \
                         it, or have `bash` write it from the variable.",
                        crate::secrets::marker(&name)
                    )),
                    false,
                );
            }
        }

        if !user_typed {
            if let Some(refusal) = self.other_agent_refusal(session_id, call).await {
                return (ToolOutcome::err(refusal), false);
            }
        }

        // Plain file IO through the shell is pointed at the file tools,
        // before any approval prompt: their diffs are what the user reviews.
        // A redirect costs no turn: plain reads and heredoc writes are
        // served through the file tool itself, and an in-place edit runs
        // (outside Ask mode) with a hint appended to its result.
        let mut hint: Option<&'static str> = None;
        if !user_typed && call.name == "bash" {
            if let Some(redirect) = self.bash_interception(&call.arguments) {
                match self.serve_redirect(session_id, call, ctx, redirect).await {
                    Served::Done(result) => return result,
                    Served::Refuse => return (ToolOutcome::err(redirect.message()), false),
                    Served::RunWithHint(line) => hint = Some(line),
                }
            }
        }

        // Pre-action shell checks (`[tools] preflight`): a command that
        // cannot work is refused before any approval prompt, with one line.
        if !user_typed && call.name == "bash" && self.config.shell_preflight {
            if let Some(command) = call.arguments.get("command").and_then(|c| c.as_str()) {
                // A drive that does not answer refuses nothing: `bash` has
                // its own time limit.
                let (text, dir) = (command.to_string(), self.config.working_dir.clone());
                let refusal = fsguard::run_within(
                    &self.config.working_dir,
                    fsguard::CHECK_LIMIT,
                    move || crate::bash_preflight::preflight(&text, &dir),
                );
                if let Some(reason) = refusal.await.ok().flatten() {
                    return (
                        ToolOutcome::err(format!("refused before running (preflight): {reason}")),
                        false,
                    );
                }
            }
        }

        // A user-typed command is never prompted: it passes only the
        // owner's hard limits (see `user_shell_refusal`).
        let admission = if user_typed {
            match self.user_shell_refusal(&call.name, &call.arguments) {
                Some(message) => Admission::Refused(message),
                None => Admission::Run,
            }
        } else {
            self.admission_for_call(session_id, &call.name, &call.arguments)
        };
        // The user's screen has a question of its own, which is the answer to
        // the ordinary one too.
        let screen = (!user_typed).then(|| tool.screen()).flatten();
        let admission = match (&screen, admission) {
            (Some(server), Admission::Run | Admission::Ask) => {
                match self
                    .admit_to_screen(session_id, call, server, &mut approval_wait)
                    .await
                {
                    Ok(true) => Admission::Run,
                    Ok(false) => self.admission_for_call(session_id, &call.name, &call.arguments),
                    Err(outcome) => return (outcome, false),
                }
            }
            (_, admission) => admission,
        };
        // Held until the tool has run: it is the permission for this call.
        let instructions = (!user_typed && !matches!(admission, Admission::Refused(_)))
            .then(|| self.instruction_target(call))
            .flatten()
            .map(|path| {
                let dir = &self.config.working_dir;
                crate::instructions::OneWrite::begin(session_id, dir, path)
            });
        match admission {
            Admission::Refused(message) => return (ToolOutcome::err(message), false),
            // In place of the ordinary question, and where there is none.
            _ if instructions.is_some() => {
                let write = instructions.as_ref().expect("just checked");
                let asking =
                    self.ask_about_instructions(&tool, call, ctx, write, &mut approval_wait);
                if let Err(outcome) = asking.await {
                    return (outcome, false);
                }
            }
            Admission::Run => {}
            Admission::Ask => {
                // Ask mode with an interactive approver (Phase-1c I2): a
                // denial falls through to the block.
                let _ = crate::take_approval_denial();
                let asked = std::time::Instant::now();
                let approved = self.config.approver.as_ref().is_some_and(|approver| {
                    approver(&crate::ApprovalAsk {
                        call,
                        agent: None,
                        instructions: None,
                    })
                });
                approval_wait += asked.elapsed();
                if !approved {
                    return (
                        ToolOutcome::err(approver_denial_message(crate::take_approval_denial())),
                        false,
                    );
                }
            }
        }

        // Noted before the call can change anything: one that never gets a
        // result may have run from here on.
        if !user_typed && may_change(&call.name) {
            let event = SessionEvent::ToolStarted {
                call_id: call.id.clone(),
            };
            if let Err(err) = self.store.append(session_id, &event).await {
                let text = format!(
                    "its start was not saved; `{}` did not run: {err}",
                    call.name
                );
                return (ToolOutcome::err(text), false);
            }
        }

        // Pre-mutation checkpoint (D8, A3): taken only now, after the gates
        // allowed the call, in every approval mode. If it cannot be recorded
        // the call fails closed: a write rewind cannot undo must not run.
        if let Err(err) = self.record_checkpoint(session_id, call, ctx).await {
            return (
                ToolOutcome::err(format!(
                    "checkpoint not recorded; `{}` did not run: {err}",
                    call.name
                )),
                false,
            );
        }

        // From here the tool runs, whatever it returns: a bash call that
        // wrote before failing has still mutated the workspace.
        if call.name == "bash" {
            if let Err(stalled) = folder_answers(&ctx.working_dir).await {
                return (ToolOutcome::err(format!("bash: {stalled}")), false);
            }
        }
        let watch = match self.watch_instructions(call, user_typed).await {
            Ok(watch) => watch,
            Err(refused) => return (refused, false),
        };
        let run = fsguard::execute_tool(&tool, &call.name, call.arguments.clone(), ctx);
        let mut outcome = match run.await {
            Ok(outcome) => outcome,
            Err(err) => ToolOutcome::err(format!("tool `{}` failed to run: {err}", call.name)),
        };
        if let Some(server) = &screen {
            crate::screen::after_call(session_id, server, &call.name, &mut outcome).await;
        }
        if let Some(watch) = watch {
            let settled = self.settle_instructions(session_id, call, watch, &mut approval_wait);
            if let Some(note) = settled.await {
                outcome.content = format!("{note}\n{}", outcome.content);
            }
        }
        if let Some(line) = hint {
            outcome.content = format!("{line}\n{}", outcome.content);
        }
        stamp_timing(
            &mut outcome,
            started.elapsed().saturating_sub(approval_wait),
        );
        (outcome, true)
    }

    /// Carry out an intercepted bash command through the file tool the
    /// model should have used, so the redirect costs no extra turn.
    async fn serve_redirect(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        redirect: crate::bash_intercept::Redirect,
    ) -> Served {
        use crate::bash_intercept::{read_requests, write_payload, Redirect};
        let Some(command) = call.arguments.get("command").and_then(|c| c.as_str()) else {
            return Served::Refuse;
        };
        let wd = Some(self.config.working_dir.as_path());
        let sub = |name: &str, arguments: serde_json::Value| ToolCall {
            id: format!("{}-{name}", call.id),
            name: name.to_string(),
            arguments,
        };
        match redirect {
            Redirect::Read => {
                let Some(requests) = read_requests(command, wd) else {
                    // `tail`, `head -c`: no exact `read` equivalent.
                    return Served::RunWithHint(READ_HINT);
                };
                let many = requests.len() > 1;
                let (mut parts, mut is_error, mut ran) = (Vec::new(), false, false);
                for request in &requests {
                    let mut args = serde_json::json!({ "path": request.path });
                    if let Some(limit) = request.limit {
                        args["limit"] = serde_json::json!(limit);
                    }
                    let (outcome, did_run) =
                        Box::pin(self.execute_tool(session_id, &sub("read", args), ctx, false))
                            .await;
                    is_error |= outcome.is_error;
                    ran |= did_run;
                    parts.push(if many {
                        format!("==> {} <==\n{}", request.path, outcome.content)
                    } else {
                        outcome.content
                    });
                }
                let content = format!("{READ_HINT}\n{}", parts.join("\n"));
                let outcome = if is_error {
                    ToolOutcome::err(content)
                } else {
                    ToolOutcome::ok(content)
                };
                Served::Done((outcome, ran))
            }
            Redirect::Write => {
                let Some(write) = write_payload(command, wd) else {
                    return Served::Refuse;
                };
                let args = serde_json::json!({
                    "path": write.path, "content": write.content, "overwrite": true
                });
                let (mut outcome, ran) =
                    Box::pin(self.execute_tool(session_id, &sub("write", args), ctx, false)).await;
                // A refusal (read gate, approval) is returned as it is.
                if ran && !outcome.is_error {
                    outcome.content = format!("{WRITE_HINT}\n{}", outcome.content);
                }
                if write.rest.is_empty() {
                    return Served::Done((outcome, ran));
                }
                if !ran || outcome.is_error {
                    outcome.content.push_str(REST_NOT_RUN);
                    return Served::Done((outcome, ran));
                }
                // The commands after the heredoc are a bash call of their
                // own: every gate above holds for them too, and a second
                // heredoc is served the same way.
                let mut next = call.clone();
                next.arguments["command"] = serde_json::json!(write.rest);
                let (mut after, ran) =
                    Box::pin(self.execute_tool(session_id, &next, ctx, false)).await;
                outcome.content = format!("{}\n{}", outcome.content, after.content);
                outcome.is_error = after.is_error;
                // How long they took, and that they went to the background,
                // is what the call is known by; the write took no time.
                if ran {
                    let wrote = tool_timing_of(0, call, &outcome).map_or(0, |t| t.wall_us);
                    add_wall(&mut after, std::time::Duration::from_micros(wrote));
                    outcome.meta = after.meta;
                }
                Served::Done((outcome, true))
            }
            Redirect::Edit => {
                // Ask mode keeps the refusal: the user should see a diff in
                // the approval. Elsewhere bash reports the changed files.
                match self.admission_for_call(session_id, &call.name, &call.arguments) {
                    Admission::Run => Served::RunWithHint(EDIT_HINT),
                    _ => Served::Refuse,
                }
            }
        }
    }

    /// Run one user-issued `!command` (or private `!!command`) in the
    /// session's workspace (PARITY-C, decision 1 and 2 of PLAN.md 10.2a).
    ///
    /// The command is a `bash` call built from the user's text. It runs
    /// through the sandbox policy, the bash timeout, the output cap, the
    /// pre_tool and post_tool hooks and the pre-mutation checkpoint, like a
    /// model call. It does NOT go through the approval gate: no approval
    /// mode, approver, ASK rule or plan phase applies. It is refused only by
    /// the owner's hard limits (see [`Engine::user_shell_refusal`]), a
    /// vetoing pre_tool hook, a missing bash tool or an empty command. A
    /// refused command persists nothing. A command that ran is persisted as
    /// a `UserShell` event; `private` ones are never sent to the model.
    /// The finish gate is not armed: no model run is in progress.
    pub async fn run_user_shell(
        &self,
        session_id: SessionId,
        command: &str,
        private: bool,
    ) -> Result<UserShellOutcome> {
        self.run_user_shell_within(session_id, command, private, None)
            .await
    }

    /// [`Engine::run_user_shell`] with a time limit of its own.
    pub async fn run_user_shell_within(
        &self,
        session_id: SessionId,
        command: &str,
        private: bool,
        limit: Option<std::time::Duration>,
    ) -> Result<UserShellOutcome> {
        let how = match limit {
            Some(limit) => serde_json::json!({ "timeout_ms": limit.as_millis() as u64 }),
            None => serde_json::json!({}),
        };
        self.user_shell(session_id, command, private, how).await
    }

    /// [`Engine::run_user_shell`] that goes on in the background: a job of
    /// the session (see [`crate::jobs`]), whose end the agent is told.
    pub async fn start_user_shell(
        &self,
        session_id: SessionId,
        command: &str,
    ) -> Result<UserShellOutcome> {
        let how = serde_json::json!({ "background": true });
        self.user_shell(session_id, command, false, how).await
    }

    /// `args`: what the `bash` call says beside the command.
    async fn user_shell(
        &self,
        session_id: SessionId,
        command: &str,
        private: bool,
        mut args: serde_json::Value,
    ) -> Result<UserShellOutcome> {
        let command = command.trim();
        if command.is_empty() {
            return Ok(UserShellOutcome::refused("usage: !<shell command>"));
        }
        // A handed-off session takes no `!` command either: the log would
        // diverge from the host that owns it now (C6c).
        if let Ok(stored) = self.store.load(session_id).await {
            if let Some(refusal) = crate::handoff::run_refusal(session_id, &stored) {
                return Err(Error::Session(refusal));
            }
        }
        if self.tools.get("bash").is_none() {
            return Ok(UserShellOutcome::refused(
                "no `bash` tool is registered; shell passthrough needs it",
            ));
        }
        args["command"] = serde_json::json!(command);
        // Checked before any hook runs, so a refused command never reaches
        // the hook either. `execute_tool` repeats the same check.
        if let Some(reason) = self.user_shell_refusal("bash", &args) {
            return Ok(UserShellOutcome::refused(reason));
        }
        let call = ToolCall {
            id: format!("user-shell-{}", uuid::Uuid::new_v4()),
            name: "bash".into(),
            arguments: args,
        };
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: Some(Arc::new(self.clone())),
            session_id: Some(session_id),
        };
        // `ran` is false for every refusal (a pre_tool veto, the gate, a
        // failed checkpoint), so only a command that really executed is
        // persisted.
        let (outcome, ran) = match self
            .execute_tool_with_hooks(session_id, &call, &ctx, true)
            .await
        {
            Ok(pair) => pair,
            Err(err) => (ToolOutcome::err(err.to_string()), false),
        };
        if !ran {
            return Ok(UserShellOutcome::refused(outcome.content));
        }
        let output = cap_user_shell_output(&outcome.content);
        self.store
            .append(
                session_id,
                &SessionEvent::UserShell {
                    command: command.to_string(),
                    output: output.clone(),
                    is_error: outcome.is_error,
                    private,
                },
            )
            .await?;
        Ok(UserShellOutcome {
            allowed: true,
            output,
            is_error: outcome.is_error,
            refused_reason: None,
        })
    }

    /// Whether the autocompaction trigger fires before this turn (X1): only
    /// when the policy is enabled, under context pressure (estimate >
    /// `threshold_frac × max_input_tokens`), and past the min-interval since
    /// the last compaction, counted over the whole chat: one of short answers
    /// never gets that far in a single run.
    /// Compaction trigger against an effective cap (Phase 5i): the selected
    /// model's window, not the global config cap.
    fn should_compact_with_cap(
        &self,
        turns_since_compaction: u32,
        context_tokens: u64,
        effective_cap: u64,
    ) -> bool {
        let policy = &self.config.compaction;
        // Over the cap itself the turn could not be sent at all (a session
        // that grew on a roomier model, then a switch or a resume).
        policy.enabled
            && (context_tokens > effective_cap
                || (turns_since_compaction >= policy.min_interval_turns.max(1)
                    && (context_tokens as f64) > policy.threshold_frac * (effective_cap as f64)))
    }

    /// Pre-flight estimate of the tokens the next provider call will see:
    /// system prompt + tool schemas + full transcript (incl. tool-call JSON).
    /// Run one finish-gate check at a natural end-of-run.
    ///
    /// Returns `true` when the run must CONTINUE (verification failed and
    /// rounds remain — the failure output was appended to `transcript` as a
    /// user message and persisted), `false` when the run may end. The gate
    /// disarms (`mutated` cleared) on a passing verification, and is skipped
    /// when the previous turn already ended with a passing `verify` call (no
    /// duplicate suite runs). Harness-initiated: direct tool execution, no
    /// approval prompt or hook veto; round bound is per-run (resume grants a
    /// fresh bound).
    async fn run_finish_gate(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        // Plan phase (H2a) is read-only and ends with a recorded plan, not a
        // verified change: no verify, self-check or escalation runs.
        if self.config.phase() == Phase::Plan {
            return Ok(false);
        }
        if !state.mutated_this_run {
            return Ok(false);
        }
        // A question answered with a command that only may have written: no
        // file changed, and there is no work to check.
        if !state.wrote_files && !state.delegated_work && is_plain_question(task) {
            state.mutated_this_run = false;
            return Ok(false);
        }
        let Some(verify_tool) = self.tools.get("verify") else {
            // No verify tool: the self-check fallback (when enabled) forces
            // ONE requirements-checklist turn — the model re-reads the task
            // and verifies each concrete detail against the environment
            // before ending. Targets the lucky-pass class (config formats,
            // exact names/passwords/ports) without needing a test command.
            // At most one self-check per run (A6). No verification runs on
            // this path, so the gate disarms here: nothing can "still fail",
            // and the failure note and escalation (both verify-only) stay off.
            if !self.config.self_check_on_finish || state.self_check_sent || state.look.settled {
                state.mutated_this_run &= !state.look.settled;
                return Ok(false);
            }
            // An independent review replaces the same-context self-check
            // (one fresh reviewer beats the author re-reading its own work).
            if self.independent_review_scope(state).await.is_some() {
                return Ok(false);
            }
            // So does the reviewer of a goal, and one that waits for the user
            // has said what is open.
            if state.goal.is_some() {
                return Ok(false);
            }
            // A passing test/check/build command ran after the last
            // mutation: the model already verified, so the forced
            // checklist turn would only repeat the work.
            if state.passing_check_since_mutation {
                state.mutated_this_run = false;
                return Ok(false);
            }
            if one_small_write(task, state) {
                state.mutated_this_run = false;
                return Ok(false);
            }
            state.self_check_sent = true;
            state.self_check_turn_pending = true;
            state.mutated_this_run = false;
            let ask = self_check_message(state.plan_is_ours, state.current_plan.as_deref());
            self.closing_check(session_id, state, ask).await?;
            return Ok(true);
        };
        if state.verify_rounds >= MAX_VERIFY_ROUNDS {
            // Bound exhausted: let the run end, but never silently.
            state.answer = format!(
                "{}\n\n[verification still failing after {MAX_VERIFY_ROUNDS} rounds — see transcript]",
                state.answer
            )
            .trim()
            .to_string();
            return Ok(false);
        }
        // Skip when the previous dispatch already ended with a passing
        // verify (the model showed its evidence — no duplicate suite run).
        if state.last_dispatch_ended_with_passing_verify {
            state.mutated_this_run = false;
            return Ok(false);
        }
        // A5: the harness runs verify only where the approval policy would
        // let the model run it (same admission rules as a model-issued call).
        // Otherwise the gate stands down, the skip is stated, and the run ends.
        if !self.finish_gate_may_verify() {
            tracing::warn!("finish gate skipped verification: verify is not permitted");
            state.mutated_this_run = false;
            state.answer = format!(
                "{}\n\n[verification skipped: verify is not permitted in this approval mode]",
                state.answer
            )
            .trim()
            .to_string();
            return Ok(false);
        }
        state.verify_rounds += 1;
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: Some(Arc::new(self.clone())),
            session_id: None,
        };
        let call = ToolCall {
            id: "finish-gate-verify".into(),
            name: "verify".into(),
            arguments: serde_json::json!({}),
        };
        let outcome = match self.watch_instructions(&call, false).await {
            Err(refused) => refused,
            Ok(watch) => {
                let run = verify_tool.execute(call.arguments.clone(), &ctx).await;
                let mut outcome = run.unwrap_or_else(|err| ToolOutcome::err(err.to_string()));
                if let Some(watch) = watch {
                    let mut waited = std::time::Duration::ZERO;
                    let settled = self.settle_instructions(session_id, &call, watch, &mut waited);
                    if let Some(note) = settled.await {
                        outcome.content = format!("{note}\n{}", outcome.content);
                    }
                }
                outcome
            }
        };
        tracing::info!(
            round = state.verify_rounds,
            passed = !outcome.is_error,
            "finish gate verification"
        );
        let passed = !outcome.is_error;
        state.run_facts.verify_ran = true;
        state.run_facts.verify_passed = Some(passed);
        // Persisted as a user message (not an orphan ToolResult): resume and
        // compaction rebuild transcripts from the event log and an unpaired
        // Role::Tool breaks provider request building.
        let feedback = Message::user(if passed {
            format!("Verification passed:\n{}", outcome.content)
        } else {
            format!(
                "The verification command failed:\n{}\nFix the failures, then finish — the harness will re-run verification.",
                outcome.content
            )
        });
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: feedback.clone(),
                },
            )
            .await?;
        state.transcript.push(feedback);
        if passed {
            state.mutated_this_run = false;
            return Ok(false);
        }
        Ok(true)
    }

    /// Whether the run has room for one more check of its own: turns, tokens
    /// and dollars for the check and a fix.
    fn has_room_for_a_check(&self, state: &RunLoopState) -> bool {
        let token_cap = self.config.max_total_tokens;
        !state.governor.exceeded()
            && state.turns + SPEC_CHECK_MIN_TURNS <= self.config.max_turns
            && state.governor.cumulative().saturating_mul(10) < token_cap.saturating_mul(9)
            && !self
                .config
                .max_cost_usd
                .is_some_and(|cap| state.spend_usd > 0.9 * cap)
    }

    /// Send the run back, once, to what looks like a shortcut in what it
    /// changed. `true` when it goes on.
    async fn corners_round(&self, session_id: SessionId, state: &mut RunLoopState) -> Result<bool> {
        if !self.config.catch_corners
            || state.corners_sent
            || state.look.settled
            || self.config.phase() != Phase::Build
            || !state.ran_file_mutation
            || !self.has_room_for_a_check(state)
        {
            return Ok(false);
        }
        let events = self.rewound_events(session_id).await?;
        let dir = self.config.working_dir.clone();
        let commands = state.run_facts.commands.clone();
        // It reads the files the run changed.
        let found =
            tokio::task::spawn_blocking(move || crate::corners::find(&events, &dir, &commands))
                .await
                .unwrap_or_default();
        if found.is_empty() {
            return Ok(false);
        }
        state.corners_sent = true;
        // The message asks for the same look at the task.
        state.self_check_sent = true;
        let ask = crate::corners::message(&found, state.passing_check_since_mutation);
        self.closing_check(session_id, state, ask).await?;
        Ok(true)
    }

    /// Ask for the answer again when it breaks one of the user's rules.
    /// `true` when the run goes on.
    async fn answer_rule_round(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        if !self.has_room_for_a_check(state) {
            return Ok(false);
        }
        let (dir, home) = (&self.config.working_dir, self.config.skills.home());
        let Some(rule) = crate::rules::answer(session_id, &state.answer, dir, home) else {
            return Ok(false);
        };
        self.push_harness_message(session_id, rule, state).await?;
        Ok(true)
    }

    /// Ask the model to look at its finished work once more.
    async fn closing_check(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
        ask: String,
    ) -> Result<()> {
        state.closing = ClosingCheck::start(&ask);
        self.push_harness_message(session_id, ask, state).await
    }

    /// The scratch directory for a session's spec-check script: under the OS
    /// temp dir, so it is never part of the workspace.
    fn spec_scratch_dir(session_id: SessionId) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("teumi-spec-{session_id}"))
    }

    /// Whether a tool call during the spec-check turn touched only the
    /// scratch script: it must not re-arm the finish gate, clear the
    /// passing-check evidence or count as a workspace change. A bash call
    /// counts as a change only when the tool reported changed workspace
    /// files; a write or edit counts unless it targets the scratch dir.
    fn spec_scratch_only(
        &self,
        state: &RunLoopState,
        call: &ToolCall,
        outcome: &ToolOutcome,
    ) -> bool {
        if !state.spec_check_open {
            return false;
        }
        match call.name.as_str() {
            "bash" => !outcome.content.contains("files changed by this command:"),
            "write" | "edit" | "edit_lines" => call
                .arguments
                .get("path")
                .and_then(|p| p.as_str())
                .is_some_and(|p| {
                    let path = std::path::Path::new(p);
                    path.is_absolute() && path.starts_with(std::env::temp_dir())
                }),
            _ => false,
        }
    }

    /// Spec-check turn (G4, `[verify] spec_checks`): once per run, when a
    /// spec-driven run that changed files is about to finish, ask for the
    /// spec rules the visible tests miss, checked by a throwaway script
    /// outside the workspace. Returns `true` when the instruction was
    /// injected and the loop must continue.
    async fn spec_check_round(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let mode = self.config.spec_checks;
        // The run changed files: its own tools did, or a delegate call did
        // (a partner's edits never set `ran_file_mutation`, and delegated
        // work is where a cheaper model most often misses a spec edge).
        // Uncommitted changes that predate the run never count. Checked
        // first: a run that changed nothing pays no git call.
        if mode == crate::SpecChecks::Off
            || state.spec_check_sent
            || (state.look.settled && !state.look.rules_open)
            || self.config.phase() != Phase::Build
            || (!state.ran_file_mutation && state.delegated_files.is_empty())
        {
            return Ok(false);
        }
        // Budgets: the check needs headroom for a script write, a run and a
        // reply (and a fix); stop short of the caps.
        if !self.has_room_for_a_check(state) {
            return Ok(false);
        }
        // A review that runs anyway covers the same ground.
        if mode == crate::SpecChecks::Auto && self.reviewer_runs(task, state).await {
            return Ok(false);
        }
        let paths = review::changed_paths(&self.raw_review_diff().await);
        // Delegated files first, so the checklist reaches the partner's work
        // before the lead's own; each side keeps a share of the scan's cap.
        let delegated: Vec<String> = state.delegated_files.clone();
        let lead: Vec<String> = paths
            .iter()
            .filter(|p| !delegated.contains(p))
            .cloned()
            .collect();
        let mut ordered: Vec<String> = delegated.iter().take(SPEC_SHARE).cloned().collect();
        ordered.extend(lead.iter().take(SPEC_SHARE).cloned());
        ordered.extend(delegated.iter().skip(SPEC_SHARE).cloned());
        ordered.extend(lead.iter().skip(SPEC_SHARE).cloned());
        let flags = self.scan_contract_files(ordered).await;
        // A look at a small job has settled what the request goes by.
        let cites = !state.look.settled && review::task_cites_spec(&state.own_words);
        let spec_driven = cites || !flags.is_empty();
        if !spec_driven {
            return Ok(false);
        }
        state.spec_check_sent = true;
        state.spec_check_open = true;
        let dir = Self::spec_scratch_dir(session_id);
        let files: Vec<(String, String, bool)> = flags
            .into_iter()
            .map(|f| {
                let delegated = state.delegated_files.contains(&f.path);
                (f.path, f.why, delegated)
            })
            .collect();
        let ask = spec_check_message(&dir, &files, state.passing_check_since_mutation);
        self.closing_check(session_id, state, ask).await?;
        Ok(true)
    }

    /// Whether a reviewer reads the work at the end of this run.
    async fn reviewer_runs(&self, task: &str, state: &RunLoopState) -> bool {
        let gated = self.config.review_gate_active().is_some();
        self.independent_review_scope(state).await.is_some()
            || (!gated && (self.config.reviewer.is_some() || self.critic_reviewer(task).is_some()))
    }

    /// Independent reviewer pass (H4a) and claim checks (H4b) at normal run
    /// completion. Returns `true` when NeedsFix findings were queued as a
    /// user message and the loop must continue; `false` ends the run
    /// normally. A reviewer error never fails the run: every such path
    /// records `Skipped`. Claim findings never extend the run: a claim-driven
    /// NeedsFix is recorded, but only the reviewer's own verdict queues a
    /// feedback round.
    async fn review_round(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let claims = self.run_claim_findings(state);
        // A gated independent review (`delegated`, `spec`, `auto`) that the
        // gate did not open leaves no review at all, whatever model is set.
        let scope = self.independent_review_scope(state).await;
        if scope.is_none() && self.config.review_gate_active().is_some() {
            self.record_claims_only(session_id, claims).await?;
            return Ok(false);
        }
        // An explicit reviewer wins over the `critic` role (H7c).
        let reviewer = self
            .config
            .reviewer
            .clone()
            .or_else(|| self.critic_reviewer(task))
            .or_else(|| {
                // `[review] independent` with no reviewer model: the lead
                // model reviews (empty model = the parent's routing).
                scope.is_some().then(crate::ReviewerConfig::default)
            })
            .map(|mut r| {
                if let Some(rounds) = self.config.review_max_rounds {
                    r.max_rounds = rounds;
                }
                r
            });
        let Some(reviewer) = reviewer else {
            self.record_claims_only(session_id, claims).await?;
            return Ok(false);
        };
        let Some(reviewed) = self
            .run_reviewer(session_id, task, state, &reviewer, scope)
            .await?
        else {
            self.record_claims_only(session_id, claims).await?;
            return Ok(false);
        };
        let reviewer_verdict = reviewed.verdict;
        let (verdict, findings) = review::merge_claims(reviewer_verdict, reviewed.findings, claims);
        self.record_review(session_id, verdict, findings.clone(), &reviewed.model)
            .await?;

        // Feedback only while the round bound, the turn headroom and the
        // budgets all leave the loop able to service the fix.
        let can_feed_back = reviewer_verdict == ReviewVerdict::NeedsFix
            && state.review_feedback_rounds < reviewer.max_rounds
            && state.turns < self.config.max_turns
            && !state.governor.exceeded()
            && !self
                .config
                .max_cost_usd
                .is_some_and(|cap| state.spend_usd > cap);
        if !can_feed_back {
            return Ok(false);
        }
        state.review_feedback_rounds += 1;
        // Persisted as a user message, like the finish gate's feedback.
        let feedback = Message::user(review::feedback_message(&findings));
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: feedback.clone(),
                },
            )
            .await?;
        state.transcript.push(feedback);
        Ok(true)
    }

    /// Record the claim checks alone, under model `rules`, when no reviewer
    /// result is recorded. No claim findings records nothing.
    async fn record_claims_only(
        &self,
        session_id: SessionId,
        claims: Vec<teumi_types::Finding>,
    ) -> Result<()> {
        if claims.is_empty() {
            return Ok(());
        }
        let (verdict, findings) = review::merge_claims(ReviewVerdict::Pass, Vec::new(), claims);
        self.record_review(session_id, verdict, findings, "rules")
            .await
    }

    /// Claim checks (H4b) on the final answer. Only runs once a file-mutating
    /// tool ran; a read-only answer makes no claim this check cares about.
    fn run_claim_findings(&self, state: &RunLoopState) -> Vec<teumi_types::Finding> {
        if !state.ran_file_mutation {
            return Vec::new();
        }
        review::claim_findings(&state.answer, &state.run_facts)
    }

    /// One tool-less model turn for team mode (V3): the plan call and the
    /// reviewer pass on the merged diff. `role_model` (a configured model id)
    /// resolves through [`Self::role_choice`]; `None` routes by `action`. The
    /// result is the text, its usage and its model, or `None` when the model
    /// does not resolve or the provider fails (the caller records a skip).
    pub(crate) async fn team_turn(
        &self,
        task: &str,
        action: ActionKind,
        role: &str,
        role_model: Option<&str>,
        system: &str,
        prompt: String,
    ) -> Option<(String, Usage, String)> {
        let base = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action,
            context_tokens: estimate_tokens(system) + estimate_tokens(&prompt),
            budget_remaining_usd: None,
        });
        let choice = match role_model {
            Some(model) => self.role_choice(base, model, role)?,
            None => base,
        };
        let (provider, model) = self.resolve_provider(&choice).ok()?;
        let request = Arc::new(TurnRequest {
            model: model.clone(),
            system: system.to_string(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            max_tokens: self.output_cap(&model),
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: None,
        });
        match turn_unobserved(&provider, request).await {
            Ok(response) => Some((response.text, response.usage, model)),
            Err(err) => {
                tracing::warn!(error = %err, role, "team turn failed; stage skipped");
                None
            }
        }
    }

    /// The reviewer call (H4a). `None` when no review applies (wrong phase,
    /// nothing mutated, verification given up, budget exhausted). Otherwise
    /// the outcome to record; `Skipped` whenever the review could not run.
    async fn run_reviewer(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
        reviewer: &crate::ReviewerConfig,
        scope: Option<ReviewScope>,
    ) -> Result<Option<ReviewedDiff>> {
        // Build phase only, and only after a file-mutating tool actually ran.
        let changed_files = state.ran_file_mutation
            || (self.config.review_independent && state.delegated_work)
            || (scope.is_some() && !state.delegated_files.is_empty());
        if self.config.phase() != Phase::Build || !changed_files {
            return Ok(None);
        }
        // The finish gate gave up with verification still failing: the
        // escalation owns that outcome, the reviewer does not run.
        if state.mutated_this_run && state.verify_rounds >= MAX_VERIFY_ROUNDS {
            return Ok(None);
        }
        // Abnormal stops never get a review: budget, spend cap, and no
        // turn headroom left to service a feedback round.
        if state.governor.exceeded()
            || state.turns >= self.config.max_turns
            || self
                .config
                .max_cost_usd
                .is_some_and(|cap| state.spend_usd > cap)
        {
            return Ok(None);
        }

        // Only the model part of `provider::model` reaches the wire and the
        // records; the provider is resolved below.
        let model = model_part(&reviewer.model).to_string();
        let Some(diff) = self.collect_review_diff().await else {
            return Ok(Some(ReviewedDiff::skipped(model)));
        };

        if let Some(scope) = scope {
            // A delegated-only gate reviews just what delegated work changed.
            let files = match scope {
                ReviewScope::Full => None,
                ReviewScope::Files(files) => Some(files),
            };
            return self
                .run_independent_reviewer(session_id, task, state, reviewer, &diff, files)
                .await;
        }

        // Provider resolution mirrors the escalation turn: the reviewer model's
        // provider (explicit, catalog, else the selector's), the model swapped
        // in; a model that does not resolve to itself is not silently run
        // elsewhere (Skipped).
        let prompt = review::build_review_prompt(task, &diff);
        let context_tokens = estimate_tokens(review::REVIEWER_SYSTEM) + estimate_tokens(&prompt);
        let mut choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens,
            budget_remaining_usd: self
                .config
                .max_cost_usd
                .map(|cap| (cap - state.spend_usd).max(0.0)),
        });
        let Some((provider_id, _)) = self.resolve_model_ref(&reviewer.model, &choice.provider)
        else {
            return Ok(Some(ReviewedDiff::skipped(model.clone())));
        };
        choice.provider = provider_id;
        choice.model = model.clone();
        choice.reason = format!("review: independent reviewer → {model}");
        choice.confident = true;
        let (provider, _) = match self.resolve_provider(&choice) {
            Ok(resolved) if resolved.1 == model => resolved,
            _ => {
                tracing::warn!(model = %model, "reviewer model did not resolve; review skipped");
                return Ok(Some(ReviewedDiff::skipped(model.clone())));
            }
        };

        // ONE tool-less call. Its usage is counted like any other turn.
        let request = Arc::new(TurnRequest {
            model: model.clone(),
            system: review::REVIEWER_SYSTEM.to_string(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            max_tokens: self.output_cap(&model),
            // Reviewer stays on the provider default (H7a): an independent
            // check must not inherit the main run's thinking budget.
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: None,
        });
        tracing::info!(provider = provider.id(), model = %model, "review turn: independent reviewer");
        let turn_started = std::time::Instant::now();
        let response = match turn_unobserved(&provider, request).await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(error = %err, "review turn failed; review skipped");
                return Ok(Some(ReviewedDiff::skipped(model.clone())));
            }
        };

        state.turns += 1;
        state.governor.feed_turn(response.usage);
        add_usage(&mut state.total, &response.usage);
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage: response.usage,
                },
            )
            .await?;
        if !state.models_used.contains(&model) {
            state.models_used.push(model.clone());
        }
        let turn_cost = self.turn_cost_usd(&model, &response.usage);
        state.spend_usd += turn_cost;
        self.store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: provider.id().to_string(),
                    model: model.clone(),
                    prompt_hash: None,
                    latency_ms: Some(turn_started.elapsed().as_millis() as u64),
                    cost_usd: Some(turn_cost),
                    usage: Some(response.usage),
                    verifier: None,
                    failure_label: None,
                    tool_timings: Vec::new(),
                },
            )
            .await?;

        let (verdict, findings) = review::parse_review(&response.text);
        Ok(Some(ReviewedDiff {
            verdict,
            findings,
            model,
        }))
    }

    /// Independent review (`[review] independent`): one fresh-context child
    /// run that sees the task, the full diff and the spec files, with
    /// read-only tools and a test-only bash. Its usage joins the run totals
    /// under `review (model)`. Every failure records `Skipped`.
    async fn run_independent_reviewer(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
        reviewer: &crate::ReviewerConfig,
        diff: &str,
        scope: Option<Vec<String>>,
    ) -> Result<Option<ReviewedDiff>> {
        // The scoped review sees only the delegated files' diff.
        let scoped_diff = scope
            .as_ref()
            .map(|files| review::restrict_diff(diff, files));
        if scoped_diff.as_deref().is_some_and(|d| d.trim().is_empty()) {
            return Ok(None);
        }
        let diff = scoped_diff.as_deref().unwrap_or(diff);
        let (max_tokens, max_turns) = if scope.is_some() {
            (DELEGATED_REVIEW_MAX_TOKENS, DELEGATED_REVIEW_MAX_TURNS)
        } else {
            (INDEPENDENT_REVIEW_MAX_TOKENS, INDEPENDENT_REVIEW_MAX_TURNS)
        };
        // Tokens left in the run's budget; a review must fit in what remains.
        let remaining = self
            .config
            .max_total_tokens
            .saturating_sub(state.total.total());
        let budget = remaining.min(max_tokens);
        let label_model = match reviewer.model.is_empty() {
            true => self.reader_base(task).model,
            false => model_part(&reviewer.model).to_string(),
        };
        if budget < INDEPENDENT_REVIEW_MIN_TOKENS {
            tracing::warn!(
                remaining,
                "independent review skipped: token budget nearly spent"
            );
            return Ok(Some(ReviewedDiff::skipped(label_model)));
        }

        let system = review::INDEPENDENT_REVIEWER_SYSTEM;
        let Some((_, persona)) = self.reader_persona(task, reviewer, system, max_turns) else {
            return Ok(Some(ReviewedDiff::skipped(label_model)));
        };

        let (engine, task_text, diff_text) = (self.clone(), task.to_string(), diff.to_string());
        let specs =
            fsguard::run_within(&self.config.working_dir, fsguard::CHECK_LIMIT, move || {
                engine.collect_spec_docs(&task_text, &diff_text)
            })
            .await
            .unwrap_or_default();
        let specs_text = review::render_spec_context(&specs);
        let prompt = match &scope {
            Some(files) => review::build_delegated_prompt(task, diff, &specs_text, files),
            None => review::build_independent_prompt(task, diff, &specs_text),
        };
        tracing::info!(model = %label_model, "review turn: independent reviewer (fresh context)");
        // Boxed: the review child runs a whole engine loop (a recursive future).
        let handle = self.spawn_handle(state);
        let owner = crate::subagent::ChildOwner::for_session(Some(session_id));
        let child = Box::pin(crate::subagent::review_child(
            owner, &handle, &prompt, &persona, budget,
        ));
        let report = child.await;
        let Some((brief, model)) = self
            .charge_reader(session_id, report, &label_model, state)
            .await?
        else {
            tracing::warn!("independent review failed; review skipped");
            return Ok(Some(ReviewedDiff::skipped(label_model)));
        };
        let (verdict, findings) = review::parse_independent_review(&brief);
        Ok(Some(ReviewedDiff {
            verdict,
            findings,
            model,
        }))
    }

    /// What a reader in a fresh context runs on when no model is set for it.
    fn reader_base(&self, task: &str) -> ModelChoice {
        self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens: 1_000,
            budget_remaining_usd: None,
        })
    }

    /// A reader in a fresh context: its system prompt, its turns and, when a
    /// model is set for it, that model and its provider. The name is the
    /// model's, for the log. `None` when that model does not resolve.
    fn reader_persona(
        &self,
        task: &str,
        reader: &crate::ReviewerConfig,
        system: &str,
        max_turns: u32,
    ) -> Option<(String, crate::PersonaSpec)> {
        let base = self.reader_base(task);
        let mut persona = crate::PersonaSpec {
            system: Some(system.to_string()),
            max_turns: Some(max_turns),
            ..crate::PersonaSpec::default()
        };
        if reader.model.is_empty() {
            return Some((base.model, persona));
        }
        let (provider, wire) = self.resolve_model_ref(&reader.model, &base.provider)?;
        persona.model = Some(wire);
        persona.provider = Some(provider);
        Some((model_part(&reader.model).to_string(), persona))
    }

    /// Charge a reader's run to this one, under `review (model)`: its reply
    /// and its model. `None` when it failed or was stopped, which still spent
    /// tokens.
    async fn charge_reader(
        &self,
        session_id: SessionId,
        report: Result<crate::subagent::ExploreReport>,
        label_model: &str,
        state: &mut RunLoopState,
    ) -> Result<Option<(String, String)>> {
        let (spent, brief) = match report {
            Ok(report) => (
                Some(crate::subagent::ChildSpend::of(&report)),
                (!report.killed).then_some(report.brief),
            ),
            Err(error) => (crate::subagent::failed_spend(&error), None),
        };
        let mut model = label_model.to_string();
        if let Some(spent) = spent.filter(|s| brief.is_some() || s.usage.total() > 0) {
            if !spent.model.is_empty() {
                model = spent.model;
            }
            add_usage(&mut state.total, &spent.usage);
            state.spend_usd += spent.spend_usd;
            self.store
                .append(
                    session_id,
                    &SessionEvent::Usage {
                        model: format!("review ({model})"),
                        usage: spent.usage,
                    },
                )
                .await?;
            if brief.is_some() {
                state.turns += 1;
                state.governor.feed_turn(spent.usage);
                if !state.models_used.contains(&model) {
                    state.models_used.push(model.clone());
                }
            }
        }
        Ok(brief.map(|brief| (brief, model)))
    }

    /// Spec and contract texts for the independent reviewer: files the task
    /// or the diff names (`SPEC.md`, `MIGRATION.md`), then the doc comment at
    /// the top of each changed file. Paths are confined to the working
    /// directory, symlinks are not followed, and the total is capped.
    fn collect_spec_docs(&self, task: &str, diff: &str) -> Vec<review::SpecDoc> {
        let dir = &self.config.working_dir;
        let changed = review::changed_paths(diff);
        let mut docs = Vec::new();
        for path in review::referenced_spec_paths(task, diff) {
            // A changed doc is already in the diff.
            if changed.contains(&path) {
                continue;
            }
            if let Some(text) = read_confined_text(dir, &path, review::SPEC_DOC_MAX_BYTES) {
                docs.push(review::SpecDoc { path, text });
            }
        }
        let mut heads = String::new();
        for path in changed.iter().take(INDEPENDENT_REVIEW_DOC_FILES) {
            if let Some(text) = read_confined_text(dir, path, 8 * review::SPEC_DOC_MAX_BYTES) {
                let head = review::top_doc_comment(&text, 1_500);
                if !head.is_empty() {
                    heads.push_str(&head);
                    heads.push('\n');
                    docs.push(review::SpecDoc {
                        path: format!("{path} (top doc comment)"),
                        text: head,
                    });
                }
            }
        }
        // A doc comment that points at a spec file ("see SPEC.md") brings it in.
        for path in review::referenced_spec_paths("", &heads) {
            if changed.contains(&path) || docs.iter().any(|d| d.path == path) {
                continue;
            }
            if let Some(text) = read_confined_text(dir, &path, review::SPEC_DOC_MAX_BYTES) {
                docs.push(review::SpecDoc { path, text });
            }
        }
        docs
    }

    /// Append one `Review` event (H4a).
    async fn record_review(
        &self,
        session_id: SessionId,
        verdict: ReviewVerdict,
        findings: Vec<teumi_types::Finding>,
        model: &str,
    ) -> Result<()> {
        self.store
            .append(
                session_id,
                &SessionEvent::Review {
                    verdict,
                    findings,
                    model: model.to_string(),
                },
            )
            .await
    }

    /// The diff the reviewer sees: the injected source when configured,
    /// else `git diff --no-color` in the working dir. Empty means no review.
    async fn collect_review_diff(&self) -> Option<String> {
        let diff = self.raw_review_diff().await;
        (!diff.trim().is_empty()).then_some(diff)
    }

    /// The working-tree diff as the reviewer would see it; empty when there
    /// is none or git is unavailable.
    async fn raw_review_diff(&self) -> String {
        match &self.config.review_diff_source {
            Some(source) => (source.as_ref())().map(truncate_review_diff),
            None => git_diff_text(&self.config.working_dir).await,
        }
        .unwrap_or_default()
    }

    /// Whether, and over what, this run gets the independent review. Always
    /// under `independent = true` (full diff). A gated mode opens when its
    /// trigger holds: `delegated` (a delegate call changed files; scoped to
    /// them), `spec` (the task or a changed file's doc comment cites a spec
    /// or contract), `auto` (spec, delegated, or more than
    /// `review_min_files` changed files). A change of at most
    /// `review_skip_max_lines` lines that a verification command passed
    /// after is never reviewed in a gated mode.
    async fn independent_review_scope(&self, state: &RunLoopState) -> Option<ReviewScope> {
        if self.config.review_independent {
            return Some(ReviewScope::Full);
        }
        let gate = self.config.review_gate_active()?;
        let delegated = !state.delegated_files.is_empty();
        if gate == crate::ReviewGate::Delegated && !delegated {
            return None;
        }
        let diff = self.raw_review_diff().await;
        if diff.trim().is_empty() {
            return None;
        }
        if state.passing_check_since_mutation
            && review::changed_line_count(&diff) <= self.config.review_skip_max_lines
        {
            tracing::info!("independent review skipped: tiny change, verification passed");
            return None;
        }
        let paths = review::changed_paths(&diff);
        let wide = gate == crate::ReviewGate::Auto && paths.len() > self.config.review_min_files;
        let spec = gate != crate::ReviewGate::Delegated
            && (review::task_cites_spec(&state.own_words)
                || !self.scan_contract_files(paths).await.is_empty());
        match gate {
            crate::ReviewGate::Spec => spec.then_some(ReviewScope::Full),
            crate::ReviewGate::Delegated => Some(ReviewScope::Files(state.delegated_files.clone())),
            crate::ReviewGate::Auto => {
                if spec || wide {
                    Some(ReviewScope::Full)
                } else {
                    delegated.then(|| ReviewScope::Files(state.delegated_files.clone()))
                }
            }
        }
    }

    /// ONE best-effort escalation turn after the finish gate exhausted its
    /// feedback rounds (`escalate_on_check_failure` set): the configured
    /// model re-checks every concrete requirement and its answer REPLACES
    /// the run answer on success. Every failure mode degrades to "keep the
    /// pre-escalation answer" (warned, `Ok` returned) — the gate's give-up
    /// note in `answer` is already an honest end state, so a failed
    /// escalation must never destroy it, let alone fail the run.
    ///
    /// Shape mirrors [`Self::run_compaction`]: a harness-initiated model
    /// call outside the main loop (plain `provider.turn`, full usage
    /// accounting by the caller's locals). Tool-less by design: a single
    /// turn cannot service tool calls it provokes, and a persisted
    /// assistant message with unanswered tool_calls would break provider
    /// request building on resume (the same orphan-record concern that
    /// keeps the gate's feedback a user message).
    ///
    /// Store errors propagate (infrastructure — the run is already broken);
    /// provider/resolution failures are swallowed here.
    async fn run_escalation_turn(
        &self,
        session_id: SessionId,
        task: &str,
        system: &str,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let escalation_model = self
            .config
            .escalate_on_check_failure
            .clone()
            .ok_or_else(|| {
                Error::Config(
                    "escalation turn requested without `escalate_on_check_failure`".into(),
                    "set `escalate_on_check_failure` in the engine config".into(),
                )
            })?;

        // The escalation model's provider (explicit `provider::`, catalog,
        // else the selector's for a Chat action), then the usual
        // resolve_provider ladder. Unresolvable = keep the pre-escalation
        // answer, as every other escalation failure does.
        let context_tokens = estimate_context_tokens(system, &[], &state.transcript);
        let mut choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens,
            budget_remaining_usd: self
                .config
                .max_cost_usd
                .map(|cap| (cap - state.spend_usd).max(0.0)),
        });
        let Some((provider_id, escalation_wire)) =
            self.resolve_model_ref(&escalation_model, &choice.provider)
        else {
            return Ok(());
        };
        choice.provider = provider_id;
        choice.model = escalation_wire.clone();
        choice.reason = format!(
            "escalation: verification failed after {MAX_VERIFY_ROUNDS} rounds → {escalation_model}"
        );
        choice.confident = true;
        let (provider, model) = self.resolve_provider(&choice)?;
        // resolve_provider's fallback swaps the MODEL when the selector's
        // provider is unregistered — an escalation that silently runs on
        // default_model would lie about "the escalation model re-checked
        // this". Abort the escalation instead; the old answer survives.
        if model != escalation_wire {
            tracing::warn!(
                requested = %escalation_model,
                resolved = %model,
                "escalation model did not resolve; keeping the pre-escalation answer"
            );
            return Ok(());
        }

        self.store
            .append(
                session_id,
                &SessionEvent::ModelSelected {
                    model: model.clone(),
                    reason: choice.reason.clone(),
                    action: Some(format!("{:?}", ActionKind::Chat)),
                    context_tokens: Some(context_tokens),
                },
            )
            .await?;

        // Handoff to the escalated model, persisted as a user message (the
        // gate's feedback pattern): resume and compaction rebuild the
        // transcript from the event log, so the escalation's context must
        // live in a `Message` event, not in a transient.
        let handoff = Message::user(format!(
            "Verification failed after {MAX_VERIFY_ROUNDS} feedback rounds. This run is \
             escalated to `{model}` for one re-check: re-read the ORIGINAL task and verify \
             every concrete requirement against the evidence above, then give the corrected \
             final answer."
        ));
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: handoff.clone(),
                },
            )
            .await?;
        state.transcript.push(handoff);

        let messages = self.turn_messages(state, &model);
        let request = std::sync::Arc::new(TurnRequest {
            model: model.clone(),
            system: format!("{system}{ESCALATION_SYSTEM_ADDENDUM}"),
            messages,
            // No tools: see the doc comment — a tool call the harness
            // cannot service must not be provoked.
            tools: Vec::new(),
            max_tokens: self.output_cap(&model),
            effort: self.config.effort(),
            reasoning_summary: self.config.reasoning_summary,
            uncached_tail: 0,
            place: Some(state.place()),
        });
        tracing::info!(
            provider = provider.id(),
            model = %model,
            "escalation turn: re-checking after verification failure"
        );
        let turn_started = std::time::Instant::now();
        // Best-effort by contract: a provider failure keeps the
        // pre-escalation answer (which already carries the gate's give-up
        // note) and ends the run — never a failed run for a bonus turn.
        let response = match turn_unobserved(&provider, request).await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "escalation turn failed; keeping the pre-escalation answer"
                );
                return Ok(());
            }
        };

        // Honest accounting to the token: the escalation's usage joins the
        // governor, the run totals, the event log and the USD spend exactly
        // like a main-loop turn (compaction precedent).
        state.turns += 1;
        state.governor.feed_turn(response.usage);
        add_usage(&mut state.total, &response.usage);
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage: response.usage,
                },
            )
            .await?;
        if !state.models_used.contains(&model) {
            state.models_used.push(model.clone());
        }
        let turn_cost = self.turn_cost_usd(&model, &response.usage);
        state.spend_usd += turn_cost;
        self.store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: provider.id().to_string(),
                    model: model.clone(),
                    // No prompt hash: the one-off system addendum breaks the
                    // stable-prefix contract the hash audits — recording a
                    // divergent hash would read as a cache bug, not the
                    // exceptional turn it is.
                    prompt_hash: None,
                    latency_ms: Some(turn_started.elapsed().as_millis() as u64),
                    cost_usd: Some(turn_cost),
                    usage: Some(response.usage),
                    verifier: None,
                    failure_label: None,
                    tool_timings: Vec::new(),
                },
            )
            .await?;

        // Record the escalated answer as the assistant message it stands
        // for (transcript stays rebuildable from the log).
        let assistant = Message {
            role: Role::Assistant,
            content: response.text.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
            provider_blocks: response.provider_blocks.clone(),
        };
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: assistant.clone(),
                },
            )
            .await?;
        state.transcript.push(assistant);

        // An empty escalation is no replacement: models that refuse or
        // truncate yield "" and the honest give-up note must survive it.
        if response.text.trim().is_empty() {
            tracing::warn!("escalation turn returned no text; keeping the pre-escalation answer");
            return Ok(());
        }
        state.answer = response.text;
        Ok(())
    }

    /// Execute one model tool call, reusing a speculative result computed
    /// mid-stream when (tool, args) match exactly. The deny list is
    /// re-checked here: a result speculated before the dispatch must never
    /// smuggle a denied tool's output into the transcript.
    async fn dispatch_tool_call(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        speculative: &std::collections::HashMap<String, ToolOutcome>,
        speculation_ok: bool,
    ) -> (ToolOutcome, bool) {
        // `speculation_ok` is false when a file-mutating call precedes this
        // one in the same turn: the mid-stream result may be stale.
        if speculation_ok
            && speculative::SPECULATIVE_TOOLS.contains(&call.name.as_str())
            && !self.config.approvals.denies(&call.name)
        {
            if let Some(outcome) = speculative.get(&speculative::speculative_key(call)) {
                // The empty error is the driver's placeholder: a task that
                // panicked before overwriting it must NOT feed the model an
                // empty tool result - fall through and execute for real
                // (cycle-2 audit M6).
                if !(outcome.is_error && outcome.content.is_empty()) {
                    tracing::info!(tool = %call.name, "speculative hit: reuse mid-stream result");
                    // Speculation only covers read-only tools, so nothing
                    // mutated here.
                    return (outcome.clone(), false);
                }
                tracing::warn!(tool = %call.name, "speculative placeholder left by a panicked task - re-executing");
            }
        }
        self.execute_tool_with_hooks(session_id, call, ctx, false)
            .await
            .unwrap_or_else(|err| (ToolOutcome::err(err.to_string()), false))
    }

    /// One compaction pass (X1, PLAN.md §4.10): load the session's events,
    /// render everything older than the policy tail
    /// ([`compact::older_transcript_text`]), summarize it with a routed
    /// cheap-model call (`ActionKind::Summarize`, small output cap, no
    /// tools), cap the summary ([`compact::cap_summary`]), append the
    /// `Compaction` event plus its `Usage` event, and return the rebuilt
    /// transcript: `[compact state] + recent tail verbatim`.
    ///
    /// Bitmap compaction (additive): when the policy allows it and
    /// `next_model` — the model selected for the turn AFTER the compaction —
    /// is vision-capable, the same older-transcript text is also rendered as
    /// one pixel-font PNG and attached to the compact-state message, so the
    /// model reads the full pruned history from a single image instead of
    /// the lossy summary alone. The text summary is always kept.
    ///
    /// `Ok(None)` means there was nothing older than the tail to summarize —
    /// no provider call, no events, no interval reset. The caller feeds the
    /// returned usage into the budget governor and run totals.
    ///
    /// With `live` ([`Self::live_turn`]) and the summary going to the model
    /// of the run, the ask follows the conversation itself, which the
    /// provider then reads from its cache; the rendered text is the fallback.
    async fn run_compaction(
        &self,
        session_id: SessionId,
        task: &str,
        next_model: &str,
        live: Option<(Arc<dyn ModelProvider>, TurnRequest)>,
    ) -> Result<Option<CompactionOutcome>> {
        let events = self.rewound_events(session_id).await?;
        self.compact_events(session_id, task, &events, next_model, None, live)
            .await
    }

    /// Compact the running conversation and charge the call to the run.
    /// `false` when there was nothing to shorten.
    async fn compact_run(
        &self,
        session_id: SessionId,
        task: &str,
        next_model: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let live = self.live_turn(state);
        let Some(outcome) = self
            .run_compaction(session_id, task, next_model, live)
            .await?
        else {
            return Ok(false);
        };
        state.governor.feed_turn(outcome.usage);
        state.spend_usd += self.turn_cost_usd(&outcome.model, &outcome.usage);
        add_usage(&mut state.total, &outcome.usage);
        if !state.models_used.contains(&outcome.model) {
            state.models_used.push(outcome.model);
        }
        state.transcript = outcome.transcript;
        state.turns_since_compaction = 0;
        state.summed_up = true;
        Ok(true)
    }

    /// The session's event log as a resume sees it: the rewind view applied,
    /// so a rewound range is never summarized back into context.
    pub(crate) async fn rewound_events(&self, session_id: SessionId) -> Result<Vec<SessionEvent>> {
        let events = self.store.load(session_id).await?;
        Ok(rewind_view(
            &events,
            self.config.resume_from_event,
            self.config.resume_skip_end,
            &self.config.resume_skip_ranges,
        )
        .into_owned())
    }

    /// The shared compaction routine (autocompaction and `compact_session`):
    /// summarize everything in `events` older than the kept tail, persist the
    /// `Compaction` and `Usage` events, and return the rebuilt transcript.
    /// `events` is the rewound log. `Ok(None)` writes nothing and calls no
    /// provider when there is nothing older than the tail.
    async fn compact_events(
        &self,
        session_id: SessionId,
        task: &str,
        events: &[SessionEvent],
        next_model: &str,
        focus: Option<&str>,
        live: Option<(Arc<dyn ModelProvider>, TurnRequest)>,
    ) -> Result<Option<CompactionOutcome>> {
        let (older, _) = compact::split_older_tail(events, self.config.compaction.tail_messages);
        let summarized_count = older
            .iter()
            .filter(|event| is_transcript_item(event))
            .count();
        if summarized_count == 0 {
            tracing::debug!(session = %session_id, "compaction skipped: nothing older than the tail");
            return Ok(None);
        }
        let summarized_events = u32::try_from(summarized_count).unwrap_or(u32::MAX);
        // Only what the previous compaction did not already cover (A7),
        // capped so the summarizer request cannot outgrow its window.
        let older_text =
            compact::incremental_transcript_text(events, self.config.compaction.tail_messages);

        // Route the summarization (cheap model for Summarize per PLAN §4.3).
        let choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Summarize,
            context_tokens: estimate_tokens(&older_text),
            budget_remaining_usd: None,
        });
        let choice = self.with_role(choice, self.config.roles.summary.as_deref(), "summary");
        let (provider, model) = self.resolve_provider(&choice)?;

        let max_tokens = self.answer_room(&model, COMPACTION_ANSWER_TOKENS);
        let live = live.filter(|(live_provider, request)| {
            request.model == model && live_provider.id() == provider.id()
        });
        let cached = match live {
            Some((provider, request)) => {
                self.summary_after_the_turn(session_id, provider, request, max_tokens)
                    .await?
            }
            None => (None, Usage::default()),
        };
        let (response, usage) = match cached {
            (Some(response), usage) => (response, usage),
            (None, mut usage) => {
                let request = std::sync::Arc::new(TurnRequest {
                    model: model.clone(),
                    system: compact::summarizer_prompt_for(focus),
                    messages: vec![Message::user(older_text.as_str())],
                    tools: Vec::new(),
                    max_tokens,
                    // Summarizer stays on the provider default (H7a).
                    effort: None,
                    reasoning_summary: false,
                    uncached_tail: 0,
                    place: None,
                });
                tracing::info!(
                    provider = provider.id(),
                    model = %model,
                    summarized_events,
                    "compaction turn: summarizing older transcript"
                );
                let response = turn_unobserved(&provider, request).await?;
                add_usage(&mut usage, &response.usage);
                (response, usage)
            }
        };

        // Cap the summary before it is persisted (char boundary + marker).
        // An empty one would leave the model with nothing of its earlier
        // work, so the end of that work stands in for it.
        let max_bytes = self.config.compaction.summary_max_bytes;
        let summary = if response.text.trim().is_empty() {
            tracing::warn!(session = %session_id, "the compaction came back empty; keeping the end of the older transcript");
            compact::stand_in_summary(task, &older_text, max_bytes)
        } else {
            compact::cap_summary(&response.text, max_bytes)
        };

        self.store
            .append(
                session_id,
                &SessionEvent::Compaction {
                    summary: summary.clone(),
                    summarized_events,
                },
            )
            .await?;
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage,
                },
            )
            .await?;
        crate::first_read::read_again(session_id);

        // Rebuild the in-memory transcript: one compact-state user message
        // replaces everything summarized, then the recent tail verbatim.
        // The bitmap (when gated in below) rides on that message only — the
        // persisted `Compaction` event stays text-shaped, so old logs and
        // non-vision resumes are unaffected.
        let mut compact_message = compact_state(&summary, &events[..older.len()]);
        if let Some(bitmap) = self.compaction_bitmap(&older_text, next_model) {
            compact_message.attachments.push(bitmap);
        }
        // The kept tail goes through the same prune a resume applies: a
        // tool call an earlier interrupt left unanswered is still in the
        // log, and a rebuilt transcript that carries it is rejected by the
        // provider. No call of THIS run is unanswered here: compaction runs
        // between turns, after every result of the last turn was logged.
        let tail = prune_unanswered_tool_calls(&events[older.len()..]);
        let mut transcript = Vec::with_capacity(tail.len() + 1);
        transcript.push(compact_message);
        transcript.extend(events_to_messages(tail.iter()));

        // Debug-level: the CLI surfaces the user-facing `compacted: …
        // (est. saved ~… tok)` line itself (X3); this is the verbose detail.
        tracing::debug!(session = %session_id, summarized_events, "compaction summarized the older transcript");

        Ok(Some(CompactionOutcome {
            transcript,
            usage,
            model,
        }))
    }

    /// The summary, asked for as one more message after the run's own
    /// request: same system prompt, tools, messages and settings, so the
    /// provider reads all of it from its prompt cache. `None` when no summary
    /// came of it (an error, a tool call, another shape); the caller then
    /// asks the plain way. The usage counts either way.
    async fn summary_after_the_turn(
        &self,
        session_id: SessionId,
        provider: Arc<dyn ModelProvider>,
        mut request: TurnRequest,
        max_tokens: u32,
    ) -> Result<(Option<TurnResponse>, Usage)> {
        request.messages.push(Message::user(compact::summary_ask()));
        request.uncached_tail = 1;
        request.max_tokens = max_tokens;
        request.place = None;
        match turn_unobserved(&provider, Arc::new(request)).await {
            Ok(response) => {
                let usage = response.usage;
                tracing::info!(
                    session = %session_id,
                    input = usage.input_tokens,
                    cached = usage.cached_input_tokens,
                    "compaction turn: asked after the conversation"
                );
                let summary = response.tool_calls.is_empty() && compact::has_shape(&response.text);
                Ok((summary.then_some(response), usage))
            }
            Err(err) => {
                tracing::warn!(error = %err, "compaction after the conversation failed; rendering it instead");
                Ok((None, Usage::default()))
            }
        }
    }

    /// The compact-state bitmap attachment, or `None` when it does not
    /// apply: the policy kill-switch is off, the next-turn model is not
    /// vision-capable (an unreadable image is pure token spend), or the
    /// older transcript misses the bitmap's caps (empty/oversize). Every
    /// refusal degrades to the text-only compact state — never an error.
    fn compaction_bitmap(&self, older_text: &str, next_model: &str) -> Option<crate::Attachment> {
        if !self.config.compaction.bitmap_compaction || !bitmap_compact::vision_capable(next_model)
        {
            tracing::debug!(
                model = %next_model,
                "compaction bitmap skipped (policy off or non-vision model)"
            );
            return None;
        }
        bitmap_compact::render_text_bitmap(older_text, bitmap_compact::COMPACT_BITMAP_WIDTH_PX)
    }

    /// Manual compaction (H9b, the `Compact` command) for an IDLE session:
    /// the same routine autocompaction runs ([`Self::compact_events`]), with
    /// the threshold and min-interval rule ignored. The starting context is
    /// rebuilt exactly as a resume would rebuild it (rewind view, orphan
    /// prune, compaction-aware reconstruction), so `tokens_before` is the
    /// occupancy the next request would carry. Too little history (nothing
    /// older than the kept tail) is a no-op: nothing is written.
    ///
    /// The caller must ensure no run is active on the session; this method
    /// does not take a run lock.
    ///
    /// `focus` is what the user wants kept in detail (`/compact <focus>`).
    pub async fn compact_session(
        &self,
        session_id: SessionId,
        focus: Option<&str>,
    ) -> Result<CompactOutcome> {
        if let Ok(mut stored) = self.store.load(session_id).await {
            if let Some(refusal) = crate::handoff::run_refusal(session_id, &stored) {
                return Err(Error::Session(refusal));
            }
            self.settle_cut_off_calls(session_id, &mut stored).await?;
        }
        let events = self.rewound_events(session_id).await?;
        let tool_specs = self.tools.specs_prompt();
        let system = self.system_prompt(session_id, false, &tool_specs).await?;
        let tokens_before = estimate_context_tokens(
            &system,
            &tool_specs,
            &resumed_transcript(&events, self.config.compaction.tail_messages),
        );
        // The next turn's model decides the bitmap gate; the default model
        // is the session's model when no run has selected another.
        let next_model = self.config.default_model.clone();
        // The summary is made of the whole messages; they are cut after it.
        let done = self
            .compact_events(session_id, "", &events, &next_model, focus, None)
            .await?;
        let cut = self.cut_long_messages(session_id, &events).await?;
        let rebuilt = match (cut, &done) {
            (true, _) => Some(resumed_transcript(
                &self.rewound_events(session_id).await?,
                self.config.compaction.tail_messages,
            )),
            (false, done) => done.as_ref().map(|done| done.transcript.clone()),
        };
        match rebuilt {
            None => Ok(CompactOutcome {
                compacted: false,
                tokens_before,
                tokens_after: tokens_before,
                usage: Usage::default(),
                note: "nothing to compact: history fits in the kept tail".into(),
            }),
            Some(transcript) => {
                let tokens_after = estimate_context_tokens(&system, &tool_specs, &transcript);
                Ok(CompactOutcome {
                    compacted: true,
                    tokens_before,
                    tokens_after,
                    usage: done.map(|done| done.usage).unwrap_or_default(),
                    note: format!("compacted: {tokens_before} -> {tokens_after} tokens"),
                })
            }
        }
    }

    /// Cuts the long messages of the user in what the model reads, and keeps
    /// each whole beside the session. Whether there were any.
    async fn cut_long_messages(
        &self,
        session_id: SessionId,
        events: &[SessionEvent],
    ) -> Result<bool> {
        let texts: Vec<(String, String)> = compact::long_messages(events)
            .into_iter()
            .map(|text| (compact::message_file(text), text.to_string()))
            .collect();
        if texts.is_empty() {
            return Ok(false);
        }
        let folder = match self.store.keep_texts(session_id, &texts) {
            Ok(folder) => folder.map(|folder| folder.display().to_string()),
            Err(error) => {
                tracing::warn!(session = %session_id, %error, "long messages stay whole");
                return Ok(false);
            }
        };
        let event = SessionEvent::LongMessagesCut { folder };
        self.store.append(session_id, &event).await?;
        Ok(true)
    }

    /// The session's context occupancy (H9b). `used` is the pre-flight
    /// estimate of the next request: system prompt, tool specs and the
    /// transcript a resume rebuilds. `window` is the cap the compaction
    /// trigger uses for the default model: the selector's `context_window`
    /// (falling back to `max_input_tokens`), never above `max_input_tokens`.
    /// Read-only: nothing is persisted.
    pub async fn context_gauge(&self, session_id: SessionId) -> Result<ContextGauge> {
        let events = self.rewound_events(session_id).await?;
        let tool_specs = self.tools.specs_prompt();
        let system = self.system_prompt(session_id, false, &tool_specs).await?;
        let used = estimate_context_tokens(
            &system,
            &tool_specs,
            &resumed_transcript(&events, self.config.compaction.tail_messages),
        );
        Ok(ContextGauge {
            used,
            window: self.context_window(used),
        })
    }

    /// The window the context meter measures against (see
    /// [`Self::context_gauge`]).
    pub fn context_window(&self, used: u64) -> u64 {
        let choice = self.selector.select(&SelectRequest {
            task: String::new(),
            action: ActionKind::Chat,
            context_tokens: used,
            budget_remaining_usd: None,
        });
        self.input_cap(&choice, false)
    }

    /// The most tokens a conversation may hold with the chosen model: the
    /// model's own cap when there is one, else `max_input_tokens`, and never
    /// more than its window. `refused`: the provider turned a prompt of this
    /// run down as too long, so the model's own cap no longer counts.
    fn input_cap(&self, choice: &ModelChoice, refused: bool) -> u64 {
        let cap = self
            .config
            .input_cap_lookup
            .as_ref()
            .filter(|_| !refused)
            .and_then(|lookup| lookup(&choice.model))
            .unwrap_or(self.config.max_input_tokens);
        choice.context_window.unwrap_or(cap).min(cap)
    }
}

/// The transcript a resume rebuilds from a (rewound) event log: orphaned
/// tool calls pruned, then the compaction-aware reconstruction. Shared by
/// [`Engine::compact_session`] and [`Engine::context_gauge`].
pub(crate) fn resumed_transcript(events: &[SessionEvent], tail_messages: usize) -> Vec<Message> {
    let (compact_state, tail, after) = context_parts(events, tail_messages);
    let mut messages: Vec<Message> = compact_state.into_iter().collect();
    // Pruned per part: a call and its result are always on the same side of
    // a compaction (it runs between turns), and the boundary is counted on
    // the unpruned log, exactly as the compaction recorded it.
    messages.extend(events_to_messages(prune_unanswered_tool_calls(tail).iter()));
    messages.extend(events_to_messages(
        prune_unanswered_tool_calls(after).iter(),
    ));
    messages
}

/// What a rebuilt context is made of: the last compaction's state message
/// (if any), the verbatim tail that compaction kept, and everything after
/// it. The tail starts where the `Compaction` event's `summarized_events`
/// count says it did when the compaction ran; only a count that does not fit
/// the log falls back to the `tail_messages` rule
/// ([`compact::compaction_boundary`]). Without a compaction all events are
/// "after".
fn context_parts(
    events: &[SessionEvent],
    tail_messages: usize,
) -> (Option<Message>, &[SessionEvent], &[SessionEvent]) {
    let last_compaction = events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, event)| match event {
            SessionEvent::Compaction {
                summary,
                summarized_events,
            } => Some((idx, summary, *summarized_events)),
            _ => None,
        });
    match last_compaction {
        None => (None, &[], events),
        Some((idx, summary, summarized_events)) => {
            let before = &events[..idx];
            let boundary = compact::compaction_boundary(before, summarized_events, tail_messages);
            let state = compact_state(summary, &before[..boundary]);
            (Some(state), &before[boundary..], &events[idx + 1..])
        }
    }
}

/// Result of one compaction pass: the rebuilt in-memory transcript plus the
/// compaction call's provider-reported usage and model for accounting.
struct CompactionOutcome {
    transcript: Vec<Message>,
    usage: Usage,
    model: String,
}

/// The user-role message that replaces the summarized older transcript. The
/// label is byte-stable: resumed sessions and tests match on it.
fn compact_state_message(summary: &str) -> Message {
    Message::user(format!("{COMPACTED_LABEL}\n{summary}"))
}

pub(crate) const COMPACTED_LABEL: &str = "Conversation compacted; summary of earlier work:";

/// [`compact_state_message`] with what a summary does not hold of the events
/// it stands for: the user's own words, pictures, and the names of documents.
fn compact_state(summary: &str, older: &[SessionEvent]) -> Message {
    let mut message = compact_state_message(summary);
    message.attachments = summarized_images(older);
    message.content.push_str(&compact::user_words(older));
    message.content.push_str(&summarized_documents(older));
    message
        .content
        .push_str(&crate::moving::after_summary(older));
    message
}

/// Whether the event carries transcript content (counts toward the tail).
pub(crate) fn is_transcript_item(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Task { .. }
            | SessionEvent::Message { .. }
            | SessionEvent::ToolResult { .. }
            | SessionEvent::UserShell { private: false, .. }
    )
}

/// Convert session events to transcript messages. A `Compaction` event
/// becomes the compact-state user message it stands for (so a verbatim tail
/// that spans an older compaction keeps its state); accounting events are
/// dropped.
/// sha256 over the exact wire bytes of (system + tool specs): the
/// prefix-stability key for cache-discipline auditing.
fn prompt_wire_hash(system: &str, tools: &[ToolSpec]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(system.as_bytes());
    if let Ok(wire) = serde_json::to_string(tools) {
        hasher.update(wire.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Rewrite a rewind-cut slice so every kept assistant `tool_use` has its
/// `tool_result`. The cut lands before abandoned results, but a MULTI-call
/// turn interleaves them (`[assistant(c1,c2), ToolResult(c1),
/// Checkpoint(c2), ToolResult(c2)]`): a tail-only trim still leaves c2
/// unanswered, and both provider APIs reject tool_use without tool_result
/// (cycle-2 audit H1; the cycle-3 adversarial pass caught the multi-call
/// gap). Tool calls without a result in the slice are dropped from their
/// assistant message; a message left with no calls AND no text disappears.
fn prune_unanswered_tool_calls(events: &[SessionEvent]) -> std::borrow::Cow<'_, [SessionEvent]> {
    let answered: std::collections::HashSet<&str> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    // Calls actually present in the slice; a result whose call is missing
    // is an orphan and would 400 the provider just like an unanswered call.
    let called: std::collections::HashSet<&str> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
                Some(message.tool_calls.iter().map(|c| c.id.as_str()))
            }
            _ => None,
        })
        .flatten()
        .collect();
    let needs_rewrite = events.iter().any(|e| match e {
        SessionEvent::Message { message, .. } => {
            message.role == Role::Assistant
                && message
                    .tool_calls
                    .iter()
                    .any(|c| !answered.contains(c.id.as_str()))
        }
        SessionEvent::ToolResult { call_id, .. } => !called.contains(call_id.as_str()),
        _ => false,
    });
    if !needs_rewrite {
        return std::borrow::Cow::Borrowed(events);
    }
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        match event {
            SessionEvent::Message { parent_id, message }
                if message.role == Role::Assistant
                    && message
                        .tool_calls
                        .iter()
                        .any(|c| !answered.contains(c.id.as_str())) =>
            {
                let mut kept = message.clone();
                kept.tool_calls.retain(|c| answered.contains(c.id.as_str()));
                if !kept.tool_calls.is_empty() || !kept.content.is_empty() {
                    out.push(SessionEvent::Message {
                        parent_id: *parent_id,
                        message: kept,
                    });
                }
            }
            // Checkpoints around the cut carry no context.
            SessionEvent::Checkpoint { .. } => {}
            // A result whose call is gone would be an orphan tool message.
            SessionEvent::ToolResult { call_id, .. } if !called.contains(call_id.as_str()) => {}
            other => out.push(other.clone()),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Puts a result where it belongs in a conversation: behind the answer that
/// asked for it and the results of that answer's earlier calls. The log has
/// results in the order the calls ended, and a `!` command can stand between.
/// A second result of one call is left out: providers refuse it.
fn push_result(messages: &mut Vec<Message>, result: Message) {
    let asked = messages.iter().rposition(|m| m.role == Role::Assistant);
    let place = asked.and_then(|asked| {
        let calls = &messages[asked].tool_calls;
        let nth = |m: &Message| {
            let id = m.tool_call_id.as_deref()?;
            calls.iter().position(|call| call.id == id)
        };
        let this = nth(&result)?;
        let behind = messages[asked + 1..].iter().map(nth);
        let earlier = behind.take_while(|other| other.is_some_and(|other| other < this));
        let place = asked + 1 + earlier.count();
        let next = messages.get(place);
        Some((place, next.and_then(nth) == Some(this)))
    });
    match place {
        Some((_, true)) => {}
        Some((place, false)) => messages.insert(place, result),
        None => messages.push(result),
    }
}

fn events_to_messages<'a>(events: impl IntoIterator<Item = &'a SessionEvent>) -> Vec<Message> {
    let mut messages = Vec::new();
    for event in events {
        match event {
            SessionEvent::TurnTrace { .. } => {}
            SessionEvent::Task { text, attachments } => {
                messages.push(Message::user_with_attachments(
                    text.clone(),
                    attachments.clone(),
                ));
            }
            SessionEvent::UserShell {
                command,
                output,
                private,
                ..
            } => {
                // A private `!!` command is shown to the user only: it is
                // skipped here, so it never reaches a TurnRequest.
                if !private {
                    messages.push(Message::user(user_shell_transcript(command, output)));
                }
            }
            SessionEvent::Message { message, .. } => messages.push(message.clone()),
            SessionEvent::ToolResult { call_id, outcome } => {
                push_result(&mut messages, Message::tool_result(call_id.clone(), outcome));
            }
            SessionEvent::Compaction { summary, .. } => {
                messages.push(compact_state_message(summary));
            }
            SessionEvent::Checkpoint { .. }
            | SessionEvent::ModelSelected { .. }
            // An ownership fact is not conversation content (C6c).
            | SessionEvent::HandedOff { .. }
            // A review verdict is not conversation content: its feedback
            // is persisted as its own `Message` event.
            | SessionEvent::Review { .. }
            | SessionEvent::Usage { .. } => {}
            // The plan is not a conversation message: `run_loop` re-injects
            // the current plan as a transient tail on every turn (H2a), so
            // raw plan writes stay out of the transcript.
            SessionEvent::Plan { .. } => {}
            // A team stage note is for the transcript only (never a message),
            // and so is what a run changed.
            SessionEvent::Progress { .. }
            | SessionEvent::ToolStarted { .. }
            | SessionEvent::Steered {}
            | SessionEvent::CommandStarted { .. }
            | SessionEvent::Changes { .. }
            | SessionEvent::Unknown(_) => {}
            // Already applied to the results (`context_use::without_dropped`).
            SessionEvent::OutputDropped { .. } | SessionEvent::LongMessagesCut { .. } => {}
            SessionEvent::Rewound { note, .. } | SessionEvent::Moved { note, .. } => {
                if !note.is_empty() {
                    messages.push(Message::user(note.clone()));
                }
            }
        }
    }
    messages
}

/// Rebuild the linear transcript from a session's event log (see
/// [`Engine::run_task_resuming`]).
///
/// Compaction-aware: everything before the LAST `Compaction` event collapses
/// into that event's compact-state message, plus the verbatim tail that was
/// never summarized (from the boundary the compaction recorded, see
/// [`context_parts`]), followed by every event after the compaction.
/// Sessions without compaction replay exactly as before. Nothing is pruned
/// here: a resume uses [`resumed_transcript`], which drops tool calls left
/// unanswered.
pub(crate) fn reconstruct_transcript(
    events: &[SessionEvent],
    tail_messages: usize,
) -> Vec<Message> {
    // The standing plan is not replayed here: `run_loop` re-injects the
    // current plan as a transient tail on every model turn (H2a).
    let (compact_state, tail, after) = context_parts(events, tail_messages);
    let mut messages: Vec<Message> = compact_state.into_iter().collect();
    messages.extend(events_to_messages(tail));
    messages.extend(events_to_messages(after));
    messages
}

/// The most recent plan in the log, if any.
fn latest_plan(events: &[SessionEvent]) -> Option<Vec<teumi_types::PlanItem>> {
    let plan = teumi_types::newest_plan(events);
    (!plan.is_empty()).then(|| plan.to_vec())
}

/// First line of the task, trimmed to ~[`TITLE_MAX_CHARS`] characters.
/// A session's title: the first line of its first task, cut to fit a list.
pub fn session_title(task: &str) -> String {
    let first_line = task.trim().lines().next().unwrap_or("").trim();
    let mut title: String = first_line.chars().take(TITLE_MAX_CHARS).collect();
    if first_line.chars().count() > TITLE_MAX_CHARS {
        title.push('…');
    }
    if title.is_empty() {
        title = "(empty task)".into();
    }
    title
}

/// Derive the routing action from the most recent tool call: mutating or
/// executing tools route to `Edit`, read-only search tools to `Search`,
/// anything else to `Chat`. Deliberately simple — richer heuristics live in
/// the router crate.
fn derive_action(messages: &[Message]) -> ActionKind {
    for message in messages.iter().rev() {
        if let Some(call) = message.tool_calls.last() {
            let name = call.name.as_str();
            return if name.contains("edit") || name.contains("write") || name.contains("bash") {
                ActionKind::Edit
            } else if name.contains("grep")
                || name.contains("glob")
                || name.contains("read")
                || name.contains("search")
                || name.contains("find")
            {
                ActionKind::Search
            } else {
                ActionKind::Chat
            };
        }
    }
    ActionKind::Chat
}

/// Upper bound of the pre-flight estimate for one image attachment. Above
/// what current providers charge for their largest accepted image, so the
/// estimate stays on the safe side.
const IMAGE_TOKEN_CEILING: u64 = 6_000;

pub(crate) fn estimate_context_tokens(
    system: &str,
    tools: &[ToolSpec],
    messages: &[Message],
) -> u64 {
    let mut tokens = estimate_tokens(system);
    if let Ok(json) = serde_json::to_string(tools) {
        tokens += estimate_tokens(&json);
    }
    for message in messages {
        tokens += estimate_tokens(&message.content);
        // Attachments ride the first user message as base64 blocks; the
        // pre-flight budget check must see them or a big image spend goes
        // unaccounted until the provider rejects the request (cycle-2 L5).
        for attachment in &message.attachments {
            match attachment {
                crate::Attachment::Image { data, .. } => {
                    // Providers bill an image by its pixels, a few thousand
                    // tokens at most, not by its base64 length. Counting
                    // bytes / 4 put a 600 KB screenshot at 150k tokens: the
                    // run failed pre-flight, and a compaction bitmap made
                    // the context look full again right after compacting.
                    tokens += (data.len() as u64).div_ceil(4).min(IMAGE_TOKEN_CEILING);
                }
                crate::Attachment::Document { text, .. } => {
                    tokens += estimate_tokens(text);
                }
            }
        }
        for call in &message.tool_calls {
            // Serialized-size estimate WITHOUT building the JSON string:
            // the per-turn pass walks every historical call, and the
            // to_string allocation per call was the O(context) churn
            // (2026-11-12 audit).
            tokens += estimate_tokens(&call.name) + 48 + json_serialized_len(&call.arguments);
        }
    }
    tokens
}

/// Approximate serialized-JSON byte length by traversal (no string built).
fn json_serialized_len(value: &serde_json::Value) -> u64 {
    use serde_json::Value;
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(n) => n.to_string().len() as u64,
        Value::String(s) => s.len() as u64 + 2,
        Value::Array(items) => {
            items.iter().map(json_serialized_len).sum::<u64>() + items.len() as u64 + 2
        }
        Value::Object(map) => {
            map.iter()
                .map(|(k, v)| k.len() as u64 + 3 + json_serialized_len(v))
                .sum::<u64>()
                + 2
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rewind_view_skips_only_the_abandoned_range() {
        use super::rewind_view;
        let ev = |t: &str| crate::SessionEvent::Task {
            text: t.into(),
            attachments: Vec::new(),
        };
        let events = vec![ev("a"), ev("b"), ev("c"), ev("d"), ev("e")];
        let texts = |v: &[crate::SessionEvent]| -> Vec<String> {
            v.iter()
                .map(|e| match e {
                    crate::SessionEvent::Task { text, .. } => text.clone(),
                    _ => String::new(),
                })
                .collect()
        };
        // No cut: everything.
        assert_eq!(texts(&rewind_view(&events, None, Some(3), &[])).len(), 5);
        // Cut only: the old meaning, everything from the cut is dropped.
        assert_eq!(texts(&rewind_view(&events, Some(2), None, &[])), ["a", "b"]);
        // Cut and end: [2, 4) abandoned, later work kept.
        assert_eq!(
            texts(&rewind_view(&events, Some(2), Some(4), &[])),
            ["a", "b", "e"]
        );
        // Restart (cut 0) keeps only post-restart work.
        assert_eq!(
            texts(&rewind_view(&events, Some(0), Some(3), &[])),
            ["d", "e"]
        );
        // End at or past the log end, or below the cut, never panics.
        assert_eq!(
            texts(&rewind_view(&events, Some(2), Some(99), &[])),
            ["a", "b"]
        );
        assert_eq!(
            texts(&rewind_view(&events, Some(4), Some(1), &[])),
            ["a", "b", "c", "d", "e"]
        );
        assert_eq!(texts(&rewind_view(&events, Some(99), None, &[])).len(), 5);
        // Earlier rewinds stay abandoned when a later one is recorded.
        assert_eq!(
            texts(&rewind_view(&events, Some(3), Some(4), &[(0, 1)])),
            ["b", "c", "e"]
        );
        assert_eq!(
            texts(&rewind_view(&events, None, None, &[(1, 3)])),
            ["a", "d", "e"]
        );
    }

    use super::*;
    use crate::{EngineConfig, Tool, ToolOutcome, ToolRegistry, TurnResponse};
    use async_trait::async_trait;
    use serde_json::json;

    #[test]
    fn prune_unanswered_tool_calls_trims_the_orphaned_rewind_tail() {
        use crate::ToolOutcome;
        let mut assistant_with_call = Message::assistant("reading the file");
        assistant_with_call.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        }];
        let events = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message: assistant_with_call,
            },
            SessionEvent::Checkpoint {
                path: "f".into(),
                prior_content_b64: None,
                event_index: 3,
                uncaptured: false,
            },
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome: ToolOutcome::ok("contents"),
            },
        ];
        // The rewind cut is at the checkpoint index: the slice keeps
        // [task, assistant(c1), checkpoint]. c1 was abandoned: the call is
        // stripped, the assistant's prose survives, the checkpoint goes.
        let pruned = prune_unanswered_tool_calls(&events[..3]);
        assert_eq!(pruned.len(), 2, "checkpoint dropped, prose kept");
        let kept = match &pruned[1] {
            SessionEvent::Message { message, .. } => message,
            other => panic!("expected assistant, got {other:?}"),
        };
        assert!(kept.tool_calls.is_empty());
        assert_eq!(kept.content, "reading the file");

        // MULTI-call turn (cycle-3 adversarial F2): results interleave, the
        // cut lands before the LAST result, and the kept assistant must
        // lose only the unanswered call - not the whole turn.
        let mut multi = Message::assistant("working on it");
        multi.tool_calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
            },
            ToolCall {
                id: "c2".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path": "b.rs"}),
            },
        ];
        let multi_events = [
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message: multi,
            },
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome: ToolOutcome::ok("a"),
            },
            SessionEvent::Checkpoint {
                path: "b.rs".into(),
                prior_content_b64: None,
                event_index: 4,
                uncaptured: false,
            },
            SessionEvent::ToolResult {
                call_id: "c2".into(),
                outcome: ToolOutcome::ok("b"),
            },
        ];
        // Cut before the abandoned c2 result: keep [task, assistant(-c2),
        // ToolResult(c1)].
        let pruned = prune_unanswered_tool_calls(&multi_events[..4]);
        assert_eq!(pruned.len(), 3, "checkpoint stripped, turn kept");
        let kept_calls = match &pruned[1] {
            SessionEvent::Message { message, .. } => &message.tool_calls,
            other => panic!("expected assistant, got {other:?}"),
        };
        assert_eq!(kept_calls.len(), 1, "c2 (unanswered) dropped");
        assert_eq!(kept_calls[0].id, "c1");

        // An answered run (full log) is untouched.
        assert_eq!(prune_unanswered_tool_calls(&events).len(), events.len());

        // Orphan result (its call is not in the slice): dropped, so no
        // tool message reaches the provider without an assistant call.
        let orphan = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::ToolResult {
                call_id: "gone".into(),
                outcome: ToolOutcome::ok("stray"),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("next"),
            },
        ];
        let pruned = prune_unanswered_tool_calls(&orphan);
        assert_eq!(pruned.len(), 2, "orphan result removed");
        assert!(!pruned
            .iter()
            .any(|e| matches!(e, SessionEvent::ToolResult { .. })));

        // A text-only trailing assistant stays.
        let text_only = vec![
            SessionEvent::Task {
                text: "t".into(),
                attachments: Vec::new(),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("done, no tools"),
            },
        ];
        assert_eq!(
            prune_unanswered_tool_calls(&text_only).len(),
            text_only.len()
        );
    }

    #[test]
    fn title_is_first_line_truncated() {
        assert_eq!(session_title("fix the bug"), "fix the bug");
        let long = format!("{}\nsecond line", "x".repeat(100));
        let title = session_title(&long);
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS + 1); // 60 chars + ellipsis
        assert!(title.ends_with('…'));
    }

    #[test]
    fn action_derivation_from_tool_names() {
        let search = vec![assistant_with_call("grep")];
        assert_eq!(derive_action(&search), ActionKind::Search);
        let edit = vec![assistant_with_call("edit")];
        assert_eq!(derive_action(&edit), ActionKind::Edit);
        let bash = vec![assistant_with_call("bash")];
        assert_eq!(derive_action(&bash), ActionKind::Edit);
        assert_eq!(derive_action(&[Message::user("hi")]), ActionKind::Chat);
        // No tool call at all in newer messages either.
        assert_eq!(derive_action(&[]), ActionKind::Chat);
    }

    fn assistant_with_call(name: &str) -> Message {
        let mut message = Message::assistant("working");
        message.tool_calls = vec![ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments: json!({}),
        }];
        message
    }

    #[test]
    fn estimate_covers_system_tools_and_transcript() {
        let tools = vec![ToolSpec {
            name: "t".into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![Message::user("abcd")]; // 1 token
        let est = estimate_context_tokens("abcdefgh", &tools, &messages); // 2 tokens + tools
        assert!(
            est > 3,
            "estimate must include the tool schema cost, got {est}"
        );
    }

    /// A write tool (records the call) and a verify tool whose first run
    /// fails and second passes — the finish-gate scenario.
    struct GateWriteTool;
    #[async_trait]
    impl Tool for GateWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "test write".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("wrote"))
        }
    }
    struct GateVerifyTool(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl Tool for GateVerifyTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "verify".into(),
                description: "test verify".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(ToolOutcome::err("test run failed: 2 tests failed"))
            } else {
                Ok(ToolOutcome::ok("all green"))
            }
        }
    }

    struct AlwaysFailVerifyTool;
    #[async_trait]
    impl Tool for AlwaysFailVerifyTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "verify".into(),
                description: "test verify".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::err("test run failed"))
        }
    }

    fn gate_engine(script: Vec<TurnResponse>) -> (Engine, std::sync::Arc<GateVerifyTool>) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let verify = std::sync::Arc::new(GateVerifyTool(std::sync::atomic::AtomicUsize::new(0)));
        registry.register(std::sync::Arc::clone(&verify) as std::sync::Arc<dyn Tool>);
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::new(crate::testing::MockProvider::with_script(script)),
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: approve_all_config(),
        };
        (engine, verify)
    }

    fn call(name: &str) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("c-{name}"),
                name: name.into(),
                arguments: json!({}),
            }],
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn text(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Default::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn finish_gate_feeds_verify_failures_back_until_green() {
        // Turn 1 writes; turn 2 tries to finish (verify FAILS -> feedback);
        // turn 3 finishes again (verify passes -> run ends).
        let (engine, verify) = gate_engine(vec![call("write"), text("done?"), text("done")]);
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "done");
        assert_eq!(
            verify.0.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "verify ran twice (fail then pass)"
        );
        assert!(summary.turns >= 3, "the gate forced an extra model turn");
    }

    /// Engine over an arbitrary provider/registry with the steer inbox wired.
    fn steer_engine(
        provider: Arc<dyn ModelProvider>,
        registry: ToolRegistry,
        inbox: Arc<crate::SteerInbox>,
    ) -> Engine {
        let mut providers = std::collections::HashMap::new();
        providers.insert("mock".to_string(), provider);
        Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                steer: Some(inbox),
                ..approve_all_config()
            },
        }
    }

    /// Tool that types a steer message while it runs.
    struct SteerProbeTool(Arc<crate::SteerInbox>);
    #[async_trait]
    impl Tool for SteerProbeTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "steer_probe".into(),
                description: "pushes a steer message".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.0.push("also check the logs".into());
            Ok(ToolOutcome::ok("probed"))
        }
    }

    /// Provider wrapper that pushes a steer message during provider call
    /// number `at_call` (1-based), then answers as the inner mock does.
    struct SteerOnCallProvider {
        inner: Arc<crate::testing::MockProvider>,
        inbox: Arc<crate::SteerInbox>,
        at_call: usize,
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl ModelProvider for SteerOnCallProvider {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n == self.at_call {
                self.inbox.push("wait, also check the tests".into());
            }
            self.inner.turn(req).await
        }
    }

    #[tokio::test]
    async fn steer_queued_before_the_run_reaches_the_first_turn() {
        let inbox = Arc::new(crate::SteerInbox::new());
        inbox.push("use tabs".into());
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![text("ok")]));
        let engine = steer_engine(mock.clone(), ToolRegistry::new(), Arc::clone(&inbox));
        let summary = engine.run_task("write it").await.unwrap();
        let reqs = mock.requests();
        let first = &reqs[0].messages;
        assert_eq!(first[0].content, "write it");
        assert!(matches!(first[1].role, Role::User));
        assert_eq!(first[1].content, "use tabs");
        assert!(inbox.is_empty(), "drained by the first iteration");
        let events = engine.store.load(summary.session_id).await.unwrap();
        assert!(events
            .iter()
            .any(|e| matches!(e, SessionEvent::Task { text, .. } if text == "use tabs")));
    }

    #[tokio::test]
    async fn steer_sent_during_a_tool_call_reaches_the_next_turn() {
        let inbox = Arc::new(crate::SteerInbox::new());
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(SteerProbeTool(Arc::clone(&inbox))));
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![
            call("steer_probe"),
            text("done"),
        ]));
        let engine = steer_engine(mock.clone(), registry, Arc::clone(&inbox));
        let summary = engine.run_task("investigate").await.unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        let second = &reqs[1].messages;
        let pos = second
            .iter()
            .position(|m| m.content == "also check the logs")
            .expect("steer message in the second turn");
        assert!(matches!(second[pos].role, Role::User));
        assert!(matches!(second[pos - 1].role, Role::Tool));
        let events = engine.store.load(summary.session_id).await.unwrap();
        // And the log says that it started no turn of its own.
        assert!(events.windows(2).any(|pair| matches!(
            pair,
            [SessionEvent::Task { text, .. }, SessionEvent::Steered {}]
                if text == "also check the logs"
        )));
    }

    #[tokio::test]
    async fn steer_arriving_as_the_model_finishes_adds_one_more_turn() {
        let inbox = Arc::new(crate::SteerInbox::new());
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![
            text("first answer"),
            text("answer to steer"),
        ]));
        let wrapped = Arc::new(SteerOnCallProvider {
            inner: Arc::clone(&mock),
            inbox: Arc::clone(&inbox),
            at_call: 1,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let engine = steer_engine(wrapped, ToolRegistry::new(), Arc::clone(&inbox));
        let summary = engine.run_task("hello").await.unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2, "the waiting steer forced one more turn");
        assert!(reqs[1]
            .messages
            .iter()
            .any(|m| m.content == "wait, also check the tests"));
        assert_eq!(summary.answer, "answer to steer");
    }

    #[tokio::test]
    async fn turn_trace_records_land_in_the_session_log() {
        let (engine, _verify) = gate_engine(vec![text("done")]);
        let summary = engine.run_task("hello").await.unwrap();
        let events = engine.store.load(summary.session_id).await.unwrap();
        let traces: Vec<(u32, Option<String>, Option<String>)> = events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::TurnTrace {
                    turn,
                    prompt_hash,
                    failure_label,
                    ..
                } => Some((*turn, prompt_hash.clone(), failure_label.clone())),
                _ => None,
            })
            .collect();
        assert!(
            traces.iter().any(|(t, hash, _)| *t == 1 && hash.is_some()),
            "per-turn record carries the prompt hash: {traces:?}"
        );
        assert!(
            traces
                .iter()
                .any(|(_, _, label)| label.as_deref() == Some("end_turn")),
            "terminal record carries the stop label: {traces:?}"
        );
    }

    /// Observe-only lifecycle hooks (H9c): `session_start` fires once per run,
    /// `turn_end` once per model turn with the right turn numbers, and the
    /// turn_end stdin carries the turn's usage but no assistant text.
    #[tokio::test]
    async fn lifecycle_hooks_fire_once_per_run_and_once_per_turn() {
        let dir = tempfile::tempdir().unwrap();
        let starts = dir.path().join("starts.txt");
        let ends = dir.path().join("ends.txt");
        let json = dir.path().join("turn_end.json");
        let config = EngineConfig {
            hooks: crate::hooks::HookConfig {
                session_start: Some(format!(
                    "printf '%s\\n' \"$TEUMI_EVENT\" >> {}",
                    starts.display()
                )),
                turn_end: Some(format!(
                    "printf '%s|%s|%s\\n' \"$TEUMI_EVENT\" \"$TEUMI_TURN\" \"$TEUMI_TOOL_CALLS\" >> {ends}; \
                     cat >> {json}; echo >> {json}",
                    ends = ends.display(),
                    json = json.display()
                )),
                ..Default::default()
            },
            ..approve_all_config()
        };
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut first = call_with("probe", json!({}));
        first.usage = Usage {
            input_tokens: 11,
            output_tokens: 3,
            cached_input_tokens: 0,
        };
        let mut last = text("done");
        last.usage = Usage {
            input_tokens: 20,
            output_tokens: 5,
            cached_input_tokens: 0,
        };
        let tool: Arc<dyn Tool> = Arc::new(CountingTool {
            name: "probe",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(vec![first, last], config, vec![tool]);
        let summary = engine.run_task("go").await.unwrap();
        assert_eq!(summary.turns, 2);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(std::fs::read_to_string(&starts).unwrap(), "session_start\n");
        assert_eq!(
            std::fs::read_to_string(&ends).unwrap(),
            "turn_end|1|1\nturn_end|2|0\n"
        );
        let raw = std::fs::read_to_string(&json).unwrap();
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{raw}");
        assert_eq!(lines[0]["turn"], 1);
        assert_eq!(lines[0]["input_tokens"], 11);
        assert_eq!(lines[0]["output_tokens"], 3);
        assert_eq!(lines[1]["turn"], 2);
        assert_eq!(lines[1]["input_tokens"], 20);
        assert_eq!(lines[1]["output_tokens"], 5);
        assert!(!raw.contains("done"), "assistant text leaked: {raw}");
    }

    /// Lifecycle hooks are observe-only: a failing hook never fails the run.
    #[tokio::test]
    async fn failing_lifecycle_hooks_never_fail_the_run() {
        let config = EngineConfig {
            hooks: crate::hooks::HookConfig {
                session_start: Some("echo boom >&2; exit 1".into()),
                turn_end: Some("exit 2".into()),
                ..Default::default()
            },
            ..approve_all_config()
        };
        let engine = engine_over(vec![text("fine")], config, Vec::new());
        let summary = engine.run_task("go").await.unwrap();
        assert_eq!(summary.answer, "fine");
        assert_eq!(summary.turns, 1);
    }

    /// Glob stub counting executions (speculative-execution tests).
    struct CountingGlob(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl Tool for CountingGlob {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "glob".into(),
                description: "counting glob".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(ToolOutcome::ok("one file"))
        }
    }

    /// A provider that completes a read tool call MID-STREAM (emitting
    /// ToolCallReady) and returns the same call at turn end.
    struct SpeculativeStreamProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl ModelProvider for SpeculativeStreamProvider {
        fn id(&self) -> &str {
            "spec-stream"
        }
        async fn turn(&self, _req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse> {
            unreachable!("streaming path under test")
        }
        async fn turn_streaming(
            &self,
            _req: std::sync::Arc<TurnRequest>,
            tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
        ) -> Result<TurnResponse> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                // Turn 2+: finish with plain text.
                let _ = tx.send(StreamDelta::Text("done".into()));
                return Ok(TurnResponse {
                    text: "done".into(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                });
            }
            let read_call = ToolCall {
                id: "s1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            };
            let _ = tx.send(StreamDelta::Text("checking ".into()));
            let _ = tx.send(StreamDelta::ToolCallReady(read_call.clone()));
            // Simulate the rest of the turn still streaming.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(TurnResponse {
                text: String::new(),
                tool_calls: vec![read_call],
                usage: Default::default(),
                stop_reason: StopReason::ToolUse,
                provider_blocks: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn speculation_disabled_when_a_speculative_tool_is_denied() {
        use std::collections::HashMap;
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CountingGlob(Arc::clone(&executions))));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "spec-stream".into(),
            Arc::new(SpeculativeStreamProvider {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "spec-stream")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                on_delta: Some(Arc::new(|_delta| {})),
                approvals: crate::ApprovalPolicy {
                    deny: vec!["glob".into()],
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        // glob is denied: the dispatch blocks the call, so the run ends
        // without any glob execution — and crucially the speculative
        // driver must NOT have executed it either.
        let summary = engine.run_task("list files").await.unwrap();
        assert_eq!(
            executions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a denied tool must never execute — not even speculatively"
        );
        // The denied call still counts as dispatched (its blocked outcome
        // enters the transcript) — one call, zero executions is the contract.
        assert_eq!(summary.tool_calls, 1);
    }

    #[tokio::test]
    async fn speculative_read_runs_once_and_is_reused_at_dispatch() {
        use std::collections::HashMap;
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CountingGlob(Arc::clone(&executions))));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "spec-stream".into(),
            Arc::new(SpeculativeStreamProvider {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "spec-stream")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            // Streaming + an on_delta sink arms the speculative driver.
            config: EngineConfig {
                on_delta: Some(Arc::new(|_delta| {})),
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("list files").await.unwrap();
        assert!(summary.tool_calls >= 1, "the turn dispatched the glob call");
        assert_eq!(
            executions.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "glob executed exactly once (speculated mid-stream, reused at dispatch)"
        );
    }

    /// Streams one glob `ToolCallReady` mid-stream (speculated), then ends
    /// its first turn with `final_calls`; turn 2+ finishes with text.
    struct StreamThenCalls {
        turns: Arc<std::sync::atomic::AtomicUsize>,
        final_calls: Vec<ToolCall>,
    }
    #[async_trait]
    impl ModelProvider for StreamThenCalls {
        fn id(&self) -> &str {
            "spec-stream"
        }
        async fn turn(&self, _req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse> {
            unreachable!("streaming path under test")
        }
        async fn turn_streaming(
            &self,
            _req: std::sync::Arc<TurnRequest>,
            tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
        ) -> Result<TurnResponse> {
            if self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                return Ok(text("done"));
            }
            let speculated = ToolCall {
                id: "spec-glob".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            };
            let _ = tx.send(StreamDelta::ToolCallReady(speculated));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(TurnResponse {
                text: String::new(),
                tool_calls: self.final_calls.clone(),
                usage: Default::default(),
                stop_reason: StopReason::ToolUse,
                provider_blocks: Vec::new(),
            })
        }
    }

    /// Run one streamed turn whose final calls are `final_calls`; returns
    /// how many times glob actually executed.
    async fn glob_executions_for_turn(final_calls: Vec<ToolCall>) -> usize {
        use std::collections::HashMap;
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CountingGlob(Arc::clone(&executions))));
        registry.register(std::sync::Arc::new(GateWriteTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "spec-stream".into(),
            Arc::new(StreamThenCalls {
                turns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                final_calls,
            }),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "spec-stream")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                on_delta: Some(Arc::new(|_delta| {})),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        engine.run_task("edit then read").await.unwrap();
        executions.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn speculative_read_after_a_mutation_in_the_same_turn_is_reexecuted() {
        // [edit X, read X]: the mid-stream glob ran before the write, so the
        // dispatch must run glob again rather than reuse the stale result.
        let executions = glob_executions_for_turn(vec![
            ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: json!({}),
            },
            ToolCall {
                id: "g1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            },
        ])
        .await;
        assert_eq!(
            executions, 2,
            "speculated glob + a real re-execution after the write"
        );
    }

    #[tokio::test]
    async fn speculative_read_before_a_mutation_is_still_reused() {
        // [read X, edit X]: nothing mutated before the read, so the
        // speculated result is still valid and reused (one execution).
        let executions = glob_executions_for_turn(vec![
            ToolCall {
                id: "g1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            },
            ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: json!({}),
            },
        ])
        .await;
        assert_eq!(
            executions, 1,
            "read before any mutation reuses the speculation"
        );
    }

    #[test]
    fn auth_failure_matches_the_http_status_prefix_only() {
        let provider_err = |message: &str| Error::Provider {
            provider: "p".into(),
            message: message.into(),
        };
        assert!(Engine::is_auth_failure(&provider_err(
            "HTTP 401 Unauthorized: bad key"
        )));
        assert!(Engine::is_auth_failure(&provider_err(
            "HTTP 403 Forbidden: no access"
        )));
        // A 429 whose body mentions "40300 tokens" is not an auth failure.
        assert!(!Engine::is_auth_failure(&provider_err(
            "HTTP 429 Too Many Requests: request asks for 40300 tokens"
        )));
        // A non-auth status whose body quotes 401 is not an auth failure.
        assert!(!Engine::is_auth_failure(&provider_err(
            "HTTP 500 Internal Server Error: upstream said 401"
        )));
    }

    #[tokio::test]
    async fn spend_cap_stop_keeps_the_capped_turn_text() {
        use std::collections::HashMap;
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                TurnResponse {
                    text: "final words".into(),
                    tool_calls: Vec::new(),
                    usage: Usage {
                        input_tokens: 1_000_000,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                    },
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                },
            ])),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                // $1 per million input tokens: the single turn costs $1 > $0.50.
                price_lookup: Some(Arc::new(|_: &str| Some((1.0, 1.0)))),
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("big task").await.unwrap();
        assert!(
            summary.answer.starts_with("final words"),
            "the capped turn's text is kept: {:?}",
            summary.answer
        );
        assert!(
            summary.answer.contains("spend cap"),
            "the cap note is still appended: {:?}",
            summary.answer
        );
    }

    /// A stand-in for `delegate`: spent a million tokens behind its
    /// interface, priced by the child at $0.01.
    struct CheapChildTool;
    #[async_trait]
    impl Tool for CheapChildTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "delegate".into(),
                description: "test delegate".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome {
                content: "child done".into(),
                is_error: false,
                usage: Some(Usage {
                    input_tokens: 1_000_000,
                    output_tokens: 0,
                    cached_input_tokens: 0,
                }),
                meta: Some(json!({
                    "delegated_spend_usd": 0.01,
                    "delegated_model": "cheap-partner",
                })),
                pictures: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn delegated_spend_is_charged_at_the_child_price() {
        // The lead's model costs $10 per million input tokens. Charging the
        // child's million tokens at that rate would trip the $0.50 cap; the
        // child's own $0.01 does not.
        use crate::SessionStore;
        use std::collections::HashMap;
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                call("delegate"),
                TurnResponse {
                    text: "all done".into(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                },
            ])),
        );
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(CheapChildTool));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("lead", "mock")),
            providers,
            tools: Arc::new(tools),
            store: store.clone(),
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                price_lookup: Some(Arc::new(|_: &str| Some((10.0, 10.0)))),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("lead and partner").await.unwrap();
        assert!(
            !summary.answer.contains("spend cap"),
            "the child's spend is its own price: {:?}",
            summary.answer
        );
        let events = store.load(summary.session_id).await.unwrap();
        assert!(
            events.iter().any(|e| matches!(
                e,
                SessionEvent::Usage { model, .. } if model == "subagent (delegate: cheap-partner)"
            )),
            "the log names the child's model"
        );
    }

    /// A background child counts toward its own lead's run (totals and USD
    /// cap) once, though the run never asks for its result; the map is shared
    /// by every session of a server.
    #[tokio::test]
    async fn a_background_child_counts_toward_its_leads_run_only() {
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let provider = crate::testing::MockProvider::new()
            .then_text("first")
            .then_text("second")
            .then_text("third");
        let mut providers: std::collections::HashMap<String, Arc<dyn ModelProvider>> =
            std::collections::HashMap::new();
        providers.insert("mock".into(), Arc::new(provider));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store,
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                ..EngineConfig::default()
            },
        };
        let lead = engine.run_task("hello").await.unwrap().session_id;
        let settled = |lead: SessionId, tokens: u64| crate::BackgroundDelegate {
            label: "delegate".into(),
            lead: Some(lead),
            status: crate::BackgroundStatus::default(),
            uncharged: Some(crate::subagent::ChildSpend {
                usage: Usage {
                    input_tokens: tokens,
                    ..Usage::default()
                },
                turns: 1,
                spend_usd: 0.75,
                model: "cheap".into(),
            }),
        };
        {
            let mut children = engine.config.background_subagents.lock().unwrap();
            children.insert("mine".into(), settled(lead, 5_000));
            children.insert("theirs".into(), settled(SessionId::new_v4(), 90_000));
        }
        let first = engine.run_task_resuming(lead, "go").await.unwrap();
        assert!(first.answer.contains("spend cap"), "{}", first.answer);
        assert!((5_000..90_000).contains(&first.usage.total()));
        let second = engine.run_task_resuming(lead, "go on").await.unwrap();
        assert!(!second.answer.contains("spend cap"), "{}", second.answer);
        assert!(second.usage.total() < 5_000, "counted once");
        let children = engine.config.background_subagents.lock().unwrap();
        assert!(children["theirs"].uncharged.is_some(), "not this lead's");
    }

    /// A tool that takes a while, like a partner working on a hand-off.
    struct SlowTool;
    #[async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "slow".into(),
                description: "test slow tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            Ok(ToolOutcome::ok("slow done"))
        }
    }

    /// One write, a compaction before the next turn, then the answer. The
    /// first turn reports `cached` tokens read from the cache; `replies` are
    /// what the compaction gets. Hands back the requests and the summary run.
    async fn run_with_compaction(
        cached: u64,
        replies: Vec<TurnResponse>,
        config: impl FnOnce(&mut EngineConfig),
    ) -> (Vec<Arc<TurnRequest>>, RunSummary, Vec<SessionEvent>) {
        let mut first = call("write");
        first.usage = Usage {
            input_tokens: 1_000,
            output_tokens: 10,
            cached_input_tokens: cached,
        };
        let mut script = vec![first];
        script.extend(replies);
        script.push(text("done"));
        let mut wanted = approve_all_config();
        wanted.self_check_on_finish = false;
        wanted.effort = Some(crate::Effort::High);
        wanted.compaction.threshold_frac = 0.000_001;
        wanted.compaction.min_interval_turns = 1;
        wanted.compaction.tail_messages = 1;
        config(&mut wanted);
        let (engine, _verify, mock) = finish_engine(script, wanted, false);
        let summary = engine.run_task("do it").await.unwrap();
        let events = engine.store.load(summary.session_id).await.unwrap();
        (mock.requests(), summary, events)
    }

    const COMPACT_STATE: &str = "TASK: do it\nDECISIONS: none\nEDITS: a\nOPEN ITEMS: none";

    fn summaries(events: &[SessionEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Compaction { summary, .. } => Some(summary.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The compaction repeats the run's own request to the letter and only
    /// adds its ask, so the provider can read the rest from its cache.
    #[tokio::test]
    async fn a_compaction_asks_after_the_conversation_it_has_in_the_cache() {
        let (requests, summary, events) =
            run_with_compaction(900, vec![text(COMPACT_STATE)], |_| {}).await;
        assert_eq!(summary.answer, "done");
        assert_eq!(requests.len(), 3);
        let (turn, compaction) = (&requests[0], &requests[1]);
        assert_eq!(compaction.system, turn.system);
        assert_eq!(compaction.model, turn.model);
        assert_eq!(compaction.effort, turn.effort);
        assert_eq!(compaction.reasoning_summary, turn.reasoning_summary);
        assert_eq!(
            serde_json::to_value(&compaction.tools).unwrap(),
            serde_json::to_value(&turn.tools).unwrap()
        );
        let wire = |messages: &[Message]| serde_json::to_value(messages).unwrap();
        let said = turn.messages.len();
        assert_eq!(wire(&compaction.messages[..said]), wire(&turn.messages));
        assert_eq!(compaction.uncached_tail, 1);
        assert_eq!(
            compaction.messages.last().unwrap().content,
            compact::summary_ask()
        );
        assert_eq!(summaries(&events), [COMPACT_STATE]);
        // The ask itself never becomes part of the conversation.
        let next = wire(&requests[2].messages).to_string();
        assert!(next.contains("OPEN ITEMS: none") && !next.contains("is getting long"));
    }

    /// Without a cached prefix to read, or with a model of its own for
    /// summaries, the transcript is rendered for a small request as before.
    #[tokio::test]
    async fn a_compaction_without_a_cache_to_read_renders_the_transcript() {
        let plain = |requests: &[Arc<TurnRequest>]| {
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1].system, compact::summarizer_prompt());
            assert!(requests[1].tools.is_empty());
        };
        let reply = || vec![text(COMPACT_STATE)];
        plain(&run_with_compaction(0, reply(), |_| {}).await.0);
        let (requests, ..) = run_with_compaction(900, reply(), |config| {
            config.roles.summary = Some("small".into());
        })
        .await;
        plain(&requests);
        assert_eq!(requests[1].model, "small");
    }

    /// A model that goes on with the work is asked the plain way, and both
    /// calls are paid for in one compaction.
    #[tokio::test]
    async fn a_compaction_that_got_no_summary_is_asked_the_plain_way() {
        for wrong in [call("write"), text("I'll run the tests next.")] {
            let mut wrong = wrong;
            wrong.usage.output_tokens = 7;
            let mut right = text(COMPACT_STATE);
            right.usage.output_tokens = 5;
            let (requests, summary, events) =
                run_with_compaction(900, vec![wrong, right], |_| {}).await;
            assert_eq!(summary.answer, "done");
            assert_eq!(summary.tool_calls, 1, "the reply's own call never ran");
            assert_eq!(requests.len(), 4);
            assert_eq!(requests[2].system, compact::summarizer_prompt());
            assert_eq!(summaries(&events), [COMPACT_STATE]);
            assert_eq!(summary.usage.output_tokens, 10 + 7 + 5);
        }
    }

    /// Answers like Anthropic: a tool call, then an answer; a one-token
    /// request is a keep-warm replay and reads the cache.
    struct CachingProvider {
        id: &'static str,
        /// How long the first answer takes.
        thinks: std::time::Duration,
        calls: std::sync::Mutex<Vec<u32>>,
    }
    #[async_trait]
    impl ModelProvider for CachingProvider {
        fn id(&self) -> &str {
            self.id
        }
        async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
            let main_turns = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(req.max_tokens);
                calls.iter().filter(|m| **m > 1).count()
            };
            if req.max_tokens == 1 {
                return Ok(TurnResponse {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage {
                        input_tokens: 1_000,
                        output_tokens: 1,
                        cached_input_tokens: 1_000,
                    },
                    stop_reason: StopReason::MaxTokens,
                    provider_blocks: Vec::new(),
                });
            }
            Ok(if main_turns == 1 {
                tokio::time::sleep(self.thinks).await;
                call("slow")
            } else {
                TurnResponse {
                    text: "all done".into(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                }
            })
        }
    }

    /// The tool of the run takes 150 ms.
    async fn run_with_keep_warm(
        id: &'static str,
        every_ms: u64,
        thinks_ms: u64,
    ) -> (Vec<u32>, Vec<SessionEvent>) {
        use crate::SessionStore;
        use std::collections::HashMap;
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let provider = Arc::new(CachingProvider {
            id,
            thinks: std::time::Duration::from_millis(thinks_ms),
            calls: Default::default(),
        });
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(id.into(), provider.clone());
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(SlowTool));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("lead", id)),
            providers,
            tools: Arc::new(tools),
            store: store.clone(),
            config: EngineConfig {
                keep_warm: Some(std::time::Duration::from_millis(every_ms)),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("lead hands off").await.unwrap();
        assert_eq!(summary.answer, "all done");
        let calls = provider.calls.lock().unwrap().clone();
        (calls, store.load(summary.session_id).await.unwrap())
    }

    #[tokio::test]
    async fn keep_warm_replays_the_lead_request_while_a_tool_runs() {
        let (calls, events) = run_with_keep_warm("anthropic", 40, 0).await;
        let replays = calls.iter().filter(|m| **m == 1).count();
        assert!(replays >= 1, "replays every 40ms for 150ms: {calls:?}");
        assert_eq!(
            calls.last(),
            Some(&DEFAULT_MAX_OUTPUT_TOKENS),
            "no replay after the tool"
        );
        let charged = events
            .iter()
            .filter(|e| matches!(e, SessionEvent::Usage { model, usage } if model == "lead" && usage.cached_input_tokens == 1_000))
            .count();
        assert_eq!(
            charged, replays,
            "every replay is charged to the lead model"
        );
    }

    #[tokio::test]
    async fn keep_warm_counts_from_the_request_and_covers_a_long_answer() {
        // The cache lives from the start of the request: 150 ms of answer
        // and 150 ms of tool are over an interval of 220 ms, though neither
        // is by itself.
        let (calls, events) = run_with_keep_warm("anthropic", 220, 150).await;
        assert_eq!(calls.iter().filter(|m| **m == 1).count(), 1, "{calls:?}");
        // Also when the answer alone takes that long.
        let (calls, _) = run_with_keep_warm("anthropic", 100, 250).await;
        assert!(calls[1] == 1, "during the answer: {calls:?}");
        let charged = events
            .iter()
            .filter(|e| matches!(e, SessionEvent::Usage { usage, .. } if usage.cached_input_tokens == 1_000))
            .count();
        assert_eq!(charged, 1);
    }

    #[tokio::test]
    async fn keep_warm_gives_up_when_waiting_costs_more_than_the_cache() {
        let (calls, _) = run_with_keep_warm("anthropic", 5, 0).await;
        let replays = calls.iter().filter(|m| **m == 1).count();
        assert!(replays <= KEEP_WARM_MAX_REPLAYS, "{replays}");
    }

    #[tokio::test]
    async fn keep_warm_skips_providers_without_a_prompt_cache() {
        let (calls, _) = run_with_keep_warm("openai-compat", 40, 100).await;
        assert!(calls.iter().all(|m| *m > 1), "{calls:?}");
    }

    #[tokio::test]
    async fn spend_cap_stop_logs_the_billed_tool_call_turn() {
        // The capped turn is billed, so its assistant message (with the tool
        // call it requested) must reach the log even though the run stops
        // before any tool runs. Resume must then prune the dangling call.
        use crate::SessionStore;
        use std::collections::HashMap;
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                TurnResponse {
                    text: "reading first".into(),
                    usage: Usage {
                        input_tokens: 1_000_000,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                    },
                    ..call("read")
                },
            ])),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: store.clone(),
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                price_lookup: Some(Arc::new(|_: &str| Some((1.0, 1.0)))),
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("big task").await.unwrap();
        let events = store.load(summary.session_id).await.unwrap();
        let logged: Vec<&Message> = events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Message { message, .. } => Some(message),
                _ => None,
            })
            .filter(|m| m.role == Role::Assistant)
            .collect();
        assert_eq!(logged.len(), 1, "the billed turn is in the log");
        assert_eq!(logged[0].content, "reading first");
        assert_eq!(logged[0].tool_calls.len(), 1);
        // Resume: the dangling call is pruned before the next request.
        let pruned = prune_unanswered_tool_calls(&events);
        assert!(
            !pruned.iter().any(|e| matches!(
                e,
                SessionEvent::Message { message, .. }
                    if message.role == Role::Assistant && !message.tool_calls.is_empty()
            )),
            "a dangling tool call is not replayed on resume"
        );
    }

    #[tokio::test]
    async fn usage_totals_saturate_instead_of_wrapping() {
        // Hostile counts: turn 1 reports u64::MAX, turn 2 adds more. Plain
        // `+=` would wrap (release) or panic (debug) on the second add.
        use std::collections::HashMap;
        let huge = Usage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cached_input_tokens: u64::MAX,
        };
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                TurnResponse {
                    usage: huge,
                    ..call("write")
                },
                TurnResponse {
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        cached_input_tokens: 1,
                    },
                    ..text("done")
                },
            ])),
        );
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                max_total_tokens: u64::MAX,
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("overflow me").await.unwrap();
        assert_eq!(summary.usage.input_tokens, u64::MAX);
        assert_eq!(summary.usage.output_tokens, u64::MAX);
        assert_eq!(summary.usage.cached_input_tokens, u64::MAX);
        assert_eq!(summary.turns, 2);
    }

    #[tokio::test]
    async fn finish_gate_is_inert_without_a_registered_verify_tool() {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::new(crate::testing::MockProvider::with_script(vec![
                call("write"),
                text("done"),
            ])),
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig::default(),
        };
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.turns, 2, "no verify tool registered: no gate");
    }

    #[tokio::test]
    async fn finish_gate_gives_up_after_max_rounds() {
        // Verify always fails: the run ends after MAX_VERIFY_ROUNDS rounds
        // of feedback rather than looping forever.
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(AlwaysFailVerifyTool));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::new(crate::testing::MockProvider::with_script(vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ])),
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: approve_all_config(),
        };
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer,
            "attempt 3

[verification still failing after 2 rounds — see transcript]"
        );
    }

    /// Gate engine variant for the escalation tests: AlwaysFail verify (so
    /// the bound IS exhausted) plus a handle on the mock to assert the
    /// escalation turn's wire shape.
    fn escalation_engine(
        script: Vec<TurnResponse>,
        escalate: Option<&str>,
    ) -> (Engine, std::sync::Arc<crate::testing::MockProvider>) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(AlwaysFailVerifyTool));
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                escalate_on_check_failure: escalate.map(str::to_string),
                approvals: approve_all(),
                ..EngineConfig::default()
            },
        };
        (engine, mock)
    }

    #[tokio::test]
    async fn escalation_fires_once_when_the_gate_exhausts_its_rounds() {
        // Turns 1-4 drive the gate to its bound (write, then two failing
        // verify feedback rounds); the 5th scripted response serves the
        // escalation turn and must REPLACE the run answer.
        let (engine, mock) = escalation_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
                text("ESCALATED ANSWER"),
            ],
            Some("claude-opus-escalated"),
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer, "ESCALATED ANSWER",
            "the escalated answer replaces the run answer (give-up note included)"
        );
        assert!(
            summary
                .models_used
                .contains(&"claude-opus-escalated".to_string()),
            "the escalation model is accounted in models_used: {:?}",
            summary.models_used
        );

        // Wire shape of the escalation turn: escalation model id, the
        // system addendum, no tools, and the persisted handoff message as
        // the last transcript entry (the gate's Message::user pattern).
        let requests = mock.requests();
        let escalated = requests.last().expect("escalation turn hit the provider");
        assert_eq!(
            escalated.model, "claude-opus-escalated",
            "the escalation turn must carry the escalation model id"
        );
        assert!(
            escalated.system.contains("VERIFICATION ESCALATION"),
            "the escalated turn carries the system-prompt addendum"
        );
        assert!(
            escalated.tools.is_empty(),
            "the escalation turn is tool-less: one turn cannot service tool calls"
        );
        assert!(
            matches!(escalated.messages.last(), Some(message) if message.role == Role::User
                && message.content.contains("escalated")),
            "the handoff rides the transcript as a user message"
        );

        // Exactly ONE extra turn: the four main-loop requests kept the
        // selector's model; the escalation was granted once.
        assert_eq!(requests.len(), 5);
        assert!(requests[..4].iter().all(|r| r.model == "m"));
        assert_eq!(summary.turns, 5);
    }

    /// The escalation harness with a second provider `other`: the main loop
    /// runs on `mock`, and the escalation model (`other-*`) is served by
    /// `other` through the provider lookup.
    fn escalation_on_other_provider(
        mock_script: Vec<TurnResponse>,
        other_script: Vec<TurnResponse>,
        escalate: &str,
    ) -> (
        Engine,
        std::sync::Arc<crate::testing::MockProvider>,
        std::sync::Arc<crate::testing::MockProvider>,
    ) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(AlwaysFailVerifyTool));
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(mock_script));
        let other = std::sync::Arc::new(crate::testing::MockProvider::with_script(other_script));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        providers.insert(
            "other".into(),
            std::sync::Arc::clone(&other) as std::sync::Arc<dyn ModelProvider>,
        );
        let lookup: std::sync::Arc<crate::ProviderLookup> = std::sync::Arc::new(|model: &str| {
            model.starts_with("other-").then(|| "other".to_string())
        });
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                escalate_on_check_failure: Some(escalate.to_string()),
                approvals: approve_all(),
                provider_lookup: Some(lookup),
                ..EngineConfig::default()
            },
        };
        (engine, mock, other)
    }

    #[tokio::test]
    async fn escalation_follows_the_lookup_to_its_provider() {
        let (engine, mock, other) = escalation_on_other_provider(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ],
            vec![text("ESCALATED ANSWER")],
            "other-escalated",
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "ESCALATED ANSWER");
        assert_eq!(mock.requests().len(), 4, "main turns stay on the router");
        let escalated = other.requests();
        assert_eq!(escalated.len(), 1, "one escalation turn");
        assert_eq!(escalated[0].model, "other-escalated");
    }

    #[tokio::test]
    async fn escalation_does_not_fire_when_unset() {
        // Same exhausted-gate script without `escalate_on_check_failure`:
        // the give-up note stays the final word and no fifth turn exists.
        let (engine, mock) = escalation_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ],
            None,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert!(summary
            .answer
            .contains("[verification still failing after 2 rounds"));
        // write + attempt 1 + attempt 2 + attempt 3 — no escalation turn.
        assert_eq!(mock.requests().len(), 4);
        assert!(mock.requests().iter().all(|r| r.model == "m"));
        assert_eq!(summary.turns, 4);
    }

    #[tokio::test]
    async fn escalation_provider_failure_keeps_the_pre_escalation_answer() {
        // The script covers only the main-loop turns, so the escalation
        // turn hits the mock's exhausted-script provider error. The run
        // must stay Ok, warn, and keep the honest give-up answer.
        let (engine, mock) = escalation_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ],
            Some("claude-opus-escalated"),
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer,
            "attempt 3

[verification still failing after 2 rounds — see transcript]"
        );
        // The attempt reached the provider under the escalation model id
        // (recorded even though the turn errored) — once.
        let requests = mock.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests.last().map(|r| r.model.as_str()),
            Some("claude-opus-escalated")
        );
    }

    /// Mutating tools execute without prompting. The default policy is Ask
    /// with no approver, which blocks every edit, so finish-gate fixtures
    /// that expect a real edit must opt in.
    fn approve_all() -> crate::ApprovalPolicy {
        crate::ApprovalPolicy {
            mode: crate::ApprovalMode::ApproveAll,
            ..crate::ApprovalPolicy::default()
        }
    }

    fn approve_all_config() -> EngineConfig {
        EngineConfig {
            approvals: approve_all(),
            ..EngineConfig::default()
        }
    }

    /// Engine over the write tool (plus the counting verify tool when
    /// `with_verify`) with an explicit config. Returns the verify handle and
    /// the mock for request inspection.
    fn finish_engine(
        script: Vec<TurnResponse>,
        config: EngineConfig,
        with_verify: bool,
    ) -> (
        Engine,
        std::sync::Arc<GateVerifyTool>,
        std::sync::Arc<crate::testing::MockProvider>,
    ) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let verify = std::sync::Arc::new(GateVerifyTool(std::sync::atomic::AtomicUsize::new(0)));
        if with_verify {
            registry.register(std::sync::Arc::clone(&verify) as std::sync::Arc<dyn Tool>);
        }
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config,
        };
        (engine, verify, mock)
    }

    #[tokio::test]
    async fn blocked_edit_does_not_arm_the_finish_gate() {
        // Default policy (Ask, no approver): the write is refused and never
        // executes, so the finish gate must not run verify on the user's behalf.
        let (engine, verify, _mock) = finish_engine(
            vec![call("write"), text("done")],
            EngineConfig::default(),
            true,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            verify.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a blocked edit must not arm verify"
        );
        assert_eq!(summary.answer, "done", "no verification note either");
        assert_eq!(summary.turns, 2);
    }

    #[tokio::test]
    async fn denied_verify_is_never_run_by_the_finish_gate() {
        // A real edit arms the gate, but `verify` is on the deny list: the
        // gate skips verification and the run ends with a visible note.
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: crate::ApprovalMode::ApproveAll,
                deny: vec!["verify".into()],
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let (engine, verify, _mock) =
            finish_engine(vec![call("write"), text("done")], config, true);
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(verify.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            summary.answer,
            "done\n\n[verification skipped: verify is not permitted in this approval mode]"
        );
        assert_eq!(summary.turns, 2, "the skip ends the run, no feedback turn");
    }

    /// Tool that counts its executions under a fixed name (rule tests).
    struct CountingTool {
        name: &'static str,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "counting tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutcome::ok("ran"))
        }
    }

    fn call_with(name: &str, arguments: serde_json::Value) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("c-{name}"),
                name: name.into(),
                arguments,
            }],
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    /// Engine over the given tools with an explicit config.
    fn engine_over(
        script: Vec<TurnResponse>,
        config: EngineConfig,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Engine {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        let mock = Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock as Arc<dyn ModelProvider>);
        Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config,
        }
    }

    /// An approver that counts its calls and answers `answer`.
    fn counting_approver(
        answer: bool,
    ) -> (Arc<crate::Approver>, Arc<std::sync::atomic::AtomicUsize>) {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &crate::ApprovalAsk<'_>| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            answer
        });
        (approver, asked)
    }

    /// Comparable form of an admission verdict.
    fn admission_tag(admission: &Admission) -> String {
        match admission {
            Admission::Run => "run".to_string(),
            Admission::Ask => "ask".to_string(),
            Admission::Refused(message) => format!("refused: {message}"),
        }
    }

    fn rules_of(specs: &[(crate::permissions::RuleEffect, &str)]) -> crate::permissions::RuleSet {
        crate::permissions::RuleSet::new(
            specs
                .iter()
                .map(|(effect, spec)| crate::permissions::Rule::parse(*effect, spec).unwrap())
                .collect(),
        )
    }

    #[test]
    fn rule_deny_refuses_even_under_approve_all() {
        use crate::permissions::RuleEffect::Deny;
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                rules: rules_of(&[(Deny, "bash(rm -rf*)")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let engine = engine_over(Vec::new(), config, Vec::new());
        let admission = engine.admission_for_call(
            SessionId::new_v4(),
            "bash",
            &json!({"command": "rm -rf /tmp/x"}),
        );
        assert_eq!(
            admission_tag(&admission),
            "refused: tool `bash` denied by rule `deny bash(rm -rf*)`"
        );
        // A non-matching call still gets the mode's verdict.
        let ok = engine.admission_for_call(SessionId::new_v4(), "bash", &json!({"command": "ls"}));
        assert_eq!(admission_tag(&ok), "run");
    }

    #[tokio::test]
    async fn rule_ask_forces_an_ungated_tool_to_the_approver() {
        use crate::permissions::RuleEffect::Ask;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (approver, asked) = counting_approver(true);
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                rules: rules_of(&[(Ask, "read(.env*)")]),
                ..crate::ApprovalPolicy::default()
            },
            approver: Some(approver),
            ..EngineConfig::default()
        };
        let read = Arc::new(CountingTool {
            name: "read",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call_with("read", json!({"path": ".env"})), text("done")],
            config,
            vec![read as Arc<dyn Tool>],
        );
        let admission =
            engine.admission_for_call(SessionId::new_v4(), "read", &json!({"path": ".env"}));
        assert_eq!(admission_tag(&admission), "ask");
        // Other paths stay on the ungated fast path.
        let plain =
            engine.admission_for_call(SessionId::new_v4(), "read", &json!({"path": "src/lib.rs"}));
        assert_eq!(admission_tag(&plain), "run");

        engine.run_task("read the secrets").await.unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "approved once"
        );
    }

    #[tokio::test]
    async fn rule_ask_without_an_approver_refuses_the_call() {
        use crate::permissions::RuleEffect::Ask;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                rules: rules_of(&[(Ask, "read(.env*)")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let read = Arc::new(CountingTool {
            name: "read",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call_with("read", json!({"path": ".env"})), text("done")],
            config,
            vec![read as Arc<dyn Tool>],
        );
        let admission =
            engine.admission_for_call(SessionId::new_v4(), "read", &json!({"path": ".env"}));
        assert_eq!(
            admission_tag(&admission),
            "refused: tool `read` requires approval by rule `ask read(.env*)`"
        );
        engine.run_task("read the secrets").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rule_allow_runs_a_gated_tool_without_prompting() {
        use crate::permissions::RuleEffect::Allow;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // The approver would refuse, so any prompt would block the write.
        let (approver, asked) = counting_approver(false);
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::Ask,
                rules: rules_of(&[(Allow, "write(src/**)")]),
                ..crate::ApprovalPolicy::default()
            },
            approver: Some(approver),
            ..EngineConfig::default()
        };
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![
                call_with("write", json!({"path": "src/a.rs"})),
                text("done"),
            ],
            config,
            vec![write as Arc<dyn Tool>],
        );
        let admission =
            engine.admission_for_call(SessionId::new_v4(), "write", &json!({"path": "src/a.rs"}));
        assert_eq!(admission_tag(&admission), "run");
        engine.run_task("edit").await.unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// What the model sees when `approver` answers a gated `write`.
    async fn write_result_with(approver: Option<Arc<crate::Approver>>) -> ToolOutcome {
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::Ask,
                ..crate::ApprovalPolicy::default()
            },
            approver,
            ..EngineConfig::default()
        };
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(Vec::new(), config, vec![write as Arc<dyn Tool>]);
        let call = ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: json!({"path": "src/a.rs"}),
        };
        let ctx = ToolCtx {
            sandbox: engine.config.sandbox,
            working_dir: engine.config.working_dir.clone(),
            engine: None,
            session_id: None,
        };
        let (outcome, ran) = engine
            .execute_tool(SessionId::new_v4(), &call, &ctx, false)
            .await;
        assert!(!ran);
        outcome
    }

    /// A tool that records its arguments under a fixed name.
    struct RecordingTool {
        name: &'static str,
        log: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    }
    #[async_trait]
    impl Tool for RecordingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "recording tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.log.lock().unwrap().push((self.name.to_string(), args));
            Ok(ToolOutcome::ok(format!("{} result", self.name)))
        }
    }

    type ToolLog = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    /// What the model sees for a bash `command` under `config` with the named
    /// file tools registered, and the calls the tools received.
    async fn bash_served(
        command: &str,
        config: EngineConfig,
        tools: &[&'static str],
    ) -> (ToolOutcome, bool, ToolLog) {
        let log: ToolLog = Arc::default();
        let mut registered: Vec<Arc<dyn Tool>> = Vec::new();
        for name in tools.iter().chain(&["bash"]) {
            registered.push(Arc::new(RecordingTool {
                name,
                log: Arc::clone(&log),
            }));
        }
        let engine = engine_over(Vec::new(), config, registered);
        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": command}),
        };
        let ctx = ToolCtx {
            sandbox: engine.config.sandbox,
            working_dir: engine.config.working_dir.clone(),
            engine: None,
            session_id: None,
        };
        let session = engine.store.create_session("t").await.unwrap().id;
        let (out, ran) = engine.execute_tool(session, &call, &ctx, false).await;
        (out, ran, log)
    }

    fn ask_config(approve: bool) -> EngineConfig {
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &crate::ApprovalAsk<'_>| approve);
        EngineConfig {
            approver: Some(approver),
            ..EngineConfig::default()
        }
    }

    /// What the model sees for a bash `command` with `interceptor` on or off
    /// and the named file tools registered.
    async fn bash_result(
        command: &str,
        interceptor: bool,
        tools: &[&'static str],
    ) -> (ToolOutcome, bool) {
        let config = EngineConfig {
            bash_interceptor: interceptor,
            ..approve_all_config()
        };
        let (out, ran, log) = bash_served(command, config, tools).await;
        // `ran` here means: the bash tool itself executed.
        let bash_ran = log.lock().unwrap().iter().any(|(n, _)| n == "bash");
        let _ = ran;
        (out, bash_ran)
    }

    #[tokio::test]
    async fn a_plain_read_is_served_by_the_read_tool() {
        let all = ["read", "edit", "write"];
        let (out, ran, log) = bash_served("cat src/a.js", approve_all_config(), &all).await;
        assert!(ran && !out.is_error, "{out:?}");
        assert_eq!(out.content, format!("{READ_HINT}\nread result"));
        assert_eq!(
            *log.lock().unwrap(),
            vec![("read".to_string(), json!({"path": "src/a.js"}))]
        );
        // head -n N becomes a limit; several files are each served.
        let (out, _, log) = bash_served("head -n 3 a.js", approve_all_config(), &all).await;
        assert!(out.content.starts_with(READ_HINT));
        assert_eq!(
            log.lock().unwrap()[0].1,
            json!({"path": "a.js", "limit": 3})
        );
        let (out, _, log) = bash_served("cat a.js b.js", approve_all_config(), &all).await;
        assert_eq!(log.lock().unwrap().len(), 2);
        assert!(out.content.contains("==> a.js <==\nread result"));
        assert!(out.content.contains("==> b.js <==\nread result"));
    }

    #[tokio::test]
    async fn one_turn_with_a_read_and_a_command_runs_both() {
        let log: ToolLog = Arc::default();
        let tools: Vec<Arc<dyn Tool>> = ["read", "bash"]
            .into_iter()
            .map(|name| {
                Arc::new(RecordingTool {
                    name,
                    log: Arc::clone(&log),
                }) as Arc<dyn Tool>
            })
            .collect();
        let batch = TurnResponse {
            tool_calls: vec![
                ToolCall {
                    id: "r".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.go"}),
                },
                ToolCall {
                    id: "t".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "go test ./..."}),
                },
            ],
            ..call("read")
        };
        let engine = engine_over(vec![batch, text("done")], approve_all_config(), tools);
        let summary = engine.run_task("look and test").await.unwrap();
        assert_eq!(summary.turns, 2, "one tool turn, one answer");
        let names: Vec<String> = log.lock().unwrap().iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, ["read", "bash"]);
    }

    /// A `bash` that takes a moment and counts how many of it run at once.
    #[derive(Default)]
    struct CountingBash {
        now: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Tool for CountingBash {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "counting stand-in".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.now.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            self.now.fetch_sub(1, SeqCst);
            let mut said = format!("ran {}", args["command"]);
            if said.contains("changes") {
                said.push_str("\nfiles changed by this command:\na.rs (+1 -0)");
            }
            Ok(ToolOutcome::ok(said))
        }
    }

    /// How many of `commands`, called in one turn, ran at once, and the
    /// result of each.
    async fn at_once(config: EngineConfig, commands: &[&str]) -> (usize, Vec<String>) {
        let args = commands.iter().map(|command| json!({"command": command}));
        calls_at_once(config, args.collect()).await
    }

    async fn calls_at_once(
        config: EngineConfig,
        args: Vec<serde_json::Value>,
    ) -> (usize, Vec<String>) {
        let bash = Arc::new(CountingBash::default());
        let calls = args.into_iter().enumerate().map(|(n, arguments)| ToolCall {
            id: format!("c{n}"),
            name: "bash".into(),
            arguments,
        });
        let batch = TurnResponse {
            tool_calls: calls.collect(),
            ..call("bash")
        };
        let tools = vec![Arc::clone(&bash) as Arc<dyn Tool>];
        let engine = engine_over(vec![batch, text("done")], config, tools);
        let id = engine.run_task("go").await.unwrap().session_id;
        let events = engine.store.load(id).await.unwrap();
        let results = events.into_iter().filter_map(|event| match event {
            SessionEvent::ToolResult { call_id, outcome } => Some((call_id, outcome.content)),
            _ => None,
        });
        // The log has them as they came in, and on a busy machine the first
        // call is not always the first to end.
        let mut results: Vec<(String, String)> = results.collect();
        results.sort();
        let most = bash.most.load(std::sync::atomic::Ordering::SeqCst);
        (most, results.into_iter().map(|(_, said)| said).collect())
    }

    #[tokio::test]
    async fn commands_that_look_check_or_test_run_side_by_side() {
        let looks = ["git status", "go vet ./...", "go test ./..."];
        let (most, results) = at_once(approve_all_config(), &looks).await;
        assert_eq!(most, 3);
        let ran = looks.map(|command| format!("ran {}", json!(command)));
        assert_eq!(results, ran, "each call has its own result");

        // What may write, and a second test run, wait their turn.
        let writes = ["./a.sh", "./b.sh", "python3 gen.py"];
        assert_eq!(at_once(approve_all_config(), &writes).await.0, 1);
        let tests = ["go test ./a", "go test ./b"];
        assert_eq!(at_once(approve_all_config(), &tests).await.0, 1);

        // With a hook, which may assume one call at a time, everything does.
        let mut hooked = approve_all_config();
        hooked.hooks.post_tool = Some("true".into());
        assert_eq!(at_once(hooked, &looks).await.0, 1);

        // Where the user is asked, one question at a time.
        let (most, results) = at_once(ask_config(true), &looks).await;
        assert_eq!((most, results), (1, ran.to_vec()));
        let (most, results) = at_once(ask_config(false), &looks).await;
        assert_eq!((most, results.len()), (0, 3), "each is turned down");

        // What may write keeps its place between two that do not.
        let mixed = ["go vet ./...", "./gen.sh", "go test ./..."];
        assert_eq!(at_once(approve_all_config(), &mixed).await.0, 1);
    }

    #[tokio::test]
    async fn commands_the_model_calls_independent_run_side_by_side() {
        let alone = |command: &str| json!({"command": command});
        let vouched = |command: &str| json!({"command": command, "independent": true});
        let run = |args| calls_at_once(approve_all_config(), args);
        // Scripts overlap each other and a plain test run.
        let args = vec![vouched("./a.sh"), alone("go test ./a"), vouched("./b.sh")];
        let (most, results) = run(args).await;
        assert_eq!(most, 3);
        assert!(results.iter().all(|r| !r.contains("note:")), "{results:?}");
        // One that nobody vouched for is as ever, and so is one whose own
        // words say that it changes the project.
        assert_eq!(run(vec![vouched("./a.sh"), alone("./b.sh")]).await.0, 1);
        let args = vec![
            vouched("git stash"),
            vouched("npm install"),
            vouched("./a.sh"),
        ];
        assert_eq!(run(args).await.0, 1);
        let heredoc = "cat > a.js <<'E'\nx\nE\nnode a.js";
        assert_eq!(run(vec![vouched("./a.sh"), vouched(heredoc)]).await.0, 1);
        // Where the user is asked, one at a time.
        let args = vec![vouched("./a.sh"), vouched("./b.sh")];
        assert_eq!(calls_at_once(ask_config(true), args).await.0, 1);

        // It did change files: the others hear that, and a check beside it
        // proves nothing.
        let args = vec![vouched("./changes.sh"), alone("go test ./a")];
        let (most, results) = run(args).await;
        assert_eq!(most, 2);
        assert!(!results[0].contains("note:"), "{results:?}");
        assert!(results[1].ends_with(BESIDE_A_CHANGE), "{results:?}");
    }

    #[tokio::test]
    async fn a_tail_runs_in_bash_with_a_hint() {
        let all = ["read", "edit", "write"];
        let (out, ran, log) = bash_served("tail -n 5 log.txt", approve_all_config(), &all).await;
        assert!(ran);
        assert_eq!(out.content, format!("{READ_HINT}\nbash result"));
        assert_eq!(log.lock().unwrap()[0].0, "bash");
    }

    #[tokio::test]
    async fn a_heredoc_write_goes_through_the_write_tool() {
        let all = ["read", "edit", "write"];
        let (out, ran, log) = bash_served(
            "cat > src/a.js <<'E'\nx = 1;\nE",
            approve_all_config(),
            &all,
        )
        .await;
        assert!(ran && !out.is_error, "{out:?}");
        assert_eq!(out.content, format!("{WRITE_HINT}\nwrite result"));
        assert_eq!(
            *log.lock().unwrap(),
            vec![(
                "write".to_string(),
                json!({"path": "src/a.js", "content": "x = 1;\n", "overwrite": true})
            )]
        );
        // A write the shell would expand is refused as before.
        let (out, ran, log) =
            bash_served("cat > a.js <<EOF\n$HOME\nEOF", approve_all_config(), &all).await;
        assert!(out.is_error && !ran && out.content.contains("`write`"));
        assert!(log.lock().unwrap().is_empty());
    }

    /// Refusing such a command cost the model the whole file a second time.
    #[tokio::test]
    async fn commands_after_a_heredoc_write_run_once_it_is_written() {
        let all = ["read", "edit", "write"];
        let cmd = "cat > a.js <<'E'\nx\nE\ncat > b.js <<'E'\ny\nE\nnode a.js | tail -5";
        let (out, ran, log) = bash_served(cmd, approve_all_config(), &all).await;
        assert!(ran && !out.is_error, "{out:?}");
        let write = |path: &str, text: &str| {
            let args = json!({"path": path, "content": text, "overwrite": true});
            ("write".to_string(), args)
        };
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                write("a.js", "x\n"),
                write("b.js", "y\n"),
                (
                    "bash".to_string(),
                    json!({"command": "node a.js | tail -5"})
                ),
            ]
        );
        assert!(out.content.ends_with("bash result"), "{}", out.content);

        // What it is known by is the command's: its time, and its place in
        // the background. The written file counts even when that part fails.
        struct Slow;
        #[async_trait]
        impl Tool for Slow {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "bash".into(),
                    description: "slow stand-in".into(),
                    parameters: json!({"type": "object"}),
                }
            }
            async fn execute(&self, _: serde_json::Value, _: &ToolCtx) -> Result<ToolOutcome> {
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                let mut out = ToolOutcome::err("exit code: 1");
                out.meta = Some(json!({"job": "bg1", "wait_us": 60_000}));
                Ok(out)
            }
        }
        let write = RecordingTool {
            name: "write",
            log: Arc::default(),
        };
        let one = "cat > a.js <<'E'\nx\nE\nnode a.js";
        let mut turn = call("bash");
        turn.tool_calls[0].arguments = json!({"command": one});
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(write), Arc::new(Slow)];
        let engine = engine_over(
            vec![turn.clone(), text("done")],
            approve_all_config(),
            tools,
        );
        let id = engine.run_task("go").await.unwrap().session_id;
        let events = engine.store.load(id).await.unwrap();
        let out = events.into_iter().find_map(|event| match event {
            SessionEvent::ToolResult { outcome, .. } => Some(outcome),
            _ => None,
        });
        let out = out.unwrap();
        let meta = out.meta.as_ref().unwrap();
        assert!(meta["timing"]["wall_us"].as_u64().unwrap() >= 60_000);
        assert_eq!(meta["timing"]["wait_us"], 60_000);
        assert_eq!(meta["job"], "bg1");
        assert!(out.is_error && call_mutates_files(&turn.tool_calls[0], &out));

        // Each part is asked about by itself: a write that is turned down
        // stops the rest.
        let (out, ran, log) = bash_served(cmd, ask_config(false), &all).await;
        assert!(out.is_error && !ran, "{out:?}");
        assert!(out.content.ends_with(REST_NOT_RUN), "{}", out.content);
        assert!(log.lock().unwrap().is_empty());
        let only_writes: Arc<crate::Approver> =
            Arc::new(|ask: &crate::ApprovalAsk<'_>| ask.call.name == "write");
        let config = EngineConfig {
            approver: Some(only_writes),
            ..EngineConfig::default()
        };
        let (out, ran, log) = bash_served(cmd, config, &all).await;
        assert!(out.is_error && ran, "{out:?}");
        let names: Vec<String> = log.lock().unwrap().iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, ["write", "write"]);
    }

    #[tokio::test]
    async fn a_served_write_keeps_the_approval_semantics_of_write() {
        let all = ["read", "edit", "write"];
        let cmd = "echo hi > a.txt";
        // Ask mode, approver says no: the write tool's refusal comes back.
        let (out, ran, log) = bash_served(cmd, ask_config(false), &all).await;
        assert!(out.is_error && !ran, "{out:?}");
        assert!(log.lock().unwrap().is_empty());
        // Approved: the write runs.
        let (out, ran, log) = bash_served(cmd, ask_config(true), &all).await;
        assert!(ran && !out.is_error);
        assert_eq!(log.lock().unwrap()[0].0, "write");
    }

    #[tokio::test]
    async fn an_in_place_edit_is_refused_in_ask_mode_and_runs_elsewhere() {
        let all = ["read", "edit", "write"];
        let cmd = "sed -i 's/a/b/' src/a.js";
        let (out, ran, log) = bash_served(cmd, ask_config(true), &all).await;
        assert!(
            out.is_error && !ran && out.content.contains("`edit`"),
            "{out:?}"
        );
        assert!(log.lock().unwrap().is_empty());
        let (out, ran, log) = bash_served(cmd, approve_all_config(), &all).await;
        assert!(ran && !out.is_error);
        assert_eq!(out.content, format!("{EDIT_HINT}\nbash result"));
        assert_eq!(log.lock().unwrap()[0].0, "bash");
    }

    #[tokio::test]
    async fn a_served_write_arms_the_finish_gate_only_when_it_ran() {
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({"command": "echo hi > a.txt"}),
        };
        assert!(call_mutates_files(&call, &ToolOutcome::ok("served")));
        assert!(!call_mutates_files(&call, &ToolOutcome::err("denied")));
    }

    #[tokio::test]
    async fn the_interceptor_leaves_pipelines_and_other_commands_alone() {
        let all = ["read", "edit", "write"];
        for command in [
            "node --test test/a.test.js | grep ok",
            "cargo test",
            "cat a | head",
        ] {
            let (_, ran) = bash_result(command, true, &all).await;
            assert!(ran, "{command} must run");
        }
    }

    #[tokio::test]
    async fn preflight_refuses_a_command_that_cannot_work_and_runs_the_rest() {
        let on = || EngineConfig {
            shell_preflight: true,
            ..approve_all_config()
        };
        // A syntax error: refused with one line, the tool never runs.
        let (out, ran, log) = bash_served("if true; then echo x", on(), &[]).await;
        assert!(out.is_error && !ran, "{out:?}");
        assert!(out
            .content
            .starts_with("refused before running (preflight): shell syntax error"));
        assert_eq!(out.content.lines().count(), 1, "{}", out.content);
        assert!(log.lock().unwrap().is_empty());
        // A program that is nowhere.
        let (out, ran, _) = bash_served("zzz-no-such-program-qq --x", on(), &[]).await;
        assert!(out.is_error && !ran);
        assert!(out
            .content
            .contains("command not found: zzz-no-such-program-qq"));
        // A usual command runs.
        let (out, ran, log) = bash_served("echo hi && ls | head -1", on(), &[]).await;
        assert!(ran && !out.is_error, "{out:?}");
        assert_eq!(log.lock().unwrap().len(), 1);
        // Off (the default): even the broken command reaches the tool.
        let (_, ran, log) = bash_served("zzz-no-such-program-qq", approve_all_config(), &[]).await;
        assert!(ran);
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_interceptor_can_be_switched_off_and_needs_the_target_tool() {
        let all = ["read", "edit", "write"];
        let (_, ran) = bash_result("cat src/a.js", false, &all).await;
        assert!(ran, "bash_interceptor = false lets the command run");
        // No `read` tool registered: refusing would leave no way to read.
        let (_, ran) = bash_result("cat src/a.js", true, &["edit", "write"]).await;
        assert!(ran);
    }

    #[tokio::test]
    async fn an_explicit_deny_says_denied_by_the_user() {
        let approver: Arc<crate::Approver> = Arc::new(|_ask: &crate::ApprovalAsk<'_>| {
            crate::note_approval_denial(crate::ApprovalDenial::Denied);
            false
        });
        let outcome = write_result_with(Some(approver)).await;
        assert!(outcome.is_error);
        assert_eq!(outcome.content, "denied by the user");
    }

    #[tokio::test]
    async fn an_unanswered_approval_says_timed_out() {
        let approver: Arc<crate::Approver> = Arc::new(|_ask: &crate::ApprovalAsk<'_>| {
            crate::note_approval_denial(crate::ApprovalDenial::TimedOut);
            false
        });
        let outcome = write_result_with(Some(approver)).await;
        assert_eq!(
            outcome.content,
            "approval request timed out (no answer from the user)"
        );
    }

    #[tokio::test]
    async fn a_stale_timeout_note_does_not_leak_into_a_later_denial() {
        crate::note_approval_denial(crate::ApprovalDenial::TimedOut);
        let (approver, _asked) = counting_approver(false);
        let outcome = write_result_with(Some(approver)).await;
        assert_eq!(outcome.content, "denied by the user");
    }

    #[tokio::test]
    async fn no_approver_keeps_the_non_interactive_hint() {
        let outcome = write_result_with(None).await;
        assert!(
            outcome.content.contains("non-interactive run")
                && outcome.content.contains("--approve-all"),
            "{}",
            outcome.content
        );
    }

    #[test]
    fn rule_allow_keeps_deny_mode_blocking() {
        use crate::permissions::RuleEffect::Allow;
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::Deny,
                rules: rules_of(&[(Allow, "write")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let engine = engine_over(Vec::new(), config, Vec::new());
        let admission =
            engine.admission_for_call(SessionId::new_v4(), "write", &json!({"path": "a"}));
        assert_eq!(
            admission_tag(&admission),
            "refused: blocked by approval mode: deny"
        );
    }

    #[test]
    fn deny_list_beats_an_allow_rule() {
        use crate::permissions::RuleEffect::Allow;
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                deny: vec!["bash".into()],
                rules: rules_of(&[(Allow, "bash(cargo*)")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let engine = engine_over(Vec::new(), config, Vec::new());
        let admission = engine.admission_for_call(
            SessionId::new_v4(),
            "bash",
            &json!({"command": "cargo test"}),
        );
        assert_eq!(
            admission_tag(&admission),
            "refused: tool `bash` denied by configuration (--deny)"
        );
    }

    #[test]
    fn no_rules_leaves_admission_unchanged() {
        let cases = [
            (ApprovalMode::Ask, vec![], vec![]),
            (ApprovalMode::Deny, vec![], vec![]),
            (ApprovalMode::ApproveAll, vec![], vec![]),
            (ApprovalMode::Ask, vec!["write".to_string()], vec![]),
            (ApprovalMode::Ask, vec![], vec!["read".to_string()]),
        ];
        for (mode, allow, deny) in cases {
            let config = EngineConfig {
                approvals: crate::ApprovalPolicy {
                    mode,
                    allow: allow.clone(),
                    deny: deny.clone(),
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            };
            let engine = engine_over(Vec::new(), config, Vec::new());
            for name in ["read", "write", "bash", "edit_lines", "mcp__fs__x"] {
                let args = json!({"path": "src/a.rs", "command": "ls"});
                assert_eq!(
                    admission_tag(&engine.admission_for_call(SessionId::new_v4(), name, &args)),
                    admission_tag(&engine.admission(name)),
                    "{name} under {mode:?} allow={allow:?} deny={deny:?}"
                );
            }
        }
    }

    /// A tool-call turn that also carries non-empty assistant text.
    fn call_with_text(text: &str, name: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            ..call(name)
        }
    }

    #[tokio::test]
    async fn no_verify_tool_runs_exactly_one_self_check() {
        // Self-check on, no verify tool, escalation configured: the first
        // finish earns ONE self-check turn; the second finish ends the run.
        // No failure note and no escalation turn.
        let config = EngineConfig {
            self_check_on_finish: true,
            escalate_on_check_failure: Some("claude-opus-escalated".into()),
            ..approve_all_config()
        };
        let (engine, _verify, mock) = finish_engine(
            vec![call("write"), text("attempt 1"), text("attempt 2")],
            config,
            false,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        // The one-line reply to the check is an acknowledgement, not a
        // second answer: the real answer stays.
        assert_eq!(summary.answer, "attempt 1");
        assert_eq!(
            mock.requests().len(),
            3,
            "edit, first answer, exactly one self-check reply"
        );
        assert!(mock.requests().iter().all(|r| r.model == "m"));
    }

    struct CounterBash;

    #[async_trait]
    impl Tool for CounterBash {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _: serde_json::Value, _: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("2"))
        }
    }

    /// A question is not work: a command that only counted something for it
    /// earns no closing check. One that wrote does, and so does a request.
    #[tokio::test]
    async fn a_plain_question_earns_no_self_check() {
        let config = || EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        let mut count = call("bash");
        count.tool_calls[0].arguments = serde_json::json!({"command": "python3 -c 'print(2)'"});
        for (task, first, requests) in [
            ("How many lines are in a.py?", &count, 2),
            ("Count the lines in a.py", &count, 3),
            ("What does a.py do?", &call("write"), 3),
        ] {
            let script = vec![first.clone(), text("2 lines"), text("All good.")];
            let (mut engine, _verify, mock) = finish_engine(script, config(), false);
            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(GateWriteTool));
            tools.register(Arc::new(CounterBash));
            engine.tools = Arc::new(tools);
            engine.run_task(task).await.unwrap();
            assert_eq!(mock.requests().len(), requests, "{task}");
        }
    }

    #[test]
    fn a_plain_question_is_one_question_and_nothing_else() {
        for task in [
            "How many tests are there?",
            "What\u{2019}s in a.py?",
            " Is main.rs used? ",
        ] {
            assert!(is_plain_question(task), "{task}");
        }
        for task in [
            "Can you add a test?",
            "Fix the parser",
            "Why does it fail? Fix it, will you?",
            "What is missing. Add it?",
            "Whatever is broken, fix it?",
        ] {
            assert!(!is_plain_question(task), "{task}");
        }
    }

    #[test]
    fn short_ack_is_one_short_line_or_empty() {
        assert!(is_short_ack(""));
        assert!(is_short_ack("All requirements verified.\n"));
        assert!(!is_short_ack("| a | b |\n| - | - |"));
        assert!(!is_short_ack(&"x".repeat(201)));
    }

    #[tokio::test]
    async fn a_multi_line_self_check_reply_is_added_to_the_answer() {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        let (engine, _verify, _mock) = finish_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("not checked: the port\nand the name"),
            ],
            config,
            false,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer,
            "attempt 1\n\nnot checked: the port\nand the name"
        );
    }

    /// The answer of a run with a self-check, and the text that went to a
    /// client while it ran.
    async fn checked(script: Vec<TurnResponse>) -> (String, String) {
        let shown = Arc::new(std::sync::Mutex::new(String::new()));
        let sink = Arc::clone(&shown);
        let config = EngineConfig {
            self_check_on_finish: true,
            on_delta: Some(Arc::new(move |delta| match delta {
                StreamDelta::Text(text) => sink.lock().unwrap().push_str(&text),
                StreamDelta::Done => sink.lock().unwrap().push('|'),
                _ => {}
            })),
            ..approve_all_config()
        };
        let (engine, _verify, _mock) = finish_engine(script, config, false);
        let answer = engine.run_task("ship it").await.unwrap().answer;
        let shown = shown.lock().unwrap().clone();
        (answer, shown)
    }

    fn with_words(words: &str, turn: TurnResponse) -> TurnResponse {
        TurnResponse {
            text: words.into(),
            ..turn
        }
    }

    #[tokio::test]
    async fn the_summary_is_the_last_thing_a_client_gets_when_all_is_well() {
        let summary = "Added the port.\nThe default is 8080.";
        let (answer, shown) = checked(vec![
            call("write"),
            text(summary),
            text("Everything matches the original request."),
        ])
        .await;
        assert_eq!(answer, summary);
        assert!(shown.trim_end_matches('|').ends_with(summary), "{shown}");
    }

    #[tokio::test]
    async fn a_look_with_a_tool_does_not_cost_the_summary() {
        let summary = "Added the port.\nThe default is 8080.";
        let (answer, shown) = checked(vec![
            call("write"),
            text(summary),
            with_words("Let me look once more.", call("read")),
            text("Everything matches the original request."),
        ])
        .await;
        assert_eq!(answer, summary);
        // The words before a call are shown, the confirmation isn't.
        assert!(shown.contains("Let me look once more."), "{shown}");
        assert!(!shown.contains("Everything matches"), "{shown}");
    }

    #[tokio::test]
    async fn after_a_fix_the_answer_covers_the_whole_job() {
        let summary = "Added the port.\nThe default is 8080.";
        let whole = "Added the port.\nThe default is 9090, as the task says.";
        let (answer, shown) = checked(vec![
            call("write"),
            text(summary),
            call("write"),
            text(whole),
        ])
        .await;
        assert_eq!(answer, whole);
        assert!(shown.trim_end_matches('|').ends_with(whole), "{shown}");
        // A model that tells only of the fix does not cost the summary, and
        // a short line about a fix is shown.
        let (answer, shown) = checked(vec![
            call("write"),
            text(summary),
            call("write"),
            text("Fixed the default: 9090."),
        ])
        .await;
        assert_eq!(answer, format!("{summary}\n\nFixed the default: 9090."));
        assert!(shown.contains("Fixed the default: 9090."), "{shown}");
    }

    /// A bash stand-in that succeeds or fails on demand.
    struct GateBashTool(bool);
    #[async_trait]
    impl Tool for GateBashTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "test bash".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            // A command naming `FAILING` fails whatever the switch says.
            let failing = args
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.contains("FAILING"));
            let command = args.get("command").and_then(|c| c.as_str()).unwrap_or("");
            // A compound line whose tests pass but whose last segment exits 1.
            if command.contains("SUMMARYOK") {
                return Ok(ToolOutcome::err(
                    "test result: ok. 3 passed; 0 failed; 0 ignored\nexit code: 1",
                ));
            }
            Ok(if self.0 && !failing {
                ToolOutcome::ok("ok\nexit code: 0")
            } else {
                ToolOutcome::err("boom\nexit code: 1")
            })
        }
    }

    fn bash_call(id: &str, command: &str) -> TurnResponse {
        TurnResponse {
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "bash".into(),
                arguments: json!({"command": command}),
            }],
            ..call("bash")
        }
    }

    /// Requests the mock saw after running `script` with bash outcome `ok`.
    async fn self_check_requests(script: Vec<TurnResponse>, bash_ok: bool) -> usize {
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(GateBashTool(bash_ok)));
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: std::collections::HashMap<String, std::sync::Arc<dyn ModelProvider>> =
            std::collections::HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                self_check_on_finish: true,
                ..approve_all_config()
            },
        };
        engine.run_task("ship it").await.unwrap();
        mock.requests().len()
    }

    #[tokio::test]
    async fn passing_test_after_the_last_edit_skips_the_self_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "node --test test/duration.test.js"),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 3, "write, test, answer: no self-check turn");
    }

    #[tokio::test]
    async fn an_edit_after_the_passing_test_still_gets_the_self_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                call("write"),
                text("done"),
                text("ok"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 5, "the later edit is unverified: self-check runs");
    }

    #[tokio::test]
    async fn failing_or_unrelated_bash_still_gets_the_self_check() {
        let failing = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                text("done"),
                text("ok"),
            ],
            false,
        )
        .await;
        assert_eq!(failing, 4, "a failing test is not evidence");
        let unrelated = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "ls -la"),
                text("done"),
                text("ok"),
            ],
            true,
        )
        .await;
        assert_eq!(unrelated, 4, "ls is not a check");
    }

    #[tokio::test]
    async fn reads_and_test_runs_alone_never_arm_the_finish_gate() {
        let requests = self_check_requests(
            vec![
                bash_call("b1", "cat main.go"),
                bash_call("b2", "go test ./... 2>&1 | tail -20"),
                text("cannot be done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 3, "no mutation: no self-check turn");
    }

    #[tokio::test]
    async fn a_bash_that_may_write_still_arms_the_finish_gate() {
        let requests = self_check_requests(
            vec![bash_call("b1", "python gen.py"), text("done"), text("ok")],
            true,
        )
        .await;
        assert_eq!(requests, 3, "a script may have written files: self-check");
    }

    #[tokio::test]
    async fn a_later_failing_adhoc_command_keeps_the_passing_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                bash_call("b2", "python adhoc.py FAILING"),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 4, "write, test, failing script, answer: skip");
    }

    #[tokio::test]
    async fn a_later_failing_non_check_reader_keeps_the_passing_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                bash_call("b2", "grep FAILING log.txt"),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 4, "write, test, failing grep, answer: skip");
    }

    #[tokio::test]
    async fn a_compound_check_whose_tests_passed_skips_the_self_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call(
                    "b1",
                    "cargo test 2>&1 | tail -30; grep -rn raw src # SUMMARYOK",
                ),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 3, "write, compound test, answer: skip");
    }

    #[tokio::test]
    async fn a_later_failing_check_cancels_the_passing_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                bash_call("b2", "cargo test FAILING"),
                text("done"),
                text("ok"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 5, "the last check failed: self-check runs");
    }

    #[tokio::test]
    async fn provider_error_on_the_self_check_turn_keeps_the_answer() {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        // The self-check reply hits the exhausted script: the pre-check
        // answer survives and the run stays Ok.
        let (engine, _verify, _mock) =
            finish_engine(vec![call("write"), text("attempt 1")], config, false);
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "attempt 1");
    }

    #[tokio::test]
    async fn provider_error_after_the_self_check_turn_propagates() {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        // The self-check reply is a tool turn with text; the turn after it
        // errors (script exhausted). Only the immediate self-check turn may
        // be swallowed, so the error must reach the caller.
        let (engine, _verify, _mock) = finish_engine(
            vec![
                call("write"),
                text("attempt 1"),
                call_with_text("checking", "write"),
            ],
            config,
            false,
        );
        let result = engine.run_task("ship it").await;
        assert!(
            result.is_err(),
            "a provider error on a later turn must propagate, got {result:?}"
        );
    }

    /// Plan-phase fixtures (H2a). `PlanWriteTool` appends a plan to the
    /// run's log the way the real `plan` tool does (the engine supplies the
    /// session through the tool context).
    struct PlanWriteTool;
    #[async_trait]
    impl Tool for PlanWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "plan".into(),
                description: "test plan".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
            let (Some(engine), Some(session)) = (ctx.engine.as_ref(), ctx.session_id) else {
                return Ok(ToolOutcome::err("no session in context"));
            };
            engine
                .store
                .append(
                    session,
                    &SessionEvent::Plan {
                        items: plan_items(),
                    },
                )
                .await?;
            Ok(ToolOutcome::ok("plan set"))
        }
    }

    fn plan_items() -> Vec<teumi_types::PlanItem> {
        vec![
            teumi_types::PlanItem {
                text: "map the crate".into(),
                done_criteria: "crate listed".into(),
                status: "done".into(),
            },
            teumi_types::PlanItem {
                text: "draft the fix".into(),
                done_criteria: String::new(),
                status: "pending".into(),
            },
        ]
    }

    use crate::plan_looks::REFUSAL as PLAN_REFUSAL;

    const PLAN_TAIL: &str = "Current plan:\n[done] map the crate (done: crate listed)\n[pending] draft the fix\nPhase: plan (read-only).";

    fn plan_config(approvals: crate::ApprovalPolicy) -> EngineConfig {
        EngineConfig {
            phase: Phase::Plan,
            approvals,
            ..EngineConfig::default()
        }
    }

    #[test]
    fn plan_phase_refuses_gated_tools_even_under_approve_all_and_allow_rules() {
        let approve_all_plan = admission_engine(plan_config(approve_all()));
        assert_eq!(
            admission_tag(&approve_all_plan.admission_for_call(
                SessionId::new_v4(),
                "write",
                &json!({})
            )),
            format!("refused: {PLAN_REFUSAL}")
        );
        for name in ["bash", "delegate", "verify", "mcp__a__b"] {
            assert!(
                matches!(approve_all_plan.admission(name), Admission::Refused(_)),
                "every gated tool is refused, not just write: {name}"
            );
        }
        let allow_rule_plan = admission_engine(plan_config(crate::ApprovalPolicy {
            mode: ApprovalMode::Ask,
            rules: rules_of(&[(crate::permissions::RuleEffect::Allow, "write")]),
            ..crate::ApprovalPolicy::default()
        }));
        assert_eq!(
            admission_tag(&allow_rule_plan.admission_for_call(
                SessionId::new_v4(),
                "write",
                &json!({"path": "a"})
            )),
            format!("refused: {PLAN_REFUSAL}"),
            "an allow rule cannot lift the plan-phase refusal"
        );
    }

    /// What only looks goes the way it goes outside the phase: the mode, the
    /// rules and the deny list still decide.
    #[test]
    fn plan_phase_leaves_what_only_looks_to_the_rules() {
        use crate::permissions::RuleEffect::Deny;
        let verdict = |approvals: crate::ApprovalPolicy, command: &str| {
            let engine = admission_engine(plan_config(approvals));
            let args = json!({"command": command});
            engine.admission_for_call(SessionId::new_v4(), "bash", &args)
        };
        let log = "git log --oneline | head";
        assert!(matches!(verdict(approve_all(), log), Admission::Run));
        let refused = |admission| matches!(admission, Admission::Refused(_));
        assert!(refused(verdict(approve_all(), "git log > log.txt")));
        assert!(refused(verdict(crate::ApprovalPolicy::default(), log)));
        let ruled = crate::ApprovalPolicy {
            rules: rules_of(&[(Deny, "bash(git log*)")]),
            ..approve_all()
        };
        assert!(refused(verdict(ruled, log)));
    }

    /// Engine with no tools or script, for admission-level checks.
    fn admission_engine(config: EngineConfig) -> Engine {
        engine_over(Vec::new(), config, Vec::new())
    }

    #[tokio::test]
    async fn plan_phase_never_runs_a_gated_tool() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call("write"), text("done")],
            plan_config(approve_all()),
            vec![write],
        );
        let summary = engine.run_task("plan it").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(summary.answer, "done");
    }

    #[tokio::test]
    async fn plan_phase_still_runs_ungated_tools() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read = Arc::new(CountingTool {
            name: "read",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call("read"), text("done")],
            plan_config(crate::ApprovalPolicy::default()),
            vec![read],
        );
        engine.run_task("explore").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn build_phase_runs_gated_tools_under_approve_all() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call("write"), text("done")],
            approve_all_config(),
            vec![write],
        );
        engine.run_task("build it").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn plan_note_shapes() {
        let items = plan_items();
        let with = |phase, planned| plan_note(phase, planned, Some(&items)).unwrap();
        assert_eq!(with(Phase::Plan, false), PLAN_TAIL);
        let bare = PLAN_TAIL.replace("\nPhase: plan (read-only).", "");
        assert_eq!(with(Phase::Build, false), bare);
        assert_eq!(
            with(Phase::Build, true),
            format!("{bare}\n{BUILD_PHASE_LINE}")
        );
        assert_eq!(plan_note(Phase::Plan, false, None).unwrap(), PLAN_PHASE_ASK);
        assert_eq!(
            plan_note(Phase::Build, true, None).unwrap(),
            BUILD_PHASE_LINE
        );
        assert!(plan_note(Phase::Build, false, None).is_none());
        assert!(plan_note(Phase::Build, false, Some(&[])).is_none());
        // Clients know every shape for a note of ours.
        for (phase, planned, plan) in [
            (Phase::Plan, false, None),
            (Phase::Plan, false, Some(items.as_slice())),
            (Phase::Build, true, None),
        ] {
            let note = plan_note(phase, planned, plan).unwrap();
            assert!(teumi_types::is_plan_note(&note), "{note}");
        }
    }

    /// Claude's thinking is bound to the conversation before it, so a
    /// request must carry the one before it unchanged and only add to it:
    /// over a plan that changes, a resume and a change of phase.
    #[tokio::test]
    async fn a_conversation_with_a_plan_only_grows() {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(PlanWriteTool));
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![
            call("plan"),
            call("plan"),
            text("planned"),
            text("built"),
        ]));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let mut engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: plan_config(crate::ApprovalPolicy::default()),
        };
        let session = engine.run_task("ship it").await.unwrap().session_id;
        engine.config.phase = Phase::Build;
        engine.config.live = Default::default();
        engine.run_task_resuming(session, "go").await.unwrap();

        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        let said = |r: &TurnRequest| -> Vec<String> {
            r.messages.iter().map(|m| format!("{m:?}")).collect()
        };
        for pair in requests.windows(2) {
            let (before, after) = (said(&pair[0]), said(&pair[1]));
            assert_eq!(before[..], after[..before.len()]);
        }
        let notes = |r: &TurnRequest| -> Vec<String> {
            let notes = r.messages.iter().map(|m| m.content.clone());
            notes.filter(|c| teumi_types::is_plan_note(c)).collect()
        };
        // The phase, then the plan once: the second write changed nothing.
        assert_eq!(notes(&requests[0]).len(), 1);
        assert_eq!(notes(&requests[1])[1..], [PLAN_TAIL.to_string()]);
        assert_eq!(requests[1].messages.last().unwrap().content, PLAN_TAIL);
        assert_eq!(notes(&requests[2]).len(), 2);
        // The read-only phase it was told of is over, and it is told that.
        let last = notes(&requests[3]).pop().unwrap();
        assert!(last.ends_with(BUILD_PHASE_LINE), "{last}");
    }

    #[tokio::test]
    async fn a_long_run_is_shown_its_plan_again() {
        let engine = admission_engine(EngineConfig::default());
        let session = engine.store.create_session("long").await.unwrap().id;
        let mut state = RunLoopState::new(vec![Message::user("go")], 1_000);
        state.current_plan = Some(plan_items());
        let mut shown = Vec::new();
        for turn in 0..=PLAN_REPEAT_TURNS {
            let before = state.transcript.len();
            engine.show_plan(session, &mut state).await.unwrap();
            if state.transcript.len() > before {
                shown.push(turn);
            }
            state.transcript.push(Message::assistant("working"));
        }
        assert_eq!(shown, [0, PLAN_REPEAT_TURNS]);
    }

    #[tokio::test]
    async fn resumed_run_is_shown_its_plan_once() {
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![text(
            "continued",
        )]));
        let mut providers: std::collections::HashMap<String, Arc<dyn ModelProvider>> =
            std::collections::HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                phase: Phase::Build,
                ..EngineConfig::default()
            },
        };
        let session = engine.store.create_session("resume").await.unwrap().id;
        engine
            .store
            .append(
                session,
                &SessionEvent::Task {
                    text: "first".into(),
                    attachments: Vec::new(),
                },
            )
            .await
            .unwrap();
        engine
            .store
            .append(
                session,
                &SessionEvent::Plan {
                    items: plan_items(),
                },
            )
            .await
            .unwrap();
        engine.run_task_resuming(session, "again").await.unwrap();

        let requests = mock.requests();
        let messages = &requests[0].messages;
        // Task, the new task, and the plan once.
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages.last().unwrap().content,
            PLAN_TAIL.replace("\nPhase: plan (read-only).", "")
        );
        assert!(messages
            .iter()
            .all(|m| !m.content.contains("standing plan")));
    }

    // ---- review 2026-11-23 fixes ----

    /// A model with a cap of its own fills it, one without keeps the general
    /// cap, a window is never exceeded, and a refused prompt ends the
    /// model's own cap.
    #[test]
    fn a_models_own_input_cap_replaces_the_general_one() {
        let engine = engine_over(
            Vec::new(),
            EngineConfig {
                input_cap_lookup: Some(Arc::new(|model: &str| (model == "m").then_some(500_000))),
                ..approve_all_config()
            },
            Vec::new(),
        );
        let choice = |model: &str, window: Option<u64>| crate::ModelChoice {
            model: model.into(),
            provider: "mock".into(),
            reason: String::new(),
            context_window: window,
            confident: true,
        };
        assert_eq!(
            engine.input_cap(&choice("m", Some(1_000_000)), false),
            500_000
        );
        assert_eq!(
            engine.input_cap(&choice("m", Some(200_000)), false),
            200_000
        );
        assert_eq!(engine.input_cap(&choice("m", None), true), 180_000);
        assert_eq!(
            engine.input_cap(&choice("x", Some(1_000_000)), false),
            180_000
        );
    }

    /// A session that is over the cap before its first turn (it grew on a
    /// roomier model) is compacted then; one that only nears it is not.
    #[test]
    fn the_first_turn_of_a_chat_compacts_only_over_the_cap() {
        let engine = engine_over(Vec::new(), approve_all_config(), Vec::new());
        assert!(engine.should_compact_with_cap(0, 180_001, 180_000));
        assert!(!engine.should_compact_with_cap(0, 170_000, 180_000));
        assert!(engine.should_compact_with_cap(9, 170_000, 180_000));
        assert!(!engine.should_compact_with_cap(1, 170_000, 180_000));
    }

    /// Refuses every prompt of more than `room` messages as too long, and
    /// answers the others from the script.
    struct TightProvider {
        room: usize,
        inner: Arc<crate::testing::MockProvider>,
    }

    #[async_trait]
    impl ModelProvider for TightProvider {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
            if req.messages.len() > self.room {
                return Err(Error::Provider {
                    provider: "mock".into(),
                    message: "400 Bad Request: prompt is too long: 9 tokens > 8 maximum".into(),
                });
            }
            self.inner.turn(req).await
        }
    }

    /// A prompt refused as too long is compacted and asked again.
    #[tokio::test]
    async fn a_prompt_refused_as_too_long_is_compacted_and_asked_again() {
        let run = |room: usize| async move {
            let script = vec![
                call("write"),
                call("write"),
                text("summary of the work"),
                text("done"),
            ];
            let (mut engine, _verify, mock) = finish_engine(script, approve_all_config(), false);
            engine.config.compaction.tail_messages = 1;
            let tight = TightProvider { room, inner: mock };
            engine
                .providers
                .insert("mock".into(), Arc::new(tight) as Arc<dyn ModelProvider>);
            let summary = engine.run_task("do it").await;
            let store = Arc::clone(&engine.store);
            let sessions = store.list().await.unwrap();
            let events = store.load(sessions[0].id).await.unwrap();
            let compactions = events
                .iter()
                .filter(|e| matches!(e, SessionEvent::Compaction { .. }))
                .count();
            (summary, compactions)
        };
        let (summary, compactions) = run(4).await;
        assert_eq!(summary.unwrap().answer, "done");
        assert_eq!(compactions, 1);
        // Nothing to shorten: the provider's own words end the run.
        let (summary, compactions) = run(0).await;
        assert!(summary.unwrap_err().to_string().contains("too long"));
        assert_eq!(compactions, 0);
    }

    /// B5: the output cap of a turn request is the config override, else the
    /// model's own limit from the lookup, else 8192.
    #[tokio::test]
    async fn the_output_cap_follows_the_override_then_the_model_limit_then_8192() {
        let lookup: Arc<crate::OutputLimitLookup> =
            Arc::new(|model: &str| (model == "m").then_some(32_000));
        let max_tokens = |config: EngineConfig| async move {
            let (engine, _verify, mock) = finish_engine(vec![text("hi")], config, false);
            engine.run_task("say hi").await.unwrap();
            mock.requests()[0].max_tokens
        };
        assert_eq!(max_tokens(approve_all_config()).await, 8192);
        let with_lookup = EngineConfig {
            output_limit_lookup: Some(Arc::clone(&lookup)),
            ..approve_all_config()
        };
        assert_eq!(max_tokens(with_lookup.clone()).await, 32_000);
        let overridden = EngineConfig {
            max_output_tokens: Some(4096),
            ..with_lookup.clone()
        };
        assert_eq!(max_tokens(overridden).await, 4096);
        // A model the lookup does not know, and a zero, keep the default.
        let engine = engine_over(Vec::new(), with_lookup, Vec::new());
        assert_eq!(engine.output_cap("other"), 8192);
        let zero = EngineConfig {
            max_output_tokens: Some(0),
            ..approve_all_config()
        };
        assert_eq!(
            engine_over(Vec::new(), zero, Vec::new()).output_cap("m"),
            8192
        );
    }

    /// Requests the mock saw for `task` over the write tool, self-check on.
    async fn self_check_requests_for(task: &str, script: Vec<TurnResponse>) -> usize {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        let (engine, _verify, mock) = finish_engine(script, config, false);
        engine.run_task(task).await.unwrap();
        mock.requests().len()
    }

    fn small_write() -> TurnResponse {
        call_with("write", json!({"path": "note.txt", "content": "hello\n"}))
    }

    /// B6: one small file write, and a task that names no check, ends
    /// without the forced self-check turn.
    #[tokio::test]
    async fn one_small_write_with_no_check_named_skips_the_self_check() {
        let requests = self_check_requests_for(
            "put a greeting in note.txt",
            vec![small_write(), text("done")],
        )
        .await;
        assert_eq!(requests, 2, "write, answer: no self-check turn");
    }

    /// B6: the skip is narrow. A task that names a check, a second write, a
    /// large write and an edit of unknown size all keep the self-check.
    #[tokio::test]
    async fn the_self_check_skip_is_limited_to_one_small_write() {
        let named = self_check_requests_for(
            "put a greeting in note.txt and make sure it is valid",
            vec![small_write(), text("done"), text("ok")],
        )
        .await;
        assert_eq!(named, 3, "the task names a check");
        let two = self_check_requests_for(
            "put a greeting in note.txt",
            vec![small_write(), small_write(), text("done"), text("ok")],
        )
        .await;
        assert_eq!(two, 4, "two writes");
        let big = "line\n".repeat(SMALL_WRITE_MAX_LINES + 1);
        let large = self_check_requests_for(
            "put a greeting in note.txt",
            vec![
                call_with("write", json!({"path": "note.txt", "content": big})),
                text("done"),
                text("ok"),
            ],
        )
        .await;
        assert_eq!(large, 3, "a write over the line bound");
        assert!(is_small_file_write(&small_write().tool_calls[0]));
        let sweep = call_with(
            "edit",
            json!({"path": "a", "old_string": "x", "new_string": "y", "replace_all": true}),
        );
        assert!(!is_small_file_write(&sweep.tool_calls[0]));
        assert!(!is_small_file_write(
            &bash_call("b", "echo hi > a").tool_calls[0]
        ));
        assert!(!task_names_a_check("put a greeting in note.txt"));
        assert!(task_names_a_check("fix it and run the tests"));
    }

    /// A `plan` stand-in: the real tool lives in teumi-tools.
    struct PlanStub;
    #[async_trait]
    impl Tool for PlanStub {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "plan".into(),
                description: "test plan".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("plan updated"))
        }
    }

    /// B12: the second plan-only turn in a row gets the nudge, a turn that
    /// does real work resets the streak, and a run appends at most
    /// `MAX_PLAN_NUDGES`.
    #[tokio::test]
    async fn plan_only_turns_in_a_row_get_a_bounded_nudge() {
        let mut script = vec![call("plan"), call("plan"), call("write"), call("plan")];
        script.extend((0..5).map(|_| call("plan")));
        script.push(text("done"));
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(PlanStub), Arc::new(GateWriteTool)];
        let engine = engine_over(script, approve_all_config(), tools);
        let summary = engine.run_task("ship it").await.unwrap();
        let events = engine.store.load(summary.session_id).await.unwrap();
        let nudged: Vec<bool> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::ToolResult { outcome, .. } => {
                    Some(outcome.content.ends_with(PLAN_CHURN_NUDGE))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            nudged,
            vec![
                false, true,  // second plan-only turn in a row
                false, // the write
                false, true, true, // streak restarted; nudges two and three
                false, false, false, // the run's bound is spent
            ]
        );
        // The model sees the nudge on the tool result of that turn.
        let seen = match &events
            .iter()
            .filter(|e| matches!(e, SessionEvent::ToolResult { .. }))
            .nth(1)
        {
            Some(SessionEvent::ToolResult { outcome, .. }) => outcome.content.clone(),
            _ => String::new(),
        };
        assert!(seen.starts_with("plan updated\n[harness]"), "{seen}");
    }

    /// C8: a speculative read stays valid only while every earlier call of
    /// the turn is known to leave files alone.
    #[test]
    fn speculative_reads_are_invalid_after_any_call_that_may_write() {
        let calls = |names: &[&str]| -> Vec<ToolCall> {
            names
                .iter()
                .map(|name| ToolCall {
                    id: format!("c-{name}"),
                    name: (*name).into(),
                    arguments: json!({}),
                })
                .collect()
        };
        assert_eq!(
            speculation_validity(&calls(&["read", "grep", "plan", "glob", "read"])),
            vec![true; 5],
            "reads and the plan write no files"
        );
        for writer in [
            "edit",
            "bash",
            "mcp__files__write_file",
            "interact",
            "delegate",
            "merge_worktree",
            "some_future_tool",
        ] {
            assert_eq!(
                speculation_validity(&calls(&["read", writer, "read", "read"])),
                vec![true, true, false, false],
                "{writer} may write: later reads re-run"
            );
        }
    }

    /// A tool that records the spend its engine handle carries.
    struct SpentProbe(Arc<std::sync::Mutex<Vec<f64>>>);
    #[async_trait]
    impl Tool for SpentProbe {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "probe".into(),
                description: "test probe".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
            let engine = ctx.engine.as_ref().expect("engine handle");
            self.0.lock().unwrap().push(engine.config.spent_usd);
            Ok(ToolOutcome::ok("probed"))
        }
    }

    /// C5: the engine handle a tool spawns children through carries the
    /// run's spend so far, so `child_config` hands out the remaining cap.
    #[tokio::test]
    async fn the_tool_engine_handle_carries_the_spend_so_far() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let million_in = |mut turn: TurnResponse| {
            turn.usage = Usage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cached_input_tokens: 0,
            };
            turn
        };
        let config = EngineConfig {
            max_cost_usd: Some(10.0),
            price_lookup: Some(Arc::new(|_: &str| Some((1.0, 0.0)))),
            ..approve_all_config()
        };
        let engine = engine_over(
            vec![
                million_in(call("probe")),
                million_in(call("probe")),
                text("done"),
            ],
            config,
            vec![Arc::new(SpentProbe(Arc::clone(&seen)))],
        );
        engine.run_task("probe twice").await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![1.0, 2.0]);
        assert_eq!(
            engine.config.spent_usd, 0.0,
            "the run's own engine is untouched"
        );
    }
}

#[cfg(test)]
mod estimate_tests {
    use super::*;

    /// One large image is a few thousand tokens to a provider. The
    /// estimate must not turn it into a budget failure.
    #[test]
    fn pictures_of_tools_go_many_at_a_time_and_only_to_a_model_that_sees() {
        let result = |n: usize, len: usize| {
            let mut outcome = ToolOutcome::ok(format!("look {n}"));
            outcome.pictures = vec![crate::Attachment::Image {
                media_type: "image/jpeg".into(),
                data: "x".repeat(len),
            }];
            Message::tool_result(format!("c{n}"), &outcome)
        };
        let sent = |n: usize, len: usize, model: &str| {
            let mut messages: Vec<_> = (0..n).map(|i| result(i, len)).collect();
            limit_images(&mut messages, model, false);
            messages
        };
        let shown = |messages: &[Message]| {
            let shown = messages.iter().map(|m| !m.attachments.is_empty());
            shown.collect::<Vec<_>>()
        };
        let sees = "claude-opus-5";
        assert!(shown(&sent(16, 4, sees)).iter().all(|s| *s));
        // The same twelve are out for the next twelve requests.
        for n in 17..=28 {
            let messages = sent(n, 4, sees);
            assert_eq!(shown(&messages).iter().filter(|s| !**s).count(), 12, "{n}");
            assert!(!shown(&messages)[11] && shown(&messages)[12], "{n}");
            assert!(messages[0].content.starts_with(OLD_PICTURE));
            assert_eq!(messages[12].content, "look 12");
        }
        assert_eq!(shown(&sent(29, 4, sees)).iter().filter(|s| **s).count(), 5);
        // Few, but too big for one request: the oldest go.
        let big = sent(3, MAX_IMAGE_BYTES / 2, sees);
        assert_eq!(shown(&big), [false, true, true]);
        let blind = sent(2, 4, "glm-4.7");
        assert_eq!(shown(&blind), [false, false]);
        assert!(blind[1].content.starts_with(NO_PICTURES));
    }

    #[test]
    fn an_image_is_estimated_by_a_ceiling_not_by_its_bytes() {
        let big = crate::Attachment::Image {
            media_type: "image/png".into(),
            data: "A".repeat(800_000),
        };
        let small = crate::Attachment::Image {
            media_type: "image/png".into(),
            data: "A".repeat(400),
        };
        let estimate = |attachment: crate::Attachment| {
            estimate_context_tokens(
                "",
                &[],
                &[Message::user_with_attachments("", vec![attachment])],
            )
        };
        let base = estimate_context_tokens("", &[], &[Message::user("")]);
        assert_eq!(estimate(big) - base, IMAGE_TOKEN_CEILING);
        assert_eq!(estimate(small) - base, 100);
    }
}

#[cfg(test)]
mod claim_pass_tests {
    //! Claim checks and the working-tree diff (H4b) against the scripted
    //! mock provider. Only the new-file test touches git (a temp repo).
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, EngineConfig, ReviewDiffSource, ReviewerConfig, SessionStore,
        Tool, ToolRegistry,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teumi_types::{Finding, ReviewVerdict, Severity};

    /// A named tool: `write`/`bash` always succeed; `verify` succeeds only
    /// when `passes` is set.
    struct NamedTool {
        name: &'static str,
        passes: bool,
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test tool".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(if self.passes {
                ToolOutcome::ok("ok")
            } else {
                ToolOutcome::err("tests failed")
            })
        }
    }

    struct Harness {
        engine: Engine,
        mock: Arc<MockProvider>,
        store: Arc<InMemoryStore>,
    }

    fn build(script: Vec<TurnResponse>, config: EngineConfig, tools: Vec<NamedTool>) -> Harness {
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(Arc::new(tool));
        }
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Harness {
            engine,
            mock,
            store,
        }
    }

    fn auto_approve() -> ApprovalPolicy {
        ApprovalPolicy {
            mode: ApprovalMode::ApproveAll,
            ..ApprovalPolicy::default()
        }
    }

    /// An agent file's body joins the normal prompt as a role section; the
    /// tool list stays.
    #[test]
    fn role_prompt_is_appended_after_the_tool_list() {
        let config = EngineConfig {
            role_prompt: "You review code.".into(),
            ..EngineConfig::default()
        };
        let h = build(
            vec![],
            config,
            vec![NamedTool {
                name: "read",
                passes: true,
            }],
        );
        let system = h
            .engine
            .assemble_system(None, false, &h.engine.tools.specs());
        let tools_at = system.find("- read:").expect("tool list kept");
        let role_at = system
            .find("## Your role\nYou review code.")
            .expect("role section");
        assert!(tools_at < role_at);
    }

    /// The picked output style and the user's skill settings reach the
    /// prompt; a skill hidden during a session leaves the next one.
    #[test]
    fn the_style_and_only_the_shown_skills_reach_the_prompt() {
        let home = tempfile::tempdir().unwrap();
        let skill = home.path().join(".claude/skills/mine");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: M.\n---\nx").unwrap();
        let config = EngineConfig {
            style: crate::output_styles::builtin_styles().into_iter().next(),
            skills: crate::skills::SkillSettings::new(Some(home.path()), []),
            ..EngineConfig::default()
        };
        let skills = config.skills.clone();
        let h = build(vec![], config, vec![]);
        let system = h.engine.assemble_system(None, false, &[]);
        assert!(system.contains("## Output style: concise\n"), "{system}");
        assert!(system.contains("- mine: M."), "{system}");
        skills.set_hidden("mine", true);
        assert!(!h
            .engine
            .assemble_system(None, false, &[])
            .contains("- mine"));
    }

    /// Named agents reach the system prompt only when `delegate` is there to
    /// start them.
    #[test]
    fn subagents_are_listed_only_with_the_delegate_tool() {
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "reviewer".to_string(),
            crate::PersonaSpec {
                description: Some("Reviews a diff for bugs.".into()),
                ..Default::default()
            },
        );
        let config = EngineConfig {
            personas,
            ..EngineConfig::default()
        };
        let with = build(
            vec![],
            config.clone(),
            vec![NamedTool {
                name: "delegate",
                passes: true,
            }],
        );
        let system = with
            .engine
            .assemble_system(None, false, &with.engine.tools.specs());
        assert!(system.contains("## Subagents"));
        assert!(system.contains("- reviewer: Reviews a diff for bugs."));
        let without = build(vec![], config, vec![]);
        let system = without
            .engine
            .assemble_system(None, false, &without.engine.tools.specs());
        assert!(!system.contains("## Subagents"));
    }

    fn fixed_diff(diff: Option<&str>) -> Option<Arc<ReviewDiffSource>> {
        let diff = diff.map(String::from);
        Some(Arc::new(move || diff.clone()) as Arc<ReviewDiffSource>)
    }

    fn tool_turn(name: &str, arguments: serde_json::Value) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("{name}-call"),
                name: name.into(),
                arguments,
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn reply(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    async fn reviews(
        h: &Harness,
        session: SessionId,
    ) -> Vec<(ReviewVerdict, Vec<Finding>, String)> {
        h.store
            .load(session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Review {
                    verdict,
                    findings,
                    model,
                } => Some((verdict, findings, model)),
                _ => None,
            })
            .collect()
    }

    fn rules_config() -> EngineConfig {
        EngineConfig {
            approvals: auto_approve(),
            ..EngineConfig::default()
        }
    }

    #[tokio::test]
    async fn claim_without_a_reviewer_is_recorded_under_rules() {
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                reply("All tests pass."),
            ],
            rules_config(),
            vec![NamedTool {
                name: "write",
                passes: true,
            }],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, ReviewVerdict::Pass);
        assert_eq!(found[0].2, "rules");
        assert_eq!(found[0].1.len(), 1);
        assert_eq!(found[0].1[0].severity, Severity::P2);
        assert_eq!(h.mock.requests().len(), 2, "no reviewer call, no fix round");
    }

    #[tokio::test]
    async fn no_claim_records_nothing_without_a_reviewer() {
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                reply("Edited the file."),
            ],
            rules_config(),
            vec![NamedTool {
                name: "write",
                passes: true,
            }],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn a_test_command_that_ran_silences_the_tests_claim() {
        let h = build(
            vec![
                tool_turn("bash", serde_json::json!({"command": "cargo test -q"})),
                tool_turn("write", serde_json::json!({})),
                reply("All tests pass."),
            ],
            rules_config(),
            vec![
                NamedTool {
                    name: "write",
                    passes: true,
                },
                NamedTool {
                    name: "bash",
                    passes: true,
                },
            ],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn failed_verify_claim_flips_pass_to_needs_fix_without_a_round() {
        // Ask mode: the approver grants the model's own verify call and
        // refuses the finish gate's, so verify ends failed and the gate
        // stands down (the run is not extended by the gate or a feedback round).
        let calls = Arc::new(AtomicUsize::new(0));
        let approver_calls = Arc::clone(&calls);
        let approver = Arc::new(move |_ask: &crate::ApprovalAsk<'_>| {
            approver_calls.fetch_add(1, Ordering::SeqCst) == 0
        }) as Arc<crate::Approver>;
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                allow: vec!["write".into()],
                ..ApprovalPolicy::default()
            },
            approver: Some(approver),
            reviewer: Some(ReviewerConfig {
                model: "rev-model".into(),
                max_rounds: 1,
            }),
            review_diff_source: fixed_diff(Some("diff --git a/a b/a\n+x\n")),
            ..EngineConfig::default()
        };
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                tool_turn("verify", serde_json::json!({})),
                reply("All tests pass."),
                reply("VERDICT: PASS"),
            ],
            config,
            vec![
                NamedTool {
                    name: "write",
                    passes: true,
                },
                NamedTool {
                    name: "verify",
                    passes: false,
                },
            ],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, ReviewVerdict::NeedsFix);
        assert_eq!(found[0].2, "rev-model");
        assert!(
            found[0].1.iter().any(|f| f.severity == Severity::P1
                && f.text == "claims success, but the verify command failed"),
            "{:?}",
            found[0].1
        );
        assert_eq!(
            h.mock.requests().len(),
            4,
            "write, verify, answer, reviewer: no feedback round"
        );
    }

    #[tokio::test]
    async fn new_files_only_change_is_reviewed_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::write(dir.path().join("new.rs"), "fn main() {}\n").unwrap();

        let config = EngineConfig {
            approvals: auto_approve(),
            working_dir: dir.path().to_path_buf(),
            reviewer: Some(ReviewerConfig {
                model: "rev-model".into(),
                max_rounds: 1,
            }),
            review_diff_source: None,
            ..EngineConfig::default()
        };
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                reply("Added new.rs."),
                reply("VERDICT: PASS"),
            ],
            config,
            vec![NamedTool {
                name: "write",
                passes: true,
            }],
        );
        let summary = h.engine.run_task("add new.rs").await.unwrap();
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, ReviewVerdict::Pass, "reviewed, not Skipped");
        let requests = h.mock.requests();
        let reviewer_prompt = &requests[2].messages[0].content;
        assert!(reviewer_prompt.contains("diff --git a/new.rs b/new.rs"));
        assert!(reviewer_prompt.contains("+fn main() {}"));
    }
}

#[cfg(test)]
mod review_pass_tests {
    //! Reviewer pass (H4a) against the scripted mock provider. The diff is
    //! injected through `EngineConfig::review_diff_source`, so no git repo
    //! is needed. The mock serves main turns and reviewer calls alike.
    use super::*;
    use crate::review::REVIEWER_SYSTEM;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, EngineConfig, ReviewDiffSource, ReviewerConfig, SessionStore,
        Tool, ToolRegistry,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use teumi_types::{Finding, ReviewVerdict, Severity};

    /// A file-mutating tool that always succeeds (no verify tool registered,
    /// so the finish gate stays out of the way).
    struct ReviewWriteTool;

    #[async_trait]
    impl Tool for ReviewWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "test write".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("wrote"))
        }
    }

    struct Harness {
        engine: Engine,
        mock: Arc<MockProvider>,
        store: Arc<InMemoryStore>,
    }

    fn reviewer(max_rounds: u32) -> Option<ReviewerConfig> {
        Some(ReviewerConfig {
            model: "rev-model".into(),
            max_rounds,
        })
    }

    fn harness(
        script: Vec<TurnResponse>,
        reviewer: Option<ReviewerConfig>,
        diff: Option<&str>,
    ) -> Harness {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReviewWriteTool));
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let diff = diff.map(String::from);
        let source = Arc::new(move || diff.clone()) as Arc<ReviewDiffSource>;
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            reviewer,
            review_diff_source: Some(source),
            ..EngineConfig::default()
        };
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Harness {
            engine,
            mock,
            store,
        }
    }

    fn write_call() -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: serde_json::json!({}),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn reply(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    fn reply_with_usage(text: &str, usage: Usage) -> TurnResponse {
        TurnResponse {
            usage,
            ..reply(text)
        }
    }

    async fn reviews(
        h: &Harness,
        session: SessionId,
    ) -> Vec<(ReviewVerdict, Vec<Finding>, String)> {
        h.store
            .load(session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Review {
                    verdict,
                    findings,
                    model,
                } => Some((verdict, findings, model)),
                _ => None,
            })
            .collect()
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n+let x = 1;\n";

    #[tokio::test]
    async fn pass_verdict_is_recorded_and_the_run_ends() {
        let h = harness(
            vec![
                write_call(),
                reply("done"),
                reply("VERDICT: PASS\nP3 src/a.rs:1 - naming nit"),
            ],
            reviewer(1),
            Some(DIFF),
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "done", "a pass leaves the answer alone");
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Pass);
        assert_eq!(found[0].2, "rev-model");
        assert_eq!(found[0].1.len(), 1, "findings on a pass are kept as notes");
        assert_eq!(found[0].1[0].severity, Severity::P3);
        assert_eq!(h.mock.requests().len(), 3, "main, main, one reviewer call");
    }

    #[tokio::test]
    async fn reviewer_call_is_tool_less_with_the_review_prompt() {
        let h = harness(
            vec![write_call(), reply("done"), reply("VERDICT: PASS")],
            reviewer(1),
            Some(DIFF),
        );
        h.engine.run_task("add x").await.unwrap();
        let requests = h.mock.requests();
        let review_request = requests.last().unwrap();
        assert_eq!(review_request.model, "rev-model");
        assert_eq!(review_request.system, REVIEWER_SYSTEM);
        assert!(
            review_request.tools.is_empty(),
            "the reviewer gets no tools"
        );
        assert_eq!(review_request.messages.len(), 1);
        let prompt = &review_request.messages[0].content;
        assert!(prompt.contains("add x") && prompt.contains("+let x = 1;"));
    }

    #[tokio::test]
    async fn needs_fix_feeds_back_then_is_bounded_by_max_rounds() {
        // write -> answer -> review NEEDS_FIX -> feedback -> fixed answer ->
        // review NEEDS_FIX again: max_rounds = 1 spent, so the run ends with
        // the second verdict recorded and no third review.
        let h = harness(
            vec![
                write_call(),
                reply("first answer"),
                reply("VERDICT: NEEDS_FIX\nP1 src/a.rs:4 - off by one in the bound"),
                reply("fixed answer"),
                reply("VERDICT: NEEDS_FIX\nP2 src/a.rs:9 - still wrong"),
            ],
            reviewer(1),
            Some(DIFF),
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "fixed answer");

        let requests = h.mock.requests();
        assert_eq!(
            requests.len(),
            5,
            "main, main, review, main after feedback, review"
        );
        let next_turn = &requests[3];
        assert!(
            next_turn
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.content.contains("P1 src/a.rs:4 - off by one")),
            "the findings reach the next main TurnRequest"
        );

        let found = reviews(&h, summary.session_id).await;
        let verdicts: Vec<ReviewVerdict> = found.iter().map(|r| r.0).collect();
        assert_eq!(
            verdicts,
            vec![ReviewVerdict::NeedsFix, ReviewVerdict::NeedsFix]
        );
    }

    #[tokio::test]
    async fn no_file_mutation_means_no_review() {
        let h = harness(vec![reply("just an answer")], reviewer(1), Some(DIFF));
        let summary = h.engine.run_task("explain").await.unwrap();
        assert_eq!(summary.answer, "just an answer");
        assert_eq!(h.mock.requests().len(), 1, "no reviewer call");
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn reviewer_not_configured_means_no_review() {
        let h = harness(vec![write_call(), reply("done")], None, Some(DIFF));
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(h.mock.requests().len(), 2);
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn empty_diff_records_skipped_without_a_provider_call() {
        let h = harness(vec![write_call(), reply("done")], reviewer(1), None);
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "done");
        assert_eq!(
            h.mock.requests().len(),
            2,
            "no reviewer call without a diff"
        );
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Skipped);
        assert!(found[0].1.is_empty());
    }

    #[tokio::test]
    async fn reviewer_provider_error_is_skipped_and_the_run_succeeds() {
        // The script ends after the main answer: the reviewer call errors.
        let h = harness(vec![write_call(), reply("done")], reviewer(1), Some(DIFF));
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "done", "the run still succeeds");
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Skipped);
    }

    #[tokio::test]
    async fn reviewer_usage_is_counted_in_the_run_total() {
        let usage = Usage {
            input_tokens: 100,
            output_tokens: 10,
            cached_input_tokens: 0,
        };
        let h = harness(
            vec![
                write_call(),
                reply("done"),
                reply_with_usage("VERDICT: PASS", usage),
            ],
            reviewer(1),
            Some(DIFF),
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(
            summary.usage.input_tokens, 100,
            "review input is in the total"
        );
        assert_eq!(summary.usage.output_tokens, 10);
        let events = h.store.load(summary.session_id).await.unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Usage { model, usage: u } if model == "rev-model" && u.input_tokens == 100
        )));
        assert!(summary.models_used.contains(&"rev-model".to_string()));
    }

    // ---- Independent review (`[review] independent`) ---------------------

    /// A tool that records each call's arguments and answers "ok".
    struct Recording {
        name: &'static str,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Tool for Recording {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test tool".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.calls.lock().unwrap().push(args.to_string());
            Ok(ToolOutcome::ok("ran"))
        }
    }

    struct Independent {
        h: Harness,
        bash_calls: Arc<std::sync::Mutex<Vec<String>>>,
        dir: tempfile::TempDir,
    }

    fn independent(
        script: Vec<TurnResponse>,
        tweak: impl FnOnce(&mut EngineConfig),
        diff: Option<&str>,
    ) -> Independent {
        let dir = tempfile::tempdir().unwrap();
        let bash_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReviewWriteTool));
        registry.register(Arc::new(Recording {
            name: "bash",
            calls: Arc::clone(&bash_calls),
        }));
        registry.register(Arc::new(Recording {
            name: "read",
            calls: Default::default(),
        }));
        registry.register(Arc::new(Recording {
            name: "delegate",
            calls: Default::default(),
        }));
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let diff = diff.map(String::from);
        let source = Arc::new(move || diff.clone()) as Arc<ReviewDiffSource>;
        let mut config = EngineConfig {
            working_dir: dir.path().to_path_buf(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            review_independent: true,
            self_check_on_finish: true,
            review_diff_source: Some(source),
            ..EngineConfig::default()
        };
        tweak(&mut config);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("lead-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Independent {
            h: Harness {
                engine,
                mock,
                store,
            },
            bash_calls,
            dir,
        }
    }

    fn bash_call(command: &str) -> TurnResponse {
        TurnResponse {
            tool_calls: vec![ToolCall {
                id: format!("b-{command}"),
                name: "bash".into(),
                arguments: serde_json::json!({ "command": command }),
            }],
            stop_reason: StopReason::ToolUse,
            ..reply("")
        }
    }

    #[tokio::test]
    async fn independent_review_runs_fresh_with_task_diff_and_spec_text() {
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                reply("VERDICT: PASS\nno findings"),
            ],
            |_| {},
            Some(DIFF),
        );
        std::fs::write(i.dir.path().join("SPEC.md"), "RULE: always clamp to 100").unwrap();
        let summary = i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(summary.answer, "done");
        let requests = i.h.mock.requests();
        assert_eq!(
            requests.len(),
            3,
            "main, main, one review run, and no same-context self-check"
        );
        let review = requests.last().unwrap();
        assert!(review
            .system
            .starts_with(crate::review::INDEPENDENT_REVIEWER_SYSTEM));
        assert_eq!(review.model, "lead-model", "the lead model reviews");
        assert_eq!(review.messages.len(), 1, "fresh context: one message");
        let prompt = &review.messages[0].content;
        assert!(prompt.contains("add x per SPEC.md"));
        assert!(prompt.contains("+let x = 1;"));
        assert!(prompt.contains("RULE: always clamp to 100"), "{prompt}");
        let mut names: Vec<_> = review.tools.iter().map(|t| t.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["bash", "read"], "no write, no delegate");
        let found = reviews(&i.h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Pass);
    }

    #[tokio::test]
    async fn independent_review_uses_the_review_model_and_reports_its_usage() {
        let usage = Usage {
            input_tokens: 400,
            output_tokens: 20,
            cached_input_tokens: 0,
        };
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                reply_with_usage("VERDICT: PASS", usage),
            ],
            |c| {
                c.reviewer = Some(ReviewerConfig {
                    model: "rev-model".into(),
                    max_rounds: 1,
                })
            },
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().last().unwrap().model, "rev-model");
        assert_eq!(
            summary.usage.input_tokens, 400,
            "review tokens in the total"
        );
        let events = i.h.store.load(summary.session_id).await.unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Usage { model, usage: u }
                if model == "review (rev-model)" && u.input_tokens == 400
        )));
    }

    #[tokio::test]
    async fn independent_findings_go_back_to_the_lead_once() {
        let i = independent(
            vec![
                write_call(),
                reply("first answer"),
                reply("VERDICT: NEEDS_FIX\nP1 src/a.rs:4 - off by one"),
                reply("fixed answer"),
                reply("VERDICT: NEEDS_FIX\nP2 src/a.rs:9 - still wrong"),
            ],
            |_| {},
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "fixed answer");
        let requests = i.h.mock.requests();
        assert_eq!(requests.len(), 5, "main, main, review, main, review");
        assert!(
            requests[3]
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.content.contains("P1 src/a.rs:4 - off by one")),
            "one message with the findings reaches the lead"
        );
        let rounds = reviews(&i.h, summary.session_id).await.len();
        assert_eq!(rounds, 2, "max_rounds = 1 feeds back once, then ends");
    }

    #[tokio::test]
    async fn independent_max_rounds_comes_from_review_max_rounds() {
        let i = independent(
            vec![
                write_call(),
                reply("a1"),
                reply("VERDICT: NEEDS_FIX\nP1 a.rs:1 - x"),
                reply("a2"),
                reply("VERDICT: NEEDS_FIX\nP1 a.rs:1 - y"),
                reply("a3"),
                reply("VERDICT: PASS"),
            ],
            |c| c.review_max_rounds = Some(2),
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "a3");
        assert_eq!(i.h.mock.requests().len(), 7);
    }

    #[tokio::test]
    async fn independent_review_is_skipped_without_a_file_change() {
        let i = independent(vec![reply("just an answer")], |_| {}, Some(DIFF));
        let summary = i.h.engine.run_task("explain").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 1);
        assert!(reviews(&i.h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn independent_review_is_skipped_on_an_empty_diff() {
        let i = independent(vec![write_call(), reply("done")], |_| {}, None);
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2, "no review run");
        assert_eq!(
            reviews(&i.h, summary.session_id).await[0].0,
            ReviewVerdict::Skipped
        );
    }

    #[tokio::test]
    async fn delegated_work_arms_the_review() {
        let delegate = TurnResponse {
            tool_calls: vec![ToolCall {
                id: "d1".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({"task": "edit files"}),
            }],
            stop_reason: StopReason::ToolUse,
            ..reply("")
        };
        let i = independent(
            vec![delegate, reply("done"), reply("VERDICT: PASS")],
            |_| {},
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("migrate").await.unwrap();
        assert_eq!(
            i.h.mock.requests().len(),
            3,
            "the partner's diff is reviewed"
        );
        assert_eq!(reviews(&i.h, summary.session_id).await.len(), 1);
    }

    // ---- `[review] independent = "delegated"` ---------------------------

    fn spec_check_requests(i: &Independent) -> usize {
        i.h.mock
            .requests()
            .iter()
            .filter(|r| {
                r.messages
                    .iter()
                    .any(|m| m.role == Role::User && m.content.starts_with("Spec check:"))
            })
            .count()
    }

    fn spec_independent(
        script: Vec<TurnResponse>,
        mode: crate::SpecChecks,
        tweak: impl FnOnce(&mut EngineConfig),
    ) -> Independent {
        independent(
            script,
            |c| {
                c.review_independent = false;
                c.self_check_on_finish = false;
                c.spec_checks = mode;
                tweak(c);
            },
            Some(DIFF),
        )
    }

    fn spec_script() -> Vec<TurnResponse> {
        vec![
            write_call(),
            reply("done"),
            bash_call("python3 /tmp/teumi-spec-x/spec_checks.py"),
            reply("spec checks: 3 rules, all pass"),
        ]
    }

    #[tokio::test]
    async fn a_spec_driven_run_gets_exactly_one_spec_check_turn() {
        let i = spec_independent(spec_script(), crate::SpecChecks::Auto, |_| {});
        let summary = i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        // The one-line reply is an acknowledgement, not the answer.
        assert_eq!(summary.answer, "done");
        assert_eq!(i.h.mock.requests().len(), 4);
        assert_eq!(
            spec_check_requests(&i),
            2,
            "the instruction rides on the 2 later turns"
        );
        let last = i.h.mock.requests().last().unwrap().clone();
        let text = last
            .messages
            .iter()
            .find(|m| m.content.starts_with("Spec check:"))
            .unwrap()
            .content
            .clone();
        assert!(text.contains("teumi-spec-"), "{text}");
        assert!(text.contains("at most 8"));
        assert_eq!(i.bash_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_spec_check_instruction_is_short() {
        let text = spec_check_message(std::path::Path::new("/tmp/teumi-spec-0123"), &[], false);
        let words = text.split_whitespace().count();
        assert!(words < 160, "{words} words");
    }

    #[test]
    fn a_full_spec_checklist_stays_bounded() {
        let files: Vec<(String, String, bool)> = (0..20)
            .map(|i| {
                (
                    format!("src/some/deeply/nested/module_number_{i}.ts"),
                    "rules: order, ties, must".to_string(),
                    i % 2 == 0,
                )
            })
            .collect();
        let text = spec_check_message(std::path::Path::new("/tmp/teumi-spec-0123"), &files, false);
        assert_eq!(text.matches("module_number_").count(), SPEC_CHECK_MAX_FILES);
        assert!(text.split_whitespace().count() < 225, "{text}");
    }

    #[tokio::test]
    async fn committed_paths_since_sees_a_merged_partner_commit() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .current_dir(p)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(p.join("a.ts"), "a\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "start"]);
        let head = git_head(p).await.unwrap();
        assert!(
            committed_paths_since(p, &head).await.is_empty(),
            "HEAD has not moved"
        );
        std::fs::write(p.join("pqueue.ts"), "// ties are FIFO\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "merge delegated work"]);
        assert_eq!(
            committed_paths_since(p, &head).await,
            vec!["pqueue.ts".to_string()]
        );
        let none = tempfile::tempdir().unwrap();
        assert_eq!(git_head(none.path()).await, None, "outside git");
    }

    #[test]
    fn the_spec_check_lists_rule_files_with_the_partners_first() {
        let files = vec![
            (
                "src/pqueue.ts".to_string(),
                "rules: order, fifo".to_string(),
                true,
            ),
            ("src/dates.ts".to_string(), "rules: must".to_string(), false),
        ];
        let text = spec_check_message(std::path::Path::new("/tmp/teumi-spec-0123"), &files, false);
        let pq = text
            .find("src/pqueue.ts (partner's edit; rules: order, fifo)")
            .expect("partner file listed");
        let dates = text
            .find("src/dates.ts (rules: must)")
            .expect("lead file listed");
        assert!(pq < dates, "{text}");
    }

    #[tokio::test]
    async fn a_run_that_cites_no_spec_gets_no_spec_check() {
        let i = spec_independent(
            vec![write_call(), reply("done")],
            crate::SpecChecks::Auto,
            |_| {},
        );
        i.h.engine.run_task("rename x to y").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
        assert_eq!(spec_check_requests(&i), 0);
    }

    #[tokio::test]
    async fn a_contract_heavy_changed_file_makes_the_run_spec_driven() {
        let diff = file_diff("src/a.rs", 5);
        let i = independent(
            spec_script(),
            |c| {
                c.review_independent = false;
                c.self_check_on_finish = false;
                c.spec_checks = crate::SpecChecks::Auto;
            },
            Some(&diff),
        );
        std::fs::create_dir_all(i.dir.path().join("src")).unwrap();
        std::fs::write(
            i.dir.path().join("src/a.rs"),
            "//! Items must stay ordered; ties are FIFO and the queue never exceeds its limit.\n\nfn f() {}\n",
        )
        .unwrap();
        i.h.engine.run_task("add a queue").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 4);
    }

    #[tokio::test]
    async fn delegated_edits_to_a_contract_heavy_file_get_the_spec_check() {
        // The lead ran no file-changing tool itself: a delegate call changed
        // a contract-heavy file (the diff grows across the call).
        let after: &'static str = Box::leak(file_diff("src/pqueue.ts", 5).into_boxed_str());
        let i = independent(
            vec![
                delegate_call(),
                reply("done"),
                bash_call("node /tmp/teumi-spec-x/spec_checks.mjs"),
                reply("spec checks: 2 rules, all pass"),
            ],
            |c| {
                c.review_independent = false;
                c.self_check_on_finish = false;
                c.spec_checks = crate::SpecChecks::Auto;
                let calls = std::sync::atomic::AtomicUsize::new(0);
                c.review_diff_source = Some(Arc::new(move || {
                    let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(if n == 0 {
                        String::new()
                    } else {
                        after.to_string()
                    })
                }) as Arc<ReviewDiffSource>);
            },
            None,
        );
        std::fs::create_dir_all(i.dir.path().join("src")).unwrap();
        std::fs::write(
            i.dir.path().join("src/pqueue.ts"),
            "// Values with equal priority must come out in the order they were pushed (FIFO).\n\nexport {};\n",
        )
        .unwrap();
        i.h.engine.run_task("fix the queue").await.unwrap();
        assert!(
            spec_check_requests(&i) >= 1,
            "the spec check ran for delegated edits"
        );
        let asked =
            i.h.mock
                .requests()
                .iter()
                .flat_map(|r| r.messages.clone())
                .find(|m| m.role == Role::User && m.content.starts_with("Spec check:"))
                .map(|m| m.content)
                .unwrap();
        assert!(asked.contains("src/pqueue.ts (partner's edit;"), "{asked}");
    }

    #[tokio::test]
    async fn a_delegate_that_changes_nothing_on_a_dirty_tree_gets_no_spec_check() {
        // The tree already has an uncommitted contract-heavy file; the
        // delegate call leaves the diff as it was.
        let dirty: &'static str = Box::leak(file_diff("src/pqueue.ts", 5).into_boxed_str());
        let i = independent(
            vec![delegate_call(), reply("done")],
            |c| {
                c.review_independent = false;
                c.self_check_on_finish = false;
                c.spec_checks = crate::SpecChecks::Auto;
                c.review_diff_source =
                    Some(Arc::new(move || Some(dirty.to_string())) as Arc<ReviewDiffSource>);
            },
            None,
        );
        std::fs::create_dir_all(i.dir.path().join("src")).unwrap();
        std::fs::write(
            i.dir.path().join("src/pqueue.ts"),
            "// Values with equal priority must come out in push order (FIFO).\n",
        )
        .unwrap();
        i.h.engine.run_task("look at the queue").await.unwrap();
        assert_eq!(spec_check_requests(&i), 0);
    }

    #[tokio::test]
    async fn uncommitted_changes_from_before_the_run_do_not_trigger_the_spec_check() {
        // A dirty tree with a contract-heavy file, but this run changed
        // nothing (no tool of its own, no delegate call): no extra turn.
        let diff = file_diff("src/pqueue.ts", 5);
        let i = independent(
            vec![reply("it is a min-priority queue")],
            |c| {
                c.review_independent = false;
                c.self_check_on_finish = false;
                c.spec_checks = crate::SpecChecks::Auto;
            },
            Some(&diff),
        );
        std::fs::create_dir_all(i.dir.path().join("src")).unwrap();
        std::fs::write(
            i.dir.path().join("src/pqueue.ts"),
            "// Values with equal priority must come out in the order they were pushed (FIFO).\n",
        )
        .unwrap();
        i.h.engine
            .run_task("what does the queue do?")
            .await
            .unwrap();
        assert_eq!(spec_check_requests(&i), 0);
        assert_eq!(i.h.mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn spec_checks_off_never_runs() {
        let i = spec_independent(
            vec![write_call(), reply("done")],
            crate::SpecChecks::Off,
            |_| {},
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn an_independent_review_replaces_the_spec_check_in_auto() {
        let i = spec_independent(
            vec![write_call(), reply("done"), reply("VERDICT: PASS\nnone")],
            crate::SpecChecks::Auto,
            |c| c.review_independent = true,
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 3, "main, main, review");
        assert_eq!(spec_check_requests(&i), 0);
    }

    #[tokio::test]
    async fn an_opened_review_gate_replaces_the_spec_check_in_auto() {
        let i = spec_independent(
            vec![write_call(), reply("done"), reply("VERDICT: PASS\nnone")],
            crate::SpecChecks::Auto,
            |c| c.review_gate = Some(crate::ReviewGate::Spec),
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(spec_check_requests(&i), 0);
        assert_eq!(i.h.mock.requests().len(), 3);
    }

    #[tokio::test]
    async fn always_runs_the_spec_check_even_with_a_reviewer() {
        let mut script = spec_script();
        script.push(reply("VERDICT: PASS\nnone"));
        let i = spec_independent(script, crate::SpecChecks::Always, |c| {
            c.review_independent = true
        });
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 5);
        assert_eq!(
            spec_check_requests(&i),
            2,
            "the review runs in a fresh context"
        );
    }

    /// Long work ends when the model is done, not after 40 turns or 2 million
    /// tokens as it once did.
    #[tokio::test]
    async fn a_long_run_goes_on_until_the_model_is_done() {
        let step = || TurnResponse {
            usage: Usage {
                input_tokens: 100_000,
                output_tokens: 1_000,
                ..Usage::default()
            },
            ..write_call()
        };
        let mut script: Vec<TurnResponse> = std::iter::repeat_with(step).take(120).collect();
        script.push(reply("all done"));
        let h = harness(script, None, None);
        let summary = h.engine.run_task("a long job").await.unwrap();
        assert_eq!(summary.answer, "all done");
        assert_eq!(h.mock.requests().len(), 121);
    }

    #[tokio::test]
    async fn the_spec_check_respects_the_turn_cap() {
        let i = spec_independent(
            vec![write_call(), reply("done")],
            crate::SpecChecks::Auto,
            |c| c.max_turns = 3,
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2, "no headroom for the check");
    }

    #[tokio::test]
    async fn the_spec_check_respects_the_token_budget() {
        let i = spec_independent(
            vec![
                write_call(),
                reply_with_usage(
                    "done",
                    Usage {
                        input_tokens: 950,
                        output_tokens: 0,
                        ..Usage::default()
                    },
                ),
            ],
            crate::SpecChecks::Auto,
            |c| c.max_total_tokens = 1000,
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn the_spec_check_runs_once_and_leaves_no_scratch_dir() {
        let mut script = spec_script();
        script.push(reply("unused"));
        let i = spec_independent(script, crate::SpecChecks::Auto, |_| {});
        let summary = i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 4, "max one round");
        let dir = Engine::spec_scratch_dir(summary.session_id);
        assert!(!dir.exists());
        assert!(!dir.starts_with(i.dir.path()), "outside the workspace");
    }

    #[test]
    fn scratch_calls_do_not_count_as_workspace_changes() {
        let engine = independent(Vec::new(), |_| {}, None).h.engine;
        let mut state = RunLoopState::new(Vec::new(), 1000);
        let call = |name: &str, args: serde_json::Value| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: args,
        };
        let bash = call("bash", serde_json::json!({"command": "python3 s.py"}));
        let quiet = ToolOutcome::ok("ok");
        let changed = ToolOutcome::ok("ok\nfiles changed by this command:\n  M src/a.py");
        // Outside the spec-check turn nothing is excused.
        assert!(!engine.spec_scratch_only(&state, &bash, &quiet));
        state.spec_check_open = true;
        assert!(engine.spec_scratch_only(&state, &bash, &quiet));
        assert!(!engine.spec_scratch_only(&state, &bash, &changed));
        let scratch = std::env::temp_dir().join("teumi-spec-1/s.py");
        let in_scratch = call("write", serde_json::json!({"path": scratch}));
        assert!(engine.spec_scratch_only(&state, &in_scratch, &quiet));
        let in_repo = call("edit", serde_json::json!({"path": "src/a.py"}));
        assert!(!engine.spec_scratch_only(&state, &in_repo, &quiet));
    }

    const DIFF_A: &str = "diff --git a/src/a.rs b/src/a.rs\n+let lead_line = 1;\n";
    const DIFF_B: &str = "diff --git a/src/b.rs b/src/b.rs\n+let partner_line = 2;\n";

    fn delegate_call() -> TurnResponse {
        TurnResponse {
            tool_calls: vec![ToolCall {
                id: "d1".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({"task": "edit b"}),
            }],
            stop_reason: StopReason::ToolUse,
            ..reply("")
        }
    }

    /// Delegated mode; the diff source shows `before` until `changes_after`
    /// calls have been made, then `after`.
    fn delegated_mode(before: &'static str, after: &'static str) -> impl FnOnce(&mut EngineConfig) {
        move |c: &mut EngineConfig| {
            c.review_independent = false;
            c.review_gate = Some(crate::ReviewGate::Delegated);
            let calls = std::sync::atomic::AtomicUsize::new(0);
            c.review_diff_source = Some(Arc::new(move || {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(if n == 0 { before } else { after }.to_string())
            }) as Arc<ReviewDiffSource>);
        }
    }

    fn is_independent_review(req: &Arc<TurnRequest>) -> bool {
        req.system
            .starts_with(crate::review::INDEPENDENT_REVIEWER_SYSTEM)
    }

    #[tokio::test]
    async fn delegated_mode_reviews_only_the_files_the_delegate_changed() {
        let both: &'static str = Box::leak(format!("{DIFF_A}{DIFF_B}").into_boxed_str());
        let i = independent(
            vec![
                delegate_call(),
                reply("done"),
                reply("VERDICT: PASS\nno findings"),
            ],
            delegated_mode(DIFF_A, both),
            None,
        );
        let summary = i.h.engine.run_task("migrate b").await.unwrap();
        let requests = i.h.mock.requests();
        assert_eq!(requests.len(), 3, "main, main, one scoped review");
        let review = requests.last().unwrap();
        assert!(is_independent_review(review));
        let prompt = &review.messages[0].content;
        assert!(
            prompt.starts_with("SCOPE:") && prompt.contains("src/b.rs"),
            "{prompt}"
        );
        assert!(prompt.contains("partner_line"), "{prompt}");
        assert!(
            !prompt.contains("lead_line"),
            "the lead's own file is out of scope"
        );
        assert_eq!(reviews(&i.h, summary.session_id).await.len(), 1);
    }

    #[tokio::test]
    async fn delegated_mode_skips_a_run_that_did_not_delegate() {
        let i = independent(
            vec![write_call(), reply("done")],
            delegated_mode(DIFF_A, DIFF_A),
            None,
        );
        i.h.engine.run_task("add a").await.unwrap();
        assert!(
            !i.h.mock.requests().iter().any(is_independent_review),
            "a lead-only run gets no independent review"
        );
    }

    #[tokio::test]
    async fn delegated_mode_skips_a_delegate_that_changed_nothing() {
        let i = independent(
            vec![delegate_call(), reply("done")],
            delegated_mode(DIFF_A, DIFF_A),
            None,
        );
        i.h.engine.run_task("look around").await.unwrap();
        assert!(!i.h.mock.requests().iter().any(is_independent_review));
    }

    #[tokio::test]
    async fn delegated_review_uses_a_smaller_budget_and_a_turn_cap_of_eight() {
        let both: &'static str = Box::leak(format!("{DIFF_A}{DIFF_B}").into_boxed_str());
        // A full review gets the whole remaining budget; the scoped one is
        // capped, and a nearly-spent budget skips it the same way.
        let i = independent(
            vec![delegate_call(), reply("done")],
            |c| {
                delegated_mode(DIFF_A, both)(c);
                c.max_total_tokens = 5_000;
            },
            None,
        );
        let summary = i.h.engine.run_task("migrate b").await.unwrap();
        assert!(!i.h.mock.requests().iter().any(is_independent_review));
        assert_eq!(
            reviews(&i.h, summary.session_id).await[0].0,
            ReviewVerdict::Skipped
        );
        assert_eq!(super::DELEGATED_REVIEW_MAX_TOKENS, 60_000);
        assert_eq!(super::DELEGATED_REVIEW_MAX_TURNS, 8);
    }

    // ---- Gate modes: spec, auto, and the tiny-change skip -------------------

    fn file_diff(path: &str, lines: usize) -> String {
        let body: String = (0..lines).map(|i| format!("+let v{i} = {i};\n")).collect();
        format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n{body}")
    }

    fn gated(gate: crate::ReviewGate) -> impl FnOnce(&mut EngineConfig) {
        move |c: &mut EngineConfig| {
            c.review_independent = false;
            c.review_gate = Some(gate);
        }
    }

    fn review_runs(i: &Independent) -> bool {
        i.h.mock.requests().iter().any(is_independent_review)
    }

    #[tokio::test]
    async fn spec_mode_runs_when_the_task_cites_a_spec() {
        let diff = file_diff("src/a.rs", 5);
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                reply("VERDICT: PASS\nno findings"),
            ],
            gated(crate::ReviewGate::Spec),
            Some(&diff),
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert!(review_runs(&i));
    }

    #[tokio::test]
    async fn spec_mode_runs_when_a_changed_files_doc_comment_states_rules() {
        let diff = file_diff("src/a.rs", 5);
        let i = independent(
            vec![write_call(), reply("done"), reply("VERDICT: PASS")],
            gated(crate::ReviewGate::Spec),
            Some(&diff),
        );
        std::fs::create_dir_all(i.dir.path().join("src")).unwrap();
        std::fs::write(
            i.dir.path().join("src/a.rs"),
            "//! Queue. Contract: ties keep insertion order; it must never panic.\n\nfn f() {}\n",
        )
        .unwrap();
        i.h.engine.run_task("add x").await.unwrap();
        assert!(review_runs(&i));
    }

    #[tokio::test]
    async fn spec_mode_stays_quiet_for_a_plain_task_and_plain_files() {
        let diff = file_diff("src/a.rs", 5);
        let i = independent(
            vec![write_call(), reply("done")],
            gated(crate::ReviewGate::Spec),
            Some(&diff),
        );
        std::fs::create_dir_all(i.dir.path().join("src")).unwrap();
        std::fs::write(i.dir.path().join("src/a.rs"), "fn f() {}\n").unwrap();
        i.h.engine.run_task("rename x to y").await.unwrap();
        assert!(!review_runs(&i));
    }

    #[tokio::test]
    async fn auto_mode_opens_on_a_wide_diff_and_respects_min_files() {
        let wide: String = (0..5)
            .map(|n| file_diff(&format!("src/f{n}.rs"), 4))
            .collect();
        let run = |min_files: usize| {
            let wide = wide.clone();
            async move {
                let i = independent(
                    vec![write_call(), reply("done"), reply("VERDICT: PASS")],
                    move |c| {
                        gated(crate::ReviewGate::Auto)(c);
                        c.review_min_files = min_files;
                    },
                    Some(&wide),
                );
                i.h.engine.run_task("tidy up").await.unwrap();
                review_runs(&i)
            }
        };
        assert!(run(4).await, "5 files is more than 4");
        assert!(!run(5).await, "5 files is not more than 5");
    }

    #[tokio::test]
    async fn auto_mode_opens_on_delegated_work_with_the_scoped_diff() {
        let both: &'static str = Box::leak(format!("{DIFF_A}{DIFF_B}").into_boxed_str());
        let i = independent(
            vec![delegate_call(), reply("done"), reply("VERDICT: PASS")],
            |c| {
                delegated_mode(DIFF_A, both)(c);
                c.review_gate = Some(crate::ReviewGate::Auto);
            },
            None,
        );
        i.h.engine.run_task("migrate b").await.unwrap();
        let requests = i.h.mock.requests();
        let review = requests.last().unwrap();
        assert!(is_independent_review(review));
        assert!(review.messages[0].content.starts_with("SCOPE:"));
    }

    #[tokio::test]
    async fn auto_mode_stays_quiet_for_a_small_plain_change() {
        let diff = file_diff("src/a.rs", 5);
        let i = independent(
            vec![write_call(), reply("done")],
            gated(crate::ReviewGate::Auto),
            Some(&diff),
        );
        i.h.engine.run_task("rename x to y").await.unwrap();
        assert!(!review_runs(&i));
    }

    #[tokio::test]
    async fn a_tiny_verified_change_skips_the_gated_review() {
        let tiny = file_diff("src/a.rs", 2);
        let script = || {
            vec![
                write_call(),
                bash_call("cargo test"),
                reply("done"),
                reply("VERDICT: PASS"),
            ]
        };
        let i = independent(script(), gated(crate::ReviewGate::Spec), Some(&tiny));
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert!(!review_runs(&i), "2 changed lines and the tests passed");

        // A bigger limit changes nothing; a smaller one lets the review run.
        let i = independent(
            script(),
            |c| {
                gated(crate::ReviewGate::Spec)(c);
                c.review_skip_max_lines = 1;
            },
            Some(&tiny),
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert!(review_runs(&i), "2 lines is over a limit of 1");

        // No passing check after the change: the review runs.
        let i = independent(
            vec![write_call(), reply("done"), reply("VERDICT: PASS")],
            gated(crate::ReviewGate::Spec),
            Some(&tiny),
        );
        i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert!(review_runs(&i), "nothing verified the change");
    }

    #[tokio::test]
    async fn the_full_review_is_not_gated() {
        let tiny = file_diff("src/a.rs", 1);
        let i = independent(
            vec![
                write_call(),
                bash_call("cargo test"),
                reply("done"),
                reply("VERDICT: PASS"),
            ],
            |_| {},
            Some(&tiny),
        );
        i.h.engine.run_task("rename x").await.unwrap();
        assert!(review_runs(&i));
    }

    #[tokio::test]
    async fn independent_review_respects_the_token_budget_and_turn_cap() {
        // Budget nearly spent: the review is recorded as skipped, no run.
        let i = independent(
            vec![write_call(), reply("done")],
            |c| c.max_total_tokens = 1_000,
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
        assert_eq!(
            reviews(&i.h, summary.session_id).await[0].0,
            ReviewVerdict::Skipped
        );

        // No turn headroom: no review at all.
        let i = independent(
            vec![write_call(), reply("done")],
            |c| c.max_turns = 2,
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
        assert!(reviews(&i.h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn reviewer_bash_runs_tests_but_refuses_writes() {
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                bash_call("echo pwned > f.txt"),
                bash_call("cargo test"),
                reply("VERDICT: PASS"),
            ],
            |_| {},
            Some(DIFF),
        );
        i.h.engine.run_task("add x").await.unwrap();
        let ran = i.bash_calls.lock().unwrap().clone();
        assert_eq!(ran.len(), 1, "only the test command reached bash: {ran:?}");
        assert!(ran[0].contains("cargo test"));
        let requests = i.h.mock.requests();
        let last = requests.last().unwrap();
        assert!(
            last.messages
                .iter()
                .any(|m| m.content.contains("refused in review")),
            "the reviewer is told why the write was refused"
        );
    }
}

#[cfg(test)]
mod delegation_policy_tests {
    //! `[pair] policy = "auto"`: one steer when a turn's tool output shows
    //! enough independent units; silent otherwise.
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, DelegationPolicy, EngineConfig, SessionStore, Tool,
        ToolRegistry,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;

    struct Fixed {
        name: &'static str,
        output: String,
    }

    #[async_trait]
    impl Tool for Fixed {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _a: serde_json::Value, _c: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok(self.output.clone()))
        }
    }

    fn failing(n: usize) -> String {
        (0..n)
            .map(|i| format!("test mod{i}::case ... FAILED\n"))
            .collect()
    }

    fn call(name: &str, args: serde_json::Value) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("{name}-{}", uuid::Uuid::new_v4()),
                name: name.into(),
                arguments: args,
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn done() -> TurnResponse {
        TurnResponse {
            text: "done".into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    fn test_run() -> TurnResponse {
        call("bash", serde_json::json!({"command": "cargo test"}))
    }

    async fn run(
        script: Vec<TurnResponse>,
        units: usize,
        policy: Option<DelegationPolicy>,
        with_delegate: bool,
    ) -> Vec<Arc<crate::TurnRequest>> {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Fixed {
            name: "bash",
            output: failing(units),
        }));
        if with_delegate {
            registry.register(Arc::new(Fixed {
                name: "delegate",
                output: "partner done".into(),
            }));
        }
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()) as Arc<dyn SessionStore>,
            config: EngineConfig {
                approvals: ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..ApprovalPolicy::default()
                },
                delegation_policy: policy,
                ..EngineConfig::default()
            },
        };
        engine.run_task("fix the tests").await.unwrap();
        mock.requests()
    }

    fn policy(min_units: usize) -> Option<DelegationPolicy> {
        Some(DelegationPolicy {
            min_units,
            agent: "partner".into(),
        })
    }

    fn hints(request: &crate::TurnRequest) -> usize {
        request
            .messages
            .iter()
            .filter(|m| m.role == Role::User && m.content.contains("Delegation hint"))
            .count()
    }

    #[tokio::test]
    async fn enough_failing_modules_steer_the_lead_exactly_once() {
        let requests = run(
            vec![test_run(), test_run(), test_run(), done()],
            7,
            policy(6),
            true,
        )
        .await;
        assert_eq!(requests.len(), 4);
        assert_eq!(hints(&requests[0]), 0, "nothing to measure before turn one");
        assert_eq!(hints(&requests[1]), 1, "the steer follows the first turn");
        assert_eq!(hints(&requests[3]), 1, "and is not repeated");
        let text = requests[1]
            .messages
            .iter()
            .find(|m| m.content.contains("Delegation hint"))
            .unwrap();
        assert!(text.content.contains("7 failing test files or modules"));
        assert!(text.content.contains("review the partner's diffs"));
    }

    #[tokio::test]
    async fn the_steer_flags_failing_files_that_carry_contracts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pq.rs"),
            "//! Queue. Equal priorities must come out in insertion order (FIFO ties).\n\nfn f() {}\n",
        )
        .unwrap();
        let hits: String = (0..7)
            .map(|i| {
                format!(
                    "FAILED {}::t\n",
                    if i == 0 {
                        "pq.rs".into()
                    } else {
                        format!("m{i}.rs")
                    }
                )
            })
            .collect();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Fixed {
            name: "bash",
            output: hits,
        }));
        registry.register(Arc::new(Fixed {
            name: "delegate",
            output: "x".into(),
        }));
        let mock = Arc::new(MockProvider::with_script(vec![test_run(), done()]));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()) as Arc<dyn SessionStore>,
            config: EngineConfig {
                working_dir: dir.path().to_path_buf(),
                approvals: ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..ApprovalPolicy::default()
                },
                delegation_policy: policy(6),
                ..EngineConfig::default()
            },
        };
        engine.run_task("rename old").await.unwrap();
        let requests = mock.requests();
        let steer = requests[1]
            .messages
            .iter()
            .find(|m| m.content.contains("Delegation hint"))
            .expect("steer");
        assert!(
            steer.content.contains("Contract-heavy here: pq.rs (rules:"),
            "{}",
            steer.content
        );
    }

    #[tokio::test]
    async fn search_spread_alone_never_steers_toward_delegation() {
        // 40 files hit by one grep: no `Delegation hint`, but ONE
        // do-it-in-one-pass hint.
        let hits: String = (0..40).map(|i| format!("src/f{i}.rs:1: old()\n")).collect();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Fixed {
            name: "grep",
            output: hits,
        }));
        registry.register(Arc::new(Fixed {
            name: "delegate",
            output: "x".into(),
        }));
        let mock = Arc::new(MockProvider::with_script(vec![
            call("grep", serde_json::json!({"pattern": "old"})),
            call("grep", serde_json::json!({"pattern": "old"})),
            done(),
        ]));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()) as Arc<dyn SessionStore>,
            config: EngineConfig {
                approvals: ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..ApprovalPolicy::default()
                },
                delegation_policy: policy(6),
                ..EngineConfig::default()
            },
        };
        engine.run_task("port old() to new()").await.unwrap();
        let requests = mock.requests();
        let last = requests.last().unwrap();
        assert_eq!(hints(last), 0, "no delegation steer");
        let one_pass = last
            .messages
            .iter()
            .filter(|m| m.role == Role::User && m.content.contains("do it in one pass"))
            .count();
        assert_eq!(one_pass, 1, "one one-pass hint, sent once");
    }

    #[tokio::test]
    async fn too_few_units_send_no_steer() {
        let requests = run(vec![test_run(), done()], 5, policy(6), true).await;
        assert_eq!(hints(&requests[1]), 0);
    }

    #[tokio::test]
    async fn policy_off_and_non_pair_runs_send_no_steer() {
        let off = run(vec![test_run(), done()], 9, None, true).await;
        assert_eq!(hints(&off[1]), 0, "policy off");
        let no_pair = run(vec![test_run(), done()], 9, policy(6), false).await;
        assert_eq!(hints(&no_pair[1]), 0, "no delegate tool means no pair mode");
    }

    #[tokio::test]
    async fn a_lead_that_already_delegated_is_left_alone() {
        let requests = run(
            vec![
                call("delegate", serde_json::json!({"task": "x"})),
                test_run(),
                done(),
            ],
            9,
            policy(6),
            true,
        )
        .await;
        assert_eq!(hints(requests.last().unwrap()), 0);
    }
}

#[cfg(test)]
mod context_tests {
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        CompactionPolicy, Engine, EngineConfig, ModelProvider, Result, Role, SessionEvent,
        SessionStore, StopReason, Tool, ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec,
        TurnResponse, Usage,
    };
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    const TASK: &str = "Review the login module end to end and list the auth edge cases.";
    const SUMMARY: &str = "TASK: review login module. DECISIONS: none. EDITS: none. \
OPEN ITEMS: write the fix.";

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo_tool".into(),
                description: "Echoes a short confirmation.".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("echo ok"))
        }
    }

    fn config() -> EngineConfig {
        EngineConfig {
            working_dir: PathBuf::from("/nonexistent/teumi-context-test"),
            system: "You are a test agent.".into(),
            compaction: CompactionPolicy {
                // Autocompaction stays out of the way: only the manual
                // command compacts in these tests.
                enabled: false,
                threshold_frac: 0.8,
                min_interval_turns: 2,
                tail_messages: 2,
                summary_max_bytes: 2048,
                bitmap_compaction: false,
            },
            ..EngineConfig::default()
        }
    }

    fn engine(provider: Arc<MockProvider>, store: Arc<InMemoryStore>) -> Engine {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), provider);
        Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store,
            config: config(),
        }
    }

    fn tool_call(id: &str, text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "echo_tool".into(),
                arguments: json!({}),
            }],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn text_reply(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: vec![],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    /// Three tool-call turns with a long chatty middle turn, then a final
    /// answer: the history a manual compaction has real work to do on.
    fn long_run_script() -> Vec<TurnResponse> {
        let long = "chatty analysis of the login module. ".repeat(200);
        vec![
            tool_call("call_1", ""),
            tool_call("call_2", &long),
            tool_call("call_3", "short note"),
            text_reply("finished the sweep"),
        ]
    }

    #[tokio::test]
    async fn compact_session_on_long_history_writes_one_compaction_and_resume_starts_from_summary()
    {
        let mut script = long_run_script();
        // The summarizer call comes next, then the resumed run's answer.
        script.push(text_reply(SUMMARY));
        script.push(text_reply("resumed answer"));
        let provider = Arc::new(MockProvider::with_script(script));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));

        let summary = engine.run_task(TASK).await.unwrap();
        let id = summary.session_id;

        let outcome = engine.compact_session(id, None).await.unwrap();
        assert!(outcome.compacted, "long history compacts: {outcome:?}");
        assert!(
            outcome.tokens_after < outcome.tokens_before,
            "compaction shrinks the context: {outcome:?}"
        );
        assert!(outcome.note.starts_with("compacted:"), "{}", outcome.note);
        assert_eq!(outcome.usage.input_tokens, 10, "summarizer usage returned");

        let events = store.load(id).await.unwrap();
        let compactions: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Compaction { summary, .. } => Some(summary),
                _ => None,
            })
            .collect();
        assert_eq!(compactions.len(), 1, "exactly one Compaction event");
        assert_eq!(compactions[0], SUMMARY);

        let resumed = engine.run_task_resuming(id, "keep going").await.unwrap();
        assert_eq!(resumed.answer, "resumed answer");

        let requests = provider.requests();
        assert_eq!(requests.len(), 6, "4 run turns + summarizer + resumed turn");
        let messages = &requests[5].messages;
        assert_eq!(
            messages[0].content,
            format!(
                "Conversation compacted; summary of earlier work:\n{SUMMARY}{}",
                crate::compact::user_words(&events[..1])
            ),
            "resume starts from the compact state"
        );
        assert!(messages[0].content.contains(TASK), "and the task's words");
        assert!(
            !messages
                .iter()
                .any(|m| m.content.contains("chatty analysis")),
            "the summarized middle turn is not replayed"
        );
        let last = messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert_eq!(last.content, "keep going");
    }

    /// Compacted again and again, a session keeps what the user wrote.
    #[tokio::test]
    async fn the_users_words_outlive_every_compaction() {
        let mut script = long_run_script();
        script.push(text_reply(SUMMARY));
        script.extend(long_run_script());
        script.push(text_reply("TASK: something else. OPEN ITEMS: none"));
        script.push(text_reply("resumed answer"));
        let provider = Arc::new(MockProvider::with_script(script));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));
        let id = engine.run_task(TASK).await.unwrap().session_id;
        for turn in ["leave the tokens out", "go on"] {
            let done = engine.compact_session(id, None).await.unwrap();
            assert!(done.compacted, "{done:?}");
            engine.run_task_resuming(id, turn).await.unwrap();
        }
        let requests = provider.requests();
        let state = &requests.last().unwrap().messages[0].content;
        assert!(state.contains("TASK: something else"), "{state}");
        let words = format!("<user_messages>\n{TASK}\n---\nleave the tokens out\n</");
        assert!(state.contains(&words), "{state}");
        assert_eq!(state.matches(TASK).count(), 1);
    }

    #[tokio::test]
    async fn compact_session_on_short_history_is_a_noop() {
        let provider = Arc::new(MockProvider::with_script(vec![text_reply("hi")]));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));

        let summary = engine.run_task(TASK).await.unwrap();
        let id = summary.session_id;
        let before = store.load(id).await.unwrap().len();

        let outcome = engine.compact_session(id, None).await.unwrap();
        assert!(!outcome.compacted, "two items fit in the kept tail");
        assert_eq!(outcome.tokens_after, outcome.tokens_before);
        assert!(!outcome.note.is_empty());
        assert_eq!(
            store.load(id).await.unwrap().len(),
            before,
            "nothing written"
        );
        assert_eq!(provider.requests().len(), 1, "no summarizer call");
    }

    #[tokio::test]
    async fn context_gauge_grows_with_history_and_drops_after_compaction() {
        let mut script = long_run_script();
        script.push(text_reply(SUMMARY));
        let provider = Arc::new(MockProvider::with_script(script));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));

        let empty_id = store.create_session("empty").await.unwrap().id;
        let empty = engine.context_gauge(empty_id).await.unwrap();
        assert!(empty.used > 0, "system and tool specs always count");
        assert_eq!(
            empty.window, engine.config.max_input_tokens,
            "no model window: the global cap"
        );

        let id = engine.run_task(TASK).await.unwrap().session_id;
        let grown = engine.context_gauge(id).await.unwrap();
        assert!(
            grown.used > empty.used,
            "history grows the gauge: {grown:?} vs {empty:?}"
        );
        assert!(grown.window <= engine.config.max_input_tokens);

        engine.compact_session(id, None).await.unwrap();
        let compacted = engine.context_gauge(id).await.unwrap();
        assert!(
            compacted.used < grown.used,
            "compaction drops the gauge: {compacted:?} vs {grown:?}"
        );
    }
}

/// H3b: `delegate` starts without its own prompt in Ask mode with an
/// approver (the child's gated calls are the prompts), and several delegate
/// calls in one turn run concurrently.
#[cfg(test)]
mod delegate_approval_tests {
    use crate::permissions::RuleEffect;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalAsk, ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, Result,
        StopReason, Tool, ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec, TurnResponse,
        Usage,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Stand-in `delegate` that passes a two-party barrier. Both calls of one
    /// turn reach it only when they run concurrently; sequential dispatch
    /// makes the first wait time out and report `sequential`.
    struct BarrierDelegate {
        barrier: Arc<tokio::sync::Barrier>,
        met: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for BarrierDelegate {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "delegate".into(),
                description: "barrier stand-in".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            let timed =
                tokio::time::timeout(std::time::Duration::from_secs(2), self.barrier.wait()).await;
            if timed.is_ok() {
                self.met.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutcome::ok("met"))
            } else {
                Ok(ToolOutcome::err("sequential"))
            }
        }
    }

    fn engine_with(
        config: EngineConfig,
        tools: Vec<Arc<dyn Tool>>,
        script: MockProvider,
    ) -> Engine {
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), Arc::new(script));
        Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                ..config
            },
        }
    }

    fn asking_config(mode: ApprovalMode, approver: bool) -> EngineConfig {
        let counting: Arc<crate::Approver> = Arc::new(|_ask: &ApprovalAsk<'_>| true);
        EngineConfig {
            approvals: ApprovalPolicy {
                mode,
                ..ApprovalPolicy::default()
            },
            approver: approver.then_some(counting),
            ..EngineConfig::default()
        }
    }

    fn tag(admission: super::Admission) -> String {
        match admission {
            super::Admission::Run => "run".into(),
            super::Admission::Ask => "ask".into(),
            super::Admission::Refused(message) => format!("refused: {message}"),
        }
    }

    fn admission_tag(engine: &Engine, name: &str) -> String {
        tag(engine.admission(name))
    }

    #[test]
    fn delegate_starts_without_a_prompt_only_in_ask_mode_with_an_approver() {
        let script = || MockProvider::new();
        let ask_with = engine_with(asking_config(ApprovalMode::Ask, true), vec![], script());
        assert_eq!(admission_tag(&ask_with, "delegate"), "run");

        // Non-interactive Ask (no approver) keeps the old gate.
        let ask_without = engine_with(asking_config(ApprovalMode::Ask, false), vec![], script());
        assert!(admission_tag(&ask_without, "delegate").starts_with("refused"));

        // Deny mode stays the ceiling.
        let deny = engine_with(asking_config(ApprovalMode::Deny, true), vec![], script());
        assert!(admission_tag(&deny, "delegate").starts_with("refused"));

        // An ask rule still prompts for delegate; a deny entry still refuses.
        let mut ruled = asking_config(ApprovalMode::Ask, true);
        ruled.approvals.rules =
            crate::permissions::RuleSet::new(vec![crate::permissions::Rule::parse(
                RuleEffect::Ask,
                "delegate",
            )
            .unwrap()]);
        let ruled = engine_with(ruled, vec![], script());
        // Rules are evaluated per call (admission_for_call), not by admission().
        let verdict = ruled.admission_for_call(
            crate::SessionId::new_v4(),
            "delegate",
            &serde_json::json!({}),
        );
        assert_eq!(tag(verdict), "ask");

        let mut denied = asking_config(ApprovalMode::Ask, true);
        denied.approvals.deny = vec!["delegate".into()];
        let denied = engine_with(denied, vec![], script());
        assert!(admission_tag(&denied, "delegate").starts_with("refused"));
    }

    #[tokio::test]
    async fn two_delegates_in_one_turn_run_concurrently_under_ask_with_an_approver() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let met = Arc::new(AtomicUsize::new(0));
        let tool = Arc::new(BarrierDelegate {
            barrier,
            met: Arc::clone(&met),
        });
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "delegate".into(),
            arguments: serde_json::json!({"task": id}),
        };
        let fan_out = TurnResponse {
            text: String::new(),
            tool_calls: vec![call("d1"), call("d2")],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &ApprovalAsk<'_>| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        });
        let mut config = asking_config(ApprovalMode::Ask, true);
        config.approver = Some(approver);
        let engine = engine_with(
            config,
            vec![tool as Arc<dyn Tool>],
            MockProvider::new()
                .then_response(fan_out)
                .then_text("both started"),
        );
        let summary = engine.run_task("fan out").await.unwrap();
        assert_eq!(summary.answer, "both started");
        assert_eq!(
            met.load(Ordering::SeqCst),
            2,
            "both delegate calls reached the barrier (concurrent dispatch)"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "starting a delegate asks nobody; its children do"
        );
    }
}

#[cfg(test)]
mod model_role_tests {
    //! H7c model roles against the scripted mock. Every provider call goes to
    //! one recording mock, so each request's `model` shows which role or
    //! route answered the turn.
    use super::*;
    use crate::subagent::ForcedSelector;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, CompactionPolicy, EngineConfig, ModelRoles, ReviewDiffSource,
        ReviewerConfig, Tool, ToolRegistry,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;

    /// A file-mutating tool (so the reviewer pass has something to review).
    struct RoleWriteTool;

    #[async_trait]
    impl Tool for RoleWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "test write".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("wrote"))
        }
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n+let x = 1;\n";

    fn text(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    fn write_turn(id: &str, text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "write".into(),
                arguments: serde_json::json!({}),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    /// Engine on the mock provider ("mock", routed as `mock-model`), with
    /// the default model `mock-default` for provider fallbacks.
    fn role_engine(
        script: Vec<TurnResponse>,
        configure: impl FnOnce(&mut EngineConfig),
    ) -> (Engine, Arc<MockProvider>) {
        let mock = Arc::new(MockProvider::with_script(script));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(RoleWriteTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let mut config = EngineConfig {
            working_dir: std::env::temp_dir(),
            default_provider: "mock".into(),
            default_model: "mock-default".into(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            compaction: CompactionPolicy {
                enabled: false,
                tail_messages: 2,
                ..CompactionPolicy::default()
            },
            ..EngineConfig::default()
        };
        configure(&mut config);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config,
        };
        (engine, mock)
    }

    fn roles(plan: Option<&str>, critic: Option<&str>) -> ModelRoles {
        ModelRoles {
            plan: plan.map(String::from),
            critic: critic.map(String::from),
            ..ModelRoles::default()
        }
    }

    #[tokio::test]
    async fn empty_roles_send_the_router_model_as_before() {
        let (engine, mock) = role_engine(vec![text("answer")], |_| {});
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "no extra calls");
        assert_eq!(requests[0].model, "mock-model");
    }

    #[tokio::test]
    async fn plan_role_applies_only_in_the_plan_phase() {
        let (build, build_mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
        });
        build.run_task("task").await.unwrap();
        assert_eq!(build_mock.requests()[0].model, "mock-model");

        let (plan, plan_mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
            c.phase = Phase::Plan;
        });
        plan.run_task("task").await.unwrap();
        assert_eq!(plan_mock.requests()[0].model, "plan-model");
    }

    #[tokio::test]
    async fn a_pin_beats_the_plan_role() {
        let (mut engine, mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
            c.phase = Phase::Plan;
        });
        engine.selector = Arc::new(ForcedSelector::pin(
            Arc::new(StaticSelector::new("mock-model", "mock")),
            "pinned-model",
            "mock",
        ));
        engine.run_task("task").await.unwrap();
        assert_eq!(mock.requests()[0].model, "pinned-model");
    }

    #[tokio::test]
    async fn unresolvable_plan_role_falls_back_and_the_run_succeeds() {
        let (mut engine, mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
            c.phase = Phase::Plan;
        });
        // The selector's provider is not registered: the router's own turn
        // rides the default provider, and the role cannot resolve to itself.
        engine.selector = Arc::new(StaticSelector::new("mock-model", "missing"));
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        assert_eq!(mock.requests()[0].model, "mock-default");
    }

    #[tokio::test]
    async fn critic_role_alone_enables_one_review_call_on_its_model() {
        let (engine, mock) = role_engine(
            vec![write_turn("w1", ""), text("done"), text("looks fine")],
            |c| {
                c.roles = roles(None, Some("critic-model"));
                c.review_diff_source =
                    Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
            },
        );
        engine.run_task("task").await.unwrap();
        let requests = mock.requests();
        assert_eq!(requests.len(), 3, "main, main, one reviewer call");
        assert_eq!(requests[2].model, "critic-model");
        assert!(requests[2].tools.is_empty(), "the reviewer is tool-less");
    }

    #[tokio::test]
    async fn explicit_reviewer_model_wins_over_the_critic_role() {
        let (engine, mock) = role_engine(
            vec![write_turn("w1", ""), text("done"), text("looks fine")],
            |c| {
                c.reviewer = Some(ReviewerConfig {
                    model: "rev-model".into(),
                    max_rounds: 1,
                });
                c.roles = roles(None, Some("critic-model"));
                c.review_diff_source =
                    Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
            },
        );
        engine.run_task("task").await.unwrap();
        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].model, "rev-model");
    }

    #[tokio::test]
    async fn unresolvable_critic_role_means_no_review() {
        let (mut engine, mock) = role_engine(vec![write_turn("w1", ""), text("done")], |c| {
            c.roles = roles(None, Some("critic-model"));
            c.review_diff_source =
                Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
        });
        engine.selector = Arc::new(StaticSelector::new("mock-model", "missing"));
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "done");
        assert_eq!(mock.requests().len(), 2, "no reviewer call");
    }

    #[tokio::test]
    async fn subagent_role_reaches_delegate_but_not_explore() {
        let (engine, mock) = role_engine(vec![text("child answer"), text("explore answer")], |c| {
            c.roles = ModelRoles {
                subagent: Some("sub-model".into()),
                ..ModelRoles::default()
            };
        });
        crate::subagent::delegate(&engine, "do a thing", None, None, 50_000, None)
            .await
            .unwrap();
        crate::subagent::explore(Default::default(), &engine, "look around", 50_000)
            .await
            .unwrap();
        let requests = mock.requests();
        assert_eq!(requests[0].model, "sub-model", "delegate child");
        assert_eq!(
            requests[1].model, "mock-model",
            "explore stays on the router"
        );
    }

    #[tokio::test]
    async fn summary_role_drives_the_compaction_summary() {
        let long = "chatty analysis of the login module. ".repeat(200);
        let (engine, mock) = role_engine(
            vec![
                write_turn("w1", &long),
                write_turn("w2", &long),
                write_turn("w3", &long),
                text("final answer"),
                text("summary of earlier work"),
            ],
            |c| {
                c.roles = ModelRoles {
                    summary: Some("summary-model".into()),
                    ..ModelRoles::default()
                };
            },
        );
        let run = engine.run_task("task").await.unwrap();
        let outcome = engine.compact_session(run.session_id, None).await.unwrap();
        assert!(outcome.compacted, "long history compacts: {outcome:?}");
        let requests = mock.requests();
        assert_eq!(requests[0].model, "mock-model", "run turns use the router");
        assert_eq!(
            requests.last().unwrap().model,
            "summary-model",
            "the summarizer uses the summary role"
        );
    }

    /// Two distinct mock providers: `mock` (the router's, serving
    /// `mock-model`) and `other`. Each records only the requests it served.
    /// The lookup maps every `other-*` model id to `other`.
    fn two_provider_engine(
        mock_script: Vec<TurnResponse>,
        other_script: Vec<TurnResponse>,
        configure: impl FnOnce(&mut EngineConfig),
    ) -> (Engine, Arc<MockProvider>, Arc<MockProvider>) {
        let mock = Arc::new(MockProvider::with_script(mock_script));
        let other = Arc::new(MockProvider::with_script(other_script));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(RoleWriteTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        providers.insert("other".into(), Arc::clone(&other) as Arc<dyn ModelProvider>);
        let mut config = EngineConfig {
            working_dir: std::env::temp_dir(),
            default_provider: "mock".into(),
            default_model: "mock-default".into(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            compaction: CompactionPolicy {
                enabled: false,
                tail_messages: 2,
                ..CompactionPolicy::default()
            },
            provider_lookup: Some(Arc::new(|model: &str| {
                model.starts_with("other-").then(|| "other".to_string())
            }) as Arc<crate::ProviderLookup>),
            ..EngineConfig::default()
        };
        configure(&mut config);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config,
        };
        (engine, mock, other)
    }

    #[test]
    fn model_refs_parse_bare_and_explicit_forms() {
        use super::parse_model_ref;
        use super::ModelRef::{Bare, Explicit};
        assert_eq!(
            parse_model_ref("claude-opus-5-5"),
            Ok(Bare("claude-opus-5-5"))
        );
        assert_eq!(
            parse_model_ref("anthropic::claude-opus-5-5"),
            Ok(Explicit {
                provider: "anthropic",
                model: "claude-opus-5-5"
            })
        );
        // Single colons and slashes belong to the model id, not a separator.
        assert_eq!(parse_model_ref("llama3:8b"), Ok(Bare("llama3:8b")));
        assert_eq!(
            parse_model_ref("anthropic/claude-x"),
            Ok(Bare("anthropic/claude-x"))
        );
        assert_eq!(
            parse_model_ref("openai-compat::llama3:8b"),
            Ok(Explicit {
                provider: "openai-compat",
                model: "llama3:8b"
            })
        );
        assert_eq!(
            parse_model_ref("openai-compat::anthropic/claude-x"),
            Ok(Explicit {
                provider: "openai-compat",
                model: "anthropic/claude-x"
            })
        );
        // Empty parts are rejected, never guessed.
        assert!(parse_model_ref("").is_err());
        assert!(parse_model_ref("::model").is_err());
        assert!(parse_model_ref("provider::").is_err());
        assert!(parse_model_ref("::").is_err());
    }

    #[tokio::test]
    async fn lookup_sends_the_plan_role_to_its_provider() {
        let (engine, mock, other) = two_provider_engine(vec![], vec![text("answer")], |c| {
            c.roles = roles(Some("other-plan"), None);
            c.phase = Phase::Plan;
        });
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        assert!(
            mock.requests().is_empty(),
            "the router's provider is not used"
        );
        let requests = other.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "other-plan");
    }

    #[tokio::test]
    async fn explicit_prefix_beats_the_lookup() {
        let (engine, mock, other) = two_provider_engine(vec![text("answer")], vec![], |c| {
            c.roles = roles(Some("mock::other-plan"), None);
            c.phase = Phase::Plan;
        });
        engine.run_task("task").await.unwrap();
        assert!(other.requests().is_empty(), "the lookup would pick `other`");
        assert_eq!(
            mock.requests()[0].model,
            "other-plan",
            "the prefix is stripped on the wire"
        );
    }

    /// A pick whose provider has no credentials (and no usable default) is
    /// worded for the user: which provider, and `/auth` as the way out, not
    /// the engine's provider map.
    #[test]
    fn an_unconfigured_provider_is_named_with_the_way_out() {
        let (engine, _mock, _other) = two_provider_engine(vec![], vec![], |c| {
            c.default_provider = "nowhere".into();
        });
        let choice = ModelChoice {
            model: "gpt-6-luna".into(),
            provider: "chatgpt".into(),
            reason: "test".into(),
            confident: true,
            context_window: None,
        };
        let err = match engine.resolve_provider(&choice) {
            Ok(_) => panic!("chatgpt is not registered"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("chatgpt is not set up"), "{err}");
        assert!(err.contains("/auth chatgpt"), "{err}");
        assert!(!err.contains("Engine.providers"), "{err}");
    }

    #[tokio::test]
    async fn unregistered_prefix_falls_back_and_the_run_succeeds() {
        let (engine, mock, other) = two_provider_engine(vec![text("answer")], vec![], |c| {
            c.roles = roles(Some("nope::mock-plan"), None);
            c.phase = Phase::Plan;
        });
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        assert!(other.requests().is_empty());
        assert_eq!(mock.requests()[0].model, "mock-plan");
    }

    #[tokio::test]
    async fn without_a_lookup_a_role_stays_on_the_turn_provider() {
        let (engine, mock, other) = two_provider_engine(vec![text("answer")], vec![], |c| {
            c.roles = roles(Some("other-plan"), None);
            c.phase = Phase::Plan;
            c.provider_lookup = None;
        });
        engine.run_task("task").await.unwrap();
        assert!(other.requests().is_empty());
        assert_eq!(mock.requests()[0].model, "other-plan");
    }

    #[tokio::test]
    async fn reviewer_call_follows_the_lookup() {
        let (engine, mock, other) = two_provider_engine(
            vec![write_turn("w1", ""), text("done")],
            vec![text("looks fine")],
            |c| {
                c.reviewer = Some(ReviewerConfig {
                    model: "other-review".into(),
                    max_rounds: 1,
                });
                c.review_diff_source =
                    Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
            },
        );
        engine.run_task("task").await.unwrap();
        assert_eq!(
            mock.requests().len(),
            2,
            "the main turns stay on the router"
        );
        let reviewed = other.requests();
        assert_eq!(reviewed.len(), 1, "one reviewer call");
        assert_eq!(reviewed[0].model, "other-review");
        assert!(reviewed[0].tools.is_empty(), "the reviewer is tool-less");
    }

    #[tokio::test]
    async fn subagent_role_child_runs_on_the_resolved_provider() {
        let (engine, mock, other) = two_provider_engine(vec![], vec![text("child answer")], |c| {
            c.roles = ModelRoles {
                subagent: Some("other-sub".into()),
                ..ModelRoles::default()
            };
        });
        crate::subagent::delegate(&engine, "do a thing", None, None, 50_000, None)
            .await
            .unwrap();
        assert!(
            mock.requests().is_empty(),
            "the child is not routed to the router's provider"
        );
        let requests = other.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "other-sub");
    }
}

#[cfg(test)]
mod user_shell_tests {
    use super::*;
    use crate::permissions::{Rule, RuleEffect, RuleSet};
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalPolicy, EngineConfig, ModelProvider, SandboxPolicy, SessionStore, Tool,
        ToolRegistry,
    };
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stand-in `bash` tool: counts its runs, records the sandbox policy
    /// it was handed, and answers with a fixed output.
    struct FakeBash {
        runs: Arc<AtomicUsize>,
        sandbox_seen: Arc<std::sync::Mutex<Option<SandboxPolicy>>>,
        output: String,
    }

    #[async_trait::async_trait]
    impl Tool for FakeBash {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "fake bash".into(),
                parameters: json!({"type": "object"}),
            }
        }

        async fn execute(&self, _args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            *self.sandbox_seen.lock().unwrap() = Some(ctx.sandbox);
            Ok(ToolOutcome {
                content: self.output.clone(),
                is_error: false,
                usage: None,
                meta: None,
                pictures: Vec::new(),
            })
        }
    }

    struct Fixture {
        engine: Engine,
        store: Arc<InMemoryStore>,
        session: SessionId,
        runs: Arc<AtomicUsize>,
        sandbox_seen: Arc<std::sync::Mutex<Option<SandboxPolicy>>>,
        asked: Arc<AtomicUsize>,
    }

    /// An engine with a fake `bash` tool (unless `with_bash` is false) and
    /// an approver that answers `approve`. The approver counts its calls, so
    /// a test can prove a user-typed command never asks.
    async fn fixture(
        config: EngineConfig,
        output: &str,
        with_bash: bool,
        approve: bool,
    ) -> Fixture {
        let runs = Arc::new(AtomicUsize::new(0));
        let sandbox_seen = Arc::new(std::sync::Mutex::new(None));
        let asked = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        if with_bash {
            registry.register(Arc::new(FakeBash {
                runs: Arc::clone(&runs),
                sandbox_seen: Arc::clone(&sandbox_seen),
                output: output.to_string(),
            }));
        }
        let counter = Arc::clone(&asked);
        let mut config = config;
        config.approver = Some(Arc::new(move |_ask: &crate::ApprovalAsk<'_>| {
            counter.fetch_add(1, Ordering::SeqCst);
            approve
        }));
        let mock = Arc::new(MockProvider::with_script(Vec::new()));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let session = store.create_session("shell").await.unwrap().id;
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Fixture {
            engine,
            store,
            session,
            runs,
            sandbox_seen,
            asked,
        }
    }

    fn approve_all() -> EngineConfig {
        EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        }
    }

    fn with_rules(mode: ApprovalMode, effect: RuleEffect, spec: &str) -> EngineConfig {
        EngineConfig {
            approvals: ApprovalPolicy {
                mode,
                rules: RuleSet::new(vec![Rule::parse(effect, spec).unwrap()]),
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        }
    }

    async fn persisted_shell(f: &Fixture) -> Vec<(String, String, bool, bool)> {
        f.store
            .load(f.session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::UserShell {
                    command,
                    output,
                    is_error,
                    private,
                } => Some((command, output, is_error, private)),
                _ => None,
            })
            .collect()
    }

    async fn persisted_tasks(f: &Fixture) -> Vec<String> {
        f.store
            .load(f.session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Task { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn allowed_command_runs_returns_output_and_persists_it() {
        let mut config = approve_all();
        config.sandbox = SandboxPolicy::Bubblewrap;
        let f = fixture(config, "hello\nexit code: 0", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "  echo hello  ", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert!(!outcome.is_error);
        assert_eq!(outcome.refused_reason, None);
        assert_eq!(outcome.output, "hello\nexit code: 0");
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
        // The same sandbox policy the model's bash calls get.
        assert_eq!(
            *f.sandbox_seen.lock().unwrap(),
            Some(SandboxPolicy::Bubblewrap)
        );
        // Persisted as a shared UserShell event (decision 1).
        assert_eq!(
            persisted_shell(&f).await,
            vec![(
                "echo hello".to_string(),
                "hello\nexit code: 0".to_string(),
                false,
                false
            )]
        );
        assert!(persisted_tasks(&f).await.is_empty());
        assert_eq!(f.asked.load(Ordering::SeqCst), 0, "ApproveAll never asks");
    }

    #[tokio::test]
    async fn private_command_runs_and_persists_as_private() {
        let f = fixture(approve_all(), "secret=1", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "env", true)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
        assert_eq!(
            persisted_shell(&f).await,
            vec![("env".to_string(), "secret=1".to_string(), false, true)]
        );
    }

    #[tokio::test]
    async fn deny_rule_refuses_and_persists_nothing() {
        let f = fixture(
            with_rules(ApprovalMode::ApproveAll, RuleEffect::Deny, "bash(rm -rf*)"),
            "out",
            true,
            true,
        )
        .await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "rm -rf /tmp/x", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert_eq!(
            outcome.refused_reason.as_deref(),
            Some("tool `bash` denied by rule `deny bash(rm -rf*)`")
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn compound_command_hitting_a_deny_rule_in_a_later_segment_is_refused() {
        let f = fixture(
            with_rules(ApprovalMode::ApproveAll, RuleEffect::Deny, "bash(rm -rf*)"),
            "out",
            true,
            true,
        )
        .await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls && rm -rf /tmp/x", false)
            .await
            .unwrap();
        assert!(!outcome.allowed, "{outcome:?}");
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn deny_list_refuses_the_bash_tool() {
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                deny: vec!["bash".into()],
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert_eq!(
            outcome.refused_reason.as_deref(),
            Some("tool `bash` denied by configuration (--deny)")
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn ask_rule_runs_without_asking_the_approver() {
        let f = fixture(
            with_rules(ApprovalMode::Ask, RuleEffect::Ask, "bash(*)"),
            "listing",
            true,
            false,
        )
        .await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(
            f.asked.load(Ordering::SeqCst),
            0,
            "the owner is never prompted"
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn plan_phase_does_not_block_the_owners_command() {
        let mut config = approve_all();
        config.phase = Phase::Plan;
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed, "{outcome:?}");
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn deny_mode_does_not_block_the_owners_command() {
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::Deny,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
        assert_eq!(f.asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ask_mode_runs_the_command_without_a_prompt() {
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let f = fixture(config, "out", true, false).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(f.asked.load(Ordering::SeqCst), 0);
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pre_tool_hook_veto_refuses() {
        let mut config = approve_all();
        config.hooks.pre_tool = Some("exit 1".into());
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert!(
            outcome
                .refused_reason
                .as_deref()
                .unwrap_or_default()
                .contains("blocked by pre_tool hook"),
            "{outcome:?}"
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn private_and_shared_output_stay_out_of_model_context_and_compaction() {
        let f = fixture(approve_all(), "TOPSECRET", true, true).await;
        f.engine
            .run_user_shell(f.session, "cat .env", true)
            .await
            .unwrap();
        // A shared entry with its own output (the fake bash answers the same
        // text to every call, so the shared one is seeded directly).
        f.store
            .append(
                f.session,
                &SessionEvent::UserShell {
                    command: "git status".into(),
                    output: "On branch main".into(),
                    is_error: false,
                    private: false,
                },
            )
            .await
            .unwrap();
        let events = f.store.load(f.session).await.unwrap();

        // The model's transcript (what every TurnRequest is built from).
        let transcript = reconstruct_transcript(&events, 0);
        let rendered: String = transcript.iter().map(|m| m.content.as_str()).collect();
        assert!(!rendered.contains("cat .env"), "{rendered}");
        assert!(!rendered.contains("TOPSECRET"), "{rendered}");
        assert!(
            rendered.contains("$ git status\nOn branch main"),
            "{rendered}"
        );

        // The compaction summarizer's input.
        let older = crate::compact::older_transcript_text(&events, 0);
        assert!(!older.contains("cat .env"), "{older}");
        assert!(!older.contains("TOPSECRET"), "{older}");
        assert!(older.contains("On branch main"), "{older}");
    }

    #[tokio::test]
    async fn output_is_capped_keeping_the_tail() {
        let big = format!("{}TAILMARK", "x".repeat(50_000));
        let f = fixture(approve_all(), &big, true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "cat big", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert!(
            outcome.output.len() <= USER_SHELL_MAX_BYTES + 32,
            "{}",
            outcome.output.len()
        );
        assert!(outcome.output.starts_with("... (output truncated)\n"));
        assert!(outcome.output.ends_with("TAILMARK"));
    }

    #[tokio::test]
    async fn missing_bash_tool_and_empty_command_are_refused() {
        let f = fixture(approve_all(), "out", false, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert!(outcome.refused_reason.unwrap().contains("no `bash` tool"));

        let f = fixture(approve_all(), "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "   ", true)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert_eq!(
            outcome.refused_reason.as_deref(),
            Some("usage: !<shell command>")
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    }
}
