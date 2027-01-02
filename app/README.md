# Teumi app

The unified client: one NSH chat screen (`src/chat.rs`) over the shared
client core (`mobile/rust-core`), with three hosts.

- Terminal host: `src/bin/teumi-app-tui.rs`, `src/session.rs`, `src/demo.rs`.
- Web host: `src/web.rs` (wasm32 only), the same link, driven by the page timer.
- Phone host: `src/phone.rs` (iOS, and the feature `phone` for its tests), the
  same page (`src/page.rs`) in an app of its own.

## Terminal

    cargo run --bin teumi-app-tui                     # the local server (see below)
    cargo run --bin teumi-app-tui -- --demo           # built-in demo script
    cargo run --bin teumi-app-tui -- --url ws://127.0.0.1:7000 [--token T]

With no flags the app picks its server in this order:

1. `TEUMI_URL` is set: connect to it when it answers a websocket handshake
   within 500 ms, else start a server there (loopback only).
2. `--session` names a session open in another window: join it there.
3. A server the user started (`teumi serve`) answers on
   `~/.teumi/serve.sock` and serves this folder: use it. With `--provider`,
   `--model` or `--sessions-dir` the app starts its own instead.
4. Start `teumi serve` as a child of the app, wait up to 5 s for it, connect:
   on `127.0.0.1:7699` and `~/.teumi/serve.sock` when they are free, else on
   a socket of this window's own (`~/.teumi/run/app-<pid>.sock`, no port).
   So every window has its own server and folder, and none depends on
   another. The app stops that child on exit (SIGTERM, SIGKILL after 2 s),
   also on Ctrl+C and on panic, and the child stops by itself when the app is
   gone without a word (`--for-app`). A child that dies is started again on
   the same address (not after three times within a minute), gets the
   session's settings, and goes on with the turn it was cut off in
   (`/autoretry off` leaves that to you). A server that was already running
   is never touched.
5. Otherwise (remote address, or no binary): a full-screen message with the
   reason and the two ways out. Any key exits non-zero.

`--url` connects to that server without probing; `--socket PATH` connects to
a unix socket; `--demo` plays the demo.

Flags:

- `--url`, `--socket`: connect with no probe. A plain `ws://` to a
  non-loopback host is refused unless `--insecure-lan` is given (trusted LAN
  only); the reason is shown on the message screen.
- `--token T`: device token for the server (any mode that connects). Without
  it the token comes from a `?token=` in `--url`, else `TEUMI_DEVICE_TOKEN`.
- `--session UUID` (alias `--resume UUID`): attach to that session.
- `--new`: attach to nothing; the first submit starts a new session.
- Default (no session flag): the most recently updated session whose folder
  is the current directory; with none, a new session on the first submit.
- `--continue`: the most recently updated session of any folder; with none,
  a message screen that exits non-zero. Both pass over sessions that are open
  in another window; `--session` joins one of those.
- `--provider P`, `--model M`: passed to a server the app starts.
- `--working-dir DIR`, `--sessions-dir DIR`: passed to a server the app
  starts (`teumi serve` takes both); refused with `--url`, `--socket`, or a
  `TEUMI_URL` server that is already running.
- `--keep-server`: leave a server the app started running after exit.
- Config flags, sent to the attached session after attach (future turns
  only): `--approval-mode ask|yolo|deny` (also passed to a server the app starts),
  `--yolo` (alias `--approve-all`, short for `--approval-mode yolo`), `--effort low|medium|high|xhigh|max`,
  `--goal TEXT`, `--agent NAME`, `--sandbox off|seatbelt|bwrap`, `--allow TOOL`
  and `--deny TOOL` (both repeatable). With no session attached yet, the app
  starts a new one so the config has a session to apply to.

Environment:

- `TEUMI_URL`: the server address to probe, connect to, or start.
- `TEUMI_BIN`: the `teumi` binary to start. When set it must be a file
  (no fallback). Otherwise `teumi` next to the app's executable, then `teumi`
  on `PATH`.
- `XDG_STATE_HOME`, `HOME`: the log of a server the app starts goes to
  `$XDG_STATE_HOME/teumi/app-serve.log`, or `~/.local/state/teumi/app-serve.log`.
  Server output never reaches the terminal UI.

