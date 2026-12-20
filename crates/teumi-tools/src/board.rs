//! The `board` tool (G8, `[pair] intercom`): the lead's and the partners'
//! window onto the run board (`teumi_core::board`). One tool, two roles. A
//! partner posts proposals, claims files, blocks on `ask`, and pulls the
//! published board with a cursor; the lead (the hub) publishes or drops
//! proposals, answers questions and reads everything.

use crate::common::tool_err;
use crate::reduce::reduce_output;
use crate::validate::validate_args;
use serde_json::Value;
use teumi_core::board::{Board, Kind, NO_ANSWER};
use teumi_core::{Tool, ToolCtx, ToolOutcome, ToolSpec};

const NAME: &str = "board";
const MAX_BYTES: usize = 8 * 1024;

/// The run board: share facts with the lead and the other partners.
#[derive(Default)]
pub struct BoardTool;

fn text_of(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

fn strings_of(args: &Value, key: &str) -> Vec<String> {
    match args.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(one)) => one
            .split([',', ' '])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn cursor_of(args: &Value) -> u64 {
    args.get("since")
        .and_then(Value::as_f64)
        .filter(|f| *f >= 0.0)
        .map_or(0, |f| f as u64)
}

fn listing(board: &Board, cursor: u64, entries: &[teumi_core::board::Entry]) -> String {
    let mut out = format!("cursor {cursor}");
    if entries.is_empty() {
        out.push_str("\n(nothing new)");
    }
    for entry in entries {
        out.push('\n');
        out.push_str(&board.render(entry));
    }
    out
}

#[async_trait::async_trait]
impl Tool for BoardTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.to_string(),
            description: "Run board shared by the lead and partners. Partner: post (finding and \
                          decision are proposals; claim, release, blocker, question), read \
                          (published entries and answers to you after `since`; returns the next \
                          cursor), ask (waits for the lead). Lead: read, publish/drop ids, answer."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["post", "read", "ask", "publish", "drop", "answer"]},
                    "kind": {"type": "string", "enum": ["finding", "decision", "claim", "release", "blocker", "question"]},
                    "text": {"type": "string"},
                    "file": {"type": "string"},
                    "files": {"type": "array", "items": {"type": "string"}},
                    "since": {"type": "integer"},
                    "ids": {"type": "array", "items": {"type": "string"}},
                    "question_id": {"type": "string"}
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolCtx) -> teumi_core::Result<ToolOutcome> {
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(intercom) = ctx.engine.as_ref().and_then(|e| e.config.intercom.as_ref()) else {
            return Ok(tool_err(
                NAME,
                "the run board is off (`[pair] intercom` is \"off\")",
                MAX_BYTES,
            ));
        };
        let engine = ctx.engine.as_ref().expect("checked above");
        let partner = intercom.seat.is_some();
        let author = intercom.author().to_string();
        let board = intercom.board(ctx.session_id, &engine.config.working_dir);
        let exclusive = intercom.mode() == teumi_core::board::IntercomMode::Claims;
        let action = text_of(&args, "action").unwrap_or_default();
        let fail = |message: String| Ok(tool_err(NAME, message, MAX_BYTES));
        let done = |text: String| Ok(ToolOutcome::ok(reduce_output(text, MAX_BYTES)));

        match (action.as_str(), partner) {
            ("post", _) => {
                let Some(kind) = text_of(&args, "kind").and_then(|k| Kind::parse(&k)) else {
                    return fail("`post` needs a `kind`: finding, decision, claim, release, blocker or question".into());
                };
                let text = text_of(&args, "text");
                match kind {
                    Kind::Finding | Kind::Decision => {
                        let Some(text) = text else {
                            return fail("`post` needs `text`".into());
                        };
                        let entry = if kind == Kind::Finding {
                            board.post_finding(&author, &text, strings_of(&args, "files"))
                        } else {
                            board.post_decision(&author, &text)
                        };
                        done(if partner {
                            format!(
                                "{} posted as a proposal; the lead decides whether to publish it",
                                entry.id
                            )
                        } else {
                            format!("{} published", entry.id)
                        })
                    }
                    Kind::Claim | Kind::Release => {
                        if !partner {
                            return fail("only a partner claims files".into());
                        }
                        let Some(file) = text_of(&args, "file") else {
                            return fail("`post` needs `file`".into());
                        };
                        let file = board.rel(&ctx.working_dir.join(&file));
                        if kind == Kind::Claim {
                            match board.claim(&author, &file, exclusive) {
                                Ok(Some(entry)) => done(format!("{} claimed {file}", entry.id)),
                                Ok(None) => done(format!("{file} is already yours")),
                                Err(holder) => fail(format!("`{file}` is claimed by {holder}")),
                            }
                        } else {
                            match board.release(&author, &file) {
                                Some(entry) => done(format!("{} released {file}", entry.id)),
                                None => done(format!("{file} was not yours; nothing to release")),
                            }
                        }
                    }
                    Kind::Blocker | Kind::Question => {
                        if !partner {
                            return fail(
                                "the lead posts a finding or a decision; use `answer` for questions".into(),
                            );
                        }
                        let Some(text) = text else {
                            return fail("`post` needs `text`".into());
                        };
                        let entry = if kind == Kind::Blocker {
                            board.post_blocker(&author, &text)
                        } else {
                            board.post_question(&author, &text)
                        };
                        done(format!("{} posted for the lead", entry.id))
                    }
                    Kind::Answer => fail("use `answer` to answer a question".into()),
                }
            }
            ("read", true) => {
                let (cursor, entries) = board.read_since(&author, cursor_of(&args));
                done(listing(&board, cursor, &entries))
            }
            ("read", false) => {
                let (cursor, entries) = board.read_all(cursor_of(&args));
                let mut text = listing(&board, cursor, &entries);
                if let Some(claims) = board.claims_line() {
                    text.push_str(&format!("\nclaims held: {claims}"));
                }
                done(text)
            }
            ("ask", true) => {
                let Some(text) = text_of(&args, "text") else {
                    return fail("`ask` needs `text`".into());
                };
                let (id, answer) = board.ask(&author, &text, intercom.hub.ask_timeout).await;
                match answer {
                    Some(answer) => done(format!("answer to {id}: {answer}")),
                    None => done(format!("{id}: {NO_ANSWER}")),
                }
            }
            ("publish" | "drop" | "answer", true) => {
                fail("only the lead can publish, drop or answer".into())
            }
            ("ask", false) => fail("the lead does not ask; partners do".into()),
            ("publish" | "drop", false) => {
                let ids = strings_of(&args, "ids");
                if ids.is_empty() {
                    return fail("`ids` is empty".into());
                }
                let results = if action == "publish" {
                    board.publish(&ids)
                } else {
                    board.drop_entries(&ids)
                };
                let verb = if action == "publish" {
                    "published"
                } else {
                    "dropped"
                };
                let lines: Vec<String> = results
                    .into_iter()
                    .map(|(id, result)| match result {
                        Ok(()) => format!("{id} {verb}"),
                        Err(why) => format!("{id}: {why}"),
                    })
                    .collect();
                done(lines.join("\n"))
            }
            ("answer", false) => {
                let (Some(question_id), Some(text)) =
                    (text_of(&args, "question_id"), text_of(&args, "text"))
                else {
                    return fail("`answer` needs `question_id` and `text`".into());
                };
                match board.answer(&question_id, &text) {
                    Ok(entry) => done(format!("{} answered {question_id}", entry.id)),
                    Err(why) => fail(why),
                }
            }
            (other, _) => fail(format!("unknown action `{other}`")),
        }
    }
}
