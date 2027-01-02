# AGENTS.md — operating rules for coding agents working on Teumi

Teumi is a terminal-first Rust coding agent (8+ crate workspace, single
`teumi` binary). Architecture and phase history live in PLAN.md and
LEDGER.md; frozen cross-crate contracts live in crates/teumi-core/src/lib.rs.

## Engineering gates (every increment, no exceptions)

1. `cargo fmt --all` before any commit.
2. `cargo clippy --workspace --all-targets -- -D warnings` clean.
3. `cargo test --workspace` green. Never ship a suite regression.
4. Before committing a change that adds modules: `git status --short | grep "^??"`
   — an untracked .rs file fails CI fmt ("does not exist") even though local
   tests passed.
5. Never `git add -A` in a multi-agent workspace; add only your own paths.
6. Internal path dependencies carry inline versions
   (`teumi-core = { path = "../teumi-core", version = "0.1.0" }`) —
   cargo-deny's wildcard ban rejects version-less path deps.
7. Docs and commit messages in plain ASCII.
8. Names (Modron was renamed Teumi, 2026-12). Read environment variables
   through `teumi_types::brand` (`env_var`, `env_var_os`, `env_with`), always
   with the `TEUMI_*` name: the helper falls back to `MODRON_*`. Resolve the
   per-user directories through `brand::data_dir`, `config_dir` and `xdg_dir`
   (they migrate the old directory on first use) and project files through
   `brand::project_dirs` (`.teumi/` first, then `.modron/`). Do not retype
   either spelling. Wire identifiers the other side parses keep their old
   value (docs/PROTOCOL_V2.md section 12); do not rename one without reading it.
9. The site (`site/`) goes live by itself when a change to it reaches main,
   unless the same pull request changes the program: then it waits for the
   release. Docs for something unreleased in a pull request of their own need
   `NEEDS` in `site/launch.mjs` raised to the next version (site/README.md).

## UI/UX parity contract (terminal, web and phone targets)

Status 2026-11-16 (Program U, PLAN.md section 10): the old terminal UI
(crates/modron-tui) is deleted. There is ONE interactive client, the NSH app
under `app/`, with three targets: a terminal binary (`teumi-app-tui`, started
by `teumi tui`, by bare `teumi` on a terminal, or by `teumi app`), a web
bundle (`app/src/web.rs`) and an iPhone app (`app/src/phone.rs`), which shows
the web's screens. Shared logic lives in crates/teumi-view (grouped
tool activity, transcript replay, microcopy), crates/teumi-protocol (wire
vocabulary) and mobile/rust-core (client core: state, connection, attach).
`mobile/app` (TSX) is frozen: no new features, shared logic only, and it is not
a parity target. New protocol frames follow docs/PROTOCOL_V2.md.

Where the targets CAN match, they MUST match. Agents keep them in sync by
rule, not by memory.

### Shared invariants (identical in every target)

1. **Copy and microcopy.** Labels, hints and formatted strings come from
   teumi-view or mobile/rust-core: tool summary lines, per-event rows, swarm
   rows, byte formatting, the interrupt affordance, approval decisions (allow
   once / allow all / allow <tool> for session / deny, and always allow
   <command> in this project when offered), mode names (ask / yolo / deny). Grep the constants;
   do not retype them.
2. **Grouping and replay.** Tool activity is grouped by teumi-view's
   ActivityTracker (one summary line per turn, plus an expandable detail
   panel). A turn's steps and its files by kind come from
   `teumi_view::worksteps` and `teumi_view::filekinds`, whose rules are shared
   with Laelaps (`crates/teumi-view/tests/steps-examples.json`, the same file in
   both: change them together). Transcripts render replay() / TranscriptEntry order. No target
   reimplements grouping or replay.
3. **Interaction semantics.** Submit sends the task; interrupt aborts the
   active run; approvals resolve on four decisions (allow once, allow all,
   allow <tool> for session, deny) and, for a shell command that can be
   remembered, a fifth before deny (always allow it in this project), with
   allow-all sticky for the rest of the
   run and allow-tool sticky for the session; text typed while an approval
   is pending denies it and steers the model; Esc backs out one screen; type-to-filter filters,
   and Esc clears the filter before closing; a model switch pins the model AND
   follows the provider; config changes apply to future turns only.