- `TEUMI_MOUSE`: `0` leaves the mouse to the terminal, `1` takes it, over the
  `mouse` line of `app.toml` (below).

Mouse (`src/mouse.rs`): a click opens a link, picks a row or an answer, and
puts the caret in the message box. The wheel scrolls what is on screen (the transcript,
the side panel or a file
under the pointer, the help rows; on a list it moves the selection). Drag to
select, or double-click a word: the text is on the clipboard when the button
comes up (`pbcopy`, `wl-copy` or `xclip`; over SSH, or without one of them,
the terminal is asked with OSC 52, which some terminals refuse). The screen
holds still while the button is down. For the terminal's own selection hold
its modifier while dragging: Shift in most, Option in iTerm2, Fn in
Terminal.app. Two lines in `$XDG_CONFIG_HOME/teumi/app.toml` (or
`~/.config/teumi/app.toml`) change this, from the next start:

```toml
mouse = false      # the terminal keeps the mouse: plain drags select there,
                   # and the wheel does nothing here
scroll_lines = 3   # rows a wheel step scrolls, 1 to 20
```

Status (`src/report.rs`): the app tells its terminal what it does, with the
Program Status Protocol (OSC 7501), so that Herdr and others can show it beside
the terminal's name: working, blocked on an approval or a plan, done, failed or
idle. `herdr-app ls` lists it with `"app": "teumi"`. A terminal that does not
know the sequence ignores it; tmux keeps it to itself.

Dictation (`src/voice.rs`): F4 or `/voice` starts listening, F4 again writes
what was said into the message box, unsent, and Esc drops it. A recording ends
by itself after five minutes and its file is deleted once it is written down.
It takes two programs: a recorder (`rec` from sox or `ffmpeg` on a Mac;
`arecord`, `parecord`, `rec` or `ffmpeg` on Linux) and whisper.cpp
(`whisper-cli`), on a Mac `brew install sox whisper-cpp`. `/voice setup
[base|small|turbo]` fetches a speech model from whisper.cpp's page on Hugging
Face into `~/.teumi/models` (60, 190 or 574 MB; `small` without a name, `turbo`
is the most accurate) and checks it against the published SHA-1. A Mac asks
once whether the terminal may use the microphone. Nothing is sent anywhere,
unless you name a service of your own in `app.toml`:

```toml
voice_language = "en"     # default: found out from what you say
voice_model = "turbo"     # which of the fetched models, or a path
voice_record = "..."      # a command that records to {file} until Ctrl+C
voice_transcribe = "..."  # a command that prints the words in {file}
```

A speech service instead, on one line (quotes inside the value stay as they
are); your recordings then go to that service:

```toml
voice_transcribe = "curl -sf https://api.openai.com/v1/audio/transcriptions -H "Authorization: Bearer $OPENAI_API_KEY" -F model=whisper-1 -F response_format=text -F file=@{file}"
```

A status line of your own: `/statusline <command>` (saved as `statusline` in
the same file; `/statusline off` removes it) shows the first line that the
command prints above Teumi's status bar. The command runs with `sh -c` in the
session's folder, on your machine and as you, again whenever the session
changed (at most twice a second, 5 seconds each) and reads the session as JSON
on its input. The field names are Claude Code's, so its status line scripts
work: `session_id`, `cwd`, `version`, `model.id`, `model.display_name`,
`workspace.current_dir`, `workspace.project_dir`, `cost.total_cost_usd`,
`context_window.used_percentage`, `.context_window_size`,
`.total_input_tokens`, `.total_output_tokens`. Teumi adds `provider`,
`effort`, `approval_mode`, `goal`, `running` and `background_commands`.
Colours the command prints are dropped.

```sh
/statusline jq -r '"\(.model.id) \(.context_window.used_percentage)% $\(.cost.total_cost_usd)"'
```

Connection line: `connected` / `connecting` / `disconnected` (the core's
words), then the address, then `started by teumi-app` when the app started
the server. If the connection drops, the app shows `disconnected`, retries
every 2 s (doubling, capped at 30 s) and re-attaches to the same session.
Esc or Ctrl+C leaves while it retries.

