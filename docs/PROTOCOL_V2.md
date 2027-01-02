# Protocol v2 - additions for Program U

Status: design, 2026-11-15. Plan: PLAN.md section 10. Ledger: LEDGER.md
"Program U". This file is the contract both tracks (harness, NSH client)
build against. Each addition lands in `crates/teumi-protocol/src/lib.rs`
with a doc comment stating its one UI effect before any client renders it
(AGENTS.md process rule 4).

## Compatibility rules

- `PROTOCOL_VERSION` goes 1 -> 2 once, when the first v2 frame ships. A v2
  server accepts v1 clients: every new field is `#[serde(default)]`, every
  new server->client payload is ignorable, and v1 clients never send the
  new client->server payloads.
- New enum variants are additive. Clients treat an unknown payload `type`
  as a no-op (today: `UNDECODABLE_FRAME_NOTICE`; v2 clients stay silent
  for unknown server payloads).
- Persisted `SessionEvent`s stay replayable by old binaries: new facts are
  new variants, never changed fields.

- Provider blocks (H7b-2): `Message` carries an optional `provider_blocks`
  list (the provider's thinking, redacted-thinking or reasoning items) in
  the session log only. It is a serde-default field, so older binaries read
  new lines and ignore it. It never goes on the wire: the server strips it
  from snapshots and live `Event` frames at the send boundary, so no client
  receives it and no frame version changes.

## 1. Actor and role (tandem, guests)

Every connection has an identity and a role, fixed at `hello`:

```
Role = owner | driver | approver | viewer
Actor { id: String, label: String, role: Role }
```

- `owner`: the paired device or portal owner. Everything.
- `driver`: submit, steer, queue, interrupt, approve. (Owner's other
  devices; a host that handed the session off.)
- `approver`: approve/deny and read. Invite link.
- `viewer`: read only. Invite link.

`Welcome` gains `actor: Option<Actor>` (who the server thinks you are).
Server->client frames caused by a person carry `actor: Option<Actor>`:
`ApprovalResolved`, `Steered`, `QueueChanged`, `TurnAborted`,
`ConfigChanged`, `PlanDecided`. The server enforces roles; a refused frame
answers `Error { kind: Forbidden }`.

`LiveState` gains `attached: Vec<Actor>` (presence). UI effect: a presence
row in the status surface.

## 2. Steer and queue (H1)

Two ways to talk to a running session:

- Steer: delivered to the model at the next safe boundary (between model
  turns, after pending tool results). The run continues.
- Queue: held by the server; starts a new run when the current one ends.

Client -> server:

```
Steer   { session_id, text }          // idle session: behaves as Submit
Enqueue { session_id, text }          // idle session: behaves as Submit
Dequeue { session_id, index }         // remove one queued message
```

Server -> client:

```
Steered      { text, actor }          // accepted; will be injected
QueueChanged { queued: Vec<String>, actor }
```

`LiveState` gains `queued: Vec<String>` and `steer_pending: u32`.

Engine: `EngineConfig.steer: Option<Arc<SteerInbox>>`. Injected messages
persist as `SessionEvent::Task { text }`, so replay shows them as task
echoes in order. An interrupt keeps the queue, and hands back the steers that
the run had not read: `TurnAborted { unread: Vec<String> }`. The client that
asked for the stop puts them into the composer, unsent; another one shows them
in a note.

What waits is saved with the session (`<id>.waiting.json`: a JSON list, no file
when nothing waits): the steers no turn has taken yet, then the queue. A
session that is opened again, after a crash or after its window was closed, has
them all in its queue. Nothing starts by itself: they wait there as after an
interrupt.

UI effect: `Steered` shows the text as a pending task echo (dim) until its
persisted `Task` event arrives. `QueueChanged` replaces the queue chips
above the composer. Composer semantics in every client: submit while
running = steer; the alternate submit = enqueue.

## 3. Plan phase (H2)

A session has a phase: `plan` (read-only tools enforced by the engine) or
`build` (normal). The plan itself is the existing `SessionEvent::Plan`.

```
ConfigPatch.phase: Option<Phase>      // plan | build
PlanProposed { items: Vec<PlanItem> } // server -> client, run paused
DecidePlan  { session_id, decision: approve | revise, note: Option<String> }
PlanDecided { decision, actor }
```

In `plan` phase the engine refuses every mutating tool with an
explanation (what only looks runs: `crates/teumi-core/src/plan_looks.rs`),
re-injects the current plan at the tail of each model turn
(not only on resume), and ends the run with `PlanProposed`. `approve`
flips the phase to `build` and starts a run with the plan as the task.
`revise` starts another plan run with the note. A `SetConfig` with
`phase: build` while a plan waits drops the plan and starts nothing: clients
see `PlanDecided { revise }` after the phase is already `build`.

The phase and a waiting plan are kept with the session. `phase` and
`approval_mode` count in a run that is going on, from its next step.

UI effect: `PlanProposed` blocks on a decision exactly like an approval
(strip, buttons or sheet per target).

## 3b. Approval deadline, per-tool allow, deny and steer (additive)

- `ApprovalRequested` and the snapshot's `PendingApproval` gain
  `deadline_ms: Option<u64>`: unix milliseconds after which the server
  denies the request unanswered (default 10 minutes, `TEUMI_APPROVAL_TIMEOUT_SECS`,
  `0` = never; then the field is absent). UI effect: a strip may show the
  time left. A timeout publishes `ApprovalResolved { decision: deny }`, and
  the model's tool result reads "approval request timed out (no answer from
  the user)"; an explicit deny reads "denied by the user".

- `Decision` gains `allow_tool`: execute this call and auto-approve every
  later call of the SAME tool for the rest of the session (distinct from
  `allow_all`, which covers every tool for the rest of the run). The
  `ApprovalResolved` echo carries it. UI effect: label `allow <tool> for
  session`, key `s` in the terminal. An older client that cannot decode the
  variant fails on that frame, as with every additive enum value.
- "Type to deny and steer" adds no frame: the client sends `Approve { deny }`
  and then `Steer { text }` (the composer text).

## 4. Sub-agents (H3)

- `ApprovalRequested` gains `agent: Option<String>` (the sub-agent label).
  A child's mutating call is offered to the parent session's approvers; a
  child never has more permission than its parent.
- `WireSwarmRow` gains live `turns` and `tokens` on progress (today they
  are zero until finish) and `state: running | waiting_approval | done |
  failed | killed`.
- New: `SteerAgent { session_id, agent, text }`, `KillAgent { session_id,
  agent }`, and server -> client `AgentFinished { agent, ok, brief }` (a
  push; `delegate_status` polling stays for the model).

