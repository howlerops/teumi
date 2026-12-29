//! The `mock` provider with a script (`TEUMI_MOCK_SCRIPT`): a model that says
//! what a file tells it to, so a program that runs Teumi can test itself
//! without a real model. Its calls are calls like any other: they are asked
//! about, refused and run as those of a real model.
//!
//! The place in the script comes with each request ([`RunPlace`]): what the
//! run was asked for, and how many turns it has had. So nothing is kept here:
//! it holds over a restart, and sessions and sub-agents that run side by side
//! do not take turns from each other.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    Error, Message, ModelProvider, Result, Role, RunPlace, StopReason, ToolCall, TurnRequest,
    TurnResponse, Usage,
};

/// The variable that names the script. Read only for the `mock` provider.
pub const VARIABLE: &str = "TEUMI_MOCK_SCRIPT";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    runs: Vec<Run>,
}

/// What the model does about one prompt.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    /// Stands in the prompt.
    prompt: String,
    turns: Vec<Turn>,
}

/// One answer of the model. All but the last of a run call tools.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    #[serde(default)]
    text: String,
    #[serde(default)]
    calls: Vec<Call>,
    /// What the turn counts for, to reach `max_total_tokens`.
    #[serde(default)]
    tokens: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    tool: String,
    args: Map<String, Value>,
    /// Each of these stands in the call's result, or the run stops.
    #[serde(default)]
    expect: Vec<String>,
}

fn variable() -> Option<String> {
    crate::brand::env_var(VARIABLE).filter(|path| !path.is_empty())
}

/// Whether a session of `provider` follows a script. No real model answers in
/// it then, whatever keys there are: not for a sub-agent, nor as a judge.
pub fn plays(provider: &str) -> bool {
    provider == "mock" && variable().is_some()
}

/// A `mock` provider that follows a script.
#[derive(Debug)]
pub struct ScriptedModel {
    path: PathBuf,
    script: Script,
}

impl ScriptedModel {
    /// The one that [`VARIABLE`] asks for. An error when its file cannot be
    /// used: playing something else would hide that.
    pub fn from_env() -> Result<Option<Self>> {
        match variable() {
            Some(path) => Self::load(Path::new(&path)).map(Some),
            None => Ok(None),
        }
    }

    fn load(path: &Path) -> Result<Self> {
        let failed =
            |why: String| Error::Other(anyhow::anyhow!("{VARIABLE}={}: {why}", path.display()));
        // Not a pipe or a device: it could hang.
        if !path.is_file() {
            return Err(failed("there is no such file".into()));
        }
        let text = std::fs::read_to_string(path).map_err(|e| failed(e.to_string()))?;
        let script: Script = serde_json::from_str(&text).map_err(|e| failed(e.to_string()))?;
        script.check().map_err(failed)?;
        Ok(Self {
            path: path.to_path_buf(),
            script,
        })
    }

    fn answer(&self, request: &TurnRequest) -> std::result::Result<TurnResponse, String> {
        let messages = &request.messages;
        let Some(RunPlace { prompt, turns }) = &request.place else {
            return Err("asked for something beside a run, such as a summary or a review".into());
        };
        let Some(number) = self.script.run_for(prompt) else {
            return Err(format!(
                "no run has a `prompt` that stands in: {}",
                short(prompt)
            ));
        };
        let run = &self.script.runs[number];
        let answered = *turns as usize;
        // Teumi may ask the model to look over its work once it is done: then
        // it has nothing to add.
        let turn = &run.turns[answered.min(run.turns.len() - 1)];
        if let Some(before) = answered.checked_sub(1).and_then(|n| run.turns.get(n)) {
            before.check_results(messages).map_err(|why| {
                format!(
                    "run {} (`{}`), turn {answered}, {why}",
                    number + 1,
                    run.prompt
                )
            })?;
        }
        let tool_calls: Vec<ToolCall> = turn
            .calls
            .iter()
            .enumerate()
            .map(|(n, call)| ToolCall {
                // No other call of the conversation has it.
                id: format!("mock-{}-{}", messages.len(), n + 1),
                name: call.tool.clone(),
                arguments: Value::Object(call.args.clone()),
            })
            .collect();
        Ok(TurnResponse {
            text: turn.text.clone(),
            stop_reason: match tool_calls.is_empty() {
                true => StopReason::EndTurn,
                false => StopReason::ToolUse,
            },
            tool_calls,
            usage: Usage {
                input_tokens: turn.tokens,
                ..Usage::default()
            },
            provider_blocks: Vec::new(),
        })
    }
}

#[async_trait::async_trait]
impl ModelProvider for ScriptedModel {
    fn id(&self) -> &str {
        "mock"
    }

    async fn turn(&self, request: Arc<TurnRequest>) -> Result<TurnResponse> {
        self.answer(&request).map_err(|why| {
            Error::Other(anyhow::anyhow!(
                "mock script {}: {why}",
                self.path.display()
            ))
        })
    }
}