4. **Status surface.** These facts are visible at all times: connection state,
   current model and provider, cumulative tokens (and cache %), turn and tool
   counts, approval mode, running or idle. The terminal says less while all is
   well: the connection is named only while it is not up, and tokens and steps
   are in the side panel, `/usage` and `/context` (a context over 80 percent is
   always on the bottom line). The model is the one answering now,
   or the one the next turn starts on (docs/PROTOCOL_V2.md section 7a), never
   a stored setting; the model picker and the credentials screen leave it and
   the provider out, since they are about to change.
5. **Streaming.** Assistant text streams into a visible in-flight buffer;
   reasoning streams only when the user opted in; buffers commit to history at
   TurnDone and clear on abort.
6. **State mapping.** Every protocol event has one defined effect, as documented
   in teumi-protocol (Snapshot resets, Delta appends, Tool updates the tracker,
   ApprovalRequested blocks on a decision, ConfigChanged updates labels).

### Normative divergence table (terminal target vs web target)

| Concern | Terminal target (`teumi-app-tui`) | Web target (`app/src/web.rs`) |
|---|---|---|
| Input | Terminal keys (Esc, Ctrl+T, Shift+Tab, Ctrl+J newline, Ctrl+V image paste, Ctrl+L full redraw, `!` and `!!` shell passthrough). The message box is an editor (`app/src/term/editor.rs`): word and line cuts with Ctrl+Y, undo, Ctrl+R through what was sent before (kept across starts), long pastes folded to a word with their first lines above the box, pictures shown as pictures (`app/src/picture.rs`), Ctrl+P for both in large, image files dropped on the window attached, Ctrl+G for `$VISUAL` or `$EDITOR`, a click puts the caret | Mouse and native shortcuts; a stop control instead of Esc; an attach control for images |
| Scrollback and selection | Alt screen; the wheel and PgUp/PgDn/Home/End scroll; the app takes the mouse, so a drag or a double-click selects and copies in the app (`app/src/mouse.rs`; `mouse = false` in `app.toml` gives it back to the terminal); wraps at terminal width | Wheel and native scrolling; reflows with the window (content model stays width-independent) |
| Approval surface | A card over the message box, in its place: the question in plain words ("Run this command?", "Change src/a.rs?"), the command or the change, and one answer to a row with its key (y / s / a / n, and c when offered); Up, Down and Enter or a click pick one too; typing text and Enter denies and steers. A plan and a failed turn use the same card, the failed turn with what to do next (`app/src/term/dock.rs`, words from `teumi_view::errors`) | Strip with buttons; the composer steers the same way |
| Live todo list | The points of the plan are the steps of the turn, those to come too: in the side panel or on the Ctrl+T page, and the one that goes on in the line above the message box ("step 2 of 5"). A helper's page shows its plan as a list (`app/src/term/talk.rs` `plan_rows`) | Not shown; the plan stays in the transcript |
| Committed tool groups | One quiet line per group: how many failed and what kinds (`teumi_view::steps_line`); a click opens the step it belongs to, and Ctrl+T the page of all steps. A plan that was written has no line. While a turn runs its newest steps show one to a line, in words ("Running cargo test", "Changed src/a.rs +3 -1"), and under a command that still runs stand the last five lines it printed, beside the side panel too. Under the answer one row says how much the turn changed ("285 files changed, 64 to read", or the file when it is one) and opens it | One collapsed summary row per group; the live strip has the same last five lines under a command that still runs. The files a turn changed and their first lines are rows after its answer (`teumi_view::steps::closing_diff`) |
| What it did | Two lists, Steps and Files (`app/src/term/work.rs`, `work_rows.rs`): a step is a point of the plan, or what the agent said before it set to work, and opens to why, what it looked at, changed, ran and used, its helpers, and what goes on. Files are sorted into those to read, by folder, and one row each for the same change, moved and generated; a file opens to its changed lines without what many files got. They are the side panel from 110 columns, where a file opens in place of the conversation. Ctrl+T, or a click on the line above the message box, opens them over the window at any width: Up/Down move, Enter opens, Left closes, Tab changes the list, `/` finds a file, `d` shows all of a file's lines, Esc goes back one level and only then stops the run. Every row that opens takes a click, and the wheel scrolls what is under it | Tap on the turn summary toggles it: the live strip's summary while the turn runs, the newest committed summary row after it, and the open panel's own title row; Esc and Ctrl+T close it too; typing still goes to the composer, and the panel's move keys act only while the composer is empty |
| Proposed plan block | The card above, with as many plan lines as fit and "N more lines"; y / r decide on an empty message box | A sheet with every plan line and the two words as buttons |
| Sub-agents | Ctrl+A or `/helpers` opens the overview, over the conversation: every sub-agent of the chat, the ones at work first with what each does now and its file or command, then the finished ones and how they ended; the time and the tokens of each; one that a sub-agent started stands under it. One row each from 84 columns, two below that (`app/src/term/pages.rs` `helpers`). Up and Down choose, Enter opens its page, `k` stops it. While they work they have rows in the conversation or the side panel too. The page of one: every step it took, what it runs now, what it said, read again each second while it works; the top line names all of them; Left and Right, Ctrl+A or a click go from one to the next, Esc goes back (`app/src/term/talk.rs` `helper`) | The overview from `/helpers`, or Ctrl+A where there is a keyboard, as two lists of cards; a tap opens one, and nothing is chosen or stopped in the list. The page of one takes the place of the transcript, under a panel with the agent's state; a tap on a sub-agent row opens that agent |
| Queue removal | Backspace on an empty composer removes the last queued message | A tap on a queue chip removes that message (any position); Backspace works the same where there is a keyboard |
| `@file` completion | Typing `@` and part of a path lists matching files of the working directory; Tab completes (`app/src/suggest.rs` `file_items`) | None: a browser has no view of the session's working directory; `@path` is sent as typed |
| Theming | The terminal's own colours: its 16, or true colour with quiet grounds mixed from the ground and text colours it reports (OSC 10 and 11; without an answer, outlines instead of grounds); `NO_COLOR` leaves bold and dim (`app/src/term/ink.rs`) | System appearance, semantic roles mapped to browser colors |
| Platform chrome | None (fullscreen terminal) | Browser chrome |
| Remote-control registration | `/remote-control <bridge-url>` slash command, prints the share URL | The same command, from the slash popup or the share control |
| A form in an answer | Stands in place of the message box: one question open at a time, the field inside it, a tab for each set (`app/src/term/dock.rs`) | A card over the message box with every field of the open tab (`app/src/ui_form.rs`); the box stays usable. The questions, their check and the message they become are `teumi_view::questions`' in both |
| Transcript turns | One text column, two in from the edge and at most 96 wide: your message bold on a band behind a gold bar, one blank line between blocks, everything the agent says to you in full colour, with only its steps, notes and thinking quiet. Answers are markdown (`app/src/md.rs`, `app/src/term/rich.rs`): links the terminal can open (OSC 8), files that exist as links, code on its own ground with its words coloured, tables that wrap inside their columns, and `teumi-ui` charts, tables and forms drawn in place (`app/src/term/chart.rs`) | A task is a card and assistant text is prose blocks; the same `teumi-ui` blocks are drawn as elements (`app/src/ui_draw.rs`), a wide table scrolling inside itself. The numbers, the shares and the scale are `teumi_view::gen_ui`'s in both |
| First run | The page of the AI accounts, then the model page; the welcome after them says what happens when you type and how to be asked first | The welcome stays title, tagline and model; Settings holds the theme row |
| Presentation of per-turn meta | No row in the conversation: tokens and cost are in the side panel and `/usage`; a model that could not sign in is named in a warning | Set by the web view in app/src/chat.rs; the words are the shared ones |
| Chat chrome | Top line: the folder and branch, and at the right what is wrong with the connection or how many files changed. Message box on a soft ground (or outlined). Bottom line: Teumi's badge, what goes on or the keys that matter now, and at the right the model and what it may do without asking. No server address. From 110 columns a side panel shows the steps or the files of the work, the way to the helpers, context and tokens; `/panel` or Settings turns it off (`app/src/term/side.rs`). Without it one line above the message box says which step goes on and how many files changed | Top bar (sessions, title and connection state with a details row, settings, help), status strip above a bordered composer, send / stop / queue / attach buttons; the Esc hint is not shown |
| Connection loss | `Reconnecting` at the right of the top line while the driver retries; no retry key (Esc leaves, from the conversation). A server that the window started is started again when it dies, and a turn it cut off goes on (`/autoretry`, on by default) | The same word in a banner with a `retry now` button |
| Confirmations | The question at the foot of the page with y / n keys | Modal dialog with the same two words as buttons |
| Credentials rows | Two groups: subscriptions you have (Enter opens the browser), then API keys (Enter opens the field, common ones first); `d` signs out; while a sign-in waits, a page of its own with the code large and c / o / k to copy, open or use a key instead (`app/src/term/pages.rs`) | `sign in` and `api key` buttons on a row that can sign in; no key hints |
| Help | General, Commands and Shortcuts tabs; General is what most people need | General and Commands only (the shortcuts are terminal keys) |
| Empty session | Teumi beside the welcome on a wide terminal, the words alone on a narrow one | One empty-state block with the same title, tagline and model line |
| Alerts and push | `/alerts` (on by default): OSC 9 or the bell, only while the window has no focus | "notify this device" row in settings, web push through the bridge |
| Program status | What Teumi does now, for a terminal that lists its programs, such as Herdr: `idle`, `working`, `blocked` (an approval or a plan), `done` and `error` until the next key, cleared on every way out (OSC 7501, `app/src/report.rs`). Written once per change, between two frames, and never into a pipe | None: a browser tab has no such list |
| `/copy` and `/export` | Clipboard tool, or OSC 52 over SSH; a file in the current folder | Browser clipboard; a download |
| Lists and settings | Full pages with a title, a search field where typing filters, and rows in groups (chats by folder and day, models by provider) | The web's own lists; the filter and the order of the rows are shared |
| Quick model switch | Alt+P or F3 (a Mac's Option may type a letter instead) | The same keys |
| Cloud runs and vault keys (owner, bridge-served) | None: no Cloud entry, `/cloud` not offered, key entry stays on the session socket | Cloud screen from the portal list and `/cloud`; key rows write to the vault over HTTPS |

### The phone target

The phone is the web column above: the same views, words and states, from the
same page (`app/src/page.rs`: what the portal is asked and what an answer
does). Only its host differs, and only in this:

| Concern | Web target | Phone target (`app/src/phone.rs`) |
|---|---|---|
| Where the portal is | The page's own address | The sign-in asks for it too, and keeps it. https only, or http to the same device |
| The sign-in | The browser keeps the portal's cookie | The app keeps it, in the Keychain of that phone, and sends it to that portal alone. The token is sent once and not kept |
| What opens | The address says: a server, a portal or the demo | The sign-in, the list of chats, or the chat an alert names |
| Alerts | Web push: the bridge's text, which names the tool | Apple's push service: the kind of news and nothing else, since a locked phone shows it. Asked for once, after the first sign-in |
| An alert that comes late | The chat as it is | The same, and a line when the approval is answered already, or the chat is offline or gone |
| Away from the app | The tab's own socket lives or drops | The connection ends after 5 s in the background, and a return starts a new one |
| Approval answers | One row | Once and deny in a row, the two that last under them, in a narrow window of the web too |
| Return key in the message box | Sends; Shift+Return is a new line | A new line; the send control sends. With text in the box it is there during a run too |
| Files | Downloads; a file input | No download (`/copy` works); pictures of the phone's library |

Divergence covers PRESENTATION and KEYS only. The words, the states, the
ordering and the semantics do not diverge. A row not listed here must match.

### Process rules for agents

1. When you change user-visible copy, grouping or state mapping, change the
   shared source (teumi-view, mobile/rust-core, teumi-protocol), then grep
   `app/` for the affected strings or behavior and update every target in the
   same commit, with tests for each.
2. Never duplicate a format function or grouping rule locally; import it from
   teumi-view or mobile/rust-core. If it needs to change, change it there.
3. A new interactive affordance lands in every target in the same increment,
   or gets an explicit row in the divergence table in the same commit. No
   silent one-sided features.
4. New protocol events get a defined effect documented in teumi-protocol's doc
   comment before any target renders them.
5. The terminal draws itself: `app/src/term` turns the state into rows with
   pure functions (`term::show` takes a `Scene`), as one native component of
   NSH. The NSH views in `chat.rs`, `screens.rs` and `ui*.rs` are the web's and
   the phone's.
6. Regression tests guard the invariants: the app's Rust tests assert AppState
   and terminal-view projections, `app/web-test.js` checks the web target and
   `app/phone` the phone's.
   Add the equivalent wherever a new target lands.
7. Do not add a third client. A new client is a new target of `app/`.
8. Comments in app/ and mobile/rust-core that cite crates/modron-tui paths are
   history references (commit `0ac5423`); do not mass-edit them.