What it did (terminal, `src/term/work.rs` and `work_rows.rs`): Ctrl+T, or a
click on the line above the message box, opens the turn's steps and every
changed file over the window. Up/Down move, Enter or Right opens, Left closes,
Tab changes between Steps and Files, `/` finds a file, Esc goes back one level
and Ctrl+T closes it. In a file `d` shows all of its lines, Left and Right go
to the files beside it, and a number goes to that step. On the web a tap on
the turn summary toggles a panel with this turn's tool rows (the last group's
when the live turn has none), verbatim from the snapshot.

Shell passthrough: a composer line starting with `!` runs the rest of the
line on the server (through the core's `shell` call, under the usual approval
rules) and never reaches the model. A bare `!` is the server's usage refusal.
Refusals and output arrive through the status line's note or error.
`!!command` is the private form: the same run, shown in the transcript with the
shared private mark, and never sent to the model (the core's
`shell_private`). Its output rows are dim; the command line is bold.

Model picker: Enter switches the session's model only. Shift+S (terminal) or
the "save as default" control (web) on the highlighted row writes that model
and its provider as the server's default for future sessions
(`persist_default_model`). A refusal (for example over a portal tunnel) shows
through the status line's error.

Pickers: `/mode`, `/sandbox`, `/effort`, `/agent`, `/style` and `/theme` with no argument
open one list screen (`nav.rs` `Screen::Picker`, `picker_rows`). The current
value carries a dot. Type to filter, Up/Down move, Enter applies and closes,
Esc clears the filter, then closes. `/rewind` lists your messages and the
branches you left; if files changed since, a second list asks whether the
conversation, the files or both go back. `/skills` is the same list with a dot on
each skill the model sees; Enter turns one over and the list stays open. A list
longer than the screen scrolls with the selection. `/secret NAME` opens a masked
field on Settings for the value of a session secret; bare `/secret` goes to
their rows, where Enter replaces a value and `d` takes one away. The Settings rows for approval mode,
effort, sandbox, theme and agent open the same pickers on Enter (the old
terminal's bare commands opened the same menus). `/mode yolo` and the other
arguments still apply directly. Shift+Tab steps the approval mode: yolo
(the default), ask, deny, then yolo again.
Agent lists the server's personas: the picker opens with `personas_req`, and each
row is the core's `name - summary` text verbatim, the current one marked. Enter
sends `set_config` with that persona. Until the list arrives, or when the server
refuses it (a portal tunnel), the picker shows the shared "none" row. There is
no row that clears the persona: the server refuses an empty name.

Settings removal: `d` on a permission rule or an allow or deny entry asks
first (y or n). A rule removal sends the rest of the set through
`ConfigPatch.rules` (the setter replaces the whole set); a tool entry goes
through `set_tool_lists`. On the web, a remove control sits beside the row.

Images: Ctrl+V (terminal) reads an image from the system clipboard: `wl-paste`
or `xclip` on Linux, `osascript` (a JavaScript-for-Automation script that writes the
pasteboard's PNG, TIFF converted, to stdout) on macOS, bounded at 2 s per tool
(`src/clipboard.rs`, the tools injectable for tests). An image waits above
the composer for the next submit, as a picture (`src/picture.rs`): the terminal
shows it itself where it answers the query of Kitty's graphics protocol (Kitty,
Ghostty, WezTerm, iTerm2, herdr in one of them), and half blocks stand for it
elsewhere. PNG is read here, other kinds through `sips` on a Mac, and by name only on
Linux. Ctrl+P makes it large, and Backspace on an empty composer removes the last one
before it dequeues a message. Sent pictures stay under the message in this window;
the log keeps the words only. A refused submit keeps
its chips. With no image on the clipboard, Ctrl+V pastes the clipboard's text into
the composer. On the web, the `attach` control beside the composer opens the browser's
file chooser for an image: the picked file becomes the same chip (`AttachFile`, read
with `Blob.arrayBuffer`, checked by the core's `attachment_from_bytes`). A paste
that is nothing but the paths of image files, which is what a terminal makes of files
dropped on it, attaches them; an empty paste asks the clipboard for its picture. A
long paste shows its first lines above the composer, and `edit it here` unfolds it.

Tool lists: `/allow <tool>` and `/deny <tool>` add the tool to the list for
future runs (the core's `set_tool_lists`); bare, they show both lists.
`/worktree <title>` creates a task session; bare `/worktree` and `/tasks` open the
tasks screen. `/automations` opens the automations screen.

Automations (`/automations`): the server's rows (name, every N minutes, last run),
type-to-filter (Esc clears the filter, then closes). `a` with an empty filter (or
the web `add` control) opens an inline form: name, prompt, interval minutes. Tab or
Enter moves between fields, Enter on the last field saves, Esc closes it. The
interval must be a whole number of at least 5 minutes (the server's floor, mirrored
in `view::AUTOMATION_MIN_INTERVAL_MINUTES`); a refused form stays open with its
message. `d` (or the web `delete` control) asks `delete <name>? y / n` first. The
list refreshes when the screen opens and after each change.

Tasks (`/tasks`, bare `/worktree`): the sessions that carry a branch, as
`title - branch - running|idle`. Type to filter; `n` (or `new task`) opens the title
form (Enter creates the task in its worktree and goes to chat); Enter attaches the
selected task's session and returns to chat; `m` (or `merge`) asks `merge <branch>
into its base? y / n`. The status line of the selected row is requested when the
screen opens and when the selection moves, and the core's note (the status, or the
merge result, ok or the conflict summary) shows at the foot of the screen. Each row shows the core's summary under it
(`ahead 3 - 1 file (+120 -14)`) once a status arrives. The statuses are asked
for when the screen opens, when the selection moves past the rows the last
refresh covered, and every 5 seconds while the screen shows (never while
another screen is up). The core answers ten rows per call, round-robin.

`/clear` hides the transcript rows on screen in this view only; nothing is sent. A
reconnect or a session change shows them again. Notes in the status area (the core's
`last_note`) expire after 2 s, the old terminal's toast length. `last_error` stays until the user has
typed, clicked or sent something and it has been up for 4 s, or for as long as it is still
the case (the connection is down, or the last turn ended with it). An outcome that is no
failure (nothing to copy, nothing new to sync) is a note, never an error.

`@file` completion (terminal only): an `@` that starts a token opens the
suggestion list with workspace paths that contain the text typed after it
(case-insensitive). Up/Down choose, Tab replaces the token with `@path `,
Esc hides the list, Enter sends as typed. The walk starts at the app's working
directory, respects `.gitignore`, skips hidden entries, `target` and
`node_modules`, keeps 200 paths and stops after 400 ms, on a background thread.

The message box grows to 6 lines on the web and 12 on the terminal, and then
scrolls inside itself; the transcript shrinks to match.

On the terminal it is an editor (`src/term/editor.rs`): Ctrl+A/E, Ctrl+B/F
and Alt+B/F or Alt with an arrow move; Ctrl+W, Alt+D, Ctrl+U and Ctrl+K cut, Ctrl+Y puts
back and Alt+Y steps to the cut before; Ctrl+Z undoes and Alt+Z does it again;
Ctrl+G opens the message in `$VISUAL` or `$EDITOR`. A paste of more than a few
lines shows as `[Pasted text #1, 40 lines]` and is sent in full; one Backspace
takes it out. Ctrl+R searches what you sent before, Ctrl+R again goes further
back, Enter takes it to edit, Esc leaves the draft as it was. The messages sent
from a folder are kept for the next start in `history.jsonl` beside the app's
log, for this user only to read.

Side panel (terminal, `src/term/side.rs`): from 110 columns, the same steps
and files beside the conversation, then the helpers, how full the context is
and what was used. A file opens in place of the conversation; Esc closes it. `/panel off`, `/panel on` or the Settings row change it, saved as
`side_panel` in `app.toml`. A narrower window has one line
above the message box instead: the step that goes on, or how it ended.

Answers (terminal): links and files that exist open with a click (or as the
terminal opens links); code is coloured; a `teumi-ui` block (the
`generative-ui` skill) is drawn as a bar, line or share chart, a table or a form,
on the web too (`src/ui_draw.rs`). While one arrives there is a word in its place.
A file from `/export`, `teumi "<task>"` and an ACP client that does not draw
such blocks (docs/CONFIG.md) get them as markdown, number for number.

Forms: an answer that ends with a `teumi-ui` form is filled in where it stands,
in place of the message box (`src/term/dock.rs`; on the web a card over the box,
`src/ui_form.rs`). Up and Down move through the choices and on to the next
question, Enter takes one, words go into the open field (any words do, also for a
question with choices), Tab goes to the next set of questions when the answer has
several forms, and everything takes a click. Nothing is sent before the last
step, except by a form with one question. The answers are one ordinary message
(`teumi_view::questions`), so `/compact`, `/handoff`, a reopened chat and a waiting plan have them (they
change the plan). Esc puts the form away to write a message instead; Tab brings
it back. Text typed before the form came is never taken for an answer.

Keys (the same on web, where the router sees DOM keys): Enter sends;
Ctrl+J and a line ending in `\` always add a line (the `\` is replaced by
the line break); Shift+Enter adds one where the terminal reports it (the app
asks for the kitty keyboard flags and falls back silently). A pasted block
arrives as one input and never submits. Alt+Enter queues. Esc takes the first
of: deny a pending approval, keep a pending plan, close suggestions, interrupt
a running turn, clear a non-empty draft, return a scrolled transcript to the
live tail ("esc live"). y/a/s/n decide approvals (`y` allow once, `a` allow all
for the run, `s` allow that tool for the session, `n` or Esc deny) and y/r a
plan. `c`, on a row of its own, always allows a shell command in this project;
it is there only when the command can be remembered (`teumi_types::remember`),
and Settings lists what was allowed, `d` takes one away. With an approval pending, text typed in the composer is a steer: Enter
denies the call and sends the text to the model (a slash command or `!` line
keeps its own meaning, and y/a/s/n are plain letters once the composer has
text). The approval type-ahead guard (below) ignores the decision keys for
300 ms after the prompt first shows. The strip names the time left
("auto-denies in 42s") in the last minute of an approval's wait (10 minutes by
default, `TEUMI_APPROVAL_TIMEOUT_SECS`).
Up/Down
recall sent inputs (last 200) from an empty or just recalled message box.
The wheel, PageUp and PageDown scroll the transcript; Home/End jump when the
composer is empty; a scrolled view stays put and shows "new output below".
The wheel never reaches the composer: only the Up and Down keys recall. Shift+Tab
steps the approval mode. Ctrl+C interrupts a running turn; a second press
within two seconds, or Ctrl+C when idle, quits. On exit the app prints the
session id and the `teumi-app-tui --session` command to resume it. The
approval type-ahead guard (`chat::route_key`, `APPROVAL_KEY_GUARD`, the old
terminal's lib.rs:962-973) ignores a decision key (y, a, s, n, Esc on an
approval; y, r on a plan) that arrives within 300 ms of a prompt first showing,
measured on the app clock. The key is consumed, not sent to the composer, and
the prompt stays. A new request id starts a new window; the web's option
buttons apply the same window to taps. The old terminal shows no cue at that
moment. A scrolled transcript shows its lines above the view ("N lines above",
`mobile-core` `scrolled_up_hint`). `/allow` and `/deny` with no argument open
the tool list in Settings (`d` removes an entry). `/auth <provider>` opens the
credentials screen on that provider's row and starts key entry or sign-in.
`/sandbox bubblewrap` is `bwrap`. `/reasoning` on also asks the provider for a
reasoning summary (`set_reasoning_summary`); a refusal shows as the error line.
The agent picker says there is no row that clears a persona (the server refuses
an empty name). The
help screen (F1, `?`, `/help`) has three tabs, General, Commands and
Shortcuts (the old terminal's tabs). Tab and Shift+Tab, or Left and Right,
switch tabs; the wheel, Up and Down, PgUp and PgDn, Home and End scroll; Esc
closes. Shortcut rows come from the key table in `src/help.rs`,
command rows from the shared slash table. `/reasoning` shows the live
reasoning tail.

Credentials (`/auth`, or the Settings auth row): the provider rows from the
core, label and status verbatim (the terminal puts subscriptions first, then
API keys). Enter on an OAuth-capable provider starts
the server-side browser sign-in and shows its progress (stage, the URL, the
device code). Enter on a key-only provider opens a masked input; Enter saves
the key through `auth_set_key` and closes the entry, Esc closes it unsent.
The keys are never logged (`SecretKey` prints redacted) or kept. On the first
snapshot after connect, the screen opens once when no provider is signed in,
or when the server says it has none (`auth_providers.setup`, see
docs/PROTOCOL_V2.md section 7d).

First-run setup (both targets, `Nav`): two steps over the same screens. The
terminal words them "Connect an AI account" and "You're signed in to
<provider>". On the web, step 1
is the credentials screen headed `set up teumi - step 1 of 2: choose a
provider`, then the server's one-line reason (`anthropic: no API key - add one
below`), then the keys (Esc skips setup). When a key is saved or a sign-in
finishes, the server clears its no-provider mark and the app moves to step 2:
the model picker headed `step 2 of 2: pick the default model for <provider>`,
listing that provider's models only. Enter pins the model for the session
(`select_model`) and saves it as the default (`persist_default_model`), then
the chat shows. Esc at either step ends setup. `teumi serve` starts without a
provider, so the app no longer ends on "could not reach a server" for a missing
key; a submit before any provider is usable fails with the same reason line.
Sign-in needs a session on the server: with none attached, the call is refused.
`d` (or the web `remove` control beside a signed-in row) asks `remove <label>
credentials? y / n` and then sends `auth_remove`; a row that is not signed in
has no remove. The refreshed rows and the server's note (a refusal for a sign-in
that another tool owns, for example) arrive through the snapshot, not by a local
change.

`/btw <question>` asks on the side: the question and its answer stand in for
the transcript (`ViewModelSnapshot.side`), Enter asks on, and Esc or the web's
`back to the conversation` control returns. A run goes on meanwhile, and its
approvals still show. The client holds the side conversation until another
session opens; bare `/btw` shows it again. `/subtask <task>` starts a copy of
the agent, a row like any sub-agent. `/workflow <name>` and `/research
<question>` start a script that drives many agents, rows like it (`/workflow`
alone lists the scripts). `/recap` answers with a note, `/handoff
[focus]` opens the fresh session when its summary is written, and `/pause`
holds the session or lets it go on (`paused` on the status line).

`/share <file>` publishes a page of the project on the bridge, `/share` alone
the transcript; the address shows as a note. In the terminal `/cloud` lists
the owner's cloud runs on the reader screen, and what follows it goes to the
server as typed (`UiAction::Cloud`), which answers with a note; on the web it
opens the Cloud screen.

`/review [security] [what]` has a fresh reviewer read a change (a pull request,
branch, commit or range; bare: the uncommitted changes, else the branch) and
puts its findings into the conversation. `/diff [what]` opens the same change on
the diff screen (`src/diff.rs`): the arrows, PgUp, PgDn, Home and End move, `]`
and `[` jump between files, `n` or Enter pins a note on the selected line, `d`
takes it off, `s` sends the notes as one message. On the web a tap selects a
line and the controls under the rows do the rest. Leaving with unsent notes
asks first.

`/guided-goal` is a skill whose interview ends with a `/goal` or `/loop` command
on the reply's last line; the client puts it into the composer, unsent
(`teumi_view::goal_command`). `/report` and `/report advice` open pages on the
reader screen.

`/release-notes` opens a page on the same screen, wrapped to the terminal and
without notes. `/feedback <text>` opens a list: the issues that may say the same,
a new issue, or nothing. Above it is the exact text; only a picked row posts.

`/restart` (terminal) leaves and becomes `teumi app` again on the same session.
A server of the window's own forgets a session's settings, so the ones changed
in it travel along (`TEUMI_RESTART_CONFIG`). It waits for a running task, and
background commands need `/restart now`. An update that waits next to `teumi`
shows in the empty composer's hint.

`/init` and `/learn [title]` are skills the server runs. Task commands: `/plan
<task>` submits the canned task text the old terminal sent (shared in
`mobile/rust-core` `view.rs`); `/plan <task>` switches to the plan phase and
submits. `/goal <text>` sets the stop condition; `/goal` alone clears it.
`/agent <name>` sets the persona. `/exit`, `/quit` and `/q` leave the
terminal app.

## Web bundle

Needs the NSH CLI (0.12.0), the wasm32 target, and the wasm-bindgen CLI at
the version the runtime links (0.2.130; the build prints the name it wants).

    rustup target add wasm32-unknown-unknown
    cargo install wasm-bindgen-cli --version 0.2.130 --locked
    nsh package --target web -o dist        # writes dist/Teumi/

Serve `dist/Teumi/` with any static server. The page address picks the mode:

- `index.html` with no query: the page asks its own origin for `/api/me`.
  200 shows the owner's session list (the portal), 401 the sign-in screen,
  anything else (the portal is off) the built-in demo.
- `index.html?url=ws%3A%2F%2Fhost%3A7000&token=T&session=UUID`: live server.
  `url` is required for live mode; `token` and `session` are optional. A
  signed-in owner also gets the Settings share section (invite links).

The portal's sign-in token is sent once to `POST /auth` and never stored: no
query string, no storage. The list refreshes every 15 s while it shows.

Web push (Settings, "notify this device"): on a page the bridge serves, the
page asks `GET /api/push/key` (with `?invite=` when the address carries one).
A 200 shows the row where the browser has `serviceWorker` and `PushManager`;
off or on follows this device's subscription. A tap subscribes (service
worker `/app/sw.js`, permission, `pushManager.subscribe`, then POST
`/api/push/subscribe`) or unsubscribes (`subscription.unsubscribe()`, then
DELETE). An iOS tab outside the Home Screen shows the row unavailable with a
hint. The state rules and request bodies are in `src/push.rs`; the browser
calls are in `src/web.rs`. Nothing subscribes without a tap.

The real server refuses browser Origins unless started with `--allow-origin`.

## Phone app

An iPhone app that signs in to a portal (docs/PORTAL.md) as a browser does:
the list of chats, a chat with its questions, settings. It shows the web's
screens; what differs is the table "The phone target" in AGENTS.md. On a Mac
with Xcode, the NSH CLI and the two Rust targets:

    rustup target add aarch64-apple-ios-sim aarch64-apple-ios
    nsh package --target ios-simulator --id dev.howlerops.teumi -o "$TMPDIR/sim"
    xcrun simctl install booted "$TMPDIR"/sim/Teumi.app
    xcrun simctl launch booted dev.howlerops.teumi

The id is that of the phone app alone: its alerts are addressed to it
(`cloud/bridge/src/apns.ts`). What a phone may do beyond the screen is listed
under `capabilities` in `nsh.json`; with that list there, nothing else is
granted, so a new ability needs its line.

Its tests run without a phone and without Apple:

    cargo test -p teumi-app-phone                     # the app, headless, against a stand-in portal
    cargo test --features phone --lib                 # the unit tests, as the phone builds them

`.github/workflows/phone-app.yml` builds the app for a simulated iPhone and has
a test use it there (`phone/ios/PhoneTests.swift`): sign in, answer a question,
leave, and come back through an alert, which the simulator gets as Apple would
send it. Its pictures are the run's `phone-app-screens`. To see the app in one
state by hand, `simctl launch` takes these with `SIMCTL_CHILD_` in front, in the
simulator only: `TEUMI_APP_PORTAL` with `TEUMI_APP_TOKEN` (signed in),
`TEUMI_APP_URL` (one chat), `TEUMI_APP_DEMO=1`, `TEUMI_APP_ALERT=<session>`.

`.github/workflows/phone-release.yml` signs the app and hands it to TestFlight.
It is started by hand and has never run: what it needs first stands at its top.

## Tests

    cargo test                                        # headless NSH + scripted server
    (cd .. && cargo build --bin teumi) && cargo test -- --include-ignored   # and the tests that run the real server
    cargo clippy --all-targets -- -D warnings
    cargo check --lib --target wasm32-unknown-unknown
    nsh package --target web -o dist && node web-test.js

Tests run in parallel. Each integration harness holds a serial lock as its
LAST field, so the view (and its engine thread) is torn down before the next
test may take the lock; releasing it earlier let a late mount take the next
test's client and left that screen blank.

`web-test.js` uses Playwright and headless Chromium (preinstalled). It serves
`dist/Teumi/` with `python3 -m http.server` and runs a scripted WebSocket
server in Node (RFC 6455 by hand). Set `WEB_TEST_DEBUG=1` to print the composer
and page text after Enter.

## Layout

- `src/chat.rs`: screen, model and key routing (target-neutral).
- `src/page.rs`: what a page of the portal asks and does with the answers, for
  the web's and the phone's host.
- `src/phone.rs`: the phone's host; `phone/`: its stand-in portal and tests.
- `src/push.rs`: web push row state, request bodies, base64url (target-neutral).
- `src/term/`: everything the terminal draws: `mod.rs` (the frame), `talk.rs`
  (the conversation), `rich.rs` and `chart.rs` (answers), `dock.rs` (questions,
  menus, the message box, the bottom line), `editor.rs`, `side.rs`, `pages.rs`
  (lists, sign-in, settings, help), `row.rs`, `ink.rs` (colours), `words.rs`.
- `src/session.rs`: the driver (`Driver::step`), target-neutral.
- `nsh.json`: app id `dev.teumi.app` (the phone's is given when it is packaged), theme `theme/oculus.json`.

## Status line, first screen and theme

The terminal's bottom line says what goes on or which keys matter, and at the
right who answers and what it may do; `src/term/words.rs` has its words. The
first two items below are the web's header.


- Context: the gauge reads `ctx 85%! (153k/180k)` from 80 percent up (the
  old TUI's `!` marker, `CONTEXT_WARNING_PCT` and `CONTEXT_WARNING_MARK` in
  `mobile/rust-core/src/view.rs`). The marker stays while the gauge is at or
  above 80 percent; it is not a once-only note. The old TUI suggests no
  `/compact`, so none is suggested.
- Header while a turn runs: a spinner frame (the old TUI's calculus spinner)
  and `esc to interrupt`. Idle with an empty composer: a hint that rotates
  every eight animation steps (the old TUI's eight hints, same words). Typing
  hides the hint. The steps come from `Host::tick_now` (`src/chat.rs`), which
  the web frame and the terminal loop call; the step period is `ANIM_PERIOD`
  (120 ms). The spinner stops when idle.
- A blank idle session shows the welcome banner (`welcome_lines`); the first
  row replaces it.
- Theme: `/theme`, or the Settings theme row, opens a picker with oculus dark,
  oculus light and system (`src/theme.rs`; the names are in the core's
  `view.rs`). Dark and light apply at once through NSH's `set_color_scheme`:
  the Oculus tokens carry both values, and the root paints the `background`
  token, so the whole page follows. "system" follows the terminal's or the
  browser's appearance. The choice is saved only when picked: the terminal
  writes `theme = "..."` to `$XDG_CONFIG_HOME/teumi/app.toml` (or
  `~/.config/teumi/app.toml`), the web to localStorage key `teumi.theme`.
  A missing or unknown saved value means system. Tests inject no store, so
  they touch no config.
- The terminal loop wakes at the animation period while a turn runs
  (`chat::tick_deadline`), so the spinner moves during silent waits; an idle
  app has no deadline.

## Web styling and screenshots (UX-1)

The web target's look is in `src/ui.rs` (components) and `DESIGN.md` (the
standard). Every style is web-only: on the terminal `ui::screen` returns the
body unchanged, so the terminal's screens and tests are unaffected.

Screenshots of the web target, in four variants (iPhone 13 light and dark,
1280 x 800 light and dark), from the scripted site in `web-test.js`:

    nsh package --target web -o dist < /dev/null
    node shots.mjs /tmp/shots                 # all four variants
    node shots.mjs /tmp/shots iphone-dark     # one variant

It writes `01-signin`, `02-signin-error`, `03-sessions-empty`,
`04-sessions-five`, `05-cloud`, `06-chat`, `07-settings`, `08-credentials`,
`09-help` and `10-sessions` per variant, as `<name>-<variant>.png`. It prints,
for each shot, whether the page scrolls sideways and which `role=button`
elements are under 44 px tall. It needs the preinstalled Playwright, like
`web-test.js` (`require` of `web-test.js` runs nothing: it exports the
helpers the tool uses).
