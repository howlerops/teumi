//! The key table (Packet C3f): ONE list of the app's bindings. The help
//! screen prints it, and the key-router test iterates it, so help cannot
//! drift from behaviour. Slash commands come from [`crate::slash::all`].

use uuid::Uuid;

use crate::chat::{Key, KeyFacts, PreviewStep, Routed, ScrollStep, ToolsStep, UiAction};
use crate::nav::{FormKind, NavStep, Screen};
use crate::slash;

/// One binding: the label and wording help shows, and a routing case the
/// tests check (`key`, `chord`, `alt`, the facts, the draft, the result).
pub struct Binding {
    pub label: &'static str,
    pub what: &'static str,
    pub key: Key,
    pub chord: bool,
    pub alt: bool,
    pub facts: fn() -> KeyFacts,
    pub draft: &'static str,
    pub expect: fn() -> Routed,
}

fn chat() -> KeyFacts {
    KeyFacts::default()
}

fn with(f: impl FnOnce(&mut KeyFacts)) -> KeyFacts {
    let mut facts = KeyFacts::default();
    f(&mut facts);
    facts
}

fn session_id() -> Uuid {
    Uuid::from_u128(0xd1)
}

/// Every binding the app has, in help order.
pub fn bindings() -> Vec<Binding> {
    vec![
        Binding {
            label: "a (automations)",
            what: "opens the add form: name, prompt, interval minutes (tab next, enter save, esc cancel)",
            key: Key::Char('a'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Automations;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::OpenForm(FormKind::Automation)),
        },
        Binding {
            label: "d (automations)",
            what: "asks to remove the selected automation (y removes, n keeps it)",
            key: Key::Char('d'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Automations;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::AskRemove(0)),
        },
        Binding {
            label: "n (tasks)",
            what: "opens the new task form (its title; enter creates it in a worktree)",
            key: Key::Char('n'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Tasks;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::OpenForm(FormKind::Task)),
        },
        Binding {
            label: "m (tasks)",
            what: "asks to merge the selected task's branch into its base (y merges, n keeps it)",
            key: Key::Char('m'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Tasks;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::AskMerge(0)),
        },
        Binding {
            label: "x (tasks)",
            what: "asks to stop the selected background command (y stops, n keeps it)",
            key: Key::Char('x'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Tasks;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::AskStopJob(0)),
        },
        Binding {
            label: "enter (tasks)",
            what: "attaches the selected task's session and returns to chat",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Tasks;
                    f.selected_task = Some(session_id());
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::Attach(session_id())),
        },
        Binding {
            label: "n / enter (diff)",
            what: "pins a note on the selected line",
            key: Key::Char('n'),
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Diff),
            draft: "",
            expect: || Routed::Nav(NavStep::OpenForm(FormKind::DiffNote)),
        },
        Binding {
            label: "d (diff)",
            what: "takes the selected line's note off",
            key: Key::Char('d'),
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Diff),
            draft: "",
            expect: || Routed::Nav(NavStep::DiffDelete),
        },
        Binding {
            label: "s (diff)",
            what: "sends the notes to the agent and returns to chat",
            key: Key::Char('s'),
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Diff),
            draft: "",
            expect: || Routed::Nav(NavStep::DiffSend),
        },
        Binding {
            label: "] / [ (diff)",
            what: "the next and the previous file",
            key: Key::Char(']'),
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Diff),
            draft: "",
            expect: || Routed::Nav(NavStep::DiffFile(1)),
        },
        Binding {
            label: "ctrl+v",
            what: "add the picture on the clipboard to the next message; an image file dropped on the window does the same",
            key: Key::Char('v'),
            chord: true,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Action(UiAction::Paste),
        },
        Binding {
            label: "ctrl+p",
            what: "look at the picture or the long paste that waits above the box in large, or small again",
            key: Key::Char('p'),
            chord: true,
            alt: false,
            facts: chat,
            draft: "half a message",
            expect: || Routed::Action(UiAction::Preview(PreviewStep::Size)),
        },
        Binding {
            label: "alt+p or f3",
            what: "switch the model for this session: type part of a name, enter picks (again closes)",
            key: Key::Char('p'),
            chord: false,
            alt: true,
            facts: chat,
            draft: "half a message",
            expect: || Routed::Nav(NavStep::Open(Screen::Models)),
        },
        Binding {
            label: "f4",
            what: "dictate: listens until f4 again (esc drops it), then writes into the message",
            key: Key::F4,
            chord: false,
            alt: false,
            facts: chat,
            draft: "half a message",
            expect: || Routed::Action(UiAction::Voice(crate::chat::Voice::Toggle)),
        },
        Binding {
            label: "p (sessions)",
            what: "pins the selected session to the top of the list, or lets it go",
            key: Key::Char('p'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Sessions;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::TogglePin(0)),
        },
        Binding {
            label: "shift+s (model picker)",
            what: "saves the highlighted model and provider as the default for new sessions",
            key: Key::Char('S'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Models;
                    f.save_default = Some(UiAction::SaveDefaultModel {
                        model: "m".into(),
                        provider: "p".into(),
                    });
                })
            },
            draft: "",
            expect: || {
                Routed::Action(UiAction::SaveDefaultModel {
                    model: "m".into(),
                    provider: "p".into(),
                })
            },
        },
        Binding {
            label: "ctrl+t",
            what: "what it did, step by step, over the whole window (esc or ctrl+t closes)",
            key: Key::Char('t'),
            chord: true,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Tools(ToolsStep::Toggle),
        },
        Binding {
            label: "esc (what it did)",
            what: "back one level; up/down move, enter opens, tab goes to the files, / finds one",
            key: Key::Escape,
            chord: false,
            alt: false,
            facts: || with(|f| f.tool_panel = true),
            draft: "",
            expect: || Routed::Tools(ToolsStep::Close),
        },
        Binding {
            label: "tab (@file)",
            what:
                "complete the selected @path (terminal only; the list is the same as for /commands)",
            key: Key::Tab,
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.slash_len = 1;
                    f.file_mode = true;
                })
            },
            draft: "@ma",
            expect: || Routed::CompleteFile,
        },
        Binding {
            label: "!command",
            what: "run the rest of the line in the shell (not the model); !! runs it privately (shown, never sent to the model)",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: chat,
            draft: "!ls",
            expect: || Routed::Composer,
        },
        Binding {
            label: "enter",
            what: "send (steers while a run is active)",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: chat,
            draft: "hi",
            expect: || Routed::Composer,
        },
        Binding {
            label: "alt+enter",
            what: "queue the message for the next run",
            key: Key::Enter,
            chord: false,
            alt: true,
            facts: chat,
            draft: "hi",
            expect: || Routed::Action(UiAction::Queue("hi".into())),
        },
        Binding {
            label: "esc (composer)",
            what: "clear the composer text when nothing else takes esc (chips stay)",
            key: Key::Escape,
            chord: false,
            alt: false,
            facts: chat,
            draft: "hi",
            expect: || Routed::ClearDraft,
        },
        Binding {
            label: "esc",
            what: "deny the pending approval, else close suggestions, else interrupt the run",
            key: Key::Escape,
            chord: false,
            alt: false,
            facts: || with(|f| f.running = true),
            draft: "",
            expect: || Routed::Action(UiAction::Interrupt),
        },
        Binding {
            label: "shift+enter",
            what: "new line in the composer; ctrl+j and a line ending in \\ always do it, shift+enter where the terminal reports it",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: chat,
            draft: "first line",
            expect: || Routed::Composer,
        },
        Binding {
            label: "up / down (empty composer)",
            what: "recall the last sent input; down past the newest restores the draft",
            key: Key::Up,
            chord: false,
            alt: false,
            facts: || with(|f| f.history_len = 2),
            draft: "",
            expect: || Routed::Recall { up: true },
        },
        Binding {
            label: "shift+tab",
            what: "step how it works: without asking, asks first, plans first, only reads; the status line shows the current one",
            key: Key::BackTab,
            chord: false,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Action(UiAction::CycleMode),
        },
        Binding {
            label: "pgup / pgdn",
            what: "page the transcript; new output does not move a scrolled view",
            key: Key::PageUp,
            chord: false,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Scroll(ScrollStep::Up),
        },
        Binding {
            label: "home / end (empty composer)",
            what: "jump to the top of the transcript / back to the newest row",
            key: Key::Home,
            chord: false,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Scroll(ScrollStep::Top),
        },
        Binding {
            label: "y / a / s / c / n",
            what: "decide the pending approval (c when it is offered)",
            key: Key::Char('y'),
            chord: false,
            alt: false,
            facts: || with(|f| f.approval_options = Some(4)),
            draft: "",
            expect: || Routed::Decide(0),
        },
        Binding {
            label: "y",
            what: "with a plan proposed: the first yes (up, down and enter for the other answers)",
            key: Key::Char('y'),
            chord: false,
            alt: false,
            facts: || with(|f| f.plan_pending = true),
            draft: "",
            expect: || Routed::Action(UiAction::DecidePlan { approve: true, note: None }),
        },
        Binding {
            label: "tab (form)",
            what: "in a form Teumi asks with: the next set of questions, or the next question; up and down go through the choices, esc puts the form away and tab brings it back",
            key: Key::Tab,
            chord: false,
            alt: false,
            facts: || with(|f| f.asks = Some(true)),
            draft: "",
            expect: || Routed::Action(UiAction::Answers(teumi_view::questions::Step::Set(1))),
        },
        Binding {
            label: "Enter",
            what: "with a plan proposed and a note typed: revise the plan with the note (y decides only on an empty composer; start a note that begins with y with a space)",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: || with(|f| f.plan_pending = true),
            draft: "split it",
            expect: || {
                Routed::Action(UiAction::DecidePlan {
                    approve: false,
                    note: Some("split it".into()),
                })
            },
        },
        Binding {
            label: "backspace",
            what: "remove the last image chip, else the last queued message (empty composer)",
            key: Key::Backspace,
            chord: false,
            alt: false,
            facts: || with(|f| f.queued = 2),
            draft: "",
            expect: || Routed::Action(UiAction::Dequeue(1)),
        },
        Binding {
            label: "up / down",
            what: "move in the command suggestions",
            key: Key::Down,
            chord: false,
            alt: false,
            facts: || with(|f| f.slash_len = 2),
            draft: "/",
            expect: || Routed::Nav(NavStep::SlashMove(1)),
        },
        Binding {
            label: "tab",
            what: "complete the selected command",
            key: Key::Tab,
            chord: false,
            alt: false,
            facts: || with(|f| f.slash_len = 2),
            draft: "/mo",
            expect: || Routed::Nav(NavStep::CompleteSelected),
        },
        Binding {
            label: "enter (command)",
            what: "run the selected command, or write it when it needs words of yours",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: || with(|f| f.slash_len = 2),
            draft: "/mo",
            expect: || Routed::Nav(NavStep::RunSelected),
        },
        Binding {
            label: "esc (command)",
            what: "hide the command suggestions (text stays)",
            key: Key::Escape,
            chord: false,
            alt: false,
            facts: || with(|f| f.slash_len = 2),
            draft: "/mo",
            expect: || Routed::Nav(NavStep::SlashHide),
        },
        Binding {
            label: "?",
            what: "help (empty composer)",
            key: Key::Char('?'),
            chord: false,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Nav(NavStep::Open(Screen::Help)),
        },
        Binding {
            label: "f1",
            what: "help",
            key: Key::F1,
            chord: false,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Nav(NavStep::Open(Screen::Help)),
        },
        Binding {
            label: "f2",
            what: "settings",
            key: Key::F2,
            chord: false,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Nav(NavStep::Open(Screen::Settings)),
        },
        Binding {
            label: "ctrl+o",
            what: "sessions",
            key: Key::Char('o'),
            chord: true,
            alt: false,
            facts: chat,
            draft: "",
            expect: || Routed::Nav(NavStep::Open(Screen::Sessions)),
        },
        Binding {
            label: "ctrl+a",
            what: "every sub-agent: what each does now, its time and tokens; enter its steps",
            key: Key::Char('a'),
            chord: true,
            alt: false,
            facts: || with(|f| f.first_agent = Some("agent-1".into())),
            draft: "",
            expect: || Routed::Nav(NavStep::OpenHelpers),
        },
        Binding {
            label: "enter (sub-agent)",
            what: "every step of the selected sub-agent",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Helpers),
            draft: "",
            expect: || Routed::Nav(NavStep::OpenHelper),
        },
        Binding {
            label: "d",
            what: "delete the selected session (filter empty)",
            key: Key::Char('d'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Sessions;
                    f.selected_session = Some(session_id());
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::AskDelete(0)),
        },
        Binding {
            label: "enter (model)",
            what: "switch to the selected model",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Models;
                    f.selected_model = Some("claude-haiku-5-5".into());
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::PickModel("claude-haiku-5-5".into())),
        },
        Binding {
            label: "left / right",
            what: "the sub-agent before or after the open one",
            key: Key::Right,
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Agent),
            draft: "",
            expect: || Routed::Nav(NavStep::HelperStep(1)),
        },
        Binding {
            label: "k",
            what: "kill the open or selected sub-agent (empty steer text)",
            key: Key::Char('k'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Agent;
                    f.agent_live = true;
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::AskKill),
        },
        Binding {
            label: "o",
            what: "open an ended sub-agent's own session (its transcript)",
            key: Key::Char('o'),
            chord: false,
            alt: false,
            facts: || {
                with(|f| {
                    f.screen = Screen::Agent;
                    f.agent_transcript = Some(session_id());
                })
            },
            draft: "",
            expect: || Routed::Nav(NavStep::Attach(session_id())),
        },
        Binding {
            label: "y / n",
            what: "confirm or cancel the pending delete or kill",
            key: Key::Char('y'),
            chord: false,
            alt: false,
            facts: || with(|f| f.confirming = true),
            draft: "",
            expect: || Routed::Nav(NavStep::Confirm),
        },
        Binding {
            label: "esc (screen)",
            what: "close this screen (clears a filter first)",
            key: Key::Escape,
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Help),
            draft: "",
            expect: || Routed::Nav(NavStep::Back),
        },
        Binding {
            label: "d (settings)",
            what: "removes the selected permission rule or allow or deny entry (y confirms, n cancels)",
            key: Key::Char('d'),
            chord: false,
            alt: false,
            facts: || with(|f| {
                f.screen = Screen::Settings;
                f.removable = true;
            }),
            draft: "",
            expect: || Routed::Nav(NavStep::AskSettingRemove(0)),
        },
        Binding {
            label: "u (credentials)",
            what: "reuses a sign-in another tool on this machine holds (Claude Code, Codex CLI) for the selected provider",
            key: Key::Char('u'),
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Auth),
            draft: "",
            expect: || Routed::Nav(NavStep::ReuseRow(0)),
        },
        Binding {
            label: "d (credentials)",
            what: "removes a signed-in provider's saved credentials (y confirms, n cancels); a row not signed in has no remove",
            key: Key::Char('d'),
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Auth),
            draft: "",
            expect: || Routed::Nav(NavStep::AskAuthRemove(0)),
        },
        Binding {
            label: "enter (pickers)",
            what: "applies the highlighted row of /mode, /sandbox, /effort, /agent or /theme and closes the list",
            key: Key::Enter,
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Picker),
            draft: "",
            expect: || Routed::Nav(NavStep::PickRow(0)),
        },
        Binding {
            label: "tab (help)",
            what: "moves to the next help tab (Shift+Tab or Left goes back; Up, Down, PgUp, PgDn, Home and End scroll)",
            key: Key::Tab,
            chord: false,
            alt: false,
            facts: || with(|f| f.screen = Screen::Help),
            draft: "",
            expect: || Routed::Nav(NavStep::HelpCycle(1)),
        },
    ]
}

