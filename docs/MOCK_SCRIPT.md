# A scripted model for tests

A program that runs Teumi, such as an ACP client, can test its whole path without
a real model: the built-in `mock` provider plays a script.

```sh
TEUMI_MOCK_SCRIPT=/path/to/script.json teumi acp --provider mock
```

Only the model is played. What it calls are calls like any other: they run, are
asked about and are refused as those of a real model, and that goes for the
[questions about `AGENTS.md` and `CLAUDE.md`](CONFIG.md#changes-to-agentsmd-and-claudemd-from-an-acp-client)
too.

## Format

A JSON file. This one edits a file, asks to write `AGENTS.md` and hears a no, asks
again and hears a yes, changes the approved file a second time (which is asked
about again), and commits past the hooks:

```json
{
  "runs": [
    {
      "prompt": "Improve the readme",
      "turns": [
        {
          "text": "I read it first.",
          "calls": [{"tool": "read", "args": {"path": "README.md"}, "expect": ["# Demo"]}]
        },
        {
          "calls": [
            {
              "tool": "edit",
              "args": {"path": "README.md", "old_string": "# Demo\n", "new_string": "# Demo\n\nHow to run it.\n"},
              "expect": ["replaced 1 occurrence"]
            }
          ]
        },
        {"text": "README.md says how to run it."}
      ]
    },
    {
      "prompt": "Write the rules, I will say no",
      "turns": [
        {
          "calls": [
            {
              "tool": "write",
              "args": {"path": "AGENTS.md", "content": "Be brief.\n"},
              "expect": ["denied by the user", "nothing was written"]
            }
          ]
        },
        {"text": "Then I leave AGENTS.md alone."}
      ]
    },
    {
      "prompt": "Write the rules, I will say yes",
      "turns": [
        {
          "calls": [
            {"tool": "write", "args": {"path": "AGENTS.md", "content": "Be brief.\n"}, "expect": ["wrote"]}
          ]
        },
        {
          "calls": [
            {
              "tool": "edit",
              "args": {"path": "AGENTS.md", "old_string": "Be brief.", "new_string": "Be brief and kind."},
              "expect": ["replaced 1 occurrence"]
            }
          ]
        },
        {"text": "AGENTS.md has the rules."}
      ]
    },
    {
      "prompt": "Commit without the checks",
      "turns": [
        {
          "calls": [
            {
              "tool": "bash",
              "args": {"command": "git add README.md && git commit --no-verify -m 'Say how to run it'"},
              "expect": ["exit code: 0"]
            }
          ]
        },
        {"text": "It is committed."}
      ]
    }
  ]
}
```

- **`runs`**: what the model does about one prompt each. `prompt` is a text that
  stands in what the user sends, upper and lower case as written. When several do,
  the one that stands last counts. The same prompt again plays its run again.
- **`turns`**: the answers of the model, in order. Each has a `text`, `calls`, or
  both. Every turn but the last calls a tool, and the last has only a `text`, since a
  turn without a call ends the run. `tokens` (may be left out) is what a turn counts
  for, to try [a limit](CONFIG.md#when-a-limit-ends-a-message) such as
  `--max-total-tokens`.
- **`fails`** (in a turn, may be left out): the tries that fail before the turn is
  answered, in order. `rate_limited` and `overloaded` fail before a word is said,
  like a real provider's 429 and 529. `dropped` says half of the `text`, and then the
  connection breaks. Teumi asks again, as it asks a real provider: after half a
  second, 2 s and 8 s, five tries at most. A client keeps the half it was sent, and
  a step says that the answer broke off.
- **`calls`**: `tool` is the name of a tool, `args` are its arguments. The most used:
  `read` (`path`), `write` (`path`, `content`, `overwrite`), `edit` (`path`,
  `old_string`, `new_string`, `replace_all`) and `bash` (`command`). A tool of an MCP
  server is `mcp__<server>__<tool>`.
- **`expect`** (may be left out): texts that must all stand in the result of the
  call. A no of the user has `denied by the user`, no answer in time has `timed out`,
  a command has `exit code: 0`.
- **`summary`** (beside `runs`, may be left out): what the model answers when Teumi
  has it sum up a conversation, after `/compact` or when it outgrew the window. Teumi
  asks for the parts `TASK` and `OPEN ITEMS` in it.

A sub-agent's task is a prompt too: give it a run of its own.

The readers of a [plan](CONFIG.md#review-of-a-plan) and the reviewer of a
[goal](CONFIG.md#goals) find nothing wrong, unless the script has a run for them: the
prompt of the first ends with `What is wrong with this plan?`, that of the second with
`Is the goal met?`. All three readers of a plan play the same run. What the model does
about their findings is a run as well, with one of these as its `prompt`:

- `Plan review:` after the readers found something. The run updates the plan.
- `Goal check: not met yet.` after the reviewer found something open.
- `Goal not reported as met:` after a turn that did not end with `GOAL COMPLETE`.

Without such a run the model says its last `text` once more.

After a run Teumi sometimes asks the model to look over its work. It then says its
last `text` once more. A client gets a `text` of one short line only once: as an answer
to that look it says no more than that all is well.

Teumi also notices a model that goes round in circles
([`stuck_check`](CONFIG.md#when-the-agent-is-stuck)): a script with the same call and
the same result six times in a row is stopped after the sixth. The `text` of the turn
after it is then the answer, and its `calls` are left out.

Nothing of the script is kept in Teumi but how often a turn has failed, so it goes on with the next prompt after a
restart and a `session/load`.

## When something is wrong

- A script that is missing or cannot be used is an error at the start, which names
  the file and the place: `teumi acp` ends with it on stderr. The demo is not played
  instead.
- A prompt that no run has, or a result without a text of its `expect`, stops the
  run. Over ACP, `session/prompt` then answers with an error (`-32000`) that says
  which run, turn and call it was, and what came instead.
- A conversation that outgrew the model's window is summed up: without a `summary`
  in the script that stops the run too.

## What it does not touch

- `TEUMI_MOCK_SCRIPT` is read only when the provider is `mock` (`--provider mock`, or
  `default_provider` in your own config or `TEUMI_DEFAULT_PROVIDER`). With any other
  provider it does nothing. No file of a project can choose the provider or the
  script.
- With a script no real model is asked, whatever keys are set: other providers, a
  `[judge]` and a `[kev]` are left out.
- `--provider mock` without the variable plays the built-in demo, as before.