- Additive (subagents round): `SubagentStarted` gains `agent` (the agent
  it runs), `parent_id` (the subagent that started it; absent for a child
  of the main run) and `task` (its task's first line, capped).
  `SubagentProgress` and `SubagentFinished` gain `session_id`, the child's
  own session, so a client can open its transcript. `WireSwarmRow` carries
  the same four fields. A child's own tool starts and finishes arrive as
  `SubagentProgress` heartbeats naming the tool, never as the parent's
  `Start` / `Done`. Older peers ignore the new fields.

- Additive: `AgentLogReq { session_id, agent, after }` reads what a sub-agent
  of `session_id` did: `agent` is its own session, `after` the log events the
  client has. Answered by `AgentLog { session_id, agent, after, count, events }`
  with the events since, without what files held before an edit. A sub-agent
  of a sub-agent counts; any other session is refused. A viewer may ask. A
  `/subtask`'s log starts at what it was told, not at the conversation it is a
  copy of. Clients ask while the agent's page is open, and each second while
  it works.

- Additive: `SubagentProgress` and `WireSwarmRow` gain `last_title`, what
  `last_tool` acts on (the file, the command). `WireSwarmRow` gains `ms`, how
  long the sub-agent has run, or ran: a length, since the clocks of two
  machines differ. `LiveState` gains `past_subagents`, the rows of the turns
  before, oldest first, at most 100 that are over; `subagents` then holds the
  turn that runs. After a restart the server fills it from the logs of the
  chat's 30 newest sub-agents. An older server sends none of these: a client
  keeps the past rows it saw itself. A sub-agent whose run is interrupted ends
  with `SubagentState { killed }` and `SubagentFinished { is_error: true }`.
  `SteerAgent` and `KillAgent` reach a sub-agent of a sub-agent too.

- Additive: `Tool { activity: screen { server } }` says that the run took the
  user's screen through that MCP server, and without `server` that it let go.
  `LiveState` gains `screen`, the server now. UI effect: a warning in the status
  line as long as it is set. The question before it is an `ApprovalRequested` whose
  call is `use_screen { with, first, arguments }`: the server, and the first call.
  Clients offer `allow_once` and `deny`; any other yes counts as `allow_once`. A
  yes from a tunnel or a paired device is refused with an `Error`, and so is a
  `SetConfig` from there with a rule that would lift the question. No picture of
  a tool is in any frame.

UI effect: swarm rows update in place, and an overview lists every row, the
ones at work first; a row opens the page of the agent's
work, which takes the events as a transcript of its own; `AgentFinished` raises a toast when the agent is not the
focused view.

## 5. Reviewer verdict (H4)

```
SessionEvent::Review { verdict: pass | needs_fix | skipped,
                       findings: Vec<Finding>, model: String }
Finding { severity: p0..p3, path: Option<String>, line: Option<u32>,
          text: String }
```

Emitted after the finish gate and before `TurnDone`. `needs_fix` feeds the
findings back for a bounded number of rounds (config), like verify. Cheap
non-LLM claim checks (for example "N tests passed" with no test command
run) produce `Finding`s with `model: "rules"`.

UI effect: a transcript entry (`TranscriptEntry::Review`) with a one-line
verdict and an expandable findings list; grouped in teumi-view.

## 6. Pause, wake, notify (H5)

```
SessionEvent::Paused { reason: waiting_on_user | waiting_on_agent |
                       needs_auth | scheduled, until: Option<Timestamp>,
                       note: String }
Wake { session_id, at: Timestamp | every: Duration, prompt }   // client
Notify { session_id, kind: approval | done | failed | paused,
         text }                                                // server
```

`Timer { session_id, rounds, text }` is `/schedule` or, with `rounds`,
`/loop`, as the user typed it: the server reads the time in its own time zone
and arms the session's one wake. Empty `text` asks what is armed, `off` removes
it; answered by a `Note`. `WakeWire` says the rest: `at` (the time in words),
and for a loop `rounds` (the most), `round` (started so far) and `until` (the
command that ends it). Without `every_minutes` a round follows the last at once.
UI effect: the status line shows `loop 2 of 25` or `next run Thu 17:30`; the
`Note` at a loop's end (`loop done`, `loop ended`) stays until the next note.
On a tunnel it is Owner-only, and a share link may not send it, because a loop
runs a command.

`Notify` is what the hub (Durable Object) turns into a push notification
for devices that are not attached. A sleeping cloud container is restored
by `Wake`, by `Submit`/`Steer`/`Enqueue`, or by an approval decision.

UI effect: `Paused` sets the status surface to the pause reason; `Notify`
is never rendered in the transcript.

## 7. Effort and roles (H7), permissions (H8), context (H9b)

- `ConfigPatch.effort: Option<Effort>` (`low | medium | high | xhigh | max`; `clear_effort` returns to the provider default); status
  surface shows it next to the model.
- `ConfigPatch.roles: Option<Map<Role, String>>` for `plan`, `subagent`,
  `critic`, `summary` models.
- `ConfigPatch.rules: Option<Vec<RuleWire>>` (`effect`, `spec`), the
  `core::permissions` rule syntax. `ExplainRule { tool, args }` ->
  `Note` with the per-rule votes.
- `Compact { session_id }` runs a real compaction between runs.
  `LiveState.context: Option<ContextGauge { used, window }>` is the true
  occupancy of the next request, not cumulative tokens.
- `ConfigPatch.max_input_tokens: Option<u64>` sets the per-turn context cap
  for future turns (below `MIN_CONTEXT_LIMIT`, 8000, the patch is
  rejected); the server republishes the context gauge at once.
  `ConfigPatch.auto_compact: Option<bool>` and
  `ConfigPatch.compact_threshold: Option<f64>` (strictly between 0 and 1)
  turn autocompaction on or off and move its trigger. `LiveState` reports all
  three as `max_input_tokens` (what holds for the current model: its own cap
  or window when that is what applies), `auto_compact` and
  `compact_threshold`. UI
  effect: the status line says `auto-compact off` while it is off, and
  `/context` names the limit, the trigger and the tokens left before it.

## 7a. Model catalog

```
ModelsReq {}                                   // client
Models { models: Vec<ModelWire> }              // server
ModelWire { id, provider, label, context_window, available, tier }
PersistDefaultModel { model, provider }        // client, local only
```

`ModelsReq` is answered from the router catalog and the providers' own lists
(CONFIG.md, `[models]`), one row per id; `available` is true when the model's
provider is signed in. UI effect: the model picker lists these
rows; unavailable rows are shown but cannot be selected.

**The model a session shows** is the server's to say, read from the engine that
will run the next turn: `LiveState.model` and `provider` in a snapshot, and
`ConfigChanged` with `patch.serving { model, provider, auto }` after any change
that can move it (a model, provider, persona, phase or roles patch, a first
sign-in). `serving` is server to client only; a client's value is dropped.
`auto` (`LiveState.model_auto`) means that the router picks for each turn, so
an idle session shows `auto model` instead of a name. While a run is live the
label is its newest `ModelSelected`: the model writing the answer. A partner, a
sub-agent or a reviewer never replaces it. Older servers send neither field;
clients then take `patch.model` and `patch.provider` as the labels.

**The goal** (`LiveState.goal`, `patch.goal`) is kept with the session. A client
sets it with `Submit { task: "/goal <text>" }`, which also starts the work, or
with `SetConfig { patch: { goal } }`, which only sets it; an empty text takes it
off. The server publishes `ConfigChanged` with `patch.goal` when either changes
it, and with an empty text once a reviewer agrees that the goal is met. How a
goal ended comes as a `Progress` event of the log. `Handoff` gives the new
session the goal, `ForkSession` does not.

Selecting a model changes the current session only. An explicit save
(`PersistDefaultModel`) writes the server's default model and provider.
It is answered by a correlated `note`, or by an `error` when:

- `model` or `provider` is empty or contains a control character;
- `provider` is unknown: it names neither an auth-registry provider nor a
  provider any catalog model uses (`unknown provider <name>`).

What the save does: `default_model` and `default_provider` are written as
top-level keys of the config.toml that `teumi` reads at start
(`$TEUMI_CONFIG`, else `~/.config/teumi/config.toml`, on a Mac too). The file is read, those two keys are set, and
the rest of the file is kept. The result goes to a sibling temp file that
is renamed over the original, so a crash never leaves a half-written
config. A config file that exists but does not parse is an error and is
not overwritten. The engine template that FUTURE sessions start from is
updated in memory, with its selector pinned to the saved model as a
`/model` switch is. Sessions that already exist keep their model. When the
config also holds something that outranks a default (`[pair] lead`, `[router]`,
`[judge]`, `[kev]`), the `note` names it.

Who may send it: local connections only. It is refused for every relayed
role (owner, approver, viewer) over a remote-control tunnel, like
`PersistRouter`. UI effect: none until the `note` arrives.

## 7a2. Personas and task summaries

```
PersonasReq {}                                 // client
Personas { personas: Vec<PersonaWire> }        // server
PersonaWire { name, model?, summary }
LiveState.persona: Option<String>              // server, in snapshot
ConfigPatch.persona: Option<String>            // client, set_config
TaskStatus { session_id, worktree, branch, running, ahead, files }
```

`PersonasReq` is answered from the personas the server was configured with
(`[agents.<name>]` in config.toml, the engine template's persona map). Rows
are sorted by name. `model` is the persona's forced model, absent when it
sets none. `summary` is the first line of the persona's system prompt,
trimmed, display-sanitized (control and bidi characters become `?`) and
capped at 80 characters; it is empty when the persona has no prompt. The
full system prompt is never sent. UI effect: the persona picker lists these
rows as `name - summary` (the name alone when the summary is empty) and
marks the row whose name equals `LiveState.persona` as current. A persona is
switched with `ConfigPatch.persona` (the `/agent` command); the server
answers with `ConfigChanged` echoing it, and the snapshot's `persona` is
the server's current value (absent until one is set on this server).
An empty name (`persona: ""`) clears the persona: the session returns to the default prompt and lists, and with none set it is a no-op.

Who may send it: local connections and the owner of a trusted
remote-control tunnel, like `ModelsReq`. Approvers and viewers are refused
over a tunnel.

Task summaries are a client fold, not a new frame. A client asks for each
task's status with `GetTaskStatus { session_id }` (answered by
`TaskStatus`) and keeps the latest answer per session. UI effect on the
tasks screen: each task row shows the summary
`ahead N - F files (+added -deleted)` (`1 file` for one file; added and
deleted are summed over `files`). The summary is empty until a status
arrives for that task. A `TaskStatus` is keyed by its own session id, so it
is kept even when the client is attached to another session. Clients ask
for at most ten task statuses per refresh and cover longer lists over
several refreshes (round robin), so a long task list cannot flood the
server.

## 7b. Shell passthrough

```
Shell { session_id, command, private }         // client, owner only
```

The composer's `!` and `!!` (`parse_shell_input` in the client core, the one
shared rule) send this frame. `private` is `false` for `!cmd` and `true`
for `!!cmd`; it defaults to `false` when absent.