/// The help body, as rendered lines: the keys section, then the slash
/// commands (the shared table rows, then the app's local rows).
/// Bindings the terminal host handles before the router. Help lists them;
/// the routing test does not (it cannot name a key event the router sees).
pub const HOST_BINDINGS: &[(&str, &str)] = &[
    ("ctrl+r", "finds a message you sent before; again goes further back, enter takes it"),
    ("ctrl+a / ctrl+e", "start and end of the line (ctrl+a in an empty box opens a helper)"),
    ("alt+left / alt+right", "one word back or on (also alt+b, alt+f)"),
    ("ctrl+w / alt+d", "cut the word before or after the caret"),
    ("ctrl+u / ctrl+k", "cut to the start or to the end of the line"),
    ("ctrl+y", "puts back what was cut last; alt+y then steps to the cut before it"),
    ("ctrl+z / alt+z", "undo and redo in the message box"),
    ("ctrl+g", "writes the message in your own editor (VISUAL or EDITOR)"),
    ("click", "opens a link, picks a row, or puts the caret in the message box"),
    ("ctrl+c", "interrupt the running turn; a second press within 2 s, or when idle, quits"),
    ("ctrl+l", "draw the whole screen again"),
    ("wheel", "scrolls the chat, the tool panel or the help; it never recalls a message"),
    ("drag", "selects text and copies it; a double-click copies the word"),
    (
        "shift+drag",
        "the terminal's own selection (option in iTerm2, fn in Terminal.app); mouse = false in app.toml makes it the plain drag",
    ),
];

