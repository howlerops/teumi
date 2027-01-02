# Configuration reference

This page lists every key the `teumi` binary reads from `config.toml`, the
environment variables it reads, and where each one takes effect. The README
covers command-line flags.

Sources of truth in the code:

- `crates/teumi-cli/src/config.rs`: config keys and their types.
- `crates/teumi-cli/src/main.rs`: precedence, defaults and flag wiring.
- `crates/teumi-core/src/permissions.rs`: permission rule syntax.
- `crates/teumi-core/src/hooks.rs`: hook commands and their environment.

## File location and precedence

- Location: `~/.config/teumi/config.toml`.
- `TEUMI_CONFIG` overrides the location. A value that ends in `.toml` or names
  an existing file is used as the file. Any other value is a directory that
  holds `config.toml`.
- Per-run overlay: `teumi --config <file.toml> ...` loads a TOML file and
  merges it over the default config (`~/.config/teumi/config.toml`). Tables
  merge key by key, overlay keys win, arrays are replaced whole. A
  `TEUMI_CONFIG` that names a `.toml` file is the same kind of overlay (it
  no longer replaces the default config); `--config` is applied after it. A
  missing `--config` file is a usage error (exit 2); an unparsable overlay is
  skipped with a warning. Use it to run ablations from config alone, for
  example `--config ablate.toml` containing `[tools]` `compress_output =
  false`. The overlay applies to the CLI and headless runs.
- Precedence, per key: command-line flag, then environment variable, then
  `config.toml`, then built-in default. Four keys also have environment
  overrides: `default_provider`, `default_model`, `max_input_tokens` and
  `max_total_tokens` (listed in the tables below). Other keys are file-only.
  An empty environment variable counts as unset.
- A missing file is normal. A malformed file is ignored as a whole, with a
  warning, so every setting in it falls back to its default. Unknown keys are
  ignored. A non-numeric value in a numeric environment variable is ignored
  with a warning.
- These values are checked at startup, and a bad value stops the run with an
  error that names it: `effort`, `[permissions] mode` and every `[permissions]` rule, `[router] mode`,
  `[judge] mode`, `[kev] mode`, `[compaction] threshold_frac` (must be greater
  than 0 and less than 1), and an `[mcp.servers.<name>]` entry that sets both or
  neither of `command` and `url`, or sets `headers` without `url`.
- An unknown key under `[router.actions]` is ignored with a warning.

## Top-level keys