- `!cmd`: the labelled output joins the conversation. The next model turn
  sees it as a user message: the label "Shell command run by the user
  with !, not a model tool call", then "$ <command>" and the output.
- `!!cmd`: the command runs and its output is shown in the transcript with
  the shared `[private]` marker, but it never reaches the model. It is
  skipped when a model turn's context is built, and it is excluded from
  the input of compaction.

The persisted entry is a `UserShell { command, output, is_error, private }`
event. Logs written before this change hold the shared output as a `Task`
event with the same text; those still replay and reach the model as before.

Who may send it: the owner, on a local connection or a trusted owner
tunnel frame. Guests (approver, viewer) and share links cannot send it.
Refused for a missing session, an empty command, or a busy session (a run
is active, Conflict).

What is checked, and only this (PLAN.md 10.2a, decision 2):

- the `bash` tool must be registered;
- `bash` must not be on the deny list (`approvals.deny`), refused with
  `tool bash denied by configuration (--deny)`;
- no permission DENY rule may match the command, including a `;`, `&&`
  or `|` segment, refused with `tool bash denied by rule <rule>`;
- no `pre_tool` hook may veto it.

What is not checked: approval mode (Ask, Deny, ApproveAll), approver
prompts, ASK and ALLOW rules, and the plan phase. The owner is never
prompted. The command still runs in the sandbox policy, with the bash
timeout and output cap, the `post_tool` hook and the pre-mutation
checkpoint. A refused command persists nothing and ends with a `note`
carrying the reason, followed by `turn_done`. A command that ran ends
with `turn_done` and no `notify`.

## 7c. Removing a saved credential (AUTH-REMOVE)

```
client -> server  { "type": "auth_remove", "session_id": <uuid>, "provider": "<id>" }
server -> client  note (correlated to the request)
server -> client  auth_providers { rows }  (uncorrelated, to the same connection)
```

- `provider` must be an auth-registry id (`anthropic`, `openai-compat`,
  `zai`, `groq`, ...). Any other id gets `error` with kind `not_found`.
- What is removed: the provider's `export <VAR>=` line in Teumi's env
  file (rewritten atomically at mode 0600 or the file's existing mode;
  every other line is kept verbatim), and Teumi's own stored sign-in
  tokens for that provider (`~/.teumi/auth/anthropic.json` or
  `~/.teumi/auth/openai.json`). Nothing else is touched.