/// The help tabs, in order: the old terminal's General, Commands and
/// Shortcuts (crates/modron-tui/src/lib.rs, `HelpTab`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HelpTab {
    #[default]
    General,
    Commands,
    Shortcuts,
}

/// The tabs in display order.
pub const HELP_TABS: [HelpTab; 3] = [HelpTab::General, HelpTab::Commands, HelpTab::Shortcuts];

/// Rows of a help tab shown at once, and the rows a PgUp or PgDn moves.
pub const HELP_VISIBLE: usize = 14;

/// The rows the terminal's help page has room for, as last drawn.
static VISIBLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(HELP_VISIBLE);

pub fn visible() -> usize {
    VISIBLE.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn set_visible(rows: usize) {
    VISIBLE.store(rows.max(1), std::sync::atomic::Ordering::SeqCst);
}

pub const HELP_PAGE: usize = 10;

impl HelpTab {
    pub fn label(self) -> &'static str {
        match self {
            HelpTab::General => "General",
            HelpTab::Commands => "Commands",
            HelpTab::Shortcuts => "Shortcuts",
        }
    }

    /// The tab `delta` steps away. The ring wraps at both ends, as the old
    /// terminal's arrows did.
    pub fn step(self, delta: isize) -> HelpTab {
        let at = HELP_TABS.iter().position(|t| *t == self).unwrap_or(0) as isize;
        HELP_TABS[(at + delta).rem_euclid(HELP_TABS.len() as isize) as usize]
    }
}

