# Teumi

A terminal-first AI coding agent in Rust, built on one thesis: **the model decides
how smart the agent is; the harness decides how fast, safe, and expensive that
intelligence is to use.** Read the founding document in [PLAN.md](PLAN.md); the live
work ledger is [LEDGER.md](LEDGER.md); the configuration reference is
[docs/CONFIG.md](docs/CONFIG.md).

> **Teumi was called Modron until 2026-12.** The old name keeps working while you
> move over: the `modron` command is a link to `teumi`, `MODRON_*` environment
> variables are still read (`TEUMI_*` wins when both are set), and `~/.modron`,
> `~/.config/modron` and the state directory are moved to their `teumi` names on
> first run. See [Renamed from Modron](#renamed-from-modron).

Status: version 0.1.3 (`[workspace.package]` in Cargo.toml). One `teumi` binary
provides one-shot runs, a multi-turn REPL (`teumi chat`), the terminal app
(`teumi tui`, also the default when you run `teumi` alone in a terminal; it starts `teumi-app-tui`), a
remote-control server (`teumi serve`), and an editor protocol server (`teumi acp`).
Work in progress on the clients and remote access is tracked in LEDGER.md, Program U.

## What is new

One line per feature. The detail is in the linked document.

- **Steer and queue during a run.** A message sent to a running session is injected at
  the next safe point, between model turns. A queued message starts as the next run
  after a successful finish. Protocol frames `steer`, `enqueue` and `dequeue`; the NSH
  app uses them, the old terminal UI never did. See [docs/PROTOCOL_V2.md](docs/PROTOCOL_V2.md) section 2.
- **Plan phase.** `/plan` (or Shift+Tab) looks around and changes nothing: it reads, runs
  commands that only read (`git log`, `ls`, `rg`), looks things up on the web and sends
  the explore agent. Every other gated tool is refused. It ends on a plan that waits for
  your yes, also when you close the app meanwhile. See PROTOCOL_V2.md section 3.
- **Sub-agents (`delegate`).** A subtask runs as a child with its own transcript, a named
  agent (built-in `general`, `explore`, `plan`, `reviewer`, or your own agent files, including
  Claude Code's `.claude/agents/*.md`), and optional `background` and `isolate` modes. One call
  can pass `tasks` (up to 8, 4 at a time) with a shared `context` and get one combined result;
  several delegate calls in one turn also run concurrently. A child's approval requests go to the parent's approver
  while the parent run is live. Clients can steer or kill one live child. Details:
  PROTOCOL_V2.md section 4.
- **Reviewer pass and claim checks.** A run that finishes with a diff gets one tool-less
  review of that diff on `review_model` (or the `critic` role). Findings can be fed back for
  up to `review_max_rounds` rounds. Non-LLM claim checks run on the final answer.
  See CONFIG.md.
- **Permission rules.** `[permissions]` lists `allow`, `ask` and `deny` rules per tool and
  path or command pattern. Deny beats ask beats allow. See CONFIG.md.
- **Lifecycle hooks.** `[hooks]` runs shell commands before and after each tool call, and
  at the start of a run and after each turn. `pre_tool` can veto a call. See CONFIG.md.
- **Reasoning effort.** `effort` in config or `--effort` (`low`, `medium`, `high`, `xhigh`,
  `max`). It is not yet checked against a live provider. See CONFIG.md.
- **`web_search` tool.** On demand (found with `tool_search`) and approval-gated. It needs one of
  `BRAVE_API_KEY`, `TAVILY_API_KEY` or `EXA_API_KEY` (the first one set is used, in that order);
  with none set it refuses, and it never scrapes a search page. Returns up to 10 numbered
  results (title, url, snippet) with optional `allowed_domains` and `blocked_domains`. Keys are
  set with `teumi auth set brave|tavily|exa`. See CONFIG.md.
- **`edit_lines` and `webfetch` tools.** Both are on demand (found with `tool_search`) and
  approval-gated. `edit_lines` replaces a line range only if every line still matches the
  hash that `read` returned with `line_hashes`. `webfetch` fetches one public http(s) URL,
  refuses private and loopback addresses, follows no redirects, and refuses to run under a
  sandbox.
- **MCP over HTTP.** `[mcp.servers.<name>]` accepts a `url` (Streamable HTTP) with header
  templates `${NAME}`, alongside stdio `command` servers. See CONFIG.md.
  `teumi mcp add playwright` writes a browser-automation preset entry (Playwright MCP through
  `npx`) into the config; it refuses to replace an existing entry without `--force`.
  Pictures that a tool returns are shown to models that can read them.
- **Wake and notify (protocol).** A session holds at most one scheduled wake (one-shot or
  recurring) through the `wake` and `cancel_wake` frames. The server sends `notify` frames
  for done, failed, plan, wake and approval requests. Push delivery to phones is not built.
  See PROTOCOL_V2.md section 6.
- **Compaction and the context gauge.** Autocompaction summarises older history when the
  context nears its window. The `compact` frame compacts an idle session on demand, and the
  server reports the context size for the status display. The gauge is empty until the first
  run or compaction in a server process.
- **Named model roles.** `[roles]` picks models for the plan phase, sub-agents, the critic
  reviewer and compaction summaries. See CONFIG.md.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/howlerops/teumi/main/install.sh | bash
# or from source:
cargo install --locked --git https://github.com/howlerops/teumi teumi-cli
# Homebrew (Apple silicon macOS, x86_64 Linux):
brew tap howlerops/tap
brew trust --formula howlerops/tap/teumi   # Homebrew 7+ asks once before loading a third-party tap's formula
brew install howlerops/tap/teumi
```

The installer puts `teumi` and `teumi-app-tui` in `~/.local/bin` (or
`$TEUMI_INSTALL_DIR`) and a `modron` link to `teumi`. The repository moved from
`jbeck018/modron` to `howlerops/teumi`; GitHub redirects the old URLs, and the
installer and `teumi upgrade` fall back to the old name, so older commands and
installs keep working.

## First run & auth

With no provider configured, `teumi`, `teumi tui` and `teumi app` still open
the app. The `teumi serve` it starts runs with no provider (a "no provider"
state, not an exit with status 1), and the app opens a two-step setup:

1. **Provider.** The provider list with each one's auth kind. Enter on a
   browser sign-in (Anthropic subscription, ChatGPT, Z.ai) starts the flow; Enter
   or `k` on a key provider opens a masked key field that saves through
   `auth_set_key`. A pinned `--provider anthropic` with no key says so in one
   line at the top (`anthropic: no API key - add one below`), not by pointing at a
   log.
2. **Default model.** The models of the provider you just set up; Enter picks
   one for this session and saves it as the default for new sessions.

The server rebuilds its providers from the new credential, so there is no
restart and you land in the chat. Esc skips a step (a submit with no provider
says why); everything else (theme, approvals, effort) stays at its default and
lives in `/settings`.

Before the app opens, bare `teumi` checks for sign-ins other agent CLIs
already hold on this machine and offers one-press reuse, only when it finds one:

- **Codex CLI**: ChatGPT tokens in `~/.codex/auth.json`
- **Claude Code**: `~/.claude/.credentials.json`, else the macOS keychain

Enter reuses the first detected sign-in; `s` falls through to the manual
provider list. The source tool keeps its copy. If it refreshes its tokens
first, re-import.

`teumi auth` manages credentials any time: `auth add` (interactive wizard),
`auth login` (Claude subscription OAuth in the browser), `auth set <provider>
[key]` (omit the key or pass `-` and it is read from stdin, so piped secrets
never touch shell history or `ps`; on a terminal the key is typed with echo off
and confirmed masked, `saved sk-ant-...AbCd`; `auth add` and the first-run key
prompts do the same), `auth status` (masked), and `auth logout
[provider]`. Saved keys live in `~/.config/teumi/env` (mode 0600), sourced on
every launch. The `/auth` command opens the same manager mid-session.

EXPERIMENTAL: ChatGPT subscription sign-in. `teumi auth login --provider chatgpt`
(also option `g` in `auth add`, and `c` in the first-run provider list) shows a code and
opens the OpenAI device page in your browser; enter the code there and Teumi
stores the tokens 0600 in `~/.teumi/auth/openai.json`, the same store the Codex
import uses, and refreshes them itself. `--provider chatgpt` then uses the
ChatGPT backend. `teumi auth logout chatgpt` deletes that sign-in. Like the
Claude subscription login this is ToS-gray and not verified against a live
account in this repository; OpenAI API keys remain the supported route.

A provider can have more than one account: the first is used, and the next one
goes on when it is used up or refused. `teumi auth login --provider chatgpt
--backup` adds a ChatGPT sign-in, `teumi auth set <provider> --backup` an API key,
and `teumi auth first <provider> <number>` changes the order (`b`, Enter and `d` on
`/auth` in the app). The chat says when it changes. Details are in
[docs/CONFIG.md](docs/CONFIG.md#several-accounts-at-one-provider).

## Daemon (persistent sessions)

```sh
teumi daemon start --provider zai --model glm-5.3-flash
teumi daemon status      # running? socket path?
teumi daemon stop
```

The daemon runs the engine on a Unix socket (`~/.teumi/daemon.sock`), so
sessions survive terminal close. RPC is newline-delimited JSON with the methods
`ping`, `send_task`, `resume_task`, `list_sessions` and `stop`.

## Diagnostics

```sh
teumi doctor    # check keys, config, git, PDF support, storage, terminal
```

`teumi doctor` also lists the project files Teumi reads from other agents:
rule files (`.cursor/rules`, `GEMINI.md`, ...), `.claude/commands`, and
project MCP servers from `.mcp.json`. Those servers start only after
`teumi mcp trust <name>`; see [docs/CONFIG.md](docs/CONFIG.md).

## Attachments (multimodal)

```sh
teumi "what's in this image?" --attach screenshot.png
teumi "summarize the spec" --attach spec.pdf --attach notes.md
```

Images (png/jpg/gif/webp) are sent as image content. Text and PDF files are
inlined as documents. PDF extraction uses `pdftotext` (`brew install poppler`).

## Upgrade

Teumi updates itself while you work. As long as the app is open it looks for a
newer release, at most once an hour, and gets it in the background: it is
downloaded, checked, and waits next to `teumi`. On a Homebrew install Homebrew
installs it beside the version you run. The bottom line then says
`Teumi v0.1.23 is ready: /restart to switch`. `/restart` goes on with the same
session in the new version, and every window you open from then on is the new
one. Windows that are open keep the version they started with.

If an update fails, the bottom line names the command to run yourself, and Teumi
tries again after an hour, then every six. A release that fails the checks is not
installed, and the line says so. What happened is in
`~/.local/state/teumi/update.log`. `[update] auto = false` or `TEUMI_NO_UPDATE=1`
turns all of this off, `brew pin teumi` stops it for a Homebrew install, and a
build from source is left alone. `/release-notes` shows what the last versions
changed.

On Homebrew this runs `brew update`, then `brew upgrade` for Teumi alone. First
the archive that Homebrew fetched has to be the one Teumi's key signed, and has
to run. The version before stays until the next update, and longer while a window
still runs it.

```sh
teumi upgrade
```

does it now. On a Homebrew install it runs `brew update` and `brew upgrade`. Otherwise it checks the latest GitHub release, downloads the platform archive and installs
both binaries it ships, `teumi` and `teumi-app-tui`, next to the running `teumi`.
Previous files are kept as `teumi.bak` and `teumi-app-tui.bak`. Both binaries must
be in the archive and the new `teumi` must run before anything is replaced, and a
failed rename puts back whatever was already swapped, so an upgrade never leaves
`teumi` without its app.
The archive is checked against the release's `SHA256SUMS` (SHA-256) before anything
is extracted or replaced; a missing manifest, a missing entry, a malformed manifest or
a digest mismatch aborts the upgrade and leaves the installed binaries untouched.
`SHA256SUMS` in turn has to be signed with the key the running `teumi` knows, so that
whoever can change a release's files still cannot get them installed; `install.sh` checks
the same signature where `ssh-keygen` is there. v0.1.8 and older are not signed and do not
check. How the key is kept: [docs/RELEASING.md](docs/RELEASING.md). The same checks hold for an update that downloads itself. Downgrades are refused, and redirects are followed only to https.
When the latest release is the version already running but `teumi-app-tui` cannot
be found, `teumi upgrade` installs that release again to repair the install.

Upgrading from 0.1.2 or older replaced only `teumi` and left `teumi-app-tui` out,
because that version's upgrade code did not know about the app. To repair such an
install by hand, extract the app from the release archive next to `teumi`:

```sh
# macOS (Apple silicon); use teumi-x86_64-unknown-linux-gnu.tar.gz on Linux
curl -fsSL https://github.com/howlerops/teumi/releases/latest/download/teumi-aarch64-apple-darwin.tar.gz \
  | tar -xz -C ~/.local/bin teumi-app-tui
```
`teumi chat` shows
an upgrade notice when a newer release exists; it looks at most once a day.

## Renamed from Modron

Teumi (a Teumessian fox kit, the mascot) is the new name of Modron. Nothing you
had needs to change on the day you upgrade:

- **Command.** `teumi` is the binary; `install.sh` and `teumi upgrade` leave a
  `modron` symlink to it. `teumi app` and `teumi tui` find `teumi-app-tui` via
  `TEUMI_APP_BIN`, next to the binary, then `PATH`, and fall back to
  `MODRON_APP_BIN` and a sibling `modron-app-tui` from an old install.
- **Environment.** Every `MODRON_*` variable has a `TEUMI_*` twin
  (`TEUMI_CONFIG`, `TEUMI_APP_BIN`, `TEUMI_DEVICE_TOKEN`, ...). `TEUMI_*` wins
  when both are set; otherwise the `MODRON_*` value is used. Hook scripts get
  both `TEUMI_TOOL_NAME` and `MODRON_TOOL_NAME` (and the other hook variables).
- **Directories.** On first run, `~/.modron` becomes `~/.teumi`,
  `~/.config/modron` becomes `~/.config/teumi` and `~/.local/state/modron`
  (or `$XDG_STATE_HOME/modron`) becomes `.../teumi`: the old directory is
  renamed and a symlink is left at the old path, so an old `modron` binary
  keeps working on the same data. If both exist the new one wins and the old
  one is not touched. If the rename fails (a read-only home, say) Teumi reads
  the old directory instead; nothing is deleted. Project directories are not
  renamed in your repository: `.teumi/skills`, `.teumi/agents` and friends are
  read first, then the old `.modron/` ones; new files (worktrees, plans)
  go under `.teumi/`.
- **Peers.** Frames, handoff refs, the bridge's cookie, headers and key
  derivation labels are unchanged where the other side parses them, so old
  clients, servers and the cloud bridge keep working (PROTOCOL_V2.md,
  "Rename compatibility").

## Release archive and install size

Each release archive (`teumi-<arch>-<os>.tar.gz`) holds `teumi` and
`teumi-app-tui`. For the rename transition every release also carries
`modron-<arch>-<os>.tar.gz`, which holds the same binaries under the names
`modron` and `modron-app-tui`: an already installed `modron upgrade` downloads
that one and keeps working. `SHA256SUMS` covers both families. `install.sh` places both in
`~/.local/bin` when the archive has the app. The terminal app is much larger than
`teumi`: the spike measured a stripped, size-optimised build at 17,081,600 bytes
(about 17 MB) before any feature trimming (`spikes/nsh-tui/RESULTS.md`, Follow-up
S2c). That is a measurement, not a promise for the shipped build.

## Build

```sh
cargo build --release
```

## Quickstart (no API key needed)

Run the agent against a scripted mock provider. This exercises the full loop
(engine, approval gate, tools, session store, budget, usage table) offline:

```sh
cargo run -p teumi-cli -- "list the rust files here and summarize" --provider mock
```

You get the assistant's answer on stdout, then a usage table with the estimated
cost and cache-hit rate, and a session transcript on disk. Progress (turn starts,
tool calls, compactions) streams to stderr. Add `--verbose` for debug detail.

To test a program that runs Teumi, the mock can play a script of your own:
[docs/MOCK_SCRIPT.md](docs/MOCK_SCRIPT.md).

### Approvals: yolo by default

On your own machine Teumi starts in **yolo** mode: it runs commands and changes files
without asking first, with the same access your user account has. Teumi says so once, the
first time, and the bottom line always shows the mode.

To be asked before each command or edit instead:

- **For one run:** `--approval-mode ask`.
- **For good:** `mode = "ask"` under `[permissions]` in `~/.config/teumi/config.toml`.
- **In the app:** Shift+Tab, or `/mode ask`; `/mode` alone lists the ways it can work, planning
  included. The session keeps it when you resume it.

Ask **prompts** (`y` once, `a` for the rest of the run, `n` to refuse). Without a terminal it
refuses and says why. `--approval-mode deny` refuses commands and edits outright.

Yolo lifts only the question. These still hold: `deny` and `ask` rules in `[permissions]`,
`--deny`, plan mode, the paths the file tools never write (`AGENTS.md`, `CLAUDE.md`, `.git`,
`.teumi`, `.claude`), the sandbox when you turn it on (it is off by default), and token and
`--max-cost` limits. A repository cannot
turn yolo on for you.

Yolo is the default for you, at your machine, and not for anyone else. When someone sends work
through a share link, the portal, or a paired device, the session goes back to asking, unless you
chose yolo yourself. Editors that drive Teumi over ACP also keep asking. See
[docs/CONFIG.md](docs/CONFIG.md#approval-mode) and
[docs/remote-control.md](docs/remote-control.md#approvals-from-elsewhere).

In the app an approval also offers `always allow cargo test in this project` (`c`)
for shell commands it can describe that way. See
[docs/CONFIG.md](docs/CONFIG.md#commands-you-always-allow).

### Interactive chat

```sh
cargo run -p teumi-cli -- chat --provider mock        # or any live provider
```

One session, many turns: each line is a task, answers stream as they arrive,
and the transcript (compaction and memory included) carries context across
lines. `/exit` or Ctrl-D quits. The session id prints for `--resume`. A token
line with the exchange count and the cumulative total follows each answer.

### The terminal app (`teumi tui`)

`teumi tui`, and bare `teumi` in a terminal, start the terminal target of the NSH
app (`teumi-app-tui`; see `teumi app` and [app/README.md](app/README.md) for its
flags, keys and server choice). It takes over the terminal and starts a `teumi serve` of
its own, or uses one you started yourself in the same folder. The old built-in terminal UI (`crates/modron-tui`) was
deleted on 2026-11-16; git history at commit `0ac5423` has it.

**Side by side.** Open as many windows as you like, in one folder or in several: each
runs its own session in its own folder and stops only itself. They share your sessions,
memory and sign-ins. A session is open in one window at a time;
`teumi --resume=<id>` joins it from another, and plain `--resume` picks the newest one
that is not open. Worktrees of all windows merge into a checkout one at a time, and a
merge you have open there is never aborted.

Old flags map to the app: `--resume` and `--connect` pick the session and the server;
`--approval-mode`, `--yolo`, `--effort`, `--goal`, `--agent`, `--sandbox`, `--allow` and `--deny` reach the
app's config. Flags with no app equivalent (`--max-turns`, `--max-cost`, `--attach`,
compaction flags) are named on stderr and ignored.

The slash commands are shared with the app (`crates/teumi-view/src/slash.rs`); `/help`
lists them. Transient notes appear in the status area and expire.

## Live usage

**Anthropic** ([get a key](https://console.anthropic.com)):

```sh
export ANTHROPIC_API_KEY=sk-ant-...
cargo run -p teumi-cli -- "explain what this repo does" --model claude-haiku-5-5
```

**Any OpenAI-compatible endpoint** (OpenAI, OpenRouter, DeepSeek, ...):

```sh
export OPENAI_API_KEY=sk-...
cargo run -p teumi-cli -- "explain what this repo does" \
    --provider openai-compat --model gpt-6.2-sol
# Optional: export OPENAI_BASE_URL=https://openrouter.ai/api/v1
```

**Ollama (local, keyless)**: a custom `OPENAI_BASE_URL` needs no API key:

```sh
export OPENAI_BASE_URL=http://localhost:11434/v1
cargo run -p teumi-cli -- "summarize this directory" \
    --provider openai-compat --model llama3.1
```

**Z.ai (GLM)**: first-class, OpenAI-compatible at `https://api.z.ai/api/paas/v4`:

```sh
export ZAI_API_KEY=...          # pay-as-you-go key: https://z.ai/manage-apikey/apikey-list
cargo run -p teumi-cli -- "list the rust files here and summarize" \
    --provider zai --model glm-5.3-flash
```

The built-in catalog includes `glm-5.4`, `glm-5.3` and `glm-5.3-flash`. For the
China mainland mirror, set `ZAI_BASE_URL=https://open.bigmodel.cn/api/paas/v4`.

**Coding Plan caveat:** GLM Coding Plan subscription keys are NOT interchangeable
with standard API keys. They work only on `https://api.z.ai/api/coding/paas/v4`
(OpenAI-compatible) and `https://api.z.ai/api/anthropic`, and they get 401 on the
pay-as-you-go endpoint above. Coding Plan holders:

```sh
export ZAI_API_KEY=<coding-plan-key>
export ZAI_BASE_URL=https://api.z.ai/api/coding/paas/v4
cargo run -p teumi-cli -- "task" --provider zai --model glm-5.4
```

Other providers (Groq, Google, Cerebras, Mistral, NVIDIA, OpenRouter) are
configured by their key variable and base URL. The full table is in
[docs/CONFIG.md](docs/CONFIG.md#provider-credentials-and-endpoints).

A family word stands for its newest model (`--model opus`, `/model sol`), and a
saved model that its provider took away runs on its successor.
`teumi serve`, and so the app, also asks each provider you have an API key for
which models it lists, once a day in the background, so a model newer than this
version of Teumi is in the picker too. See
[docs/CONFIG.md](docs/CONFIG.md#models).

## Useful flags

Flags apply to every subcommand (they are global). Config keys noted here are
described in [docs/CONFIG.md](docs/CONFIG.md).

| Flag | Meaning | Default |
|---|---|---|
| `--provider` | `anthropic`, `openai-compat`, `chatgpt`, `zai` or `mock` | config `default_provider`, else `anthropic` |
| `--model` | model that answers every turn of the run; without it and without a saved `default_model`, pair mode or the router picks | config `default_model`; see CONFIG.md |
| `--effort` | reasoning effort: `low`, `medium`, `high`, `xhigh`, `max` | config `effort`, else provider default |
| `--approval-mode <ask\|yolo\|deny>` | whether `bash`, `write`, `edit` and the other gated tools ask first, run without asking, or are refused | config `[permissions] mode`, else `yolo` |
| `--yolo` / `--approve-all` | short for `--approval-mode yolo`: a yolo you chose, so it also covers remote clients and editors | none |
| `--allow <tool>` / `--deny <tool>` | per-run tool permissions, repeatable. Deny is checked first | none |
| `--agent <name>` | run as a persona from `[agents.*]` (prompt, model, tool lists) | none |
| `--goal "<what is to be true>"` | go on until it is true: the agent says so, and a reviewer in a fresh context agrees (see [Goals](docs/CONFIG.md#goals)). At most `TEUMI_GOAL_MAX_ITERATIONS` rounds | 10 rounds |
| `--sandbox <off\|seatbelt\|bubblewrap>` | OS sandbox for mutating tool subprocesses. `seatbelt` is macOS, `bubblewrap` is Linux | `off` |
| `--max-cost <usd>` | USD spend cap for the run, enforced per turn from catalog prices | unlimited |
| `--resume[=<uuid>]` | continue a session. Bare `--resume` picks the most recent one | none |
| `--connect <target>` | drive a running `teumi serve` instead of an in-process engine: `unix`, `unix:<path>` or `ws://host:port` | in-process |
| `--max-turns` | max model turns for the run | no limit |
| `--max-input-tokens` | per-turn assembled-context cap | 180000 |
| `--max-total-tokens` | cumulative token cap for the run | no limit |
| `--compact-threshold <0..1>` | autocompaction trigger fraction | 0.8 |
| `--no-compact` | disable autocompaction for this run | compaction on |
| `--working-dir` | directory the tools run in | `.` |
| `--sessions-dir` | session store location | `~/.teumi/sessions` |
| `--attach <file>` | attach a file to the task, repeatable | none |
| `--verbose` | debug tracing to stderr | info-level progress only |

## Subcommands

```sh
teumi tui                      # terminal app, teumi-app-tui (bare `teumi` on a terminal does the same)
teumi chat                     # interactive multi-turn session
teumi serve [--listen ADDR] [--bridge URL] [--require-token] [--allow-origin ORIGIN]
                                # remote-control server; see "Remote access"
teumi pair [NAME]              # mint a device token; `pair list`, `pair revoke NAME`
teumi acp                      # Agent Client Protocol server over stdio (editors)
teumi auth add|login|set|status|logout
                                # provider credentials (API keys + OAuth);
                                #   auth set <provider> reads the key from
                                #   stdin when the key arg is omitted or '-'
teumi workflow                 # list the workflows; the app runs them (see below)
teumi agent "<task>" [--with FILE] [--tools a,b]
                                # in a workflow's script: one agent's answer
teumi mcp info <name>          # tools with schema costs, resources, prompts
teumi mcp read <name> <uri>    # read one resource from a configured server
teumi eval [--models a,b] [--filter TEXT] [--suite mini|edit|long]
            [--arms default,single,routed,pair,pair-fresh] [--repeats N]
                                # mini-swe evals: verifier-scored task suite
teumi eval review [--cases N] [--rules FILE] [--max-usd USD]
                                # does /review find this repo's past bugs?
                                #   without --max-usd it only lists them
teumi eval climb <PROMPT> (--cases FILE [--judge CMD] | --review [N]) --max-usd USD [--rounds N]
                                # improve a prompt against a score
teumi router eval              # score the model router offline
teumi bench [--models a,b] [--list] [--delay-ms N] [--json PATH]
                                # compare models on the fixed task suite
teumi usage [--last N]         # aggregate token/cost/cache-hit dashboard; subagent rows (the pair partner) priced at their own model, with a lead vs subagents split
teumi report                   # how the last week went: what repeats, fails and costs
teumi sessions [list]          # stored sessions with tokens + est. cost
teumi sessions vacuum --older-than-days N [--dry-run]
                                  # delete stale sessions ([sessions] ttl_days in config)
teumi sessions restart <id>    # same session id, fresh context
teumi traces <session>         # per-turn TurnTrace rows for one session
teumi rewind [--session ID]    # undo the last tool call that changed files
teumi rewind --list            # your messages, numbered; then go back to before one:
teumi rewind --turn N [--files-only|--conversation-only]
teumi memory list|show|forget|stats|curate
                                # inspect and forget the workspace's persistent memory
teumi daemon start|status|stop # background engine (see Daemon)
teumi doctor                   # diagnose the setup
teumi upgrade                  # replace the binary with the latest release
teumi team [-n N] [--until-verified] [--max-rounds R] <task>
                                # team mode: parallel workers in git worktrees (see below)
```

## Team mode

`/team [N] <task>` in the app, or `teumi team [-n N] <task>`, splits a task
into up to N independent items (default 3, at most 5). Each item runs as a
subagent in its own git worktree under `.teumi/worktrees/`, in parallel. The
team works on its own branch `team/<id>`, created from HEAD: items are merged
into it in item order, and a merge conflict becomes a fix item. The `[verify]`
command and the reviewer then check the team branch, and failures become items
for the next round. The run stops when a round is clean, at the fix-round cap
(`--max-rounds`, default 2), or when the token budget or spend cap is spent.
`--until-verified` raises the cap to 6. Each stage boundary (plan, round start,
merge, verify, review, round result) adds one note to the transcript.

Your branch is changed only at the end. A clean run (verify passed or not
configured, the reviewer satisfied, no failed item) fast-forwards your branch to
`team/<id>` and deletes the team branch. Any other run leaves your branch
untouched, keeps `team/<id>`, and prints the command to merge it
(`git merge team/<id>`). Items that failed keep their worktrees for inspection.
The run refuses to start when tracked files have uncommitted changes, and needs a
git repository with at least one commit.

If a run is interrupted, its worktrees and team branch are removed. A run that
was killed outright leaves its worktrees behind; the next team run removes them
for any team whose process has exited (identified by a marker file, never a
delegate or user worktree). Its `team/<id>` branch is kept, since it holds work
nobody landed; delete it with `git branch -D team/<id>` once you no longer want it.

## Workflows

A workflow is a script that drives many agents: work that repeats over a list,
parts that can run side by side, a second agent that checks the first. Any
script in `.teumi/workflows/` (this project) or `~/.teumi/workflows/`
(everywhere) is one, in any language; its first comment line is what
`/workflow` lists it with. Start it with `/workflow <name> <arguments>`, or any
script by its path: `/workflow scripts/audit.sh src`.

```sh
# Look for missing tests, one agent per folder
for dir in "$@"; do
  teumi agent --name "$dir" --agent explore \
    "Which public functions in $dir have no test? One per line, or NONE." > "/tmp/$$.${dir##*/}" &
done
wait
cat /tmp/$$.* | teumi agent --tools "" --with - "Which five matter most, and why?"
```

`teumi agent "<task>"` runs one agent on the session's model, waits, and prints
its answer; it fails when there is none. `--agent` picks one of `/agent`'s,
`--tools read,grep` narrows its tools (`""`: none), `--with <file>` gives it a
file to read first (`-`: the standard input), `--budget` caps its tokens (100k
unless set) and `--name` names its row. Eight work at once, the others wait, and
one workflow may start 200.

The script runs in the background, in the project's folder; `/tasks` shows and
stops it, and its agents stop with it. You can go on talking to the agent, which
hears what the script printed last when it ends. `/new-workflow <what it should
do>` has the agent write one. The one that comes with Teumi is `research`
(`/research <question>`); a `research` of your own takes its place.

## Cloud runs

`/cloud <task>` works on a task in a container of its own in your Cloudflare
account, on this repository, also while this computer is off. Several can go on
at once. `/cloud` lists them, with links to follow and steer them in the portal.

- `/cloud move` sends this session there with your changes, commits you have not
  pushed included; `/cloud move: <message>` has it go on with that message.
  Meanwhile the session here is read-only.
- `/cloud back` stops the run and brings the session home: the conversation, the
  files, and the commits onto your branch. `/cloud back <run>` does it for any
  run on this repository. It refuses to write over changes that are only here.
- `/cloud schedule daily 9:00 <task>` starts a new run by itself, at the times
  `/schedule` takes. `/cloud schedule off <id>` ends that.

A run clones from GitHub and leaves its work, conversation included, on the
branches `modron/handoff/<id>` there. On a public repository anyone could read
that, so `/cloud` asks for `--public` first. A run ends by itself ten minutes
after its last work, because a container costs money while it runs; its session
stays, and `/cloud wake <run>` or `/cloud back` goes on with it.

It needs your bridge (`[cloud] bridge` in config.toml) with its cloud container
([cloud/container](cloud/container)), `TEUMI_HOST_TOKEN` in
`~/.config/teumi/env`, and in the portal a GitHub token that may write to the
repository and a provider key.

## Handoff between hosts

`teumi handoff export` moves one session from this host to another: it
commits the working tree (not ignored files) and the session log to git refs
`modron/handoff/<id>` and `modron/handoff/<id>-session` (the old prefix is
kept on purpose: the importing side parses it, see PROTOCOL_V2.md; import also
accepts `teumi/handoff/`), pushes them to
`origin`, and marks the session handed off here. On the other host,
`teumi handoff import <id>` fetches them, checks the tree out without
switching branches, and restores the log. The cloud container accepts
`HANDOFF_REF` and runs that import before `teumi serve`. See
[docs/HANDOFF.md](docs/HANDOFF.md).

## Moving a chat

`/move <folder>` takes a chat to another folder on this machine, and it goes on
there with its history, plan, goal and queue. It waits for the agent to be idle.
The model is told once where it is, so paths from before the move are not taken
for files of the new folder. The chat opens in that folder again, whichever
window opens it, and `teumi --resume <id> "task"` runs there too.

| | Another work tree of the same repository | Another project |
|---|---|---|
| Approvals, `/mode`, secrets | go along | back to how a new chat starts; what you had denied stays denied |
| Agents, MCP servers | go along | those of the new folder; its own servers only if you trusted them there |
| Loop or schedule | goes along | turn it off first |
| Rules, skills, commands, output styles | of the new folder | of the new folder |
| Memory | of the new folder | of the new folder |

- Background commands go on in the folder they were started in, and the agent
  knows which.
- `/rewind` puts back files only in the folder the chat is in now. What was
  changed in another one is left as it is, and named.
- The next answer costs a full read of the conversation when the new folder has
  other rules (`AGENTS.md`). With the same ones the prompt cache holds.
- If the folder is gone, the chat goes on in the folder of the window, and the
  model is told.
- Over ACP the editor names the folder: loading a session with another `cwd` is
  the move.

## Memory, caching, compaction

- **Memory (two tiers):** the workspace's `AGENTS.md` is loaded into the system prompt,
  or `CLAUDE.md` when there is no `AGENTS.md`. Rules that need no place there go into
  `.teumi/rules/*.md`: the agent hears of one only when it breaks it
  ([docs/CONFIG.md](docs/CONFIG.md)). The agent can persist durable facts with the
  `remember` tool (available on demand), and every later session in the same workspace
  sees them. A chat keeps what it read of both at its start, so that the provider does not
  read the whole chat again: a memory saved or an `AGENTS.md` changed meanwhile counts from
  the next chat on, or after `/compact`. Memory is inspectable and forgettable (`teumi memory ...`), so nothing is silent.
  The file tools refuse to write `AGENTS.md`, `CLAUDE.md` and `.teumi/`; only a run you start
  with `/init` or `/learn` may, and it asks before each write in every approval mode.
- **Prompt caching:** Anthropic requests carry explicit `cache_control` breakpoints on the
  stable prefix (system and tools). The prefix is byte-stable across turns (asserted by tests),
  and the usage table shows the provider-reported cache-hit rate.
- **Autocompaction:** when the context grows past `threshold_frac` of the window, the engine
  summarises older history and continues from the summary plus the recent tail. Compaction
  usage counts against the budget. The gate in tests: post-compaction input stays within 1.5x
  of a fresh session's for the same task.

## Reliability, observability, tool tiering

- **Finish gate:** a run that mutated files does not just stop. With a `[verify]` command
  configured, the engine re-runs it and feeds failures back, for at most two rounds. With no
  verify command, one requirements-checklist turn is forced: the model re-reads the original
  task and checks each concrete detail it names (paths, exact names, ports, config formats)
  against the environment before ending.
- **TurnTrace:** every model turn appends an observability record to the session JSONL: harness
  version, provider and model, a sha256 over the prompt prefix (cache-stability auditing),
  latency, cost, usage, the finish gate's verdict, and a stop label (`end_turn`, `max_turns`,
  `spend_cap`, `budget_exhausted`, `stuck`). Read them with `teumi traces <session>`.
- **Background commands:** a command that outlives its time limit (2 minutes unless the model
  asks for more, up to 10) moves to the background instead of being killed, and the model can start
  servers and long builds there (`bash` with `background: true`). Output goes to a private log file.
  The agent is told when a command ends, between turns or by waking an idle session; a one-shot
  `teumi "task"` run stops its commands when it ends and says so first. `/tasks` lists them, shows
  the end of their output and stops them (`x`). The same page holds whatever else runs beside the
  chat: its loop or schedule, tasks in their own copy of the folder (`n` adds one) and automations
  (`a` adds one).
- **Patient retries:** provider transport errors (429, 5xx, timeouts, connection errors) are
  attempted up to 5 times in total, with exponential backoff (500ms base, factor 4). When the
  provider says how long to wait, that is the wait (at most 60s), with more attempts within the
  same 40 seconds or so.
- **Broken streams:** an answer that breaks off is asked for again in the same way, also when part
  of it was shown already. The half answer is taken back. Tools start only once an answer is whole,
  so none runs twice.
- **Tool tiering:** 14 essential tools stay in the request schema: `read`, `write`, `edit`,
  `bash`, `grep`, `glob`, `tool_search`, `skill`, `memory_search`, `diagnostics`, `verify`,
  `interact`, `delegate` and `plan`. The rest stay callable but off-prompt, and are found with
  `tool_search`. These include `remember`, `read_minified`, `edit_lines`, `webfetch`, `web_search`, `explore`,
  `delegate_status`, `merge_worktree`, and MCP tools.
- **`interact` tool:** a persistent tmux session (`start` / `send` / `capture`) for screen
  programs that bash cannot hold open, such as vim, ssh, and REPLs.

## Configuration

The optional config file is `~/.config/teumi/config.toml`. Environment variables
override four of its keys, and empty values count as unset. A minimal example:

```toml
default_provider = "openai-compat"   # or TEUMI_DEFAULT_PROVIDER
default_model = "gpt-6.2-sol"        # or TEUMI_DEFAULT_MODEL
max_input_tokens = 180_000           # or TEUMI_MAX_INPUT_TOKENS
# max_total_tokens = 5_000_000       # stop a message there; or TEUMI_MAX_TOTAL_TOKENS
effort = "medium"                    # low | medium | high | xhigh | max

[verify]
command = "cargo test --quiet"       # the agent runs it; the finish gate re-runs it

[permissions]
allow = ["bash(cargo test*)"]
ask   = ["bash(git push*)"]
deny  = ["read(.env*)"]

[hooks]
pre_tool = "echo $TEUMI_TOOL_NAME"  # non-zero exit vetoes the tool call

[agents.debug]                       # select with --agent debug
system = "You are a debugging specialist. Reproduce first, then fix, then verify."
model = "glm-5.4"
deny = ["write", "edit"]

[mcp.servers.echo]
command = "teumi-mcp-echo"
```

Every key, its default and its effect are listed in
[docs/CONFIG.md](docs/CONFIG.md). That file also covers the environment variables the
binary reads. Provider keys are read from the environment: `ANTHROPIC_API_KEY` (plus
`ANTHROPIC_BASE_URL`), `OPENAI_API_KEY` (plus `OPENAI_BASE_URL`; with a custom base URL the
key may be omitted, which is what makes Ollama keyless), and `ZAI_API_KEY` (plus
`ZAI_BASE_URL`).

Sessions are append-only JSONL transcripts: one `{uuid}.jsonl` plus a `.meta.json` per
session under `~/.teumi/sessions/` (override with `--sessions-dir`). A `{uuid}.rewind`
marker stores where `teumi sessions restart` began anew. `/rewind` and `teumi rewind`
write into the log instead: nothing is deleted, the log becomes a tree and every branch
can be returned to, with what the files held until then, your own edits included. They put back files that Teumi's tools, its shell
commands and its merges changed, up to 256 KB each. Left to git: commits and branches
themselves, ignored files, and in repositories above about 20,000 files the edits a shell
command made to files it did not name; a rewind names every file it knows of and could
not put back. Changes a background command makes later are not seen at all. Workspace memory lives under
`~/.teumi/memory/<workspace-slug>/`.

## Clients

The terminal, web and mobile clients are views over the same session state. The
protocol they share is in [docs/PROTOCOL_V2.md](docs/PROTOCOL_V2.md).

- **NSH app (`app/`).** The one interactive client, with two targets: a terminal binary
  (`teumi-app-tui`, started by `teumi tui`, bare `teumi` on a terminal, or `teumi app`)
  and a web bundle. Both connect to a running `teumi serve`, share their logic with
  `crates/teumi-view` and `mobile/rust-core`, and follow the parity contract in
  AGENTS.md. `mobile/app` (TSX) is frozen. Open items are listed in LEDGER.md.

  Run it with a server up:

  ```sh
  teumi serve --listen 127.0.0.1:7000          # loopback clients need no token
  cd app && cargo run --bin teumi-app-tui -- --url ws://127.0.0.1:7000 [--token T] [--session UUID]
  ```

  `teumi app` starts the terminal app from an installed `teumi`: it finds
  `teumi-app-tui` through `TEUMI_APP_BIN`, then next to the `teumi` binary, then on
  `PATH`, sets `TEUMI_BIN` to that `teumi` so the app starts this server, and passes
  every later argument through unchanged (`teumi app --model x -- --demo`). Without
  the app binary it exits with code 2 and says how to get it. Plain `teumi` still
  starts the built-in UI.

  In the terminal app, Enter sends (steers while a run is active), Alt+Enter queues, Esc
  stops it, and a question is answered with Up, Down and Enter or its letter. From 110
  columns a side panel shows the work as steps, each with why, what it ran and what it
  changed, and every changed file with those worth reading first (`/panel` turns it off).
  Ctrl+T opens the same over the whole window, at any width. Press `?` for the keys. Everyday commands, on the terminal and the web:

  | Command | What it does |
  |---|---|
  | `/model opus`, Alt+P or F3 | switch this session's model by any part of its name; the picker opens when several match (Shift+S there saves a default) |
  | `/compact [focus]` | compact now; the focus says what the summary keeps in detail. A message of yours over 4,000 bytes, such as a pasted log, keeps its first and last 1,000; the agent can read the rest in a file |
  | `/retry` | go on with the last turn after it failed or was interrupted. In the terminal, Enter in an empty message box does the same after a turn that did not finish, unless you stopped it |
  | `/copy`, `/copy code` | the last answer, or its last code block, to the clipboard (over SSH through the terminal) |
  | `/export [file]` | save the session as Markdown; also `teumi sessions export <id>` |
  | `/rename <title>`, `/pin` | name the session; keep it at the top of the list (`p` there) and out of `sessions vacuum` |
  | `/rewind` | go back to before one of your messages: the conversation, the files or both, shell edits included. The message returns to the composer. What you leave stays in the list (also `/undo`, `/tree`) |
  | `/btw <question>` | ask on the side, also while a run goes on: answered from the conversation, never part of it. Enter asks on, Esc goes back, bare `/btw` reopens it |
  | `/helpers` | every sub-agent, at work and finished: what each does now, its time and tokens; Enter shows its steps, `k` stops it (Ctrl+A) |
  | `/subtask <task>` | a copy of the agent that knows the conversation does this in the background, next to whatever the agent does; stop or steer it like any sub-agent. Its result joins the conversation |
  | `/research <question>` | deep research: agents look the parts of the question up side by side, another checks what they found against other sources, and the report goes to `research/`. Needs a [web search key](docs/CONFIG.md#web-search-keys) to be any good |
  | `/workflow [name] [what to give it]` | run a script that drives many agents, in the background (see [Workflows](#workflows)); bare lists them |
  | `/new-workflow <what it should do>` | have the agent write one |
  | `/cloud [task]` | work on it in your own cloud (see [Cloud runs](#cloud-runs)); `/cloud move` sends this session there, `/cloud back` brings it home, `/cloud schedule <when> <task>` starts one by itself; bare lists the runs |
  | `/handoff [focus]` | go on in a fresh session that starts from a summary of this one; its loop or schedule goes along |
  | `/move <folder>` | go on in another folder, with the whole conversation: a work tree of the same repository, or another project (see [Moving a chat](#moving-a-chat)). `/move -` goes back, bare says where the chat is and names the other checkouts (also `/cd`) |
  | ``/loop [5m] [x10] <what to do> until `<command>` `` | do it again and again: the command runs before each round, the agent sees what it said, and the loop ends when it succeeds. `5m` waits between rounds, `x10` is the most rounds (25 without a time). It also ends when you press Esc or three rounds fail in a row; `/loop` shows it on the `/tasks` page, `/loop off` stops it |
  | `/schedule <when> <what to do>` | once at a time (`30m`, `17:30`, `tomorrow 9:00`, `mon 9am`, `2027-01-04 8:00`) or again and again (`every 2h`, `daily 9:00`, `every fri 16:00`), in this session. `/schedule reset` goes on when the rate limit that stopped it ends. Teumi has to be open in the folder; what it missed once runs at the next start. A session has one loop or schedule |
  | `/recap` | where the conversation stands, in one sentence |
  | `/pause` | hold the agent and its sub-agents before their next step; again lets them go on |
  | `/review plan [what to look at]` | three readers in fresh contexts look at the plan side by side, and the agent updates it. This happens by itself for a plan that is not simple (`[review] plan`) |
  | `/review [security] [what]` | a reviewer in a fresh context reads the uncommitted changes, or a pull request, branch or commit, and its findings join the conversation, numbered, worst first: say which to fix |
  | `/goal <what is to be true>` | work until it is true: the agent does not stop before it says so and a reviewer in a fresh context agrees, or it needs you, or ten rounds are up. The goal stays with the session until then. Bare `/goal` shows it, `/goal off` ends it |
  | `/guided-goal [idea]` | not sure how to word it? The agent asks a few short questions and puts a `/goal` or `/loop` command into the message box, for you to read and send |
  | `/diff [what]` | read the same change here: `]` and `[` jump between files, `n` pins a note on a line, `s` sends the notes to the agent |
  | `/simplify [what]` | make the changed code smaller and clearer without changing what it does |
  | `/commit [what]` | commit what the agent changed, one commit per change, in the repo's message style; what you staged yourself is committed as it is |
  | `/ship [draft \| merge when green]` | commit, push, open the pull request, follow its checks in the background and fix what this change broke |
  | `/init [what to add]` | write `AGENTS.md` for the repo, or bring it up to date; you are asked before each write |
  | `/learn [title]` | turn what worked in this session into a skill in `.teumi/skills`; you are asked before each write |
  | `/secret NAME` | give the session's commands a value as `$NAME`: you paste it into a field that hides it, and the agent, the transcript and the screen show `[secret NAME]` instead. Kept in memory until the server stops; bare `/secret` lists them, `d` takes one away |
  | `/skills` | what each skill costs in tokens; Enter keeps one from the model (saved for every session), `/skill-name` still runs it |
  | `/rules [what the rule is]` | house rules the agent hears when it breaks them, and only then. `/rules no unwrap outside tests` works out a pattern that catches it, shows you what it would find in your code today, and saves it for this project or for all of yours; bare `/rules` lists, changes and removes them |
  | `/sync` | what your other coding agents have (Claude Code, Codex, opencode, pi, oh my pi, Cursor and more): Enter brings in their skills, commands, agents and MCP servers, or takes them out. Nothing is copied, and none of them has to be installed; a server that waits for your sign-in has a row that starts it, and several have one row for all. Another row lets Teumi use the MCP sign-ins that Claude Code and oh my pi saved. Also `teumi sync --all` |
  | `/style [name]` | how answers are written: `concise`, `explanatory`, `learning`, or your own `output-styles/*.md` |
  | `/context` | what fills the context, part by part, and how much of it is old tool output. `/context drop` takes that output out without a model call; the log keeps it, and the newest results stay |
  | `/usage` | tokens, cache and cost of this session by model, sub-agents apart, and of the last days (also `/cost`) |
  | `/report [advice]` | your last seven days on this machine, counted without a model: what you ask again and again, commands that fail, files that change most, the biggest sessions, and what to do about it. `advice` has a model read that page |
  | `/memory` | what the agent is told at the start and what it remembers; `/memory forget <title>` removes one memory |
  | `/todo` | the agent's whole list for this session, with what makes each step done |
  | `/debug` | versions, settings, tools and the last model calls with their time, tokens and cost |
  | `/statusline [command\|off]` | terminal only: a status line of your own, see [app/README.md](app/README.md) |
  | `/browser [on\|chrome\|playwright\|off]` | give the agent a browser. `on` takes your own running Chrome (144 or newer, with your sign-ins; allow remote debugging once at `chrome://inspect/#remote-debugging`, and Chrome asks each time), or a separate one through Playwright. Needs Node.js |
  | `/computer [on\|off]` | let the agent ask for your screen, mouse and keyboard, through [DeskDive](https://github.com/lymvista/DeskDive), which you install. It asks in each run before it looks or clicks, in yolo mode too, and Esc stops it. [What to know first](docs/CONFIG.md#computer-control-deskdive) |
  | `/mcp` | the MCP servers: which run, why one does not, and their tools. `/mcp login` signs in to every one that waits for it in the browser, one after another, and ends with which work and why others do not; `/mcp login <name>` signs in to one, `/mcp logout <name>` forgets it, `/mcp reconnect` starts them again |
  | `/reload` | read config, agents, skills and MCP servers again without a restart |
  | `/restart` | terminal only: start Teumi again in this session, with its settings; installs an update that waits. It does not cut off a running task, and asks before it stops background commands |
  | `/release-notes` | what the last versions of Teumi changed |
  | `/feedback <text>` | tell Teumi's makers. It looks for issues on GitHub that say the same, shows exactly what would be posted, and posts nothing until you pick: add it to one of them, or open a new one. Uses your `gh` sign-in, else your browser |
  | `/voice` or F4 | terminal only: say your message. F4 listens, F4 again writes it into the message box, unsent; Esc drops it. Speech is recognized on your own computer: `brew install sox whisper-cpp`, then `/voice setup` once. [More](app/README.md) |
  | `/panel on\|off` | terminal only: the side panel beside the chat, when the window has 110 columns or more; also a row in Settings |
  | `/autoretry on\|off` | terminal only: when Teumi's server crashes in a turn, the window starts it again and goes on with the turn by itself. On by default. It goes on at most twice without a finished step, and never after you pressed Esc |
  | `/alerts on\|off` | terminal only: a desktop notification or the bell when a turn ends or needs you while you are in another window |

  The web bundle needs the NSH CLI (0.12.0), the wasm32 target and wasm-bindgen CLI 0.2.130:

  ```sh
  cd app && nsh package --target web -o dist    # writes dist/Teumi/
  ```

  Serve `dist/Teumi/` with any static server. `index.html` with no query runs the built-in
  demo. `index.html?url=ws%3A%2F%2Fhost%3A7000&token=T&session=UUID` runs live against a
  server. The real server refuses browser origins unless it was started with
  `--allow-origin <origin>`. See [app/README.md](app/README.md).
- **Desktop app:** removed. Its brand assets live in `app/assets/`, and the design tokens are
  in `app/theme/oculus.json`.
- **Mobile (`mobile/app`):** frozen. It is a TypeScript client over the shared core in
  `mobile/rust-core`. See [mobile/SPIKE.md](mobile/SPIKE.md) for the earlier spike.

## Remote access

- **`teumi serve`** runs the session server. It listens on a WebSocket at `--listen`
  (default `127.0.0.1:7699`; `disabled` keeps only the Unix socket, `~/.teumi/serve.sock`,
  or `--socket PATH`). A second server leaves the first one's socket alone and listens on
  one of its own under `~/.teumi/run/`.
  Sessions live in the server, so they keep running with no client attached.
- **Who may connect.** Loopback clients are trusted. Any other address needs a paired device
  token: `teumi pair <name>` mints one, `teumi pair list` lists them, and `teumi pair revoke
  <name>` revokes one. `--require-token` asks for a token on every connection, even on loopback.
  Browser origins are refused unless named with `--allow-origin` (exact match, repeatable).
- **Drive a server from a client.** `teumi --connect ws://host:port` (or `--connect unix`)
  starts the terminal app or chat against a running server, and `--resume` reattaches to a session.
- **Share a session.** In a client connected to a server, `/remote-control <bridge url>` opens a
  tunnel through a bridge and prints a share URL. Open it on any device. The share link is the
  credential for that one session: anyone who has it can watch and drive the session, so treat it
  as a secret. `/s/<key>` on the bridge redirects to the web app at `/app/`. `/s/<key>?classic=1`
  keeps the older inline viewer.
- **Share access.** The owner portal, which is opt-in, adds owner sign-in, invite links with a
  viewer or approver role, and a session list for the owner. With `OWNER_TOKEN` set, a bare share
  link stops opening a viewer socket, and guests need an invite or an owner sign-in.
  [docs/PORTAL.md](docs/PORTAL.md) is the design. Linked GitHub accounts and Web Push are not built
  yet (ledger C4e and C5).
- **Publishing pages.** `/share <file>` (alias `/publish`) puts a page of the project on the web:
  an `.html` file as it is, `.md` and `.txt` rendered. Bare `/share` publishes the transcript.
  Whoever has the link can read it, sharing the file again in the session keeps the link, and a
  page is gone a week after its last share. A shared page is sealed: its scripts and styles run,
  but it loads nothing that is not in the file. `/web-page <what>` has the agent make one that
  fits. It needs your bridge (`[cloud] bridge` in config.toml) and `TEUMI_PUBLISH_TOKEN`.
- **The bridge is yours.** The Cloudflare bridge is a Worker in [cloud/bridge](cloud/bridge). You
  deploy it into your own Cloudflare account with `npx wrangler deploy` after your own
  `wrangler login`. Nothing in this repository deploys on your behalf, and nothing is hosted for
  you. See [cloud/README.md](cloud/README.md) and [cloud/bridge/README.md](cloud/bridge/README.md).

## Benchmarks

**Results and methodology:** [evals/PERFORMANCE.md](evals/PERFORMANCE.md) has every scored comparison, how it was run, and
what we changed because of it: long code changes from DeepSWE against oh-my-pi and Claude Code, 42 short tasks across
JS/TS/Rust/Go against oh-my-pi with the feature ablations, and per-tool harness overhead on a 50k-file repo.
[evals/deepswe](evals/deepswe/README.md) is the kit for the long ones, which you run yourself. The runner and task
generators of the short ones are in `evals/cross-harness/`.

`teumi bench` compares models on a fixed task suite. `--list` prints the curated free-tier
model list. `teumi eval` scores verifier-checked mini-swe tasks (see `evals/mini_swe.toml`).
`teumi eval review` tests `/review` on this repository's own past bugs: it takes the commits
whose subject says fix, finds the commit their lines came from, and has a reviewer read that
commit without the fix in sight. `teumi eval climb` improves a prompt on test cases one change at a
time and keeps a change only when it also holds on the third of the cases it was not made from;
with `--review` the prompt is `.teumi/review.md`, the project's rules for `/review`. Both stop
before `--max-usd` (list prices; a review may pass it by its last turn).
`--suite long` runs many-file tasks (`evals/long_suite.toml`), and `--arms` compares the same
tasks on one model (`single`), routing by message (`routed`) and pair mode with the model leading
(`pair`, or `pair-fresh` for a new partner session per hand-off). The scorecard shows the resolved
share, cost per run with the partner's share, lead turns and hand-offs; `--repeats` runs each task
more than once. Evals spend real tokens on the providers they reach.
`scripts/tb` adapts Terminal-Bench: a headless in-container agent adapter, a per-task scorecard
(`score.py`), and a baseline TSV regression gate. Setup and pilot recipe:
[scripts/tb/README.md](scripts/tb/README.md).

Free-tier providers are registered when their key is set (`GROQ_API_KEY`,
`GEMINI_API_KEY`, `CEREBRAS_API_KEY`, `MISTRAL_API_KEY`, `NVIDIA_API_KEY`,
`OPENROUTER_API_KEY`; see [docs/CONFIG.md](docs/CONFIG.md)).
`teumi bench --models a,b` names the models to compare.

## Tests

```sh
cargo test --workspace                # the Rust workspace, fully offline
cargo clippy --workspace --all-targets -- -D warnings
```

`app/` is its own Cargo workspace. From inside it, run `cargo test`, then
`cargo check --lib --target wasm32-unknown-unknown` for the web target, and
`node web-test.js` after `nsh package --target web` (see [app/README.md](app/README.md)).

The **model router is careful**: outside pair mode the cheap model gets only messages that are
clearly look-ups (`crates/teumi-router/src/lookup.rs`), and a message keeps its model for all its
steps. Examples it learned from (`corpus.toml` there) can only add to what the strong model gets.
`evals/router/` checks it on messages it has never seen. Routing
decisions are logged with their features for future training. The **prompt budget is a CI gate**
(`crates/teumi-cli/tests/budget.rs`): the system prompt and tool specs must stay under 2048
estimated tokens with the real registry.

Acceptance suites live in `crates/teumi-cli/tests/`: `e2e.rs` (mock provider drives the real
engine, tools and store, as a binary subprocess), `phase1a.rs` (memory persistence and compaction
under pressure), `phase1b.rs` (approval gate, Seatbelt network-deny, hook veto, checkpoint rewind)
and `phase1c.rs`, `phase2a.rs`, `phase3a.rs` and `acp_e2e.rs` for later phases. No network is
required for any of them.

The local remote-control chain (`teumi serve` with the mock provider, the bridge under
`wrangler dev --local`, and the web app in headless Chromium) is in [e2e/](e2e) and is documented
in [e2e/README.md](e2e/README.md).

## Layout

```
crates/teumi-core        agent engine, budget and USD caps, approval, permission rules,
                           hooks, sandbox, checkpoints, autocompaction, memory, auth,
                           sub-agents, reviewer, goal loop
crates/teumi-types       session and transcript data types (split out of core so wasm
                           targets can use them)
crates/teumi-protocol    remote-control wire frames (see docs/PROTOCOL_V2.md)
crates/teumi-view        shared client view-models: tool activity grouping, transcript
                           replay, shared labels
crates/teumi-providers   Anthropic Messages, OpenAI-compatible, ChatGPT Responses and
                           free-tier providers; retry and backoff
crates/teumi-tools       built-in tools (read, write, edit, edit_lines, bash, grep, glob,
                           webfetch, web_search, interact, remember, memory_search, diagnostics, skill,
                           explore, delegate, plan, verify), output reduction, tiered registry
crates/teumi-store       JSONL session store (append-only, corrupt-line tolerant)
crates/teumi-router      model selection, learned and heuristic routers, model catalog (pricing)
crates/teumi-mcp         MCP client over stdio and Streamable HTTP
crates/teumi-server      remote-control server (teumi serve): session hub, bridge tunnel,
                           wakes, publishing
crates/teumi-cli         the teumi binary: CLI, config, daemon, onboarding, subcommands

app/                      NSH client: terminal and web targets (see app/README.md)
mobile/                   frozen mobile client (app/ TSX) and the shared rust-core
cloud/                    Cloudflare bridge (Worker and Durable Objects), and the container
e2e/                      local end-to-end chain: serve, bridge, web app
spikes/                   measurements behind the client decisions (nsh-tui, nsh-web)
docs/                     PROTOCOL_V2.md, PORTAL.md, CONFIG.md, SECURITY_PLAN.md, remote-control.md
evals/                    mini-swe eval suite; cross-harness/ runner; deepswe/ kit; PERFORMANCE.md results
scripts/                  Terminal-Bench adapter (tb), dev helpers
packaging/                Homebrew formula
```

Roadmap and architecture: [PLAN.md](PLAN.md). Phase-by-phase status:
[LEDGER.md](LEDGER.md).