- Refused, nothing changed: a credential that only another tool holds
  (Codex CLI, Claude Code) gets an `error` naming the tool ("sign out
  there"). An env-file line that names the variable in a shape Teumi
  cannot parse also fails, and the file is left as it was.
- Nothing stored is not an error: the note says "nothing saved for this
  provider".
- The note never contains a key or token. If the variable is still set in
  the server's environment (a shell export), the note says so.
- UI effect (every client): show the note; replace the provider's
  credentials row with the refreshed `auth_providers` row, which reads
  "not configured" (or the remaining status). Running sessions are not
  stopped: their provider object keeps the key or tokens it was built
  with.
- Local connections only. A relayed tunnel refuses `auth_remove` for every
  role (owner, approver, viewer), as it does for `auth_set_key`.

## 7c-2. Several accounts at one provider (ACCOUNTS)

```
server -> client  auth_providers { rows: [ { id, label, status, oauth_capable,
                    accounts?: [ { kind: "sign_in" | "key", number, label,
                                   state, in_use, expired? } ] } ] }
client -> server  { "type": "auth_account", "session_id": <uuid>,
                    "provider": "<id>", "change": <change> }
  change: { "do": "add_sign_in" }
        | { "do": "add_key", "key": "..." }
        | { "do": "first",  "kind": "sign_in" | "key", "number": 2, "label": "..." }
        | { "do": "remove", "kind": "sign_in" | "key", "number": 2, "label": "..." }
server -> client  note, or error (correlated to the request)
server -> client  auth_providers { rows }  (uncorrelated, to the same connection)
```

- `accounts` is additive: the provider's sign-ins and keys, in the order they
  are used in, `number` from 1 for each kind. `label` is masked and `state` is
  for people (`in use`, `ready`, `used up until 14:05`). `expired` means that
  only a new sign-in or key helps.
- UI effect (every client): with two or more of a kind, a row for each under the
  provider's, from which it can be put first or removed. With fewer, nothing new
  but the way to add one.
- A client sends `auth_account` only for a row that came with `accounts`. An
  older server does not list them and does not know the message.
- `first` and `remove` carry the `label` of the row. When another window has
  changed the order since, it does not fit any more, and nothing is done.
- `add_sign_in` streams `oauth_progress` like `auth_start`. Only `openai-compat`
  (ChatGPT) can have several sign-ins; any other provider gets an `error`.
- While a run goes on, a change of account is a `note` event of the session
  (`ChatGPT: sign-in 1 is used up until 14:05, going on with sign-in 2`). It names
  accounts by number only, since guests of a share link read it too.
- Local connections only, like `auth_set_key`: a relayed tunnel refuses it for
  every role. No answer holds a key, a token or a whole address, and a tunnel
  gets its `auth_providers` without `accounts`, because guests see what it sends.

## 7d. First-run setup (no usable provider)

`teumi serve` starts even when no provider can be built (no key, no
sign-in). It then runs in a "no provider" state:

```
server -> client  auth_providers { rows, setup: { provider, reason } }
```

- `setup` is additive and present only while no provider is usable.
  `provider` is the provider the server tried to start (a pinned
  `--provider`, the configured default, or the built-in default); `reason`
  is one line for the setup screen, e.g. `anthropic: no API key - add one
  below`.
- UI effect (every client): open first-run setup. Step 1 lists the
  providers (the `rows`), takes a key (`auth_set_key`) or starts a
  sign-in (`auth_start`). Step 2 picks the default model for the
  provider that became usable (`persist_default_model`). Then the chat.
- After `auth_set_key` succeeds, or an `auth_start` sign-in finishes, the
  server rebuilds its providers from the saved credentials, registers them
  with the engine template and every live session, and sends
  `auth_providers` without `setup`. No restart is needed. A session that was
  started with no provider adopts the rebuilt default model, tiers and
  fallbacks; a later `set_config` model pin still wins.
- A submit while no provider is usable fails the turn with the same reason
  line.

## 8. Host and handoff (C6)

```
LiveState.host: Option<Host { kind: local | cloud, label, state:
                              running | sleeping | handing_off }>
Handoff { session_id, to: local | cloud }      // owner only
HandoffProgress { stage, message }
```

One host owns the working directory at a time. During a handoff the
session refuses submit/steer (queue is allowed) until the new host
attaches as the agent side; every client stays attached throughout.

Persisted event `handed_off` (C6c, `teumi handoff export`, additive):

```
{"type":"handed_off","to":"laptop"|null,"at":"<RFC 3339>","carrier_ref":"refs/heads/modron/handoff/<id>"}
```

Written only as the last line of the exporting host's log; the bundle
never carries it. Effect: one transcript note (`teumi_view::handoff_note`),
no other state. While it is the last line, the host refuses runs, compaction
and `!` commands on the session (the refusal is an error reply that names
`teumi handoff import <ref>`). A longer log that continues past the line,
imported by `teumi handoff import`, clears it. Older clients skip the
unknown `type` only where they read logs; the live `Event` frame needs a
client built with this variant, as with every additive event.

## 9. Session tree and project commands (Program V, V4 and Part B)

All additive; no frame is new and `PROTOCOL_VERSION` is unchanged. Every
new field is `#[serde(default)]`, so an older peer reads the frame as the
pre-V4 shape.

```
Fork { session_id, turn?: u32 }        // turn: 1-based user turn; absent = tip
SessionMetaWire.forked_from?: { session_id, turn }
Welcome { server_version, protocol, commands?: [name] }
```

- `fork` with a `turn` copies the log up to the start of turn `turn + 1`
  (a user turn is one `task` event). `turn` 0 or past the last turn is an
  `error` frame with the plain message; nothing is copied.
- `sessions` rows carry `forked_from` for a forked session; clients show it
  as `forked from <short id> at turn <n>` (`teumi_mobile_core::view`).
  Older servers send no key: the row is a plain row.
- `welcome.commands` lists the project command names of the served
  directory (`.claude/commands/<name>.md`), sorted. Clients store them,
  show them in the slash popup after the built-ins, send a `/name` line only
  for a listed name, and show the local unknown-command notice for any other
  `/word`. Absent (an older server) reads as none. The list is read once per
  connection. `welcome.command_rows` (section 15) replaces it where present.

Persisted meta (`SessionMeta.forked_from`, store `{id}.meta.json`): the
parent id and the kept turn count. Absent on sessions that were not forked,
so older meta files load unchanged.

Approval mode (additive):

```
Welcome { approval_mode?: "ask" | "yolo" | "deny" }
SessionMeta.approval_mode?: "ask" | "deny"          // store only
```

- `welcome.approval_mode` is the mode a session this client creates starts in, so a
  client can show it before the first session exists. For a remote client it is `ask`
  when yolo is only the default. Absent on older servers: show nothing.
- The meta key keeps a stricter mode across resume, fork and handoff. It is absent in
  yolo, and an unknown word reads as `ask`.
- A session put back to `ask` because a remote client acted in it sends the usual
  `config_changed` frame and a `note`.

## 10. Team stage notes (F1, additive)

Persisted event `progress` (team mode, `SessionEvent::Progress`):

```
{"type":"progress","text":"<one line, plain ASCII>"}
```

Written by a team run (`/team`, `teumi team`) at each stage boundary: the
plan (`team plan: N item(s)`), each round's start, merge, verify, review and
result. The words are the constants in `teumi_core::team` (`progress`
module). It travels as the ordinary live `Event` frame, so no frame is new.

Effect: one transcript note (`TranscriptEntry::Note`), in log order, and no
other state. It is not model content: no provider request, compaction input,
or `fork`/`rewind` turn cut sees it, and it is not handoff ownership (only a
trailing `handed_off` line is). Old logs have none and load unchanged. An
older binary reads a log that has these lines by skipping each as a corrupt
line (the store's warn-and-skip); an older client that receives the live
`Event` frame cannot decode the variant, as with every additive event.

## 11. Changed-files count (additive)

Server frame `WorkspaceChanged { dirty: u32 }`, and `LiveState.workspace_dirty:
Option<u32>` on attach:

```
{"type":"workspace_changed","dirty":3}
```

After every run ends (the moment `ContextChanged` is sent), the server counts
the lines of `git status --porcelain` in the session's working directory and
publishes the count when it moved. A directory that is not a git repository,
or a machine without git, sends nothing.

Effect: SET the status surface's changed-files count; the status line shows
`*3` after the folder, and nothing at 0 or before the first count. No other
state. An older client ignores the frame; an older server never sends it.

## 12. Rename compatibility (Modron -> Teumi, 2026-12)

The product was renamed from Modron to Teumi. No frame, field, event type or
close code changed, and no subprotocol name exists on the websocket (the
handshake carries no `Sec-WebSocket-Protocol`). The rule for every identifier
the other side parses or checks: keep emitting the old value, accept both on
input. A name is only changed where it is purely cosmetic.

Kept as they were (the peer parses or hashes them):

| Identifier | Where | Rule |
|---|---|---|
| `refs/heads/modron/handoff/<id>` and `<id>-session` | git handoff carrier (section 8, `handed_off.carrier_ref`) | Emitted as before; `handoff import` also accepts `teumi/handoff/<id>`. An older importer only parses the old prefix. |
| furrow workspace `modron-<id>`, bundle at `.modron/handoff/<id>.handoff.tar` inside the snapshot | furrow carrier | Emitted as before; import accepts `teumi-<id>` and `.teumi/handoff/`. |
| `sha256("modron-viewer:" + agent_key)`, first 16 bytes hex | viewer key the host and the bridge both compute (remote control) | Unchanged: the bridge computes the same hash. |
| cookie `modron_owner`, header `x-modron-grant` | bridge owner sign-in and grants | Unchanged (bridge Worker and browsers). |
| HKDF salt/info `modron-portal-v1`, `modron-invite-sig-v1`, `modron-vault-v1`, `modron-vault-aes-gcm-v1` | bridge invite signatures and credential vault | Unchanged: they are key-derivation labels, changing one makes stored data unreadable. |
| `modron-claude-device-id-v1`, `-v2` | hash input for the Claude Code device id | Unchanged: changing it changes the id the account sees. |
| env names the cloud container Worker sets (`MODRON_RUN_ID`, `MODRON_BRIDGE_URL`, `MODRON_HOST_TOKEN`, `MODRON_REPO`, `MODRON_BRANCH`, `MODRON_GIT_TOKEN`, `MODRON_HANDOFF_REF`), `MODRON_TEST_HOOKS` | deployed Cloudflare Workers | Unchanged: `teumi serve` reads both prefixes, so the container entrypoint needs no change on the Worker side. On 2026-12-22 the bridge Worker kept its name `modron-bridge` (a renamed Worker starts with empty Durable Objects and no secrets) and got the address `bridge.howlerops.com`; the container Worker keeps `modron-container` with Durable Object class `ModronAgent` / binding `MODRON_AGENT` for the same reason. |
| provider-side labels: the `originator` header `modron`, the key name `modron` minted at z.ai | outgoing requests to model providers | Unchanged: providers key their behaviour or lookups on them. |

Accepted in both spellings (new first):

- Environment: `TEUMI_X`, then `MODRON_X`, for every variable.
- Generative UI fence: the model writes ```` ```teumi-ui ````; ```` ```modron-ui ````
  from an old prompt or an old transcript still renders.
- Paths: `~/.teumi` / `~/.modron`, `~/.config/teumi` / `~/.config/modron`, state
  `teumi` / `modron`, project `.teumi/` / `.modron/` (see the README, "Renamed
  from Modron"). The unix socket is `~/.teumi/serve.sock`; `~/.modron` is a
  symlink to `~/.teumi` after the first migration, so an old client dials the
  same socket.

Changed (cosmetic only): the `client` label in the `hello` frame
(`teumi-mobile`, `teumi-remote-control`; nothing checks it), MCP `clientInfo`
name, HTTP user agents of the web tools, git author name of handoff and task
commits, temp file and tmux session names, task branch names (`teumi/<slug>-<id>`),
the system prompt's product name.

Release assets: `teumi-<target>.tar.gz` (`teumi`, `teumi-app-tui`) and, for the
transition, `modron-<target>.tar.gz` (`modron`, `modron-app-tui`, copies of the
new binaries) so that an installed `modron upgrade` keeps working;
`SHA256SUMS` covers both.

## 13. Background shell commands (additive)

A `bash` call with `background: true`, one that outlives its `timeout_ms`, or one
that goes silent (three minutes without output or CPU use, half a minute when it
has no connection either, five minutes if busy) runs on beside the agent. The session's list is one value, always sent whole:

```
{"type":"jobs_changed","jobs":[{"id":"bg1","command":"cargo test",
 "started_unix":1797980000,"log":"/run/user/1000/teumi-relay/x.log",
 "state":{"kind":"running"}}]}
```

- `state` is `{"kind":"running"}`, `{"kind":"exited","code":0}` (`code` null
  when a signal ended it) or `{"kind":"stopped"}` (a client stopped it).
  `ended_unix` is set once it is not running.
- Server frame `JobsChanged { jobs }` on every start and end;
  `LiveState.jobs` on attach (omitted when empty). Effect: SET the command
  rows of the tasks screen and the status line's `N in background`.
- `GetJobOutput { session_id, job }` is answered to the requester by
  `JobOutput { job, text, cut }`: the last 16 KB of the log without terminal
  escapes. Effect: the output under the selected row.
- `StopJob { session_id, job }` ends its process group; `JobsChanged`
  follows. An unknown or ended command is an `Error` to the requester.
- Both requests are session-scoped and Owner-only over a relayed tunnel.

A command that ends sends `Notify` (`done` for exit 0, else `failed`, text
`background command bg1 finished` or `... failed`; never the command line,
because the text becomes a phone push). If no run is live the server starts
one for it: its `Task` event begins with `[background command` and shows as a
harness note. It does not start one after an interrupt, while a plan waits for
its decision, or for a command a client stopped; the agent then hears of it
with the next message.

## 14. Session name, pin, export and compaction focus

All additive. The two requests are session-scoped, Owner-only over a relayed
tunnel, and refused on a share link.

- `UpdateSession { session_id, title?, pinned? }` renames and/or pins; an
  absent field stays. The title is folded to one line of at most 120
  characters and may not be empty. Allowed during a run. Answered by a `Note`;
  the client asks for the list again. `SessionMeta.pinned` (omitted when
  false) reaches clients in `Sessions`: they list pinned rows first, and
  `teumi sessions vacuum` keeps them. The last-update time does not change.
- `SessionMeta.subagent` (omitted when false, and by older servers) marks the
  session of a sub-agent, until somebody goes on in it by hand. A client that
  goes on with the last session by itself passes these rows over: after a turn
  that was cut off, the sub-agent's is the newer one.
- `ExportSession { session_id }` is answered to the requester by
  `SessionExport { name, markdown }`: a bare file name and the whole log as
  Markdown, without tool output and private (`!!`) commands. Effect: the
  client saves it as a file. A client never uses `name` as a path.
- `Compact { session_id, focus? }`: what the summary keeps in detail, at most
  500 characters.
- `Notify` on an attached client: an alert when the user is away (the
  terminal), unless it is about a sub-agent. Clients on the web use push.
- A user `Message` event that begins with one of
  `teumi_types::PLAN_NOTE_PREFIXES` (`Current plan:` and the like) is the
  harness showing the model its plan, the phase or the MCP servers still
  starting. Clients leave it out: the `Plan` event before it has the plan. An
  older client shows it as a harness note.
- A `Task` event that begins with `[retry]` (`/retry`) shows as a harness
  note, like `[background command`.

## 15. Skills, output styles and reload

All additive.

- `welcome.command_rows`: the project commands, then the skills a user may
  start with `/name`, each `{name, summary?}`. A client that reads it uses it
  in place of `commands`.
- `SkillsReq { session_id? }` is answered by `Skills { skills, command_rows }`.
  A row has `name`, `summary`, `source`, `prompt_tokens` (its line in every
  request, 0 while hidden), `body_tokens` (when used), `hidden`,
  `hidden_by_file` and `command`. Effect: the `/skills` list.
- `SetSkillHidden { session_id?, name, hidden }` saves `[skills] hidden` in
  config.toml, applies to every session's next run and is answered by
  `Skills`. A skill whose file hides it stays hidden.
- `RulesReq { session_id? }`, `RuleDraftReq { session_id?, words }`,
  `RuleSave { session_id?, draft, personal }` and `RuleRemove { session_id?,
  source }` are answered by `Rules { rows, draft?, text? }`. A rule has
  `source` (its file; empty for a new draft), `name`, `text`, `on`, `pattern`,
  `files?`, and `wrong` when its file cannot be used; a draft also has
  `breaks` (a line it catches) and `found` (where the project breaks it
  today). `RuleDraftReq` asks a model and saves nothing. Effect: the `/rules`
  list, and the draft with the ways to save it.
- `SyncReq {}` and `SyncSet { ids, on }` (owner on this machine only) are
  answered by `Sync { rows, text?, command_rows }`. A row is something another
  coding agent has: `id`, `from`, `text`, `detail` (never a key's value),
  `state` (`new`, `on`, `partly`, `changed`, `fixed`, `no`), `main` and
  `sign_in?` (the name of an MCP server that waits for the user's sign-in). The
  id `all` is every `main` row that is new, and `login:<name>` signs in to that
  server in the browser; `login:` alone signs in to every server that waits.
  `sign-ins`, never `main`, lets Teumi use the sign-ins that other agents saved. `Note`s on the way say how far it is. Effect: the `/sync` list, `text`
  above it, and the slash popup's `command_rows`.
- A `Task` event for `/name args` holds the typed line, then
  `<skill name="...">` and the instructions, then `</skill>` as its last line.
  Clients show the typed line only (`teumi_types::typed_task`), and settle a
  pending steer by it.
- `Personas.styles`: `{name, summary?, source}` per output style.
  `ConfigPatch.style` switches one (`default` or empty clears; an unknown name
  rejects the patch) and `LiveState.style` names the current one.
- `Reload {}` rebuilds agents, permissions, hooks, skills and MCP servers and
  is answered by `Reloaded { text, command_rows }`, or by `Error` with nothing
  changed. Effect: `text` as a note.

`SkillsReq` is Owner-only for the tunnel's own session; `SetSkillHidden` and
`Reload` act on the whole server and are refused through a tunnel. All three
are refused on a share link.

## 16. Rewind and the session tree

All additive.

- `RewindPointsReq { session_id }` is answered by `RewindPoints { session_id,
  points }`: the conversation's messages, newest first, then the branches that
  earlier rewinds left. A point has `at` (what `Rewind` takes), `text` (one
  line, cut), `turn` (0 for a branch), `branch?` (how many messages a branch
  holds; 0 for a change that `teumi rewind` took back) and `files` (how many differ now from then). Effect: the `/rewind` list.
- `Rewind { session_id, at, conversation, files }` goes back to just before log
  event `at`. Refused while a run is active, and for a session handed to
  another host. Answered by `Rewound { session_id, text, prompt? }`: `text` as
  a note, `prompt` (the message the conversation is back before) into an empty
  composer.
- After a rewind every attached client gets a `Snapshot` it did not ask for,
  with a new `last_seq`. It replaces the transcript.
- `Snapshot.events` is the conversation as it stands. What a rewind left is not
  in it, and a `Checkpoint` in it has no file content.
- `SessionEvent::Rewound { at?, files?, note? }`: `files` are the paths put
  back, shown as a transcript note. `at` names a place in the stored log and is
  absent in a snapshot. `note` is what the model is told when the files and the
  conversation no longer match.

The stored log only grows. Each event follows the one before it, except that
`Rewound { at }` follows whatever event `at` followed, so the log is a tree and
a later rewind can return to a branch (`teumi_types::branch`). Before files are
put back, their present content is stored as `Checkpoint` events, so the files
of a branch return with it.

Both requests are Owner-only for the tunnel's own session and are refused on a
share link.

## 17. Remembered commands and session secrets

All additive.

- `Decision::AllowCommand` (`allow_command`) allows the call and remembers its
  command for the project. Clients offer it, before `deny`, only for a `bash`
  call that `teumi_types::remember::offer` has entries for, given
  `LiveState.remembered`; an absent `remembered` means the server keeps none.
  Its label names the entries (`always allow cargo test in this project`).
- The server resolves it as `ApprovalResolved { decision: allow_once }`, a word
  every client knows, then publishes `ConfigChanged` with
  `patch.remembered`, the project's whole list. When the command cannot be
  remembered it still runs, and a `Note` says why it will ask again.
- `SetConfig { patch: { forget_command } }` removes one entry; the echo carries
  `remembered`. Effect of both: the commands listed in settings, and what the
  waiting approvals offer.
- `SetSecret { session_id, name, value? }` sets a session secret, or takes it
  away when `value` is absent. Answered by a `Note`, or an `Error` that says why
  not. Every client gets `ConfigChanged` with `patch.secrets`, the names.
  `LiveState.secrets` has them too. No frame ever carries a value back.
- From then on every frame of the session has the value replaced by
  `[secret <name>]`. When the value already stood in the conversation, attached
  clients get a `Snapshot` they did not ask for, without it.

On a tunnel `allow_command` is Owner-only, unlike the other decisions, and
refused on a share link. A `SetSecret` with a value is refused for every role,
since it would pass the bridge; without one it is Owner-only.

## 18. Work beside the conversation

All additive.

- `Btw { session_id, question, earlier? }` asks something on the side, while a
  run goes on or not. `earlier` is the side conversation so far
  (`{ question, answer }` each), which the client holds: the server keeps
  nothing, and the session's log gets only the cost. Answered to the asker by
  `BtwAnswer { question, answer, error? }`. Effect: the side conversation,
  which stands in for the transcript while it is open.
- `Recap { session_id }` is answered by a `Note`: where the conversation
  stands, in one sentence.
- `Handoff { session_id, focus? }` makes a fresh session whose log starts with a
  summary of this one, written with `focus` in mind, on the same model, effort
  and style. Answered by `HandoffReady { session_id, text }`: the client
  attaches to `session_id`, the fresh one, and shows `text` as a note. Refused
  for a task's session, which stays in its worktree.
- `Subtask { session_id, task }` gives `task` to a copy of the session's agent
  that knows the conversation so far, at most four at a time. Answered by a
  `Note`. It is a swarm row (`steer_agent`, `kill_agent`) and a session of its
  own, goes on when the session's run ends or is interrupted, may ask for
  approvals at any time, and settles with `agent_finished`. Its result joins the
  conversation as a message that starts with `[subtask finished]`: at once
  between runs, before the next model request during one.
- `Workflow { session_id?, text }` runs a script that drives many agents: its
  name (or its path), then its arguments. Needs an idle session; without one it
  makes a session, which a client that watches none is attached to, as with
  `Submit`. Answered by a `Note`. The script is a background command of the
  session (`jobs_changed`, `stop_job`). Its agents are swarm rows labelled
  `workflow`, eight at once at most, which may ask for approvals at any time
  and end with the script.
- `Pause { session_id, paused }` holds the session's agent and every sub-agent
  before their next model request or tool call, or lets them go on. Refused
  while nothing runs. Every client gets `PauseChanged { paused }`, and
  `LiveState.paused` says it too. Interrupting, a new run, and the end of a run
  with no subtask left beside it lift the hold.

On a tunnel all of them are Owner-only and refused on a share link, but for
`Handoff`, which is refused for every role like `new_session`: a tunnel serves
one session.

## 19. Review and diff

All additive. `what` names a change as the user types it: a pull request
(`#12`, `12` or its URL), a branch (against the commit it left the default
branch at), a commit, or a range. Nothing: the uncommitted changes and new
files, or the branch when there are none.

- `Review { session_id, what }` starts a reviewer with a fresh context on that
  change. `what` may start with `security`, and may end with a note for the
  reviewer. Answered by a `Note`, or by an `Error` when there is no such change.
  It works like a `Subtask` (section 18): a swarm row, and a result that joins
  the conversation as a message, here one that starts with `[review finished]`
  and numbers the findings, the worst first. A change that is not checked out is
  read in a worktree of its own, where the reviewer runs nothing.
- `DiffReq { session_id, what }` is answered to the asker by
  `Diff { title, diff, cut }`: what the change is and its unified diff, up to
  400 KB; `cut` says that there is more. Effect: the diff screen. The notes a
  user pins there stay in the client and go out as an ordinary message.

On a tunnel both are Owner-only and refused on a share link.

## 20. Pages and feedback

- `ShareFile { session_id, path }` publishes a file of the session's project on
  the bridge: `.html` as it is, `.md` and `.txt` rendered. Nothing hidden and
  nothing outside the project. Shared again in the same session it keeps its
  address. Answered by `PagePublished { url, note? }`; `note` says what the
  page lacks (something it loads from elsewhere). Refused on every tunnel, like
  `PublishPage`.
- `Cloud { session_id?, text }` works in the owner's cloud; `text` is what was
  typed after `/cloud` (a task, `move`, `back`, `schedule ...`). Answered by
  `Note`s, the last of which says what came of it, or by an `Error`. A session
  that goes or comes back is sent to every client as a new `Snapshot`. Refused
  on every tunnel.

All additive. `session_id` is absent before the first message of a client.

- `PageReq { session_id?, page }` is answered to the asker by
  `Page { title, text }`: lines of text, where a line that starts with `# ` is a
  heading. Effect: the reader screen (the diff screen without notes). `page` is
  one of
  - `release_notes`: what the last ten releases changed, from GitHub;
  - `cloud`: the owner's cloud runs and schedules (refused on every tunnel);
  - `context`: what fills the session's context, part by part, and how much of
    it `drop_output` would take out;
  - `usage`: tokens, cache and cost of the session by model, and by day;
  - `memory`: the instruction files and the remembered facts;
  - `todo`: the agent's list in full;
  - `debug`: versions, settings, tools and the last model calls;
  - `report`: the last seven days over all sessions, counted; `report_advice`:
    the same with a model's advice, one request. Both only for the owner's
    own clients: they show other sessions' titles and messages;
  - `mcp`: the MCP servers, how each stands and its tools.
- `DropOutput { session_id }` takes old tool output out of what the model reads,
  without a model call. The newest five results, short ones, and those of
  `skill`, `ask_user` and `delegate` stay. Refused while a run goes on. The log
  gains `OutputDropped { call_ids }` and keeps the output itself; clients show
  one line. Answered by a `Note`.
- `ForgetFact { session_id?, title }` removes a remembered fact, from the
  project's memory or else from the one every project shares. Answered by a
  `Note`.
- `Mcp { action: reconnect | login | logout | browser | computer, name }` acts on
  the MCP servers; `name` is the server's, and for `browser` and `computer` what the
  user typed (`on`, `off`, or empty to ask; for `browser` also `chrome` and
  `playwright`). `login` opens the
  browser on the server's machine and waits for it; with an empty name it does so for
  every server that waits for a sign-in, and answers with which work and why others
  do not. `Note`s tell how it goes; the
  answer is a `Note` or an `Error`. Refused on every tunnel and share link, like
  `Reload`.
- `Feedback { session_id?, text }` prepares feedback about Teumi and posts
  nothing. Answered by `FeedbackDraft { title, body, matches, can_post, note? }`:
  exactly what would be posted, and up to four issues (`{ number, title, open }`)
  that share its words. `note` says why it could not look. `can_post` is whether
  the server's `gh` is signed in. Effect: a list to pick from.
- `SendFeedback { session_id?, title, body, issue? }` posts it, as a comment on
  `issue` or as a new issue, under the user's GitHub name. A client sends it
  only for a row the user picked. Answered by a `Note` with the link. Without
  `gh` the server opens the browser on the issue form, filled in.

On a tunnel all of these are Owner-only and refused on a share link.

## 21. What a running command prints (additive)

Server frame `ToolOutput { call_id, text }`, while a `bash` call (or a `!`
command) runs:

```
{"type":"tool_output","call_id":"toolu_1","text":"compiling 212 of 480\ncompiling 230 of 480"}
```

`text` is the last 12 lines the command printed so far, stdout and stderr in
the order they came, without terminal escapes, without blank lines and with
the session's secrets hidden. It is sent at most every 400 ms and only when it
changed, so a command that is done sooner sends none. A command of a sub-agent
sends none. It is not saved, and the model never gets it: the call's result
says it all.

Effect: SET the lines under that running step (the last five of them; the tool
details show all). They go when the call's `Done` arrives or the turn ends.
`LiveState.turn_tools[].output` holds them for a client that attaches while the
command runs. Nothing of it appears once the call is done, when `output` is
the start of the result, as before.

## 22. What a turn changed (additive)

`SessionEvent::Changes { files }`, an ordinary line of the log and an ordinary
live `Event` frame, right before the terminal `TurnTrace` of a run that touched
a file:

```
{"Changes":{"files":[{"path":"src/a.rs","added":1,"removed":1,
 "diff":"@@ -11,3 +11,3 @@\n fn go() {\n-    old();\n+    new();\n }\n"}]}}
```

Each file is compared as the run found it (its first `Checkpoint` of the run)
with what it holds at the end, so a step that a later one took back is not
shown; `same` says that nothing is left of its changes. `diff` holds the hunks
of a unified diff with one line around each change: at most 40 rows of a file
and 200 in all, so it can end early, while `added` and `removed` count
everything. It is empty for a file that is no text or over 256 KB. The
session's secrets are hidden. A run that failed or was stopped, and one of a
sub-agent, has none.

Effect: after the turn, its changed files with their first lines (about 16 rows
in all, `teumi_view::steps::closing_diff`), in place of the step-by-step
counts. No provider request, compaction input or turn cut sees it. Old logs
have none and show the files alone. An older binary skips the line, and an
older client cannot decode the frame, as with every additive event.

## 23. When a call begins (log only)

`SessionEvent::ToolStarted { call_id }`, a line of the log and never a frame:
clients get neither it nor a snapshot with it (`SessionEvent::is_log_only`).

```
{"type":"tool_started","call_id":"call_1"}
```

Written right before a call runs that may change something, after every
question about it is answered. Tools that only look have none. Each
`ToolResult` is written as soon as its call ends, so results of calls that ran
side by side are in the order they ended; the model and the transcript have
them in the order of the calls.

A turn can stop in between: a crash, or an interrupt. When the session goes on
(a message, `/retry`, `/compact`, `--resume`, ACP), the engine first writes a
failed `ToolResult` for every call of the last answer that has none. It says
that the call may have done some or all of its work, or, when no start was
noted, that it changed nothing. From there it is a result like any other. In a
log from before 0.1.22 a call without a result may have run.

`SessionEvent::CommandStarted { pid, started, command }` is a second line of
this kind:

```
{"type":"command_started","pid":4711,"started":91822,"command":"npm run dev"}
```

Written once a shell command has run for a second, and at once for one that
starts in the background; a sub-agent's is in its lead's log too. `started` is
when the process began, in the system's own unit, so a reused number is not
taken for it. A command goes on when Teumi is killed. So when the session goes
on in another process, a user message of the harness (it begins with
`[background command`) names the ones that still run and says how to stop
them, once. A client that opens such a session gets a `Note` about it. Teumi
stops none of them by itself.

An older binary skips both lines.

## 24. A message that a run took along (additive)

`SessionEvent::Steered {}`, a line of the log and a live `Event` frame, right
after the `Task` line of a message that was sent while a run was at work:

```
{"type":"task","text":"use the other name"}
{"type":"steered"}
```

Effect: that message goes on with the turn. The panel's steps go on too, where
any other `Task` starts a new turn. No client shows a row for it, and no
provider request sees it. Old logs have none: there each message starts a turn.
An older binary skips the line, and an older client cannot decode the frame, as
with every additive event.

## 24b. A chat that goes on in another folder (additive)

```
-> {"type":"move_session","session_id":"...","folder":"../other"}
<- {"type":"session_moved","session_id":"...","folder":"/home/me/other",
    "text":"this chat works in /home/me/other now, on branch main"}
```

`folder` is a path as the user types it: from the chat's present folder, with
`~`, or `-` for the one before. Empty, nothing moves and the answer says where
the chat is. Refused while the agent or a sub-agent is at work, for a session
handed to another host, and, towards another project, while a loop or a
schedule is set. An error means that nothing changed. Owner-only for the
tunnel's own session, and refused on a share link.

Effect (every client): `text` as a note, unless the conversation ends with it. Every attached client gets a
`Snapshot` it did not ask for, as after a rewind: it holds the new settings.

- `LiveState.folder` is where the chat works. `LiveState.commands` are that
  folder's commands and skills; absent, those of `Welcome` hold.
- `SessionEvent::Moved { from, to, text?, note }`: shown as a transcript note,
  `text` or else where the chat is now. `note` is what the model is told. The engine adds one by itself when a run starts in
  another folder than the conversation knows, whoever opened it there: a client
  over ACP that loads the session with another `cwd`, another window,
  `--working-dir`, or a folder that is gone. Every path before it is of `from`.
- A session's saved data has `folder { path, moved }`. With `moved` the user
  moved it, and it opens there again whichever window opens it.
- `create_task` and `personas_req` take an optional `session_id`: the repository
  and the agents are those of the folder that chat works in.

An older client reads the unknown event as it does any other (see the
compatibility rules). An older server that opens a moved chat runs it in its
own folder and does not tell the model.

## 25. What each step changed (`work_req`, `work_file_req`)

A turn is shown as steps (`teumi_view::worksteps`), and a step's files as those
to read and those that only got what many files got
(`teumi_view::filekinds`). The calls' own results name at most 8 files, so a
client asks for the rest:

```
-> {"type":"work_req","session_id":"...","turn":"call_1"}
<- {"type":"work","session_id":"...","turn":"call_1","work":{
     "all":{"files":[{"path":"src/a.rs","kind":"read","added":3,"removed":1}]},
     "swaps":[{"old":"modron","new":"teumi"}],
     "turn":{"files":285,"read":64,"added":6049,"removed":4520},
     "steps":[{"id":"point:Rename the crates","list":{"files":[...]}}],
     "outside":2}}
-> {"type":"work_file_req","session_id":"...","path":"src/a.rs"}
<- {"type":"work_file","session_id":"...","file":{...},"lines":[
     {"add":false,"n":12,"text":"use modron;","shared":true},
     {"add":true,"n":12,"text":"use teumi;","shared":true}]}
```

`turn` is the id of any tool call of the turn; without it, the newest turn
that has one. `all` is the whole session. A step's `id` is the one the client
cuts for itself from the transcript. `kind` is `read`, `same`, `moved` or
`generated`. `outside` counts the files that git shows as changed and no call
accounts for.

The server works it out when it is asked, from the `Checkpoint` lines that a
rewind uses and the files as they are now. Nothing is written for it and the
run knows nothing of it. The session's secrets are hidden, and a file that is
no text or over 256 KB is named with `unknown`. A list names at most 2,000
files and says in `more` how many it left out; a file shows at most 4,000
lines. Both requests need the role that `diff_req` needs.

Effect (every client): the panel's lists. A client that gets an error (it only
watches, or the server is older and cannot read the request) shows no error: it
keeps the names and counts that the calls gave it.