impl Script {
    fn check(&self) -> std::result::Result<(), String> {
        if self.runs.is_empty() {
            return Err("`runs` is empty".into());
        }
        for (n, run) in self.runs.iter().enumerate() {
            run.check()
                .map_err(|why| format!("run {} (`{}`): {why}", n + 1, run.prompt))?;
            if let Some(first) = self.runs[..n].iter().position(|r| r.prompt == run.prompt) {
                return Err(format!(
                    "runs {} and {} have the same prompt: `{}`",
                    first + 1,
                    n + 1,
                    run.prompt
                ));
            }
        }
        Ok(())
    }

    /// The run for a prompt. A sub-agent's can start with the conversation it
    /// comes from and ends with its own task, so the text that stands last
    /// counts, and the longer one of two at the same end.
    fn run_for(&self, prompt: &str) -> Option<usize> {
        let ends = self.runs.iter().enumerate().filter_map(|(n, run)| {
            let start = prompt.rfind(&run.prompt)?;
            Some(((start + run.prompt.len(), run.prompt.len()), n))
        });
        ends.max().map(|(_, n)| n)
    }
}

impl Run {
    fn check(&self) -> std::result::Result<(), String> {
        if self.prompt.trim().is_empty() {
            return Err("`prompt` is empty".into());
        }
        let Some((last, others)) = self.turns.split_last() else {
            return Err("`turns` is empty".into());
        };
        if !last.calls.is_empty() {
            return Err(format!(
                "turn {} calls a tool, so the model is asked again: end with a turn that has \
                 only `text`",
                self.turns.len()
            ));
        }
        if last.text.trim().is_empty() {
            return Err(format!("turn {} says and does nothing", self.turns.len()));
        }
        if let Some(n) = others.iter().position(|turn| turn.calls.is_empty()) {
            return Err(format!(
                "turn {} calls no tool, so the run ends there: the turns after it are never \
                 played",
                n + 1
            ));
        }
        let calls = others
            .iter()
            .enumerate()
            .flat_map(|(n, t)| t.calls.iter().map(move |c| (n, c)));
        for (n, call) in calls {
            if call.tool.trim().is_empty() {
                return Err(format!("turn {}: `tool` is empty", n + 1));
            }
            if call.expect.iter().any(String::is_empty) {
                return Err(format!(
                    "turn {}, `{}`: a text in `expect` is empty",
                    n + 1,
                    call.tool
                ));
            }
        }
        Ok(())
    }
}

impl Turn {
    /// Whether the results at the end of the conversation are what this turn
    /// expects.
    fn check_results(&self, messages: &[Message]) -> std::result::Result<(), String> {
        let Some(at) = messages.iter().rposition(|m| m.role == Role::Assistant) else {
            return Ok(());
        };
        let (asked, since) = (&messages[at], &messages[at + 1..]);
        for (n, call) in self.calls.iter().enumerate() {
            let id = asked.tool_calls.get(n).map(|call| call.id.as_str());
            let mut results = since.iter().filter(|m| m.role == Role::Tool);
            let result = results.find(|m| id.is_some() && m.tool_call_id.as_deref() == id);
            let got = result.map_or("", |m| m.content.as_str());
            if let Some(missing) = call.expect.iter().find(|text| !got.contains(*text)) {
                return Err(format!(
                    "call {} (`{}`): `{missing}` does not stand in its result: {}",
                    n + 1,
                    call.tool,
                    short(got)
                ));
            }
        }
        Ok(())
    }
}