/// The tabs the web shows. Shortcuts lists keyboard bindings, which the web's
/// controls replace; the terminal keeps all three.
pub fn shown_tabs() -> &'static [HelpTab] {
    if crate::chat::WEB_CONTROLS {
        &[HelpTab::General, HelpTab::Commands]
    } else {
        &HELP_TABS
    }
}

/// The web's General page: the terminal's names keys, this one what is on the
/// screen.
const WEB_GENERAL: &[&str] = &[
    "send - your message, also while it works",
    "queue - keeps your message for when it is done",
    "stop - ends what it is doing",
    "/plan and a task - it plans first and changes nothing until you say yes",
    "/mode - whether it asks you before edits and commands",
    "/ - the commands; the Commands page here has them all",
    "! and a command - runs it in the project's shell (!! keeps it from the model)",
];

/// The rows a tab shows. The terminal shows [`tab_lines`] as they are.
pub fn rows_for(tab: HelpTab) -> Vec<String> {
    if !crate::chat::WEB_CONTROLS {
        return tab_lines(tab);
    }
    match tab {
        HelpTab::General => WEB_GENERAL.iter().map(|line| line.to_string()).collect(),
        HelpTab::Commands => tab_lines(tab),
        HelpTab::Shortcuts => Vec::new(),
    }
}