| Key | Type | Default | Effect |
|---|---|---|---|
| `default_provider` | string | `anthropic` | Provider used when `--provider` is not given. Accepted ids: `anthropic`, `openai-compat`, `openai-responses`, `chatgpt`, `zai`, `mock`, and the free-tier ids in the environment section. Env: `TEUMI_DEFAULT_PROVIDER`. |
| `default_model` | string | see note | Model that answers when `--model` is not given. Env: `TEUMI_DEFAULT_MODEL`. |
| `max_input_tokens` | integer | by model | How many tokens a conversation may hold (pre-flight estimate) before it is compacted, see `[compaction]`. Unset, it is 500,000 for the current Claude Opus, Sonnet and Fable models, which charge a long prompt at the same rate and cached input at a fraction of it, and 180,000 for every other model. A number here holds for every model; the model's own window always applies when it is smaller. When a provider refuses a prompt as too long, Teumi compacts once, asks again, and stays at 180,000 for the rest of that run. Env: `TEUMI_MAX_INPUT_TOKENS`. `--max-input-tokens` overrides both. |
| `max_total_tokens` | integer | none | Cumulative token cap for one message, from provider-reported usage. Without it (and without `--max-turns`) a run goes on until the model is done or you stop it; up to v0.1.20 it ended after 2 million tokens or 40 turns. It counts the lead's own turns (every token, cached included). Usage a partner or sub-agent spends is not counted here: each child is bounded by its own budget and turn cap (see `[pair]` and agent `budget_tokens`). Child usage still shows in the run's totals and in its USD spend, which the `--max-cost` flag caps when you set it (unset by default: no spend cap). Env: `TEUMI_MAX_TOTAL_TOKENS`. `--max-total-tokens` overrides both. |
| `effort` | string | unset (provider default) | Reasoning effort: `low`, `medium`, `high`, `xhigh` or `max`. Sent on main-loop and escalation requests and inherited by sub-agents. Not sent on reviewer or router calls, nor on a compaction that has a request of its own (see `[compaction]`). `--effort` overrides it. |
| `reasoning_summary` | boolean | `false` | Ask the provider for a readable summary of the model's reasoning on main-loop, self-check and escalation requests, and have sub-agents inherit it. Anthropic only, and only for models that accept adaptive thinking with `display: "summarized"`: `claude-fable-5*`, `claude-mythos-5*`, `claude-opus-5*`, `claude-opus-4-8`, `claude-opus-4-7`, `claude-opus-4-6`, `claude-sonnet-5*`, `claude-sonnet-4-6` and `claude-haiku-5*` (an `anthropic.` or `anthropic/` namespace prefix is accepted). Other models, including Haiku 4.5, Sonnet 4.5 and Opus 4.5 and earlier, get no `thinking` field. Other providers ignore it. This changes only whether the reasoning text is returned for display. It does not change billing, because the model thinks the same way either way. A Claude model that always thinks (version 5 and newer) gets its own thinking back on every request whether this is on or not, on an API key or a Claude subscription sign-in, because Anthropic asks for that; the text stays hidden. An older model gets it back only with this on. After a compaction the 5.5 models and newer are told to drop a thinking block whose conversation no longer matches, so the next request is not refused. A session can switch it with a `ConfigPatch`; a client's reasoning display still needs its own opt-in. This has not been exercised against the live Anthropic API in this repository, so the exact response shape is unverified here. |
| `max_output_tokens` | integer | unset | Output-token cap per model response, reasoning included. Unset: the catalog's limit for the model when it lists one, at most 64000 and at most an eighth of the model's window, else 8192. A response cut off at the cap is continued, at most three times per run. |
| `output_style` | string | unset (none) | The output style every session starts with; `/style` changes one session's. See "Skills and output styles". |
| `escalate_on_check_failure` | string (model id) | unset (off) | When the finish gate runs out of rounds with verification still failing, one extra turn runs on this model. Its answer replaces the run answer if that turn succeeds. |
| `review_model` | string (model id) | unset (no review) | When a run finishes with a diff, one tool-less review of that diff runs on this model. NeedsFix findings are fed back to the main model. Takes precedence over `[roles] critic`. |
| `review_max_rounds` | integer | `1` | How many NeedsFix rounds the reviewer may request per run. Used only with `review_model`. |
| `stuck_check` | boolean | `true` | Notice when the main agent goes round in circles, ask it once what it will do differently, and stop for you when that does not help. See [When the agent is stuck](#when-the-agent-is-stuck). |

Note on `default_model`: the engine default is `claude-sonnet-5-6`. When neither
`--model` nor `default_model` is set, the chosen provider's first automatic
strong-tier catalog model is used instead (`claude-opus-5-6` for `anthropic`).
That model needs 30-day data retention: an organization with zero data retention
gets an error and should set `claude-opus-5-5`.

Which model answers: `--model`, or a `/model` pick in the session, answers every
turn. So does `default_model`, unless `[pair] lead` names another lead, or
`[router]`, `[judge]` or `[kev]` is set beside it (then each message is routed);
`[roles]` still applies over it. With neither, `--provider` pins its own default
model, pair mode's lead answers, or, without a pair, the router picks for each
message. A model you chose is never swapped for another when its key or sign-in is
refused: the turn fails and says so. When the provider of `default_model` has no
key or sign-in at start, a note says so and Teumi picks from your other
providers. The status line names the model that answers; while the router picks
for each turn it says `auto model` between runs (in the terminal app `model
chosen for you`). A `/model` pick is kept with its
session, so opening the session again goes on with it (`--model` and `--provider`
win for that start).

### When the agent is stuck

A message has no turn or token limit, so nothing else ends a run whose agent goes
round in circles. After each step Teumi compares what the agent did with what it
did before in the same run. That needs no model call, and an agent that gets
anywhere never hears of it.

1. **Notice.** The same call gave the same result three times, 20 steps in a row
   brought nothing new, or the history was compacted three times while the agent only
   read the same things again.
2. **Ask.** The agent gets one message: what is it stuck on, and what will it do
   differently? It stands at the end of the conversation, so the prompt cache holds.
3. **Pause.** When the agent is stuck again before it has made ten steps that got
   somewhere, it says in a few words what it needs from you, and the run stops. Your
   next message goes on from there.

A step is new when it changes something in a way the run has not changed it before,
or gives a line that the run has not seen since its last new change. How long a
command took, the time of day and the order of the lines do not count. So these are
all fine, for as long as they take: tests run again after each edit, files read again
after they changed, and hours of reading in a big codebase.

Waiting is no circle either: a command that sleeps, waits or watches for five seconds
or more, and a look at a background command, a sub-agent or a program in `interact`.
After 60 such looks at something that does not move, the agent is asked whether it
can still end. Waiting never stops a run.

What it does not catch: an agent that tries one new edit after the other against the
same failing test, one that reads and thinks for hours without building anything (each
step still reads something new), and one that waits for something that never comes.
Calls that are the same but for a counter in them look new, too.

Where you see it:

- **App and `teumi chat`:** a note under the agent's last words says that it is
  paused. A `/loop` ends there.
- **`teumi acp`:** the same words come as text of the agent, and the prompt ends with
  `end_turn`, since ACP has no stop reason for it.
- **One-off jobs (`teumi "..."`):** the run ends with exit code 0, as at any other
  limit. The last line says why and how to go on. `--goal` stops there as well.

Sub-agents are not checked: they have a turn and a token limit and report to the main
agent. `stuck_check = false` turns it off.

### When a limit ends a message

`--max-turns`, `max_total_tokens` and `--max-cost` each hold for one message, and none
is set by default. A run that reaches one stops without a last answer, and your next
message goes on from there. So that this does not look like work that is done, Teumi
says which limit it was:

- **App, `teumi chat` and `teumi acp`:** for example "Stopped at the most tokens one
  message gets. The work may not be done: write "go on" and it continues." In the app
  a stop at the spend cap has its own words, with the amount.
- **`teumi acp`:** it comes as text of the agent, right before the prompt ends with
  `end_turn`. ACP has the stop reasons `max_tokens` and `max_turn_requests`, but there
  are clients that show `max_tokens` as a failed turn, and there is none for the spend
  cap.
- **One-off jobs (`teumi "..."`):** the line under the answer says it, with the command
  that goes on. The exit code is 0.

## [permissions]

The approval mode, and rules that decide, per tool call, whether it runs, asks or
is refused. `allow`, `ask` and `deny` are lists of rule strings.

| Key | Type | Default | Effect |
|---|---|---|---|
| `mode` | string | `yolo` | Approval mode for gated tools: `yolo` runs them without asking, `ask` asks before each one, `deny` refuses them. `--approval-mode` overrides it. See [Approval mode](#approval-mode). |
| `allow` | list of strings | `[]` | Matching calls run without a prompt, except in deny mode. |
| `ask` | list of strings | `[]` | Matching calls are sent to the approver, even for ungated tools and in yolo mode. With no approver attached, the call is refused. |
| `deny` | list of strings | `[]` | Matching calls are refused. The tool error names the rule. |

Precedence: any matching `deny`, else any matching `ask`, else any matching
`allow`, else no verdict (the approval mode decides as usual).

The order of the whole gate is: `--deny` list, then plan phase (gated tools are
refused, but for the web, agents that can only read, and shell commands of which
every part is known to only read), then `[permissions]`, then the `--allow` list and the approval mode.

### Approval mode

Out of the box Teumi runs in yolo mode: commands and edits run without asking, with
the access your user account has. A line says so once (`~/.teumi/yolo-note-shown`
records that it was shown).

Where the mode comes from, first match wins:

1. `--approval-mode ask|yolo|deny`, or `--yolo` / `--approve-all`.
2. A stricter mode saved with the session. `/mode ask`, `/mode deny` and Shift+Tab
   save it, resuming keeps it, forks and handoffs carry it, and `/mode yolo` clears it.
   It never makes a session looser than the next step would.
3. `[permissions] mode`.
4. `yolo`, the built-in default.

What yolo does not lift: `deny` and `ask` rules, `--deny`, plan phase, the question
before a run uses [your screen](#computer-control-deskdive), the protected
paths of the file tools, the sandbox, and token and spend limits. The sandbox is off
unless you turn it on, and the protected paths bind the file tools, not `bash`. Only
a typed `/init` or `/learn` lets those tools write its own files there, and it asks
before each write in any mode; over ACP any run may
[ask for `AGENTS.md` and `CLAUDE.md`](#changes-to-agentsmd-and-claudemd-from-an-acp-client).
No file in a repository sets the mode: only your own config, an overlay you name, or a flag.

Yolo as the default (step 4) is for the person at the machine:

- Someone who acts through a share link, the portal or a paired device puts the
  session back to `ask`. See
  [remote-control.md](remote-control.md#approvals-from-elsewhere).
- `teumi acp` (editors) keeps asking.

Yolo that you chose (steps 1 and 3, or `/mode yolo`) applies there too.

### Rules

Rule syntax, from `permissions.rs`:

- A rule is `tool` (every call of that tool) or `tool(pattern)`.
- Tool names contain only letters, digits, `_` and `-`.
- The subject of a call is its `command` argument for `bash`. For any other tool
  it is the first string argument named `path`, `file_path` or `pattern`.
- Glob characters: `*` matches any run of characters, except `/` for path tools.
  `**` matches anything, including `/`. `?` matches one character. Every other
  character is literal.
- A leading `./` is removed from paths before matching.
- A path that contains `..` never matches an `allow` rule.
- Bash compound commands: an `allow` pattern never matches a command that
  contains `;`, `&`, `|`, a backtick, `$(`, `>`, `<` or a newline. `deny` and
  `ask` patterns also match each segment of the command, split on `;`, `&`, `|`
  and newlines.

```toml
[permissions]
allow = ["bash(cargo test*)", "read"]
ask   = ["bash(git push*)"]
deny  = ["read(.env*)", "bash(rm -rf*)"]
```

Rules are inherited by sub-agents. The same rule set applies to sessions run
by `teumi serve`, the daemon and `teumi acp`.

### Commands you always allow

An approval for a shell command can offer `always allow <command> in this
project`. The answer is kept in `~/.teumi/allowed-commands.json`, under the
project's folder (the main work tree of its git repository, so worktrees share
it). It is never read from the project itself. Settings lists the entries and
removes them.

- An entry is the first words of a command: `cargo test` covers
  `cargo test -p core`, not `cargo publish`. Commands that can do anything
  with their arguments (`rm`, `git push`, `python`, `sh -c`, `curl`, ...) are
  remembered as the whole command only, and `sudo`, `eval` and the like never.
- Each part of a command joined with `&&`, `||`, `;` or `|` needs an entry of
  its own; `head`, `tail`, `wc`, `cat` and `grep` at the end of a pipe do not.
  A command with `$(...)`, backticks, a redirect to a file or a trailing `&`
  always asks.
- The deny list, the plan phase and `[permissions]` come first: an `ask` rule
  still asks, and deny mode still refuses.

An entry trusts what the command does with the project's own files, as
`cargo test` runs the project's tests. Answer `allow once` when you do not.

### Session secrets

`/secret NAME` gives the session a value under a variable name. Its `bash`
commands, and those of its sub-agents, get it as `$NAME`. The model is told the
name. Everything sent to a model, written to the session log or shown by a
client has the value replaced by `[secret NAME]`, also where it stands in JSON
or a URL, and line by line for a value of several lines.

- The value is kept in the server's memory only: a restart, or a new session,
  does not have it. It needs at least 8 characters. It cannot be set over
  remote control, where it would pass the bridge.
- What was in the session log before the value became a secret stays in the
  file; Teumi says so when it finds it there. The copy of a file taken before
  the agent changes it, which a rewind puts back, and the full log of a
  background command under `~/.teumi` are kept as they are.
- It keeps honest work from leaking a value. A command can still send it
  anywhere, or print it in a form that is not recognized (reversed, encoded).

## [hooks]

Shell commands run through `sh -c`. Each hook runs with a 10-second limit.

| Key | Type | Default | Effect |
|---|---|---|---|
| `pre_tool` | string | unset | Runs before every tool call. A non-zero exit or a timeout vetoes the call. Its stderr tail becomes the tool error the model sees. The full arguments JSON is on stdin. |
| `post_tool` | string | unset | Runs after every tool call. Observe only: a failure is logged and never blocks. |
| `session_start` | string | unset | Runs once at the start of each run. Observe only. |
| `turn_end` | string | unset | Runs once per model turn, after its tools. Observe only. |

Environment set for each hook:

| Hook | Variables |
|---|---|
| `pre_tool`, `post_tool` | `TEUMI_TOOL_NAME`, `TEUMI_TOOL_ARGS` (compact JSON, cut at 32 KiB), `TEUMI_TOOL_ARGS_TRUNCATED` (`1` when cut), `TEUMI_SESSION_ID`. `post_tool` also gets `TEUMI_TOOL_EXIT_CODE` (`0` or `1`, from the tool outcome, not the shell). |
| `session_start` | `TEUMI_EVENT=session_start`, `TEUMI_SESSION_ID`, `TEUMI_WORKING_DIR` |
| `turn_end` | `TEUMI_EVENT=turn_end`, `TEUMI_SESSION_ID`, `TEUMI_WORKING_DIR`, `TEUMI_TURN`, `TEUMI_MODEL`, `TEUMI_TOOL_CALLS`. Stdin is a JSON object that also carries `input_tokens` and `output_tokens`. |

Hooks do not inherit provider credentials. Variables whose names end in
`_API_KEY`, start with `ANTHROPIC_`, `OPENAI_` or `ZAI_` (this includes the
`*_BASE_URL` variables of those providers), or are exactly `GITHUB_MODELS_TOKEN`,
`TEUMI_GITHUB_TOKEN`, `TEUMI_DEVICE_TOKEN` or `TEUMI_PUBLISH_TOKEN` are removed
from the child environment. `PATH`, `HOME`, `SHELL` and similar names are kept.
Other tokens, such as `GITHUB_TOKEN`, are kept so that tools can work.

## [tools]

| Key | Type | Default | Effect |
|---|---|---|---|
| `compress_output` | bool | `true` | Trims the output of common commands before the model reads it: git status, log and push/pull, cargo build/test/nextest, pytest, jest/vitest, go test, npm/pnpm/yarn/bun, pip and uv installs, docker build/pull/push, make and go build, plus progress bars and repeated lines from any unpiped command. Error, warning and `file:line` lines are always kept, verbose flags (`-v`, `--nocapture` and the like) and piped commands are left alone, and the full output is saved to a private file named in a one-line footer. A `bash` call with `raw: true` skips trimming. It can be set from a `--config` overlay (for example `--config no-trim.toml` with `compress_output = false`), and headless runs honour it like any other run. Env: `TEUMI_COMPRESS_OUTPUT=0` turns it off and wins over this key. |
| `preflight` | bool | `false` | Check a model-issued `bash` command before running it, and refuse with a one-line reason (the command does not run, and no approval is asked) when: `sh -n` finds a syntax error; the first word of a command is not a shell builtin, a function defined in the same command, an existing path or a program on PATH; a `cd` goes to a directory that does not exist; or a `>`/`>>` redirect goes into a directory that does not exist. Built to have no false positives: heredoc bodies, `$(...)`, variables and globs are not judged; fallbacks (`a || b`), probes (`command -v x && x`) and conditions are never refused; and the file system and PATH checks stand down once an earlier part of the same command could have created the path or changed PATH (`mkdir`, a build tool, an interpreter, `source`, `export PATH=`). Commands you type yourself (`!`) are not checked. |
| `bash_interceptor` | bool | `true` | Redirect a model-issued `bash` command that is plainly file IO to the file tool, without costing a turn. A plain `cat`/`head` of workspace files is served by the `read` tool (same output, marks the read-before-edit gate; one section per file) and returned as the bash result under a one-line hint; `tail` and `head -c` just run, with the hint. A heredoc (`cat > f <<'E'`, `tee f <<'E'`) or `echo`/`printf` redirect (`>`) into a workspace file is performed by the `write` tool (same approval and diff preview in Ask mode, checkpoint and read gate); if `write` refuses, its refusal is the result. A write the shell would expand (`$VAR`, an unquoted heredoc with expansions, `echo -e`, `printf` formats) or an append (`>>`) is refused with a pointer to `write`. `sed -i` and `perl -i` are refused in Ask approval mode (the user should see a diff in the approval) and run as written in yolo/allow modes, with a hint; bash already reports the changed files. Pipelines, command lists (`&&`, `;`), `>>` appends from `echo`, and writes outside the working directory are never intercepted. A file that `cat`, `head`, `tail`, `sed`, `awk` or `nl` prints anywhere in a command counts as read for the read-before-edit gate when its whole text stands in the output the model gets. Set `false` to let every such command run untouched. |
| `other_agents` | bool | `false` | Let the model start another coding agent (`claude -p`, `codex exec`, `opencode`, `omp`, `pi`, `gemini`, `cursor-agent`, `copilot -p`) from the shell by itself. Off, such a command is refused unless you asked for that agent by name in the conversation, or an `allow` rule of yours names it: what `/sync` brings over runs in Teumi itself. The refusal tells the model which of your MCP servers are missing and why. Commands you type yourself (`!`) are not checked. |

In the app, `/trim off` and `/trim on` change it for the running teumi process
(every session a server hosts follows), and bare `/trim` shows it with the
context meter. While it is off the status line says `output trim off`. Once
trimming has saved anything, the status line shows an estimate such as
`trimmed ~12k tok` (4 bytes a token), and `teumi usage` adds a line with the
total across sessions.

## [review]

The review of a plan before the work, and of the change after it. `review_model` and
`[roles] critic` (see above) pick the reviewer model; this section picks what kind of
review runs. The one of a plan is on for tasks that are not simple, the one of a change
is off by default.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `plan` | string | `auto` | The [review of a plan](#review-of-a-plan) before anything is built from it. `"auto"`: only of a plan that is not simple. `"always"`: of each plan. `"off"`: only when you type `/review plan`. |
| `independent` | boolean | `false` | A run that changed files ends with ONE fresh-context review by a separate agent. It gets the original task, the full diff of the run (including a pair-mode partner's edits to the working tree) and the text of the spec files the task or diff names (`SPEC.md`, `MIGRATION.md`, ...; 6 KB each, 16 KB in all) plus the doc comment at the top of each changed file. Its tools are `read`, `grep`, `glob` and a `bash` that runs only test, build and read-only commands, so it can run the tests but not change files. It runs on `review_model` (or `[roles] critic`) when set, else on the lead model. Its findings go back to the lead as one message, the lead fixes them and the run continues. While it is on, the same-context self-check at finish is skipped. The review is skipped when the run changed no files or the diff is empty, and it respects the token budget (it needs at least 8k tokens left), the turn cap and the cost cap. Its cost shows in the usage table as `review (model)`. |
| `independent` (modes) | string | | Besides `true` and `false`, the review can be gated so it only costs tokens when it is likely to find something. `"delegated"`: only when a delegate call (the pair partner or any sub-agent) changed files; the review sees just those files' diff plus their doc comments and referenced spec files, with a smaller budget (60k tokens, 8 turns). `"spec"`: only when the task text cites a spec or contract (a `*.md` file name, or the words spec, contract, invariant) or a changed file's top doc comment states rules (must, never, ties, order, ...) or names a spec file. `"auto"`: spec, or delegated, or the diff touches more than `min_files` files. In every gated mode a change of at most `skip_max_lines` changed lines is not reviewed once a test or build command passed after it. A gate that stays closed means no review at all, even when `model` is set. |
| `model` | string | lead model | Reviewer model. A model id (`provider::model` names the provider), or `"partner"`: in pair mode the partner's cheaper model, otherwise the lead model. Overrides the top-level `review_model`. The usage table shows `review (model)`. |
| `min_files` | integer | `4` | With `independent = "auto"`, a diff touching more files than this opens the review. |
| `skip_max_lines` | integer | `3` | In a gated mode, a change of at most this many changed lines that a passing verification followed is not reviewed. |
| `max_rounds` | integer | `1` | How many times findings may go back to the lead. Overrides `review_max_rounds`. |

Without `independent`, `review_model` keeps its older meaning: one tool-less
call on the diff.

### Review of a plan

Three readers look at the plan side by side, each in a fresh context and with one
question: does it do what was asked, does it fit the code that is there, and are its
order and its proofs right. They can read and search, nothing else, and each names at
most three points. What they say goes to the agent as a claim. It checks each point and
updates the plan itself, and asks you what only you can answer.

- With `/plan` this happens before you are asked to say yes, so the plan you approve,
  the to-do list, `/handoff` and a session opened again all have the updated one.
- Without it, it happens when the agent writes a plan of its own, before the first
  change.
- A plan is simple when it has at most three steps and names at most three files. That
  is read off the plan, so it costs no call to a model.
- Each plan is reviewed once. After your answers or your changes to it, `/review plan`
  looks again, with a few words on what to look at if you like.
- It costs three short runs, at most 60k tokens each (cache reads count a tenth), on
  `review_model`, `[roles] critic` or else the lead model. The usage table shows them as
  `review (model)`.

## Goals

`/goal <what is to be true>` in a chat, or `teumi --goal "<what is to be true>" "<task>"`,
works until it is true. When the agent stops before that, it is sent on with the steps
of its plan that are still open. When it says that the goal is met, the usual checks at
the end of the work run first. Then a reviewer in a fresh context, with `read`, `grep`,
`glob` and a `bash` for tests and read-only commands, looks for itself, and what it finds
open goes back to the agent. For something people see or use, passing tests are not enough
for it: the program has to have run.

The work ends when

- the reviewer agrees. The goal is then taken off the session;
- the agent says that only you can go on, and with what;
- ten rounds are up (`TEUMI_GOAL_MAX_ITERATIONS`), or three in a row changed no file;
- a limit is reached that holds for any run: turns, tokens, spend, the check for an
  agent that is stuck, or your Esc.

Except for the first, the goal stays: write what to do and the work goes on. It is kept
with the session, so it holds after `/compact`, in a session opened again and after
`/handoff`. A question in between ("Which files changed?") is answered without it. A
fork and a sub-agent have none. In the plan phase it waits until the plan is approved.
Bare `/goal` shows it, `/goal off` ends it.

## [verify]

| Key | Type | Default | Effect |
|---|---|---|---|
| `command` | string | none | Shell command for the project's checks, for example `cargo test --quiet`. Registers the `verify` tool (not registered when empty or absent). After a run that changed files, the finish gate re-runs it and feeds failures back, for at most two rounds. |
| `corners` | boolean | `true` | Before a run that changed files ends, Teumi reads the lines it added, without a model call: unfinished code (`todo!()`, "for now", "placeholder"), tests that are skipped or gone, checks switched off (`#[allow]`, `eslint-disable`, `--no-verify`), errors thrown away. What it finds goes back to the agent once, which does it properly or tells you in a sentence why it stays. Nothing found costs nothing. |
| `recheck` | `"auto"`, `"always"` | `"auto"` | When the model is asked to look at a small job once more before it ends (at most 6 files and 150 added lines of code). With `auto`, Teumi looks itself, without a model call: was anything run since the last change to code, and did it pass; does the answer say tests passed that never ran; does each `file:line` in the answer hold what the answer says of it; did every exact name in the request come up; and what `corners` looks for. The model is asked once, and only about what that found. A finished job with nothing to doubt ends there. With `always`, the model is asked "is all as requested?" whenever no check has passed since the last change. Larger jobs, settings files, changes to the system around the project, a plan, a goal, delegated work and a request that names a spec have all their checks either way, and a job of more than 150 added lines of code is looked at once more even when its tests pass, also for counts, limits and lists that the request states. When that look takes out something useful that a list does not name, the answer says so in one line. Env: `TEUMI_RECHECK`. |
| `spec_checks` | `"off"`, `"auto"`, `"always"` | `"auto"` | One extra turn on spec-driven runs. When a run that changed files is about to finish and what the user wrote cites a spec or contract (not the steps of a plan made for it, nor a name like `contracts.csv`), or a changed file's doc comment states rules, the model lists the spec rules the visible tests miss (at most 8), asserts them in a throwaway script under the OS temp dir (never in the repo), with the sentence of each count, limit or list beside the answer it expects (this mends miscounted arguments, such as an empty `min()`; for other limits no gain is measured), runs it, fixes any failure and replies in one line. When it takes out something useful that a list does not name, the answer says so in one line. It runs at most once per run, needs three turns and 10% of the token and spend budgets left, and does not count as a workspace change. `auto` skips it when an independent review runs anyway; `always` runs both. `true` means `auto`. |

## [compaction]

Autocompaction summarises older history when the context grows. The CLI flags
`--no-compact` and `--compact-threshold` override the matching keys. The order
is: engine default, then this section, then flags.

When the model of the run also writes the summary, Teumi asks for it as one
more message after the conversation, with the same system prompt, tools,
effort and thinking settings, so the provider reads the history from its
prompt cache. The older history is sent as text in a request of its own when
another model writes the summary (a cheap tier, or `[roles] summary`), when
the cache has run out or none was seen, for `/compact`, and when the first
way gave no summary.

In the app, `/autocompact on`, `/autocompact off` and `/autocompact 90` change
`enabled` and `threshold_frac` for the current session, and `/max-tokens 500k`
changes `max_input_tokens` the same way (the selected model's own window
still applies when it is smaller). Bare `/autocompact` and `/max-tokens` show
the current values with the context meter. These changes last for the
session; put the keys in this file to keep them.

| Key | Type | Default | Effect |
|---|---|---|---|
| `enabled` | bool | `true` | Turns autocompaction on or off. |
| `threshold_frac` | float | `0.8` | Compact when the estimated context exceeds this fraction of the input window. Must be greater than 0 and less than 1. |
| `min_interval_turns` | integer | `4` | Minimum number of turns between two automatic compactions. |
| `tail_messages` | integer | `6` | Number of most recent messages kept verbatim after compaction. |
| `summary_max_bytes` | integer | `8192` | Size limit for the summary text. What you wrote yourself is kept word for word beside it, up to 24,000 bytes, the newest messages first. After a `/compact`, a message over 4,000 bytes that came before it keeps its first and last 1,000 bytes, and stands whole in `<session>.texts/` beside the session's log. |
| `bitmap_compaction` | bool | `true` | When `false`, keeps the summary text only and drops the bitmap attachment. |

## [cache]

Anthropic prompt caching. Teumi marks the system prompt, the last tool and
the last one or two conversation turns as cache breakpoints (at most 4 per
request), so each turn reads the previous turn's prefix from cache. This is
done in the request body, identically for API-key and subscription sign-in.
OpenAI-compatible providers are unaffected.

| Key | Type | Default | Effect |
|---|---|---|---|
| `ttl` | string | `"5m"` | Cache lifetime on every breakpoint: `"5m"` or `"1h"`. `"1h"` sends `"ttl": "1h"` in `cache_control` (no beta header is added); cache writes cost more than with `"5m"`, so use it for sessions with long pauses between turns. Anything else is a startup error. |
| `keep_warm` | bool | `true` | The cache's lifetime runs from the start of a request, so an answer or a tool that takes longer than 5 minutes would lose it, and the next turn would pay for the whole conversation again. While a turn runs that long, Teumi sends its request again with `max_tokens: 1` every 4 minutes (55 with `ttl = "1h"`), at most 12 times. Each replay costs a tenth of the conversation's input price or less, and is charged to the session like any request. |

## [sessions]

| Key | Type | Default | Effect |
|---|---|---|---|
| `ttl_days` | integer | unset (never) | At startup, deletes sessions not updated for this many days. `teumi sessions vacuum` still works without it. |

## [update]

| Key | Type | Default | Effect |
|---|---|---|---|
| `auto` | bool | `true` | While the terminal app is open, a newer release is looked for in the background, at most once an hour, and made ready: downloaded and checked for the next start or `/restart`, or installed by Homebrew beside the version that runs. `false`: only `teumi upgrade` does. A build from source never looks. |

## [models]

| Key | Type | Default | Effect |
|---|---|---|---|
| `refresh` | bool | `true` | `teumi serve`, which the app starts, asks each provider you have an API key for which models it lists: once a day, in the background, a few seconds after the start. Models the built-in catalog does not know can then be picked by name. `false`: only the built-in catalog. |

Asked are Anthropic, OpenAI, Google, Groq, Cerebras, Mistral and OpenRouter, at
their own address only: a provider with a base URL of yours is left alone.
Reading a list costs nothing. A ChatGPT or Claude sign-in has no documented list
and is not asked, and neither are Z.ai and NVIDIA.

A model from a list is never picked by itself. Its price is known only where the
provider states one (OpenRouter), so elsewhere its cost shows as unknown and
`--max-cost` cannot count it.

Everywhere a config file or a flag names a model:

- a model that its provider took away runs on the one that took over. The
  command line says so and the app shows the new name; the file is not changed. An OpenAI model that left the ChatGPT
  sign-in is not moved to a paid key;
- a family word (`opus`, `sonnet`, `haiku`, `fable`, `sol`, `astra`) means the
  newest model of that family you can use.

The catalog itself is `crates/teumi-router/src/catalog.toml`, and `retired.toml`
beside it lists what replaced what.

## [cloud]

Your bridge ([cloud/bridge](../cloud/bridge)), which you deploy yourself.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `bridge` | string | none | The bridge's address, `wss://bridge.example.com`. `/share` publishes there and `/cloud` starts runs there. `teumi serve --bridge` wins over it. |

What the bridge asks for as proof comes from the environment, or from
`~/.config/teumi/env`, never from this file: `TEUMI_PUBLISH_TOKEN` for `/share`
and `TEUMI_HOST_TOKEN` for `/cloud`
(see [Remote access and publishing](#remote-access-and-publishing)).

## [handoff]

How a session moves between hosts (`teumi handoff export|import`, see
[HANDOFF.md](HANDOFF.md)).

| Key | Type | Default | Effect |
|---|---|---|---|
| `carrier` | string | `"git"` | `"git"` moves the working tree and the session log as git refs. `"furrow"` moves the working tree (ignored files included) as a furrow snapshot in `furrow_store`; the session bundle travels inside the snapshot. |
| `furrow_store` | string | unset | Required with `carrier = "furrow"`. An `s3://bucket/prefix` URL or a local directory. Credentials are never read from this file (see the furrow variables below). Note: furrow 0.3.7's `clone` (used by import) accepts only `s3://` and `ssh://` URLs, so a local directory can be exported but not imported by the real furrow. |

Furrow carrier, in short: teumi runs the `furrow` CLI found on PATH, or the
binary named by `TEUMI_FURROW_BIN`. Furrow reads its own settings from the
environment, and teumi passes the environment through without reading it:

- `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION` (or
  `AWS_DEFAULT_REGION`): S3 credentials and region.
- `FURROW_S3_ENDPOINT`, `FURROW_S3_PATH_STYLE`, `FURROW_S3_ALLOW_HTTP`: an
  S3-compatible endpoint (path style is automatic with a custom endpoint).
- `FURROW_RECOVERY_KEY` (read by teumi too, which requires it): the 64-hex
  workspace key. Every host that exports or imports the same session must hold
  the same key. Losing it makes the store unreadable.

No value of these variables is printed or logged by teumi; furrow's stderr is
passed through with any of them removed.

Serve-side option: `teumi serve --handoff-on-exit` (or `TEUMI_HANDOFF_ON_EXIT=1`)
exports the session that remote control serves when serve stops (ctrl+c or
SIGTERM), after its run is interrupted. It needs `--remote-control`. The export
has 30 seconds; after that serve exits without it. See [HANDOFF.md](HANDOFF.md).

## [router]

Model selection for each message. It acts only without pair mode, see `[pair]`.

The router is careful. The cheap model gets a message only when it is clearly a
look-up: short, one that begins like "where", "which", "list" or "show me", and
with no word of work or judgment in it. Everything else, and every language but
English, runs on the strong model. A message keeps its model for all its steps,
also when the chat is long. It changes only when the cheap model's window is too
small for the chat, when the run nears its `--max-cost`, when an action has a model
of its own under `actions`, or when you add something while it works. Helpers'
searches and summaries run on the cheap model.

`teumi router eval` scores the router on a few built-in examples. How it does on
hundreds of others is in [evals/PERFORMANCE.md](../evals/PERFORMANCE.md#the-model-picker-jan-2-2027).

| Key | Type | Default | Effect |
|---|---|---|---|
| `mode` | string | `learned` | `learned` uses the rules above and a comparison with learned examples, which can only add to what the strong model gets. `heuristic` uses the rules only. Any other value stops startup. |
| `cheap_model` | string (model id) | derived | Model for the cheap tier. |
| `strong_model` | string (model id) | derived | Model for the strong tier. |
| `actions` | table of action to model id | unset | Per-action overrides. Valid keys: `chat`, `search`, `summarize`, `plan`, `edit`. Overrides win over the tier models. |

When both `cheap_model` and `strong_model` are unset, the tiers are derived from
the providers that have a key or sign-in, and an ordered fallback chain is used.
Setting either one turns that fallback chain off. The unset tier still uses its
derived model. Without any authenticated provider, the built-in pair
`claude-haiku-5-5` and `claude-sonnet-5-6` is used.

## [pair]

Pair mode: a strong lead model does the task and hands broad or long work
(searches across the codebase, test-and-fix loops, batches of mechanical edits)
to a cheaper partner model through `delegate` and the built-in `partner` agent.
It replaces per-turn routing: every lead turn runs on the lead model.

Pair mode is on by default when all of these hold:

- `[router]`, `[judge]` and `[kev]` are not set, and the agent you run does not force a model;
- the lead is a strong-tier model your keys or sign-ins reach;
- a partner is available: a cheap-tier model you are signed in to, not a local
  (Ollama) model, with a window of at least 100k tokens, and at most a third of
  the lead's input price when the lead has a price. Preferred partners, in
  order: `deepseek-flash`, `claude-haiku-5-5`, `gemini-4-hydrogen`,
  `gpt-6.1-terra`, `glm-5.3-flash`, `gemini-3.5-flash-lite`,
  `mistral-small-latest`; then the cheapest other model that fits.
  Older, gated and preview models are never picked by themselves.

Otherwise teumi routes each turn as before. Startup prints the pair it picked.
Turn it off for one run with `--no-pair`, or for good with `enabled = false`.
`--pair` turns it on even when `[router]` is set.

| Key | Type | Default | Effect |
|---|---|---|---|
| `enabled` | bool | unset (automatic) | `true` always tries pair mode, `false` never does. |
| `lead` | string (model id) | the run's model if you chose one (`default_model`, `--provider`), else the strongest model you are signed in to | Lead model. `--model` wins over it. |
| `partner` | string (model id) | picked as above | Partner model. Must be a model your providers reach. |
| `partner_max_turns` | integer | 80 | Model turns the partner may take per hand-off (at most 200). At the limit the partner checks in (see below). |
| `partner_budget_tokens` | integer | 1000000 | Token budget per hand-off, price-weighted: uncached input counts 1, cache reads 0.1, output 5 (cache writes count 1). A partner re-sending a large cached conversation each turn spends little of it. At most 50000000. At the limit the partner checks in (see below). |
| `persistent` | bool | `true` | The partner keeps its session across hand-offs, so it remembers its own earlier work and gets only the lead's new messages. |
| `policy` | string | `auto` | Delegation policy, in pair mode only (it does nothing when pair mode is off). `auto` (the default): after a lead turn whose test or build output shows at least `auto_min_units` separately failing test files or modules (cargo, pytest, jest, vitest, go, tsc), teumi sends the lead ONE short steer (once per run) suggesting a parallel `delegate` batch with a `tasks` list, one task per unit or small group, to the partner. The steer also tells the lead to keep items whose files carry explicit contracts (doc-comment rules, SPEC.md), names the contract-heavy files it found among the failing ones, and reminds the lead to review the partner's diffs against those contracts. A search that hits many files never triggers a delegation steer: evals showed that delegating many hits of one mechanical pattern cost about 4x what one pass does. When a search hits at least `auto_min_units` files and no test failures show, the one steer instead suggests doing a uniform edit in one pass (a short script, `sed`, or a bulk replace tool if one exists). Nothing is sent after the lead has delegated. `off`: the lead decides alone. |
| `auto_min_units` | integer | `6` | Failing test files or modules (or, for the one-pass hint, files hit by a search) at which `policy = "auto"` steers. |
| `keep_warm` | bool | `true` | `false` turns `[cache] keep_warm` off in pair mode. |
| `handoff_context` | `full` or `brief` | `full` | `full` sends the lead's conversation so far with each task (a cheap partner does better with it); `brief` sends only the lead's written brief. |
| `intercom` | `off`, `claims` or `branches` | `off` | How partners coordinate (pair mode only). Both variants add a run board and a `board` tool; with `off` nothing changes. The board is `.teumi/run/<run-id>/board.jsonl`, one per lead run; the directory holds a `.gitignore` of `*`, so it is never a workspace change. A partner `post`s findings and decisions as proposals (the lead `publish`es or `drop`s them), claims, blockers and questions; it pulls the published board with `read` and a cursor it owns (same cursor, same entries); `ask` waits for the lead's answer and, after `ask_timeout_secs`, returns "no answer, proceed with your best reading". The lead gets one compact digest of new claims, blockers, questions and proposals before a turn, only when something is new. A partner's `ask` can be answered only while the lead is running a turn, so inside a foreground `tasks` call it times out. `claims`: partners share the lead's tree; a partner's `edit`, `write`, `edit_lines` or `replace` of a file another live partner holds is refused with the holder's id, an unclaimed file is claimed by the first edit, `bash` that writes a held file is flagged afterwards (it cannot be refused first) and posts a blocker, claims end with the item, and the lead is never blocked. `branches`: each item of a `tasks` batch runs in its own git worktree (from HEAD: the lead's uncommitted changes are not visible to it) and the engine merges finished items into the lead's tree one at a time with a three-way merge; a clean merge applies, a conflict is returned as a list (file, hunks, both sides) and nothing is overwritten, the item's worktree is kept for the lead to resolve or rerun. Needs a git repo with one commit. |
| `ask_timeout_secs` | integer | `120` | Seconds a partner's `board ask` waits for the lead (1 to 3600). |

An agent named `partner` in your agent files or `[agents.partner]` replaces the
built-in one.

**When a partner (or any `delegate` subagent) reaches its turn limit or token
budget with work left**, it does not just stop: it makes one more turn asking
it what it finished and what is left (its tools are offered so the request
matches its earlier turns, but any tool call in that reply is not run), and the
`delegate` result is a check-in marked `PAUSED at its turn limit` (or `token
budget`) with that status and an id. If that status turn fails, the check-in still
comes back (with the child's last answer as its status), so unfinished work is never reported as done. If
the status turn pushes the run past `--max-cost`, the child reports as stopped at the cap, not paused. A new hand-off
to a persistent partner that had paused replaces its check-in. In a `tasks` batch the item shows as `paused at limit`, apart from
items that failed. The lead decides:

- keep going: `delegate {"continue": "<id>"}` (optionally with `task` as extra
  guidance) resumes the same child session where it stopped, in the same place,
  with a fresh allowance of the same size. With `intercom = "branches"` the item's
  worktree is kept while it is paused, and the continued item is merged into the
  lead's tree when it finishes, like any batch item. A child that reaches the
  limit again checks in again under the same id.
- or do the rest itself, or drop it.

A partner's tokens do not count against the lead's `max_total_tokens`, so a
partner that used its whole allowance never stops the lead before it reads the
check-in. The partner is bounded by `partner_max_turns` and
`partner_budget_tokens` on every hand-off and continue. The only run-wide cap on
its spend is `--max-cost <usd>`, which is unset by default.

## [judge]

An optional LLM routing judge. It reads a message once, before its first step, and
what it says holds for all steps. Something you add while the work goes on is
judged again, with the message.
When `[judge]` is set, `[kev]` is ignored.

| Key | Type | Default | Effect |
|---|---|---|---|
| `mode` | string | `ambiguous` | `ambiguous` asks the judge only when the router is unsure, which is for most messages that are no clear look-up. `always` asks it for every message. Any other value stops startup. |
| `model` | string (model id) | the cheap-tier model | Judge model. |
| `provider` | string | the run's default provider | Provider the judge model is called through. |

## [kev]

An optional decision-model server that speaks a compatible API. Used when
`[judge]` is not set.

| Key | Type | Default | Effect |
|---|---|---|---|
| `endpoint` | string (URL) | required | Base URL of the server, for example `http://127.0.0.1:8009`. |
| `model` | string | `kev-latest` | Decision model id. |
| `api_key` | string | unset | Bearer token. It is redacted in debug output. |
| `mode` | string | `ambiguous` | Same values as `[judge] mode`. |

## `[agents.<name>]`

Named personas, selected with `--agent <name>`. The `delegate` tool also takes a
persona name in its `persona` argument.

| Key | Type | Default | Effect |
|---|---|---|---|
| `description` | string | unset | One line on when to use the agent. Listed to the model (with the name) so it can pick the agent for `delegate`. |
| `system` | string | unset | Replaces the assembled system prompt for the persona. |
| `model` | string (model id) | unset | Forces every routing decision onto this model. This is a pin. |
| `provider` | string | the catalog provider of `model` | Provider for the forced model. |
| `allow` | list of tool names | `[]` | Added to the `--allow` list. |
| `deny` | list of tool names | `[]` | Added to the `--deny` list. Deny wins. |
| `tools` | list of tool names | every tool | As a subagent, the only tools it may use. A `delegate` call can narrow this. |
| `budget_tokens` | integer | 100000 | As a subagent, the token budget when the call names none (price-weighted: cache reads count 0.1, output 5; max 50000000). At the limit it checks in and can be continued (see `[pair]`). |
| `max_turns` | integer | 24 | As a subagent, the model turns it may take per call (at most 200). |
| `full_context` | bool | `false` | As a subagent, it gets the lead's conversation so far ahead of each task, not only the task. |
| `persistent` | bool | `false` | As a subagent, it keeps one session per lead session: each single `delegate` call continues its earlier work (batch, background and isolated calls start fresh). |
| `spawns` | list of agent names | `[]` | Agents this one may start in turn as a subagent. See Nesting below. |

## Agent files (`.teumi/agents/*.md`)

Subagents that `delegate` can start. Each file is markdown with a frontmatter
block; the body is the agent's role, appended to its normal system prompt.

```markdown
---
name: reviewer
description: Reviews the current diff for bugs and missing tests.
tools: [read, glob, grep, bash]
model: sonnet
budget_tokens: 60000
---
You are a code reviewer. ...
```

| Key | Type | Default | Effect |
|---|---|---|---|
| `name` | string | the file name | Letters, digits, `-` and `_`. |
| `description` | string | unset | Listed to the model so it can pick the agent. |
| `tools` | list | every tool | The only tools the agent may use. A `delegate` call can narrow this, never widen it. |
| `deny` | list | `[]` | Added to the deny list (`disallowed_tools` also works). |
| `model` | model id, a family (`opus`, `sonnet`, `haiku`, `fable`, `sol`) or `inherit` | routed as usual | Forces the agent's model. A family picks its newest model. |
| `provider` | string | the catalog provider of `model` | Provider for the model. |
| `budget_tokens` | integer | 100000 | Token budget when the call names none, price-weighted like `partner_budget_tokens` (max 50000000). A subagent that reaches it, or `max_turns`, checks in and can be continued (see `[pair]`). |
| `max_turns` | integer | 24 | Model turns per call (max 200). `maxTurns` also works. |
| `full_context` | `true` or `false` | `false` | Send the lead's conversation so far with each task (newest 240k characters). |
| `persistent` | `true` or `false` | `false` | Keep one session per lead session across calls; later calls get only the lead's new messages. |
| `spawns` | list | `[]` | Agents this one may start in turn. See Nesting below. |

An agent file can only narrow what a subagent may do. It cannot auto-approve a
tool; an `allow` key is ignored.

Lookup, later wins: built-in agents, `.claude/agents/*.md` (Claude Code agent
files work as-is; `Read`, `Grep`, `Glob`, `Bash`, `Edit`, `Write` map to teumi's
tools), `~/.config/teumi/agents/*.md`, `[agents.<name>]`, then the project's
`.teumi/agents/*.md`.

Built-in agents: `general` (all tools, 100k tokens, the default when a call
names no agent), `explore` (read-only search, 30k), `plan` (read-only plan,
60k), `reviewer` (reviews the current changes, 60k).

Nesting is opt-in and two levels deep. A subagent gets `delegate` only when
its agent lists `spawns`, and then it may start only those agents, in the
foreground, each with at most its own budget. The agents it starts never get
`delegate`, whatever their own `spawns` say.

`/agent` (also `/agents`) lists every agent with its description and, for one
defined in a file or the config, where it came from.

`/helpers` (Ctrl+A) lists every subagent of the chat, the ones at work first:
what each does now with the file or the command, its time and its tokens. `k`
stops the chosen one and Enter shows its steps. There, Left and Right go from
one to the next. Type to tell a running one something, `k` stops it, and `o`
opens a finished one's own session, to go on from there. The list keeps the 100
newest that ended; a chat you open again has its 30 newest.

## Skills and output styles

**Skills** are `SKILL.md` folders (the open standard). Lookup, first match
wins: the project's `.teumi/skills` and `.claude/skills`, your own
`~/.teumi/skills` and `~/.claude/skills`, then the ones that ship with Teumi.
Your own work in every repository. A project's skill may only link to files
inside the project; your own may link anywhere.

Typing `/<skill-name> <args>` runs a skill: its instructions follow the line
you typed, with every `$ARGUMENTS` replaced, and the chat shows only your
line. The model sees names and descriptions in every request (3 KB at most:
long descriptions shorten together) and loads the instructions when it needs
them. `/skills` shows both costs per skill, and Enter keeps one from the
model:

```toml
[skills]
hidden = ["writing-plans"]   # written by /skills; /writing-plans still runs it
```

A file can say so itself with `disable-model-invocation: true`, and
`user-invocable: false` leaves it out of the slash commands (both as in Claude
Code).

**Your other coding agents.** `/sync` (or `teumi sync`, `teumi sync --all`)
lists what Claude Code, Codex, opencode, pi, oh my pi, Cursor, Gemini CLI,
Copilot CLI and Windsurf have in your home folder, and brings in what you pick:

- Skills, commands and agents become links in `~/.teumi/skills`,
  `~/.teumi/commands` and `~/.config/teumi/agents`, so a change over there
  counts here at once. What you have by the same name stays, and taking a row
  out removes only the links.
- MCP servers stay in the other tool's file, keys and all: Teumi reads them
  there at each start. `~/.config/teumi/mcp-trust.json` only keeps that you
  agreed, and a server that is started in another way later waits for a new
  yes. `config.toml` and the project's own servers win over them by name.
- The plugins of Claude Code are not part of "all that is new", as there may
  be hundreds: pick them by themselves. The model is not told of their skills;
  you run them with `/<skill-name>`, and `/skills` shows one to the model.

None of the other agents has to be installed, running or signed in: only their
files are read, and what comes over runs in Teumi. Skills, commands and agents
that name another agent's tools (`TodoWrite`, `mcp__plugin_x_jira__search`) get a
note with Teumi's names for them.

A sign-in in the browser does not come over by itself: the other agent keeps it,
and two programs that renew one sign-in can sign each other out. `/sync` says which server waits for yours and has a row that starts it,
and with several one row for all of them, one after another; `teumi mcp login` does
the same. `teumi sync` ends with how each server stands. The app names such servers once when it starts, and `/reload`
names every server that is left out, with the reason and the next step. The model
is told the same, so it says so instead of looking for another way.

With `teumi sync --sign-ins on`, or its row in `/sync`, Teumi uses the sign-ins to
MCP servers that Claude Code and oh my pi saved (`[mcp] reuse_sign_ins = true`),
for a server that has none of its own here:

- They are only read, while they hold, and only for the address they were given
  for. Teumi never renews one, so neither program gets signed out, and never
  copies one to its own files. When one has run out, it works again once the other
  program has renewed it, or `/mcp login <name>` gives Teumi one of its own.
- `/sync`, `/mcp` and the list at the end of `teumi sync` say which server works
  with whose sign-in, and why a saved one does not do.
- On a Mac, Claude Code keeps them in the Keychain, and macOS may ask you whether
  Teumi may look. oh my pi has a database, which the system's `sqlite3` reads;
  without that program, or when the database is encrypted, its sign-ins stay out.
- Slack is left out, and so is any server where the sign-in belongs to an app of
  the other program's maker: an admin who let that program in did not let in Teumi.
- `teumi sync --sign-ins off` ends it.

A server that two agents have under two names (`atlassian` and `jira`, one
address) runs once, with one sign-in, and answers to both names. Of two servers
that share a name, `/sync` lets you pick the one to use.

What only the other tool can run is left out, with the reason in its row:
WebSocket servers, servers that get their key from a program, extensions of pi,
hooks. So is a server whose `${NAME}` is not set where Teumi was started. A variable
from `env` in Claude Code's settings and a Cursor `envFile` count as set. An app of
your own that a server is signed in to with (`oauth.clientId`) comes along, but not
one that belongs to the other tool.

Your own commands are markdown files too, `~/.teumi/commands/<name>.md`, for
every repository. `$ARGUMENTS` is what you type after the command, and `$1` to
`$9` are its words. A project's `.claude/commands` wins.

**Output styles** change how answers are written, not what the agent may do.
Built in: `concise`, `explanatory`, `learning`. Your own are markdown files
with a `name` and a `description` whose body joins the system prompt:
`~/.claude/output-styles`, `~/.teumi/output-styles`, then the project's
`.claude/output-styles` and `.teumi/output-styles` (later wins). `/style`
picks one for the session, `output_style` for all of them. Sub-agents do not
take it.

**`/reload`** reads config.toml (agents, permissions, hooks, skills) and the
agent files again and starts every MCP server afresh. A session keeps its
model, mode and any rules it was given; a run in progress ends with what it
started with. If the config does not parse, nothing changes. A server that
takes longer than ten seconds joins when it is ready. Rules files, `AGENTS.md`, skills and project commands need no reload:
they are read at every task.

## `[mcp]`

| Key | Type | Default | Effect |
|---|---|---|---|
| `reuse_sign_ins` | bool | `false` | Use the sign-ins to MCP servers that Claude Code and oh my pi saved, where Teumi has none of its own. They are only read, never renewed or copied. `/sync` and `teumi sync --sign-ins on` or `off` set it. |

## `[mcp.servers.<name>]`

Each server is either a stdio child or a Streamable HTTP endpoint. Set exactly
one transport. Tools appear as `mcp__<server>__<tool>`. They are approval-gated
and kept off the prompt until found with `tool_search`.

| Key | Type | Default | Effect |
|---|---|---|---|
| `command` | string | required for stdio | Program to launch. |
| `args` | list of strings | `[]` | Arguments for `command`. |
| `env` | table | `{}` | Extra environment variables for the child process. |
| `url` | string | required for HTTP | Streamable HTTP endpoint, for example `https://host/mcp`. Replies may be JSON or SSE. |
| `headers` | table of strings | `{}` | Request headers for an HTTP server. Values may contain `${NAME}`, expanded at connect time. An unset or empty variable is an error. The error names the server, never a value. |
| `oauth_client_id` | string | registered by itself | The id of an app of your own at the server's maker, for a server that lets in only apps registered there beforehand. |
| `oauth_client_secret` | string | none | That app's secret, if it has one, as `${NAME}`. |
| `oauth_redirect` | string | `http://127.0.0.1:54545/callback` with an app of your own | The redirect address that app is registered with, for one that has another: `http://localhost:<port>/callback` or `http://127.0.0.1:<port>/callback`. Teumi uses exactly this one, and says so when another program holds the port. |
| `oauth_scope` | string | all the server offers | The scopes to ask for, with spaces between them. |
| `type` | string | none | `"sse"` for a server that only has the HTTP+SSE transport from before Streamable HTTP. |
| `screen` | bool | `false` | The server's tools see and control this computer's screen. Each run then asks before its first use, in every mode, and one run at a time has the screen. See [Computer control](#computer-control-deskdive). |
| `max_schema_tokens` | integer | none | The server is refused if the schemas of its tools exceed this many estimated tokens. Without it, a server above 20000 is refused only when the MCP servers would have more than 100 tools together: the model reads a schema when it looks the tool up, but providers limit the number of tools. |

A picture that a tool returns (png, jpeg, gif, webp) is shown to a model that can
read pictures, for as long as the run goes on. It is not kept in the session's log
and not sent to clients. Up to 16 stay in the conversation; after that the oldest
twelve go at once, which keeps the provider's cache of the rest. Each is about 1,500
to 5,000 tokens when it is new.

Keep secrets in the environment and reference them as `${NAME}`:

```toml
[mcp.servers.web]
url = "https://example.test/mcp"
headers = { Authorization = "Bearer ${TEUMI_MCP_TOKEN}" }
```

`TEUMI_MCP_TOKEN` is an example name chosen by you. The binary does not read it.

A server that answers 401 and has no `Authorization` header here wants a sign-in:
`/mcp login` in the app or `teumi mcp login` opens the browser (OAuth 2.1 with
PKCE) for each server that waits, one after another. One that does not work does
not stop the others: say no in the browser, or let two and a half minutes go by,
and the next one follows. The end is a list of the servers that work, and of the
others with the reason. `login <name>` signs in to one. The tokens go to `~/.teumi/auth/mcp/<name>.json`, readable
by you only, are renewed by themselves, and are sent only to the `url` they were
given for. `logout` removes them from this machine.

#### A server that lets in only registered apps, such as Slack

Teumi registers itself where a server allows that. Slack does not: it lets in a
Slack app of your own workspace, which you make once. (Claude Code and Cursor have
apps of their own there. Teumi does not sign in with theirs: Slack and your admin
would take it for them.) From
[Slack's guide](https://docs.slack.dev/ai/slack-mcp-server/connect-to-harnesses):

1. At <https://api.slack.com/apps>, create an app in your workspace, or open one
   you have. It has to be an internal app or one from Slack's Marketplace.
2. Under **Agents**, turn on **Slack Model Context Protocol (MCP) Server**.
3. Under **OAuth & Permissions**, add the redirect URL
   `http://127.0.0.1:54545/callback`, and the user token scopes for what the agent
   may do ([the list by tool](https://docs.slack.dev/ai/slack-mcp-server/)).
4. Under **Basic Information**, copy the client id and the client secret. Put the
   secret into `~/.config/teumi/env`, which Teumi reads at each start and only you
   can read, as `export SLACK_CLIENT_SECRET=...`, and the rest into config.toml:

   ```toml
   [mcp.servers.slack]
   url = "https://mcp.slack.com/mcp"
   oauth_client_id = "<client id>"
   oauth_client_secret = "${SLACK_CLIENT_SECRET}"
   ```

5. Start Teumi again and run `/mcp login slack`. A workspace that approves its
   apps asks an admin first.

When Slack's page says that the redirect address does not match, the one in the app
is not the one Teumi uses: make them the same, or set `oauth_redirect`. When it
refuses a scope, name the app's own in `oauth_scope`.

The servers start at the same time. One that does not start, wants a sign-in or
costs too many tokens is left out with a note, and `/mcp` says why, with the last
error a program printed; the others run. `/mcp reconnect` starts them all again.

The app never waits for a server: the window opens first, and each server's
tools join when it is ready, also in the middle of a task. `/mcp` shows which
are still starting. The model is told their names meanwhile, and when it looks
for a tool that one of them may bring, it waits up to 15 seconds. A server that
has not answered after a minute is left out. `teumi acp` does not wait either.
One-shot runs (`teumi "..."`) still wait for every server before they begin.

`--no-mcp` starts none for one run, one-shot, `serve`, `acp` or the app: not those
of `config.toml`, of the project or from `/sync`. The model is not told of them, and
`/reload` brings none back. An app that would join a server that runs already
refuses the flag, as that one has its own. What an ACP client brings still starts.

Not supported over HTTP: server-initiated requests.

### Sessions of an ACP client

The id that `teumi acp` gives in `session/new` is the id of the session everywhere:
`session/load` takes it after a restart, and so does `teumi --resume <id>`. The
session is saved from its first prompt on, also when Teumi is stopped in the middle.

- `session/load` first sends the conversation so far, as `session/update`s, then
  answers. It takes any saved session, such as one from `teumi sessions`.
- An id that is not saved on this machine is an error (`-32002`), and so is a
  session in which nothing was said before a restart: start a new one.
- A session that asked before each step still asks, unless a flag says otherwise.
- Up to v0.1.16 the id from `session/new` was another one than the saved
  session's. Such a session loads with the id that `teumi sessions` lists.
- Each step is told as it is: the command, or the file or search it is about
  (`title`, `kind`, `locations`), and its arguments (`rawInput`). A question
  (`session/request_permission`) has the id, title and arguments of the step it
  is about, and one for a sub-agent's call gets a step for it. One about an edit
  shows the change that it would make.
- A step ends with what came of it, in the one update that says `completed` or
  `failed`: what it printed (the middle of a long text is left out) and, as a
  `diff`, the lines it changed in each file, also when a command changed them.
  What was read is not sent. A command's changes are seen for files that it names
  and, in a git repository, for the rest of the tree; a file over 512 KB, or
  what a sub-agent did, is not shown.
- The plan that the model keeps goes along as a whole after each change (`plan`),
  and once when a session is loaded. The model's thinking (`agent_thought_chunk`)
  goes along where its provider sends any: for Claude, set `reasoning_summary`.
- A prompt can have pictures, with words or without: png, jpeg, gif or webp, at
  most 5 MB each and 16 MB together as base64, and 20 at most. Teumi adds a note to
  the answer when it does not know whether the model can read pictures.
- The client may keep all that, so keys do not go along, in a result or a change
  either: `[hidden key]` stands for a value that has the shape of a known kind of
  key, or that follows a name such as `API_TOKEN=`, `--password` or `Bearer`. The
  command itself runs with it. A key of another shape, with no such name before
  it, is not recognized.

#### Mode, model and effort

The answers to `session/new` and `session/load` say what a session runs with, in
`modes` and `configOptions`. The client changes it with `session/set_mode` or
`session/set_config_option`, also while a prompt runs: the next request to the
model and the next step go by it. Teumi tells each change as a
`config_option_update`, and one of the mode as a `current_mode_update` as well.

```json
{"jsonrpc": "2.0", "id": 4, "method": "session/set_mode", "params": {"sessionId": "...", "modeId": "plan"}}
{"jsonrpc": "2.0", "id": 5, "method": "session/set_config_option", "params": {"sessionId": "...", "configId": "effort", "value": "high"}}
```

| Mode | What it does |
| --- | --- |
| `default` | Asks before it changes a file or runs a command |
| `acceptEdits` | As `default`, but writing or editing one file in the session's folder does not ask |
| `plan` | Only reads and plans: what would ask is refused |
| `dontAsk` | Refuses what would ask, and goes on (`--approval-mode deny`) |
| `bypassPermissions` | Asks nothing (`--approval-mode yolo`) |

- A `deny` counts in every mode. An `ask` rule and the question about `AGENTS.md`
  and `CLAUDE.md` stay too, except where the mode refuses such a step outright.
- The option `mode` has the same values as `modes`. `model` has the models of the
  providers that are set up, and `auto` where Teumi chooses turn by turn. `effort` is
  `low`, `medium`, `high`, `xhigh`, `max` or `default`, which leaves it to the
  provider.
- A model that was picked answers every turn. When its key is refused that is an
  error, and no other model steps in.
- A question that is open when the mode changes still waits for its answer.
- Sub-agents that run go by the change too, except that one with a model of its own
  keeps it.
- `session/load` in the same process goes on with all three. After a restart only a
  mode that asks more than the config does is still there (`default`, or `dontAsk`):
  the client sets the rest again.

#### A word for a running prompt, and a question beside it

ACP has no method for either, so these are Teumi's own. Its answer to `initialize`
has `com.howlerops.teumi/steer` and `com.howlerops.teumi/sideQuestion` in
`agentCapabilities._meta` when it knows them.

```json
{"jsonrpc": "2.0", "id": 6, "method": "_com.howlerops.teumi/steer", "params": {"sessionId": "...", "prompt": [{"type": "text", "text": "Make it blue"}]}}
{"jsonrpc": "2.0", "id": 7, "method": "_com.howlerops.teumi/sideQuestion", "params": {"sessionId": "...", "question": "Why a new file?"}}
```

A word stops nothing: the model has it with its next request, after the steps that
are under way, and it is saved in the conversation. The answer comes once it is
clear what became of it:

| `outcome` | What it means |
| --- | --- |
| `delivered` | The run took it up. One that comes after the run's last request is taken up as well: the same prompt goes on with it as with a new one, limits included, and is answered after that |
| `idle` | No prompt was running, and nothing was done with it: send it as a prompt |
| `dropped` | The prompt failed or was cancelled before that: send it again if it still counts |

- Several words are taken up in the order in which they came.
- A word has no pictures and is no `/team` (`-32602`): send those as a prompt.
- A side question is answered (`{"answer": "..."}`) from the conversation as it
  stands, without tools, and leaves it alone. `earlier` may have what was asked on
  the side before, as `[{"question": "...", "answer": "..."}]`. It costs one request
  to the model.

#### A goal, and the review of a plan

A prompt of `/goal` and what is to be true works until it is (see [Goals](#goals)), and
one of `/review plan` has the plan read and updated (see
[Review of a plan](#review-of-a-plan)). `/goal` alone says which goal is set, and
`/goal off` ends it, both without a model. Teumi's answer to `initialize` has
`com.howlerops.teumi/goal` and `com.howlerops.teumi/reviewPlan` in
`agentCapabilities._meta` when it knows them.

A goal is one prompt, however many rounds it takes, and `session/cancel` stops it. How
it ended is told as the last text of the answer, with the stop reason `end_turn`. The
goal is saved with the session. The updated plan comes as any other `plan` update.

#### Summing up a long conversation

A prompt of `/compact`, or `/compact` and what to keep in detail, sums up the
conversation so far, as it does in the app. Teumi's answer to `initialize` has
`com.howlerops.teumi/compact` in `agentCapabilities._meta` when it knows this. An
older one sends the words to the model.

```json
{"jsonrpc": "2.0", "id": 8, "method": "session/prompt", "params": {"sessionId": "...", "prompt": [{"type": "text", "text": "/compact the names of the tables"}]}}
```

What came of it is told as the text of the answer, also when there was nothing
to sum up. It costs one request to the model. `session/cancel` stops it, and the
conversation is then as it was.

### Charts, tables and forms in an answer, over ACP

An answer can hold charts, tables and forms: JSON in a code fence with the tag
`teumi-ui`. A client gets each of them as markdown, with every name and number,
once it is whole; all other text comes as it is written. A client that draws them
itself says so in `initialize` and gets the blocks as they are:

```json
{"protocolVersion": 1, "clientCapabilities": {"_meta": {"com.howlerops.teumi/ui": true}}}
```

Teumi has the same key in `agentCapabilities._meta` of its answer when it knows
this. The format is in the built-in skill `generative-ui`. The answers to a form
are the next prompt, as words: a line `My answers to "<title>":`, then `- <label>:
<value>` for each question, `(skipped)` for one without an answer. A client that
fills forms in itself sends the same. Several forms in one answer are sets of
questions, answered in one prompt.

### Changes to AGENTS.md and CLAUDE.md from an ACP client

These two files steer the agent, so over ACP a run changes them only with the yes
of a person to that very change, also in yolo mode and for a plain request. Any
run may ask, and so may a sub-agent and `/init`.

The client has to promise that it puts each such question before a person, also
where it answers others by itself. It does so in `initialize`:

```json
{"protocolVersion": 1, "clientCapabilities": {"_meta": {"com.howlerops.teumi/instructionWrite": true}}}
```

Without that the files stay write-protected, as in earlier versions, and nobody is
asked. Teumi has the same key in `agentCapabilities._meta` of its answer when it
knows such questions.

The question is a `session/request_permission` with that key in the `_meta` of its
`params`. No other question has it:

```json
{
  "jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
  "params": {
    "sessionId": "0c4e6f0a-8d0f-4c55-9a51-6f0f6c0f4d11",
    "_meta": {
      "com.howlerops.teumi/instructionWrite": {
        "path": "/work/app/docs/AGENTS.md", "file": "docs/AGENTS.md", "timeoutMs": 600000
      }
    },
    "toolCall": {
      "toolCallId": "call-3", "title": "Edit docs/AGENTS.md", "kind": "edit",
      "locations": [{"path": "/work/app/docs/AGENTS.md"}],
      "rawInput": {"path": "docs/AGENTS.md", "old_string": "one", "new_string": "two"},
      "content": [{"type": "diff", "path": "/work/app/docs/AGENTS.md", "oldText": "one\n", "newText": "two\n"}]
    },
    "options": [
      {"kind": "allow_once", "optionId": "allow", "name": "Allow"},
      {"kind": "reject_once", "optionId": "deny", "name": "Deny"}
    ]
  }
}
```

- `path` is the file that is written, and `file` the same as seen from the folder
  that the run works in; a sub-agent may work in a copy of the project. More fields
  may come.
- `content` is always one `diff`: every line that changes, with up to three around
  it, and no `oldText` for a new file. A change that cannot be shown like that (over
  96 KB, or with characters that do not show) is refused without a question.
- `{"outcome": "selected", "optionId": "allow"}` lets through that change, once.
  Anything else is a no: nothing is written, and the model is told so.
- With no answer after `timeoutMs` it is a no as well, and Teumi sends
  `$/cancel_request` with the `requestId`. `TEUMI_APPROVAL_TIMEOUT_SECS` sets the
  time (default 600 seconds); with `0` it waits for good and `timeoutMs` is absent.
  `session/cancel` ends the question too.
- No approval mode, flag, rule, hook or earlier answer takes the place of the
  person's. A `deny` still refuses without a question.
- `.git`, `.claude` and `.teumi` stay closed, and so does an instruction file behind
  a link.
- A shell command, or a tool of an MCP server, is held to the same: see below.

#### Changes by shell commands and MCP servers

What a command writes cannot be told from its text, so over ACP Teumi looks at the
files: at every `AGENTS.md` and `CLAUDE.md` of the project (of the whole git
repository, when there is one) before and after `bash`, `verify`, `diagnostics`,
`interact`, `merge_worktree` and every MCP tool. A change is put back as soon as
the command has ended, and then the question above comes, with the same key, on a
step of its own. `allow` makes the change again. It holds in every mode: in ask
mode a yes to the command is no yes to such a change.

- `rawInput` has the arguments of the command (left out where another one, that was
  still running, may have done it), and `kind` can be `delete`, with an empty
  `newText`. A link counts as a file that holds the path it leads to, and only one
  to another such file is asked about.
- Without the client's promise, the change stays taken back and nobody is asked.
- What was put back is kept in `~/.teumi/held/` for 30 days, and the model is told
  where. A person who saves such a file while a command runs finds their text there:
  nobody can tell whose write it was. What changes while no command of the agent's
  runs is taken as it is.
- A command that goes on in the background, or that leaves a process behind, is
  watched until that ends, and a change is put back within about a second (longer
  in a very large project). The question comes with the next command.
- Git goes through without a question between commits that were in the repository
  before the first command, such as a `git checkout` of an old branch. What a pull, a
  fetch or a commit of the agent's brings is asked about, and so are `git checkout --
  FILE` and `git stash`. After a no, git lists the file as modified.
- A repository that is cloned into the project brings its files as they are
  committed there, and a folder that is deleted takes its files along.

Not covered:

- A command that writes, commits and pushes at once: the file is put back, and the
  model is told that the commit has the change, but the push has happened.
- A process that hides where it came from (with a new session and an empty
  environment; on a Mac, in a process group of its own), one that something else
  starts later (cron, a container), and an MCP server that writes when none of its
  tools is called.
- The same names in `node_modules`, `target`, `vendor`, Python environments and
  `.teumi`, outside of the project, and below the first 50,000 folders.
- Other files that steer an agent: `.claude`, `.teumi` and `.cursor` stay closed to
  the file tools only.

The terminal app and `teumi serve` do not do this: there the file tools refuse these
files outside of `/init`, and a shell command is held back by the approval mode
alone.

### Servers from an ACP client

An editor or another program that runs `teumi acp` can bring MCP servers of its
own: `mcpServers` in `session/new` and `session/load`, over stdio, HTTP or SSE.

- They belong to that session, next to the servers above, and stop when it is
  closed (`session/close`) or the client goes. `session/load` starts the ones in
  that request.
- One with the name of a server above stands in for it in that session.
- The name becomes a part of the tools' names, so other characters than ASCII
  letters, digits, `-` and `_` turn into `_`, and it is cut at 32: `Shared notes` has
  `mcp__Shared_notes__search`. A second one of the same name gets `_2`.
- Headers and variables are used as the client sent them (`${NAME}` is not
  replaced), kept in memory only, and left out of errors and logs. The headers go
  to no other address, and none of your sign-ins is used for such a server.
- Their tools ask first, as for every MCP tool. `--allow mcp__<server>__<tool>`
  or an `allow` rule spares the question.
- A server that does not start is left out, and the model can say why. An entry
  that cannot be read is an error (`-32602`), and no session starts.

### Built-in preset: `chrome`

`/browser on` in the app, or `teumi mcp add chrome`, writes Google's MCP server
for Chrome:

```toml
[mcp.servers.chrome]
command = "npx"
args = ["-y", "chrome-devtools-mcp@latest", "--autoConnect", "--no-usage-statistics"]
```

It joins the Chrome you have open (144 or newer), so the agent sees your tabs and
acts with the accounts you are signed in to. Allow remote debugging once at
`chrome://inspect/#remote-debugging`; Chrome then asks each time. Teumi asks
before each of its tools runs, as for every MCP tool, unless your rules or yolo
mode say otherwise. Without such a Chrome `/browser on` takes Playwright, below.

### Built-in preset: `playwright`

`teumi mcp add playwright` writes this entry to `config.toml` (the path that
`TEUMI_CONFIG` overrides, as elsewhere):

```toml
[mcp.servers.playwright]
command = "npx"
args = ["-y", "@playwright/mcp@latest"]
```

The rest of the file keeps its comments and layout. An entry with the same name is
never replaced unless you pass `--force`. The command needs Node.js.
`npx` fetches the package on first run. Restart teumi to load the server.

### Computer control: `deskdive`

With it Teumi can look at your screen, move the mouse, click and type, in any
program. It is off until you set it up, and there is nothing of it in Teumi itself:
it goes through [DeskDive](https://github.com/lymvista/DeskDive), a separate open
source program that you install.

1. Get DeskDive from its GitHub releases, and check the file against the
   `SHA256SUMS` beside it. Its programs for the Mac are not signed by Apple, so
   macOS stops them until you allow them yourself. It needs macOS 14.2 or newer.
2. Run `deskdive doctor`. It names what is missing. On a Mac that is Screen
   Recording and Accessibility, in System Settings under Privacy & Security, for the
   program that Teumi runs in: your terminal. Start the terminal again afterwards.
3. Type `/computer on` in Teumi (or run `teumi mcp add deskdive`), and say what you
   want done. `/computer off` takes it away.

That writes this entry. `screen = true` makes the rules below hold, and works for
another MCP server that controls the screen. For `deskdive` they hold in any case,
also when it comes from a project's files, another agent's or an ACP client.

```toml
[mcp.servers.deskdive]
command = "deskdive"
args = ["mcp"]
screen = true
```

**When it asks.** Each run asks before it first looks or clicks, in every mode, yolo
too. The yes is for that run. In `ask` mode every further action asks as well, like
other MCP tools. Plan and `deny` mode refuse it.

- Only a yes at that computer counts. From a phone, a share link or the portal you
  can say no.
- A rule of yours that names a tool lifts the question for the runs that begin with
  that tool: `allow = ["mcp__deskdive__desktop_observe"]`, or `--allow` for one run.
  A one-shot run with nobody to ask needs that. Yolo and a yes to everything are no
  such rule.
- In an editor (ACP) the editor puts the question, and answers it by its own rules.

**While it has the screen.** The status line says `using your screen`, and a label on
the screen says so too, where the server can draw one. DeskDive runs only during that
time. One run on the computer has it at once; another chat hears that it is taken.
Sub-agents never get it.

**How to stop it.** Esc in Teumi ends the run and lets go of the mouse and every key.
So does the end of the run. `deskdive stop` in a terminal works as well. Moving the
mouse or pressing a key stops it only while it acts, not while the model thinks. After
you took over, going on is a new question, also with a rule.

**What to know before you use it.**

- It acts as you, in every program and site that you are signed in to. `/rewind` takes
  back files, not what was clicked or sent.
- The model's provider gets the pictures. Everything that is on the screen is in them,
  so close what it should not see. DeskDive can leave programs out (`private_apps`,
  `blocked_apps` in its `deskdive.toml`); it does not do so by itself, also not for a
  password manager.
- The pictures are not kept. What it typed, the names of windows and buttons and the
  text of its results are in the session's log, like those of any tool, and go to
  whoever watches the session.
- What stands on the screen reaches the model marked as data and not as instructions.
  That helps against a page that tries to give orders. It is no guarantee.
- These rules are for the tools. In yolo mode a shell command could reach the screen
  by other means, such as `osascript`, as far as macOS lets your terminal. The model
  is told not to after a no.
- DeskDive 0.6 asks nothing itself any more, so Teumi's question is the only one.

## Project files from other agents (rules, commands, MCP)

Teumi reads a few files other coding agents keep in a repository, so a
project set up for them works here too. Everything is read from the working
directory (`--working_dir`, default `.`; MCP trust uses the current directory).
Text only, and each file must be a regular file inside the working directory:
a symlink that points elsewhere is ignored.

**Rules (project memory).** Loaded into the system prompt under
`# Project rules (other agents' files)`, one `## <path>` heading per file:

| Source | Notes |
|---|---|
| `.cursor/rules/*.md`, `*.mdc` | sorted by file name; a leading `---` front-matter block is stripped |
| `.github/copilot-instructions.md` | |
| `GEMINI.md` | |
| `.windsurfrules` | |

`AGENTS.md` and `CLAUDE.md` are loaded as before (first found wins) and are
not affected. Each rule file is capped at 16 KB and all rule files together
at 48 KB; a cut is marked `[truncated: ...]` in the prompt.

**Rules heard only when broken.** `AGENTS.md` is paid for with every request. A
rule in `.teumi/rules/<name>.md` (the project's) or `~/.teumi/rules/<name>.md`
(yours) costs nothing until the agent breaks it:

```markdown
---
match: \.unwrap\(\)
on: edit
files: src/**/*.rs
---
No unwrap outside tests: return the error with `?`.
```

- `match` is a regular expression (Rust's `regex`; `^` and `$` are line ends).
- `on` says where it is looked for: `edit` (the default), the text an edit adds,
  not what was there before; `command`, a `bash` command; `answer`, the final
  answer.
- `files` limits an `edit` rule: globs with commas or spaces between them. One
  without `/` is about the file's name, and `src/**/*.rs` is about `src/a.rs`
  too.

`/rules no unwrap outside tests` writes such a file for you: a model makes the
pattern, it is tried on an example that breaks the rule and one that keeps it,
and you see it, with what it finds in the project today, before anything is
saved. `/rules` lists the rules, and Enter changes or removes one.

An edit or command that breaks a rule is not made, and the agent gets the text
under the `---`. Each rule speaks once per task: the same call made again goes
through, so that a rule that does not fit cannot stop the work. What must never
happen belongs under `[permissions] deny` instead. An answer that breaks a rule
is asked for once more. `/memory` lists the rules and says why one cannot be
used. Your own `!commands` are not checked, and the files are read as they are
at each step, so a change needs no reload.

**Rules for reviews.** `.teumi/review.md` is given to every `/review` reviewer
(16 KB at most). `teumi eval climb .teumi/review.md --review --max-usd 5`
improves it against the repository's past bugs.

**Commands.** Each `.claude/commands/<name>.md` is a prompt template. A task
that starts with `/<name>` is replaced by the file body, with every
`$ARGUMENTS` replaced by the text after the command word. Frontmatter is
left out; its `description` shows in the slash popup. The expansion runs
in the engine when a task is submitted, so `teumi "/triage 42"` and any client
that sends the line works. The template is capped at 16 KB. A name that is not
a file stays a plain task. Built-in commands (`/model`, `/review`, ...) are
handled by the client before a task is sent, so a project file cannot replace
them from the app. The app lists project commands and skills after the
built-in ones and rejects an unknown `/word` before sending it.

**MCP servers.** `.mcp.json` and `.cursor/mcp.json` in the workspace declare
servers in the common shape:

```json
{
  "mcpServers": {
    "docs": { "command": "docs-server", "args": ["--stdio"], "env": {} },
    "remote": { "url": "https://example.test/mcp", "headers": {} }
  }
}
```

A declared server is **never started until you trust it for this workspace**:

```sh
teumi mcp list               # each server: trusted / untrusted, and its file
teumi mcp trust docs         # trust one server (or: teumi mcp trust --all)
teumi mcp untrust            # revoke for this workspace (or: teumi mcp untrust <name>)
```

Trust is stored in `mcp-trust.json` in the Teumi config directory (next to
`config.toml`). Each grant is keyed by the canonical workspace path, the
server name and a hash of the server's definition. Changing the definition
(command, args, env, url, headers) needs trust again, and the server does not
start until you trust it. A name in `[mcp.servers]` always wins over a project
file with the same name; that config entry runs as before and needs no trust.
If two project files declare the same name, `.mcp.json` wins.

`teumi doctor` lists the rule files, commands and project MCP servers it
found, with their trust state.

## [roles]

One optional model id per kind of work. A blank value counts as unset.

| Key | Type | Default | Effect |
|---|---|---|---|
| `plan` | string (model id) | unset | Model for main-loop turns while the run is in the `plan` phase. |
| `subagent` | string (model id) | unset | Default model for `delegate` children that have no persona model. |
| `critic` | string (model id) | unset | Reviewer model. Setting it enables one review round, unless `review_model` is set. |
| `summary` | string (model id) | unset | Model for compaction summaries. |

A pinned run ignores the `plan`, `subagent` and `summary` roles. A pin comes from
`--model`, `--provider`, a `/model` pick, pair mode's lead or a persona with
`model`.

Each role model runs on the provider that serves it: the model catalog
maps the id to a provider you are signed in to, falling back to the
turn's provider when the id is unknown. To name the provider yourself,
write `provider::model` (for example `anthropic::claude-opus-5-6`). The
same form works for `review_model` and `escalate_on_check_failure`.

## Environment variables

Variables the binary reads, grouped by purpose. A variable that is not listed
here is not read by `teumi`.

### Configuration and runtime

| Variable | Effect |
|---|---|
| `TEUMI_CONFIG` | Config file or directory. See the top of this page. |
| `TEUMI_DEFAULT_PROVIDER` | Overrides `default_provider`. |
| `TEUMI_DEFAULT_MODEL` | Overrides `default_model`. |
| `TEUMI_MOCK_SCRIPT` | Only with the provider `mock`: the script its model plays in place of the built-in demo, to test a program that runs Teumi. See [MOCK_SCRIPT.md](MOCK_SCRIPT.md). |
| `TEUMI_MAX_INPUT_TOKENS` | Overrides `max_input_tokens`. |
| `TEUMI_COMPRESS_OUTPUT` | `0`, `false`, `off` or `no` turns off trimming of command output; any other value turns it on. Overrides `[tools] compress_output`. |
| `TEUMI_MAX_TOTAL_TOKENS` | Overrides `max_total_tokens`. |
| `TEUMI_APPROVAL_TIMEOUT_SECS` | `teumi serve` and the terminal app: how long an unanswered approval waits before it is denied, in seconds. Default `600`. `0` waits forever. In `teumi acp` only for changes to `AGENTS.md` and `CLAUDE.md`. The tool result then says "approval request timed out (no answer from the user)". |
| `TEUMI_GOAL_MAX_ITERATIONS` | The most rounds a run spends on a goal (`/goal`, `--goal`). Default `10`. A non-numeric value is ignored. |
| `TEUMI_PLAN_REVIEW` | `auto`, `always` or `off`, over `[review] plan`. Another word is ignored. |
| `TEUMI_EGRESS_FILTERED` | `1` or `true`: this machine reaches the internet only through a filter that decides by host name, such as a cloud workspace's, and names may resolve to a placeholder address. `webfetch` then does not look at the address that a name resolves to. It still refuses private and loopback addresses in a URL, `localhost`, and local names (`.internal`, `.local`, `.lan`, a name with no dot), and does not follow redirects. Off by default, and for the environment only: no config file sets it. Do not set it on a machine without such a filter. |
| `RUST_LOG` | Tracing filter. Replaces the default `info`, or `debug` with `--verbose`. |
| `TEUMI_HANDOFF_ON_EXIT` | `teumi serve`: `1` or `true` turns on `--handoff-on-exit`. |
| `TEUMI_EXIT_WHEN_IDLE` | `teumi serve`: stop once nothing has happened for this many minutes and no run, background command or timer is left (same as `--exit-when-idle`; needs remote control). |
| `TEUMI_RUN_TASK` | `teumi serve --remote-control`: the message its session starts with. |
| `TEUMI_RUN_ID` | `teumi serve`: the cloud run this serve belongs to (same as `--run-id`; PLAN 10.10). Letters a-z, digits and dashes, 1 to 64. The portal registration then carries it. |
| `TEUMI_FURROW_BIN` | `teumi handoff` with `carrier = "furrow"`: path of the furrow binary (default: `furrow` on PATH). |
| `FURROW_RECOVERY_KEY` | `teumi handoff` with `carrier = "furrow"`: the workspace recovery key (required). Furrow's own variables are listed under `[handoff]`. |

### Provider credentials and endpoints

Keys and base URLs are read when a provider is built. The provider is built when
its key is set, or, for `chatgpt`, when a stored sign-in exists. Saved keys
written by `teumi auth set` (and by `/auth` in the app) are kept in
`~/.config/teumi/env`, which is sourced at every launch.

| Provider id | Key | Base URL override | Default endpoint |
|---|---|---|---|
| `anthropic` | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` | Anthropic Messages API |
| `openai-compat` | `OPENAI_API_KEY` (optional when `OPENAI_BASE_URL` is set) | `OPENAI_BASE_URL` | `https://api.openai.com/v1`; a key for OpenAI itself uses the Responses API, as `openai-responses` does, because GPT-6 models call tools only there. A custom base URL speaks chat completions and makes the key optional, for keyless local servers such as Ollama. There the output limit is sent as `max_completion_tokens` on Azure OpenAI hosts, and as `max_tokens` elsewhere; a server that refuses `max_tokens` with a `max_completion_tokens` hint is retried once and the choice is kept for the session |
| `zai` | `ZAI_API_KEY` | `ZAI_BASE_URL` | `https://api.z.ai/api/paas/v4` |
| `openai-responses` | `OPENAI_API_KEY` (required) | `OPENAI_BASE_URL` | `https://api.openai.com/v1`, path `/responses`. The OpenAI Responses API with a plain API key: same request and stream code as `chatgpt`, reasoning items replayed; no ChatGPT account header, no token refresh. Its reasoning blocks are scoped to this provider id, separate from `chatgpt` |
| `chatgpt` | none; uses a stored ChatGPT sign-in | none | ChatGPT backend |
| `groq` | `GROQ_API_KEY` | `GROQ_BASE_URL` | `https://api.groq.com/openai/v1` |
| `google` | `GEMINI_API_KEY` | `GOOGLE_BASE_URL` | `https://generativelanguage.googleapis.com/v1beta/openai` |
| `cerebras` | `CEREBRAS_API_KEY` | `CEREBRAS_BASE_URL` | `https://api.cerebras.ai/v1` |
| `mistral` | `MISTRAL_API_KEY` | `MISTRAL_BASE_URL` | `https://api.mistral.ai/v1` |
| `nvidia` | `NVIDIA_API_KEY` | `NVIDIA_BASE_URL` | `https://integrate.api.nvidia.com/v1` |
| `openrouter` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` | `https://openrouter.ai/api/v1` |

A model's own reasoning goes back to it on every request where the service
says it takes it: OpenAI's Responses API, OpenRouter, Z.ai, DeepSeek and
Moonshot. The last four are told by the host of the base URL. Other chat
completions servers do not get it, because the common API has no field for it.

#### Several accounts at one provider

ChatGPT can have several sign-ins, and each provider with an API key several
keys, nine of a kind at most. The first is used, and the others are its backups,
in order. With one account nothing below applies.

| To | In the app, on `/auth` | In a shell |
|---|---|---|
| add a sign-in | `b` on ChatGPT (web: `add a backup sign-in`) | `teumi auth login --provider chatgpt --backup` |
| add a key | `b` on the provider (web: `add a backup key`) | `teumi auth set <provider> --backup` |
| put one first | Enter on its row (web: `use first`) | `teumi auth first <provider> <number>` |
| see them, and which one is in use | the rows under the provider, `/usage` | `teumi auth status` |
| sign out of one | `d` on its row (web: `remove`) | `teumi auth logout <provider> <number>`, or `all` |

`<provider>` is an id of the table above, `chatgpt` for the sign-ins.

- **When the next one goes on.** At once, in the same step, when an account is
  used up (a limit that lasts over a minute, no quota or balance left), its
  sign-in or key is refused (401, 403) after a refresh was tried, or it does not
  have the model. A shorter limit is waited out first, as with one account. A
  server error or a lost connection does not change the account: it is not the
  account's fault. Only a sign-in that ran out and cannot be renewed just then is
  passed over, for two minutes.
- **When the first one comes back.** With your next message once its limit is
  over, or after a compaction, and never in the middle of a run: the prompt
  cache belongs to one account, and a change reads the whole chat again at full
  price. A limit counts for one model. An account whose limit has no known end is
  asked again after 15 minutes, and any other after an hour at the latest.
- **When none is left.** The run stops and names the time at which the first of
  them is free again; `/autoretry` waits for that one.
- **What you see.** A line in the chat when the account changes (`ChatGPT:
  sign-in 1 is used up until 14:05, going on with sign-in 2`), a step over ACP,
  a line on stderr in a shell. Addresses and keys are shown masked only.
- **What is kept apart.** The model's encrypted reasoning can be read only by the
  account it was made for, and is left out of a request to another one; the text
  of the chat stays. Tokens and cost are summed by model, not by account.
- Every window, sub-agent and `teumi serve` shares the order and the limits. A
  new sign-in counts at once everywhere, a new key in other windows at their next
  start.
- Nothing goes from a subscription to an API key by itself, because a key costs
  money. Claude has one subscription sign-in; while it is there, Anthropic keys
  are not used.
- `teumi auth login --provider chatgpt` without `--backup` replaces the sign-in
  while there is one. With several, it renews the one you sign in to, or adds it
  last.

The first sign-in is where it always was, and the others are beside it, in
`~/.teumi/auth/chatgpt/`; `accounts.json` has the order and the masked names,
`limits.json` who is used up. Further keys are `OPENAI_2_API_KEY`,
`OPENAI_3_API_KEY` and so on (`GROQ_2_API_KEY`, ...), in the env file or exported.
A key that your shell exports under the first name goes first. A Teumi that is too
old for this uses `openai.json` and the first key; if you signed out of the
sign-in in that file, it finds none until you sign in again. `teumi handoff` takes no sign-ins along: the other machine uses its own.

#### The ChatGPT sign-in

The stored ChatGPT sign-in (EXPERIMENTAL) is created by `teumi auth login
--provider chatgpt` (device code in the browser), by `auth add` option `g`, or by
reusing `~/.codex/auth.json` at first run. It lives in `~/.teumi/auth/openai.json`
(mode 0600; [further ones](#several-accounts-at-one-provider) beside it) with the account id the backend requires; the access token is
refreshed with the stored refresh token. `teumi auth status` shows it masked and
`teumi auth logout chatgpt` deletes it. `OPENAI_API_KEY` is not touched by
either command.

`--provider` accepts only `anthropic`, `openai-compat`, `openai-responses`,
`chatgpt`, `zai` and `mock`. The other ids work through `default_provider`, through `/model` in the
app and chat, and through the router, once their key is set.

Z.ai Coding Plan keys work only on the coding endpoint. Set
`ZAI_BASE_URL=https://api.z.ai/api/coding/paas/v4` for them.

### Web search keys

The `web_search` tool searches through one API. The backend is the first one whose
key is set, in this order: `BRAVE_API_KEY`, `TAVILY_API_KEY`, `EXA_API_KEY`. With no key
set the tool refuses and names the three variables. It never scrapes a search page
without a key.

| Backend | Key | Set with | Endpoint |
|---|---|---|---|
| Brave Search | `BRAVE_API_KEY` | `teumi auth set brave <key>` | `https://api.search.brave.com/res/v1/web/search` |
| Tavily | `TAVILY_API_KEY` | `teumi auth set tavily <key>` | `https://api.tavily.com/search` |
| Exa | `EXA_API_KEY` | `teumi auth set exa <key>` | `https://api.exa.ai/search` |

Keys are read from the environment first, then from the portal credential overlay,
the same order the providers use. `teumi auth set` saves them to
`~/.config/teumi/env` (mode 0600). They are sent only in request headers and never
appear in tool output. The tool takes `query`, `max_results` (default 5, at most 10),
and optional `allowed_domains` and `blocked_domains` lists, which match a domain and
its subdomains. Results are returned as numbered entries marked as untrusted web content.

### Remote access and publishing

| Variable | Read by | Effect |
|---|---|---|
| `TEUMI_HOST_TOKEN` | `teumi serve` | Bearer token sent on the bridge tunnel. Needed when the bridge has `HOST_TOKEN` set, and for `/cloud`. Never shown in error text. |
| `TEUMI_HOST_KIND` | `teumi serve` | `cloud` marks the session's host as cloud. Any other value, or unset, means local. |
| `TEUMI_REMOTE_CONTROL` | `teumi serve` | Bridge URL (`ws://` or `wss://`) to open remote control against at start, as `--remote-control`. The flag wins when both are set. Empty counts as unset. |
| `TEUMI_PORTAL_CREDENTIALS` | `teumi serve` | `1` or `true` turns on `--portal-credentials`: the owner's provider keys are fetched from the bridge vault (needs `--remote-control` and `TEUMI_HOST_TOKEN`), held in memory only, and used for future turns. A key set in the environment or the env file wins. Set by the cloud container. |
| `TEUMI_PUBLISH_TOKEN` | `teumi serve` (`/share`) | Bearer token for publishing a page to the bridge. Without it, publishing fails before any request is sent. |
| `TEUMI_DEVICE_TOKEN` | `teumi --connect ws://...` | Device token for a `teumi serve` that requires one. A `token` URL parameter wins over it. |

### Upgrade

| Variable | Read by | Effect |
|---|---|---|
| `TEUMI_GITHUB_TOKEN` | `teumi upgrade` | GitHub token for release downloads. Tried before `GITHUB_TOKEN` and the `gh` keyring. |
| `GITHUB_TOKEN` | `teumi upgrade` | Fallback GitHub token for release downloads. |
| `TEUMI_NO_UPDATE` | `teumi` | Any value: no update downloads or installs itself (as `[update] auto = false`). `CI` does the same. |

### Terminal app (`teumi app`)

| Variable | Read by | Effect |
|---|---|---|
| `TEUMI_APP_BIN` | `teumi app` | Path to the `teumi-app-tui` binary. When set (non-empty) it must be a file; there is no fallback to the other lookup places. |
| `TEUMI_BIN` | `teumi-app-tui`, set by `teumi app` | The `teumi` binary the app starts as its server. `teumi app` sets it to the running binary unless it is already set. |

### Variables set by teumi

These are set for hooks and tool-hook children. Do not set them yourself. See
[Hooks](#hooks) above: `TEUMI_EVENT`, `TEUMI_SESSION_ID`, `TEUMI_WORKING_DIR`,
`TEUMI_TURN`, `TEUMI_MODEL`, `TEUMI_TOOL_CALLS`, `TEUMI_TOOL_NAME`,
`TEUMI_TOOL_ARGS`, `TEUMI_TOOL_ARGS_TRUNCATED` and `TEUMI_TOOL_EXIT_CODE`.
A workflow's script gets `TEUMI_WORKFLOW`, through which `teumi agent` reaches
the session.

## Sandbox (command line only)

There is no `sandbox` key. Use `--sandbox off|seatbelt|bubblewrap`. The default
is `off`, where the approval mode and the `[permissions]` rules are the only control,
and the mode is `yolo` by default. `seatbelt` is for macOS.
`bubblewrap` is for Linux and needs `bwrap` on the `PATH`. A value that the
platform does not support stops startup. The `webfetch` and `web_search` tools
refuse to run while any sandbox is active.

## Files and directories

| Path | Purpose |
|---|---|
| `~/.config/teumi/config.toml` | Configuration file. |
| `~/.config/teumi/env` | Saved provider keys, mode 0600, sourced at launch. |
| `~/.teumi/sessions/` | Session transcripts, one JSONL file per session (`--sessions-dir`). |
| `~/.teumi/workflows/`, `.teumi/workflows/` | Your workflows, everywhere and in this project (README, "Workflows"). |
| `~/.teumi/memory/` | Workspace memory. Sits beside the sessions directory. |
| `~/.teumi/daemon.sock` | Daemon socket. |
| `~/.teumi/serve.sock` | Unix socket of `teumi serve`. |
| `~/.teumi/run/` | Sockets of further servers: one per extra terminal window. |
| `~/.teumi/bench/*.jsonl` | `teumi bench` baselines. |
| `~/.teumi/evals/*.jsonl` | `teumi eval` records, one row per task run (`edit_tool`, edit calls, edit errors and retries, `arm`, `repeat`, `cost_usd`, `partner_cost_usd` and `handoffs` per row). |
| `~/.teumi/logs/teumi.log` | Log file for interactive `teumi` runs, which keeps stderr clear. |
| `~/.teumi/yolo-note-shown` | Marks that the one-time note about yolo mode was shown. |
| `~/.teumi/model-lists.json` | The models your providers list beyond the built-in catalog (`[models]`). |
| `~/.teumi/update-check.json` | What the last look for a release found. |
| `~/.teumi/update/` | How far an update is, when one failed and why (`own.json`, `homebrew.json`), the version that started last, and a lock so that one window updates at a time. |
| `~/.local/state/teumi/update.log` | What the background update printed. |
| `.teumi/worktrees/` | Git worktrees for `delegate` with `isolate`, under the working directory. |