/// The start of a text, for an error.
fn short(text: &str) -> String {
    const MAX: usize = 400;
    match text.char_indices().nth(MAX) {
        Some((at, _)) => format!("{} [...]", &text[..at]),
        None if text.is_empty() => "(nothing)".into(),
        None => text.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load(script: &str) -> Result<ScriptedModel> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.json");
        std::fs::write(&path, script).unwrap();
        ScriptedModel::load(&path)
    }

    fn model(runs: Value) -> ScriptedModel {
        load(&json!({"runs": runs}).to_string()).unwrap()
    }

    fn says(prompt: &str, text: &str) -> Value {
        json!({"prompt": prompt, "turns": [{"text": text}]})
    }

    #[test]
    fn a_script_that_cannot_be_played_says_why() {
        let missing = ScriptedModel::load(Path::new("/no/such/script.json")).unwrap_err();
        let missing = missing.to_string();
        assert_eq!(
            missing,
            "TEUMI_MOCK_SCRIPT=/no/such/script.json: there is no such file"
        );
        let run = |turns: Value| json!({"runs": [{"prompt": "go", "turns": turns}]}).to_string();
        let call = json!({"tool": "read", "args": {"path": "a"}});
        for (script, why) in [
            ("{".to_string(), "EOF"),
            ("{}".to_string(), "missing field `runs`"),
            (json!({"runs": []}).to_string(), "`runs` is empty"),
            (json!({"run": []}).to_string(), "unknown field `run`"),
            (run(json!([])), "run 1 (`go`): `turns` is empty"),
            (run(json!([{"calls": [call]}])), "turn 1 calls a tool"),
            (run(json!([{"text": ""}])), "turn 1 says and does nothing"),
            (
                run(json!([{"text": "a"}, {"text": "b"}])),
                "turn 1 calls no tool",
            ),
            (
                run(json!([{"calls": [{"tool": "read"}]}, {"text": "b"}])),
                "missing field `args`",
            ),
            (
                run(json!([{"calls": [{"tool": "read", "args": {}, "expects": []}]}])),
                "unknown field `expects`",
            ),
            (
                run(
                    json!([{"calls": [{"tool": "read", "args": {}, "expect": [""]}]}, {"text": "b"}]),
                ),
                "a text in `expect` is empty",
            ),
            (
                json!({"runs": [says(" ", "a")]}).to_string(),
                "`prompt` is empty",
            ),
            (
                json!({"runs": [says("go", "a"), says("go", "b")]}).to_string(),
                "runs 1 and 2 have the same prompt",
            ),
        ] {
            let error = load(&script).unwrap_err().to_string();
            assert!(error.contains(why), "{why}: {error}");
        }
    }

    /// The next answer to `prompt`, with `talk` going on.
    fn step(
        model: &ScriptedModel,
        talk: &mut Vec<Message>,
        prompt: &str,
        turns: u32,
        results: &[&str],
    ) -> std::result::Result<TurnResponse, String> {
        let turn = model.answer(&TurnRequest {
            model: "mock".into(),
            system: String::new(),
            messages: talk.clone(),
            tools: Vec::new(),
            max_tokens: 1,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
            place: Some(RunPlace {
                prompt: prompt.into(),
                turns,
            }),
        })?;
        let mut said = Message::assistant(turn.text.clone());
        said.tool_calls = turn.tool_calls.clone();
        talk.push(said);
        for (call, result) in turn.tool_calls.iter().zip(results) {
            let outcome = crate::ToolOutcome::ok(*result);
            talk.push(Message::tool_result(call.id.clone(), &outcome));
        }
        Ok(turn)
    }

    #[test]
    fn each_prompt_has_its_run() {
        let write = |text: &str| json!({"tool": "write", "args": {"content": text}});
        let model = model(json!([
            {"prompt": "first", "turns": [
                {"text": "I look.", "calls": [write("a"), write("b")]},
                {"calls": [write("c")]},
                {"text": "all done"},
            ]},
            says("second", "2"),
            says("the second", "longer"),
        ]));
        let mut talk = Vec::new();
        let mut say = |prompt: &str, turns| step(&model, &mut talk, prompt, turns, &["ok", "ok"]);
        let turn = say("do the first thing", 0).unwrap();
        assert_eq!((turn.text.as_str(), turn.tool_calls.len()), ("I look.", 2));
        assert_eq!(turn.stop_reason, StopReason::ToolUse);
        assert_eq!(turn.tool_calls[1].arguments, json!({"content": "b"}));
        let next = say("do the first thing", 1).unwrap();
        assert_ne!(next.tool_calls[0].id, turn.tool_calls[0].id);
        // The third turn is asked for once more, to look over the work.
        for turns in [2, 3] {
            assert_eq!(say("do the first thing", turns).unwrap().text, "all done");
        }
        assert_eq!(say("now second", 0).unwrap().text, "2");
        assert_eq!(say("first, again", 0).unwrap().text, "I look.");
        let nested = "User: first\n\nYour task: the second";
        assert_eq!(say(nested, 0).unwrap().text, "longer");
        let error = say("third", 0).unwrap_err();
        assert_eq!(error, "no run has a `prompt` that stands in: third");
    }

    #[test]
    fn a_result_that_was_not_expected_stops_the_run() {
        let model = model(json!([{"prompt": "go", "turns": [
            {"calls": [
                {"tool": "read", "args": {}},
                {"tool": "bash", "args": {}, "expect": ["exit code: 0", "hi"]},
            ]},
            {"text": "done"},
        ]}]));
        let after = |result: &str| {
            let mut talk = Vec::new();
            step(&model, &mut talk, "go", 0, &["anything", result]).unwrap();
            step(&model, &mut talk, "go", 1, &[])
        };
        assert_eq!(after("hi\nexit code: 0").unwrap().text, "done");
        assert_eq!(
            after("hi\nexit code: 1").unwrap_err(),
            "run 1 (`go`), turn 1, call 2 (`bash`): `exit code: 0` does not stand in its \
             result: hi\nexit code: 1"
        );
    }
}