/// The terminal's first help page: what most people need, and no more. A row
/// is the key, three spaces, and what it does; one without is a heading.
const GENERAL: &[&str] = &[
    "Talk to it",
    "enter   sends your message, also while it works",
    "alt+enter   keeps your message for when it is done",
    "esc   stops it, or says no when it asks",
    "shift+tab   steps: works without asking, asks first, plans first, only reads",
    "@   puts a file in your message",
    "!   runs a command in your shell (!! keeps it from the model)",
    "",
    "Write",
    "shift+enter   starts a new line (ctrl+j does it in every terminal)",
    "up   brings back what you sent before, and ctrl+r searches it",
    "ctrl+w   cuts the last word, ctrl+u the line, and ctrl+y puts it back",
    "ctrl+z   takes back what you just did",
    "ctrl+g   opens your message in your own editor",
    "ctrl+v   adds the image you copied",
    "",
    "Look around",
    "ctrl+t   shows everything it did, step by step",
    "ctrl+o   opens your earlier chats",
    "alt+p   picks another model",
    "f2   opens the settings",
    "pgup   goes back in the chat, and so does the wheel",
    "drag   copies the text you select",
];

/// The rows of one tab. Commands come from the shared slash table and the
/// app's own rows; Shortcuts from the one key table, so help cannot drift
/// from behaviour.
pub fn tab_lines(tab: HelpTab) -> Vec<String> {
    match tab {
        HelpTab::General => GENERAL.iter().map(|line| line.to_string()).collect(),
        HelpTab::Commands => slash::help_lines(),
        HelpTab::Shortcuts => {
            // The list screens' keys come last, as they always have.
            let (list_keys, keys): (Vec<Binding>, Vec<Binding>) =
                bindings().into_iter().partition(|b| {
                    matches!((b.facts)().screen, Screen::Automations | Screen::Tasks | Screen::Diff)
                });
            let mut lines: Vec<String> =
                keys.iter().map(|b| format!("{}   {}", b.label, b.what)).collect();
            lines.extend(HOST_BINDINGS.iter().map(|(label, what)| format!("{label}   {what}")));
            lines.extend(list_keys.iter().map(|b| format!("{}   {}", b.label, b.what)));
            lines
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::route_key;

    #[test]
    fn every_binding_routes_as_the_table_says() {
        for b in bindings() {
            let got = route_key(b.key, b.alt, b.chord, (b.facts)(), b.draft);
            assert_eq!(got, (b.expect)(), "binding {}", b.label);
        }
    }

    #[test]
    fn help_lists_every_binding_and_every_command() {
        let shortcuts = tab_lines(HelpTab::Shortcuts);
        for b in bindings() {
            assert!(shortcuts.iter().any(|l| l.starts_with(b.label)), "{}", b.label);
        }
        let commands = tab_lines(HelpTab::Commands);
        for e in slash::all() {
            assert!(commands.iter().any(|l| l.starts_with(e.usage.as_ref())), "{}", e.usage);
        }
    }

    #[test]
    fn the_tabs_step_in_order_and_wrap_at_both_ends() {
        assert_eq!(HelpTab::General.step(1), HelpTab::Commands);
        assert_eq!(HelpTab::Commands.step(1), HelpTab::Shortcuts);
        assert_eq!(HelpTab::Shortcuts.step(1), HelpTab::General);
        assert_eq!(HelpTab::General.step(-1), HelpTab::Shortcuts);
        assert_eq!(HelpTab::Shortcuts.step(-4), HelpTab::Commands);
    }

    #[test]
    fn every_tab_has_rows_and_the_labels_are_the_old_three() {
        for tab in HELP_TABS {
            assert!(!tab_lines(tab).is_empty(), "{}", tab.label());
        }
        let labels: Vec<&str> = HELP_TABS.iter().map(|t| t.label()).collect();
        assert_eq!(labels, ["General", "Commands", "Shortcuts"]);
    }
}
