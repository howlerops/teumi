//! Screen navigation, shared by both hosts. The host owns the state: it
//! routes keys before the view sees them (`chat::route_key`), so the screen
//! stack, the filters and selections, the settings rows, the model list, the
//! sub-agents, the inline confirmation and the composer's command list live
//! in [`Nav`]. The view renders the [`NavView`] the host sends whenever it
//! changes. Presentation only: every word comes from the core or the shared
//! table.

use std::time::Duration;
use teumi_mobile_core::client::TASK_STATUS_REFRESH_BATCH;
use teumi_mobile_core::view::setup_reuse_line;
use teumi_mobile_core::view::{
    account_remove_confirm_text, cloud_account_remove_text, credential_remove_confirm_text,
    credentials_remove_confirm_text, find_model, model_matches, FeedbackView, ModelMatch,
    PersonaRowView, RewindRowView, SkillRowView, SyncRowView, AUTH_STATUS_SUBSCRIPTION,
    REWIND_BOTH_LABEL, REWIND_FILES_LABEL, REWIND_TALK_LABEL, REWIND_TITLE, REWIND_WHAT_TITLE,
    SKILLS_TITLE, STYLE_TITLE, SYNC_TITLE,
};
use teumi_mobile_core::view::{
    auth_is_signed_in, auth_row_line, auth_state, delete_confirm_text, kill_confirm_text,
    remembered_label, remove_confirm_text, sandbox_label, setup_step_line, AgentRowView, AuthState,
    OAuthProgressView, MODEL_AUTO_NAME, MODEL_ROLE_CHEAP, MODEL_ROLE_CURRENT, MODEL_ROLE_FALLBACK,
    MODEL_ROLE_STRONG, PERSONA_CLEAR_LABEL, PICKER_NONE_LABEL, SETTING_AGENT_LABEL,
    SETTING_ALLOW_LABEL, SETTING_AUTH_LABEL, SETTING_DENY_LABEL, SETTING_REMEMBERED_LABEL,
    SETTING_SECRETS_LABEL, SETTING_THEME_LABEL, SETUP_MODEL_HINT, SETUP_PROVIDER_HINT,
};
use teumi_mobile_core::view::{
    automation_interval_error, automation_row, merge_confirm_text, stop_job_confirm_text,
    stop_wake_confirm_text, JobOutputView, AUTOMATION_FIELDS_NEEDED, AUTOMATION_INTERVAL_LABEL,
    AUTOMATION_NAME_LABEL, AUTOMATION_PROMPT_LABEL, DELETE_LABEL, JOB_STOP_LABEL, TASK_MERGE_LABEL,
    TASK_TITLE_LABEL, TASK_TITLE_NEEDED,
};
use teumi_mobile_core::{
    phase_next, ApprovalModeWire, Effort, SandboxPolicy, ViewModelSnapshot, EFFORT_UNSET_LABEL,
    RULES_NONE_LABEL, SETTING_APPROVAL_LABEL, SETTING_COMPACT_LABEL, SETTING_CONTEXT_LABEL,
    SETTING_EFFORT_LABEL, SETTING_MODEL_LABEL, SETTING_PHASE_LABEL, SETTING_PROVIDER_LABEL,
    SETTING_RULES_LABEL, SETTING_SANDBOX_LABEL,
};
use teumi_protocol::{AccountChange, AccountKind, AccountWire, HouseRule, PageKind};

use crate::clock::Instant;

/// The Tasks screen asks for its statuses at most this often (the timer).
const TASK_REFRESH_EVERY: Duration = Duration::from_secs(5);
use uuid::Uuid;

use crate::chat::{SecretKey, UiAction};
use crate::cloud::{self, AccountRow, CloudView, RepoRow, RunRow};
use crate::help::{self, HelpTab, HELP_VISIBLE};
use crate::portal::{self, PortalLine, PortalRow};
use crate::push::PushView;
use crate::screens::{PICKER_SLOTS, SETTING_ROWS};
use crate::slash;
use crate::theme::{Choice, CHOICES};

/// The screens. Chat is the root; the others open over it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    #[default]
    Chat,
    Sessions,
    Settings,
    /// The key and slash-command help.
    Help,
    /// The model picker (`/model`, or the Settings model row).
    Models,
    /// One sub-agent. Its id is kept beside the stack ([`Nav::agent_id`]),
    /// so the screen type stays `Copy`.
    Agent,
    /// Every sub-agent of the chat (`/helpers`, Ctrl+A), at work and over:
    /// Enter opens the chosen one's page ([`Screen::Agent`]).
    Helpers,
    /// The owner sign-in (web, portal off the URL): one token input.
    SignIn,
    /// The owner's session list (web, portal mode).
    Portal,
    /// Credentials (`/auth`, the Settings auth row): the provider rows, the
    /// sign-in progress, and the masked key entry.
    Auth,
    /// All that runs beside the chat (`/tasks`, `/automations`, bare
    /// `/worktree`, `/loop` and `/schedule`): this chat's loop or schedule,
    /// its background commands, the task sessions and the automations, with
    /// what can be done to each, and the forms for a new one.
    Tasks,
    /// A change's diff (`/diff`), with notes to pin on its lines.
    Diff,
    /// A list of values (`/mode`, `/sandbox`, `/effort`, `/agent`, `/theme`,
    /// or their Settings rows): type to filter, Enter applies and closes.
    Picker,
    /// Cloud runs (web, owner, from the portal or `/cloud`; PLAN 10.10): the
    /// linked GitHub accounts, the new-run form and the runs list.
    Cloud,
    /// The repo picker for a new run: the repos of the chosen account, typed
    /// to filter (the host sends the text as the server's `q`).
    CloudRepos,
}

/// One navigation step. Keys and taps both become steps; [`Nav::apply`]
/// performs them and returns the core calls they imply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavStep {
    /// Open a screen on top of the stack (Sessions and Models also refresh
    /// their list from the server).
    Open(Screen),
    /// Open the agent screen for a sub-agent id (from Chat or the overview).
    OpenAgent(String),
    /// The overview of every helper, on one that works, else the newest.
    OpenHelpers,
    /// Enter on the overview: the page of the chosen helper.
    OpenHelper,
    /// The helper before (-1) or after (1) the open one.
    HelperStep(isize),
    /// `/diff [what]`: open the diff screen and ask for that change.
    OpenDiff(String),
    /// Read a page (`/release-notes`) on the diff's screen.
    OpenPage(PageKind),
    /// `/feedback <text>`: the list of where it could go.
    Feedback(String),
    /// `/rules <words>`: make a rule of them, for the user to look at.
    Rule(String),
    /// A tap on a line of the diff: select its row.
    DiffSelect(usize),
    /// The next (1) or the previous (-1) file of the diff.
    DiffFile(isize),
    /// Takes the note off the selected row.
    DiffDelete,
    /// Sends the notes to the agent and returns to the chat.
    DiffSend,
    /// The unsent notes may go: leave the diff.
    DiffLeave,
    /// Esc with no filter text: back one screen (never past Chat).
    Back,
    /// Esc with filter text: clear the filter first.
    ClearFilter,
    /// A typed character appended to the sessions or models filter.
    Filter(char),
    /// Backspace in the filter.
    FilterBack,
    /// Up / Down, or j / k with an empty sessions filter. Negative moves up.
    Move(isize),
    /// Enter or a tap on a session row: attach it and go to Chat.
    Attach(Uuid),
    /// `n` with an empty filter, or the new-session control: create one
    /// and go to Chat.
    NewSession,
    /// Enter or a tap on a model row: switch to it and go to Chat.
    PickModel(String),
    /// `/model <text>`: switch when the text names one model, else open the
    /// picker filtered to the ones it matches.
    SwitchModel(String),
    /// `p` on a session row, or its pin control: pin or unpin it.
    TogglePin(usize),
    /// Enter or a tap on a portal row (index into the visible rows): open it
    /// when it is online.
    OpenPortal(usize),
    /// `d` on a session row, or its delete control: ask first (the row index).
    AskDelete(usize),
    /// `k` on an empty steer draft, or the kill control: ask first.
    AskKill,
    /// `y` or the yes control on the inline confirmation.
    Confirm,
    /// `n`, Esc or the no control on the inline confirmation.
    Cancel,
    /// Up / Down in the composer's command suggestions.
    SlashMove(isize),
    /// Esc with the suggestions open: hide them (the text stays).
    SlashHide,
    /// Tab (or Enter on a partial command): complete the selected command.
    CompleteSelected,
    /// Run the selected suggestion, or write it when it needs words.
    RunSelected,
    /// A tap on a suggestion row: complete that command.
    Complete(String),
    /// Enter on the selected credentials row: start the browser sign-in
    /// (OAuth-capable provider) or open the masked key entry.
    Activate,
    /// A tap on a credentials row (web): select it, then as [`NavStep::Activate`].
    ActivateRow(usize),
    /// `k` on a credentials row (terminal), or the key button on a row (web):
    /// select it and open the masked key entry, whatever its kind.
    KeyRow(usize),
    /// The sign-in button on an OAuth-capable row (web): select it and start
    /// the browser sign-in. A key-only row ignores it.
    SignInRow(usize),
    /// `u` on a credentials row (terminal), or its reuse button (web): select
    /// it and reuse the sign-in another tool holds for that provider. A row
    /// with nothing to reuse ignores it.
    ReuseRow(usize),
    /// `b` on a credentials row (terminal), or its backup buttons (web): one
    /// more sign-in or key for that provider, of the kind named or the row's
    /// own. A row that can't have several ignores it.
    BackupRow(usize, Option<AccountKind>),
    /// The button of one account of several (web): use it before the others.
    FirstRow(usize),
    /// Esc during the key entry: close it, the typed text is dropped.
    AuthCancelKey,
    /// The failed browser sign-in once more (terminal).
    AuthAgain,
    /// From a sign-in's page to the key entry of that provider (terminal).
    AuthByKey(String),
    /// From a sign-in's page back to the list; the sign-in goes on (terminal).
    AuthHide,
    /// The key entry was submitted: close it (the view has sent the key).
    AuthKeyDone,
    /// `n` (a task) or `a` (an automation) on the tasks screen, or the add
    /// control: open the inline form for that kind.
    OpenForm(FormKind),
    /// A typed character into the open form's active field.
    FormChar(char),
    /// Backspace in the open form.
    FormBack,
    /// Tab: the next field (the last field stays).
    FormNext,
    /// Enter: the next field, or on the last field the submit.
    FormEnter,
    /// The form's save control (web): submit whatever field is active.
    FormSubmit,
    /// Esc in the open form (or its cancel control): close it.
    FormCancel,
    /// Bare `/loop` (true) or `/schedule`: this chat's own on the tasks
    /// screen, or how one is written when none is set.
    ShowTimer(bool),
    /// `x` on a tasks row (or its control): stop the command, the loop or the
    /// schedule, or remove the automation. Asks first (row index).
    AskStop(usize),
    /// `m` on a task row (or its merge control): ask first (row index).
    AskMerge(usize),
    /// Select a tasks row; of a background command, ask for its output.
    ShowTask(usize),
    /// Open a picker over the screen beneath it (the bare command, or the
    /// Settings row).
    OpenPicker(PickerKind),
    /// Bare `/allow` (true) or `/deny` (false): Settings with the cursor on
    /// that list's rows, where `d` removes an entry (the removal flow).
    OpenToolList(bool),
    /// `/secret`: Settings on the secrets' rows, where `d` takes one away;
    /// with a name, the masked field for its value opens there.
    OpenSecrets(Option<String>),
    /// `/auth <provider>`: the credentials screen, on that provider's row,
    /// starting key entry or sign-in for it once its row is known.
    AuthFor(String),
    /// Enter, or a tap on a picker row (index into the filtered rows): apply
    /// the row's action and close the picker.
    PickRow(usize),
    /// Save and draw the theme `Choice` (the picker's rows, `/theme <name>`).
    SetTheme(Choice),
    /// `d` on a removable Settings row (a rule, an allow or deny entry, or
    /// its remove control): ask first (row index).
    AskSettingRemove(usize),
    /// `d` (or the web remove control) on a signed-in credentials row: asks
    /// y / n first, then sends `auth_remove`.
    AskAuthRemove(usize),
    /// Left and Right, Tab and Shift+Tab, or a tap on a help tab: step the
    /// tab ring (negative steps back).
    HelpCycle(isize),
    /// Open a help tab (a tap on its label).
    HelpTo(HelpTab),
    /// Up and Down, PgUp and PgDn, or the wheel: move the help rows.
    HelpScroll(isize),
    /// Home (top) or End (bottom) on the help rows.
    HelpEdge(bool),
    /// Esc on the Cloud screen: close the token entry, else back one screen.
    CloudEsc,
    /// The "add account" control: open the masked token entry.
    CloudAddOpen,
    /// The token entry was submitted (the view has sent the token): close it.
    CloudAddDone,
    /// The account control: the next linked account for a new run.
    CloudPickAccount,
    /// `d` (or the remove control) on a linked account: asks first (row index).
    AskAccountRemove(usize),
    /// A tap on a repo row (the picker): use that repo and its default branch.
    PickRepo(usize),
    /// The open control of a run (row index): open its session.
    CloudOpenRun(usize),
    /// The branch field's text changed.
    SetBranch(String),
}

/// Which list a picker shows. [`picker_rows`] builds its rows; a row's action
/// is the one the bare command or the Settings row sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    /// Approval mode: ask, yolo (approve all), deny.
    Mode,
    /// Sandbox policy: off, seatbelt, bwrap.
    Sandbox,
    /// Reasoning effort: unset, then the five levels.
    Effort,
    /// Personas (`/agent <name>` applies directly).
    Agent,
    /// Theme: oculus dark, oculus light, system.
    Theme,
    /// Output styles (`/style <name>` applies directly).
    Style,
    /// Skills (`/skills`): a dot marks the ones the model sees, Enter turns
    /// one over and the list stays open.
    Skills,
    /// What the user's other coding agents have (`/sync`): Enter brings a row
    /// in or takes it out, and the list stays open.
    Sync,
    /// The rules the agent hears when it breaks them (`/rules`).
    Rules,
    /// One of them, by its place in the list: change or remove it.
    RuleWhat { at: usize },
    /// A rule made out of the user's words, before it is saved.
    RuleDraft,
    /// Where to go back to (`/rewind`): this session's messages, then the
    /// branches earlier rewinds left. Enter asks what goes back.
    Rewind,
    /// The answer to that: conversation, files or both, back to before the
    /// log event `at`.
    RewindWhat { at: u64 },
    /// Where feedback goes (`/feedback`): an issue that says the same, a new
    /// one, or nowhere.
    Feedback,
}

/// App copy: the terminal's side panel.
pub const SETTING_PANEL_LABEL: &str = "side panel";
pub const PANEL_ON: &str = "on when the window is wide";
pub const PANEL_OFF: &str = "off";

/// App copy: `/rules`.
pub const RULES_TITLE: &str = "house rules";
pub const RULE_TITLE: &str = "this rule";
pub const RULE_DRAFT_TITLE: &str = "a new rule";
const RULES_NOTE: &str = "The agent hears one of these when it breaks it, and only then.";
const RULES_NONE: &str = "No rules yet. The agent hears a rule when it breaks it, and only then: \
     type /rules and what it is, like /rules no unwrap outside tests";
const RULES_LOOKING: &str = "Looking for rules...";
const RULE_WORKING: &str = "Working out what would catch it...";
const RULE_ADD_LABEL: &str = "add a rule - in your own words";
const RULE_REWORD_LABEL: &str = "say it differently";
const RULE_DROP_LABEL: &str = "do not save it";

/// A rule in full: its words, then what sets it off.
fn rule_note(rule: &HouseRule) -> String {
    let mut out = match &rule.wrong {
        Some(why) => format!("It is not used: {why}."),
        None => rule.text.clone(),
    };
    out.push('\n');
    let mut line = |name: &str, value: &str| {
        if !value.is_empty() {
            out.push_str(&format!("\n{name}: {value}"));
        }
    };
    let files = rule.files.as_deref();
    match rule.on.as_str() {
        "edit" => line("Looks at", &format!("edits to {}", files.unwrap_or("every file"))),
        "command" => line("Looks at", "commands"),
        "answer" => line("Looks at", "its answers"),
        _ => {}
    }
    line("Pattern", &rule.pattern);
    line("Would catch", &rule.breaks);
    line("In this project today", &rule.found);
    line("File", &rule.source);
    out
}

/// `/rules` with the words of a rule there is, to change them.
fn reword(rule: &HouseRule) -> UiAction {
    let words = rule.text.split_whitespace().collect::<Vec<_>>().join(" ");
    UiAction::OfferText(format!("/rules {}: {words}", rule.name))
}

/// App copy: `/feedback`.
pub const FEEDBACK_TITLE: &str = "feedback about Teumi";
pub const FEEDBACK_LOOKING: &str = "looking for issues that say the same...";
pub const FEEDBACK_PUBLIC: &str = "Public on GitHub, under your name there, exactly this:";
pub const FEEDBACK_CANCEL_LABEL: &str = "do not send it";

/// One picker row: its label, whether it is the current value (drawn with a
/// dot), whether Enter may pick it, and the action Enter sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerRow {
    pub label: String,
    pub current: bool,
    pub enabled: bool,
    /// `None` closes the picker and does nothing else.
    pub action: Option<UiAction>,
}

/// The mode picker's word for planning, as `/mode plan` takes it.
const MODE_PLAN: &str = "plan";

/// A picker row's label as its name and what that means. Both apps show the
/// two apart.
pub fn choice(kind: &str, label: &str) -> (String, String) {
    let (name, about) = match (kind, label) {
        (SETTING_APPROVAL_LABEL, "ask") => {
            ("Ask me first", "before it edits files or runs commands")
        }
        (SETTING_APPROVAL_LABEL, "yolo") => ("Work without asking", "edits and commands go ahead"),
        (SETTING_APPROVAL_LABEL, MODE_PLAN) => {
            ("Plan first", "looks around, changes nothing until you say yes")
        }
        (SETTING_APPROVAL_LABEL, "deny") => ("Only read", "it changes nothing"),
        (SETTING_SANDBOX_LABEL, "off") => ("Off", "commands can reach the whole computer"),
        (SETTING_SANDBOX_LABEL, "seatbelt") => {
            ("Seatbelt", "for a Mac: commands stay in this folder")
        }
        (SETTING_SANDBOX_LABEL, "bwrap") => {
            ("Bubblewrap", "for Linux: commands stay in this folder")
        }
        (SETTING_THEME_LABEL, _) => (label, ""),
        (RULES_TITLE, label) if label.starts_with("add ") => (label, ""),
        _ => label.split_once(" - ").unwrap_or((label, "")),
    };
    (name.into(), about.into())
}

/// The values a picker marks as current: the snapshot's labels (approval
/// mode, sandbox, effort), the host's theme and the persona names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickerNow {
    pub mode: String,
    /// It plans first, whatever the approval mode under it.
    pub plans: bool,
    pub sandbox: String,
    pub effort: String,
    pub theme: Choice,
    pub personas: Vec<PersonaRowView>,
    /// The session's persona (`None` when none is set): the clear row's mark.
    pub persona: Option<String>,
    pub styles: Vec<PersonaRowView>,
    pub skills: Vec<SkillRowView>,
    pub sync: Vec<SyncRowView>,
    pub rules: Vec<HouseRule>,
    pub rule_draft: Option<HouseRule>,
    /// What was typed after `/rules`.
    pub rule_words: String,
    /// No rule came of them: the note says why.
    pub rule_failed: bool,
    pub rewinds: Vec<RewindRowView>,
    /// The feedback to place, once the server has looked for issues like it.
    pub feedback: Option<FeedbackView>,
}

/// The theme change the view applies once: `seq` rises by one per change, and
/// `remember` says whether the choice is saved (a restore on startup is not).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemeChange {
    pub seq: u64,
    pub choice: Choice,
    pub remember: bool,
}

/// The picker's title: the Settings row label it shares.
pub fn picker_title(kind: PickerKind) -> &'static str {
    match kind {
        PickerKind::Mode => SETTING_APPROVAL_LABEL,
        PickerKind::Sandbox => SETTING_SANDBOX_LABEL,
        PickerKind::Effort => SETTING_EFFORT_LABEL,
        PickerKind::Agent => SETTING_AGENT_LABEL,
        PickerKind::Theme => SETTING_THEME_LABEL,
        PickerKind::Style => STYLE_TITLE,
        PickerKind::Skills => SKILLS_TITLE,
        PickerKind::Sync => SYNC_TITLE,
        PickerKind::Rules => RULES_TITLE,
        PickerKind::RuleWhat { .. } => RULE_TITLE,
        PickerKind::RuleDraft => RULE_DRAFT_TITLE,
        PickerKind::Rewind => REWIND_TITLE,
        PickerKind::RewindWhat { .. } => REWIND_WHAT_TITLE,
        PickerKind::Feedback => FEEDBACK_TITLE,
    }
}

/// Above `/feedback`'s rows: the text that would go out, word for word.
fn feedback_note(draft: Option<&FeedbackView>, error: Option<&str>) -> String {
    /// So that the rows stay on the screen.
    const SHOWN: usize = 700;
    let Some(draft) = draft else {
        return error.unwrap_or(FEEDBACK_LOOKING).to_string();
    };
    let mut out = format!("{FEEDBACK_PUBLIC}\n\n{}\n\n", draft.title);
    out.push_str(&teumi_view::short(&draft.body, SHOWN));
    if !draft.note.is_empty() {
        out.push_str(&format!("\n\n({})", draft.note));
    }
    out
}

/// The rows of one picker, with the current value marked. Agent lists the
/// personas the core sends (`personas_req` when the picker opens), the row
/// text verbatim. Until they arrive, or when the server refuses the list, the
/// row is the shared "none" and it is not selectable. The first Agent row
/// always clears the persona (an empty name, which the server accepts); it is
/// marked current when no persona is set.
pub fn picker_rows(kind: PickerKind, now: &PickerNow) -> Vec<PickerRow> {
    let row = |label: String, current: bool, action: UiAction| PickerRow {
        label,
        current,
        enabled: true,
        action: Some(action),
    };
    match kind {
        PickerKind::Mode => {
            // Planning is one of the ways it can work: any other one ends it.
            let mode = |mode: ApprovalModeWire| {
                let current = !now.plans && now.mode == mode.label();
                row(mode.label().to_string(), current, UiAction::SetApprovalMode(mode))
            };
            let plan =
                row(MODE_PLAN.to_string(), now.plans, UiAction::SetPhase(teumi_types::Phase::Plan));
            vec![
                mode(ApprovalModeWire::Ask),
                mode(ApprovalModeWire::ApproveAll),
                plan,
                mode(ApprovalModeWire::Deny),
            ]
        }
        PickerKind::Sandbox => {
            [SandboxPolicy::Off, SandboxPolicy::Seatbelt, SandboxPolicy::Bubblewrap]
                .into_iter()
                .map(|policy| {
                    let label = sandbox_label(policy);
                    row(label.to_string(), now.sandbox == label, UiAction::SetSandbox(policy))
                })
                .collect()
        }
        PickerKind::Effort => {
            let mut rows = vec![row(
                EFFORT_UNSET_LABEL.to_string(),
                now.effort.is_empty(),
                UiAction::SetEffort(None),
            )];
            rows.extend(
                [Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh, Effort::Max]
                    .into_iter()
                    .map(|e| {
                        row(
                            e.label().to_string(),
                            now.effort == e.label(),
                            UiAction::SetEffort(Some(e)),
                        )
                    }),
            );
            rows
        }
        PickerKind::Agent => {
            let clear = PickerRow {
                label: PERSONA_CLEAR_LABEL.to_string(),
                current: now.persona.is_none(),
                enabled: true,
                action: Some(UiAction::SetPersona(String::new())),
            };
            let rest: Vec<PickerRow> = if now.personas.is_empty() {
                vec![PickerRow {
                    label: PICKER_NONE_LABEL.to_string(),
                    current: false,
                    enabled: false,
                    action: None,
                }]
            } else {
                now.personas
                    .iter()
                    .map(|persona| PickerRow {
                        label: persona.text.clone(),
                        current: persona.current,
                        enabled: true,
                        action: Some(UiAction::SetPersona(persona.name.clone())),
                    })
                    .collect()
            };
            std::iter::once(clear).chain(rest).collect()
        }
        PickerKind::Style => now
            .styles
            .iter()
            .map(|style| {
                row(style.text.clone(), style.current, UiAction::SetStyle(style.name.clone()))
            })
            .collect(),
        PickerKind::Skills => now
            .skills
            .iter()
            .map(|skill| PickerRow {
                label: skill.text.clone(),
                current: skill.shown,
                enabled: skill.can_toggle,
                action: Some(UiAction::SetSkillHidden {
                    name: skill.name.clone(),
                    hidden: skill.shown,
                }),
            })
            .collect(),
        PickerKind::Sync => now
            .sync
            .iter()
            .map(|one| PickerRow {
                label: one.text.clone(),
                current: one.on,
                enabled: one.can_toggle,
                action: Some(UiAction::SyncSet { id: one.id.clone(), on: !one.on }),
            })
            .collect(),
        PickerKind::Rules => {
            let add = row(RULE_ADD_LABEL.into(), false, UiAction::OfferText("/rules ".into()));
            let rules = now.rules.iter().enumerate().map(|(at, rule)| {
                let about = match &rule.wrong {
                    Some(why) => format!("not used: {why}"),
                    None => rule.text.split_whitespace().collect::<Vec<_>>().join(" "),
                };
                let whose = if rule.source.starts_with("~/") { " (every project)" } else { "" };
                let label = format!("{} - {}{whose}", rule.name, teumi_view::short(&about, 100));
                row(label, false, UiAction::Nav(NavStep::OpenPicker(PickerKind::RuleWhat { at })))
            });
            std::iter::once(add).chain(rules).collect()
        }
        PickerKind::RuleWhat { at } => now
            .rules
            .get(at)
            .into_iter()
            .flat_map(|rule| {
                let change = (rule.wrong.is_none())
                    .then(|| row(RULE_REWORD_LABEL.to_string(), false, reword(rule)));
                let label = format!("remove it - deletes {}", rule.source);
                let remove = row(label, false, UiAction::DropHouseRule(rule.source.clone()));
                change.into_iter().chain([remove])
            })
            .collect(),
        PickerKind::RuleDraft => {
            let words = UiAction::OfferText(format!("/rules {}", now.rule_words));
            let differently = row(RULE_REWORD_LABEL.to_string(), false, words);
            let Some(rule) = &now.rule_draft else {
                return if now.rule_failed { vec![differently] } else { Vec::new() };
            };
            let mut rows = Vec::new();
            let save = |personal| UiAction::SaveRule { personal };
            if rule.source.is_empty() {
                let file = |place: &str| format!("{place}/rules/{}.md", rule.name);
                let here = format!("save it for this project - {}", file(".teumi"));
                rows.push(row(here, false, save(false)));
                let all = format!("save it for all projects - {}", file("~/.teumi"));
                rows.push(row(all, false, save(true)));
            } else {
                let label = format!("save the change - {}", rule.source);
                rows.push(row(label, false, save(false)));
            }
            rows.push(differently);
            rows.push(PickerRow {
                label: RULE_DROP_LABEL.to_string(),
                current: false,
                enabled: true,
                action: None,
            });
            rows
        }
        PickerKind::Rewind => now
            .rewinds
            .iter()
            .map(|point| {
                // With no file changed since, only the conversation can go.
                let action = if point.files == 0 {
                    UiAction::Rewind { at: point.at, conversation: true, files: false }
                } else {
                    UiAction::Nav(NavStep::OpenPicker(PickerKind::RewindWhat { at: point.at }))
                };
                row(point.text.clone(), false, action)
            })
            .collect(),
        PickerKind::RewindWhat { at } => [
            (REWIND_BOTH_LABEL, true, true),
            (REWIND_TALK_LABEL, true, false),
            (REWIND_FILES_LABEL, false, true),
        ]
        .into_iter()
        .map(|(label, conversation, files)| {
            row(label.to_string(), false, UiAction::Rewind { at, conversation, files })
        })
        .collect(),
        PickerKind::Feedback => now
            .feedback
            .iter()
            .flat_map(|draft| {
                let there = if draft.can_post { "" } else { " in the browser" };
                let matches = draft.matches.iter().map(move |issue| {
                    let closed = if issue.open { "" } else { " (closed)" };
                    let label = if draft.can_post { "add it to" } else { "open" };
                    row(
                        format!("{label} #{}{closed}{there}: {}", issue.number, issue.title),
                        false,
                        UiAction::SendFeedback(Some(issue.number)),
                    )
                });
                matches.chain([
                    row(format!("post a new issue{there}"), false, UiAction::SendFeedback(None)),
                    PickerRow {
                        label: FEEDBACK_CANCEL_LABEL.to_string(),
                        current: false,
                        enabled: true,
                        action: None,
                    },
                ])
            })
            .collect(),
        PickerKind::Theme => CHOICES
            .into_iter()
            .map(|choice| {
                row(
                    choice.name().to_string(),
                    now.theme == choice,
                    UiAction::Nav(NavStep::SetTheme(choice)),
                )
            })
            .collect(),
    }
}

/// Which inline form is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormKind {
    /// Name, prompt and interval minutes.
    Automation,
    /// The task title.
    Task,
    /// The note on the selected line of a diff.
    DiffNote,
}

impl FormKind {
    fn labels(self) -> Vec<&'static str> {
        match self {
            FormKind::Automation => {
                vec![AUTOMATION_NAME_LABEL, AUTOMATION_PROMPT_LABEL, AUTOMATION_INTERVAL_LABEL]
            }
            FormKind::Task => vec![TASK_TITLE_LABEL],
            FormKind::DiffNote => vec![crate::diff::DIFF_NOTE_LABEL],
        }
    }
}

/// The open inline form as the view shows it: each field's label and text,
/// the active field, and the refusal (the client's check, or none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormView {
    pub kind: FormKind,
    pub labels: Vec<&'static str>,
    pub values: Vec<String>,
    pub active: usize,
    pub error: Option<String>,
}

/// What a row of the tasks screen stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskTarget {
    /// A task session (attach, status) and its branch (the merge
    /// confirmation).
    Session { id: Uuid, branch: String },
    /// A background shell command of this session: its id and command line.
    Job { id: String, command: String, running: bool },
    /// This chat's `/loop` (true) or `/schedule`.
    Timer(bool),
    /// An automation, by its name.
    Automation(String),
}

/// The titles of the groups on the tasks screen, in their order.
const TASK_GROUPS: [&str; 3] =
    ["In this chat", "In their own copy of the folder", "By itself, every so often"];

/// One row of the tasks screen: a background command or a task session, and
/// the shared row text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRow {
    pub target: TaskTarget,
    pub text: String,
    /// The latest status summary (`ahead 3 - 1 file (+120 -14)`), empty until
    /// one arrives.
    pub summary: String,
}

impl TaskRow {
    /// What a tap on row `i` does: attach the task, or show the command's
    /// output.
    pub fn tap_step(&self, i: usize) -> NavStep {
        match self.target {
            TaskTarget::Session { id, .. } => NavStep::Attach(id),
            _ => NavStep::ShowTask(i),
        }
    }

    /// The title of the group it is in.
    pub fn group(&self) -> &'static str {
        TASK_GROUPS[match self.target {
            TaskTarget::Timer(_) | TaskTarget::Job { .. } => 0,
            TaskTarget::Session { .. } => 1,
            TaskTarget::Automation(_) => 2,
        }]
    }

    /// The label of the row's control (web). A command that has ended has
    /// none.
    pub fn control(&self) -> Option<&'static str> {
        match self.target {
            TaskTarget::Session { .. } => Some(TASK_MERGE_LABEL),
            TaskTarget::Job { running, .. } => running.then_some(JOB_STOP_LABEL),
            TaskTarget::Timer(_) => Some(JOB_STOP_LABEL),
            TaskTarget::Automation(_) => Some(DELETE_LABEL),
        }
    }
}

/// One credentials row: the core's label and status (shown verbatim), and
/// whether Enter starts the browser sign-in or opens the key entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthRow {
    pub id: String,
    pub label: String,
    pub status: String,
    pub oauth_capable: bool,
    /// The tool holding a sign-in Teumi can reuse for this provider (the
    /// server's setup mark lists it), e.g. `Claude Code`.
    pub reuse: Option<String>,
    /// The terminal lists a provider's API key apart from its subscription:
    /// this row is the key.
    pub by_key: bool,
    /// The sign-ins and keys it has, where it may have several.
    pub accounts: Vec<AccountWire>,
    /// Set on a row that is one of them, under its provider's.
    pub account: Option<AccountWire>,
}

impl AuthRow {
    /// The rows under this one: its accounts, where it has several of a kind.
    fn several(&self) -> impl Iterator<Item = AuthRow> + '_ {
        let of = |kind| self.accounts.iter().filter(move |a| a.kind == kind).count();
        self.accounts.iter().filter(move |a| of(a.kind) > 1).map(|a| AuthRow {
            id: self.id.clone(),
            label: format!("{}. {}", a.number, a.label),
            status: a.state.clone(),
            oauth_capable: false,
            reuse: None,
            by_key: a.kind == AccountKind::Key,
            accounts: Vec::new(),
            account: Some(a.clone()),
        })
    }

    /// The kind of account that can be added here: the one asked for, or the
    /// row's own.
    fn backup(&self, asked: Option<AccountKind>) -> Option<AccountKind> {
        let mut has = self.accounts.iter().chain(&self.account).map(|a| a.kind);
        has.find(|kind| asked.is_none_or(|asked| asked == *kind))
    }

    /// Whether the web offers one more of `kind` on this row: on its
    /// provider's, and no key beside a subscription, which never uses one.
    pub fn offers_backup(&self, kind: AccountKind) -> bool {
        let used = kind == AccountKind::SignIn || self.status != AUTH_STATUS_SUBSCRIPTION;
        used && self.accounts.iter().any(|a| a.kind == kind)
    }

    /// The row's state: the core's status, overridden by a browser sign-in
    /// running (or just ended) for this provider.
    pub fn state(&self, progress: Option<&OAuthProgressView>) -> AuthState {
        if let Some(account) = &self.account {
            return match (account.expired, account.in_use) {
                (true, _) => AuthState::Failed,
                (_, true) => AuthState::Other,
                _ => AuthState::NotSetUp,
            };
        }
        auth_state(&self.id, &self.status, progress)
    }

    /// The row as the screen shows it after its mark: the provider's name
    /// and its state in plain words.
    pub fn line(&self, progress: Option<&OAuthProgressView>) -> String {
        // One account of several says how it is in the server's words.
        let state = match self.account {
            Some(_) => AuthState::Other,
            None => self.state(progress),
        };
        auth_row_line(&self.label, state, &self.status)
    }

    /// Whether the core counts this row as signed in (not "not configured").
    pub fn signed_in(&self) -> bool {
        auth_is_signed_in(&self.status)
    }
}

/// One sessions row: the id to attach, the title (for confirmations) and
/// the core's row text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    pub id: Uuid,
    pub title: String,
    pub text: String,
    pub pinned: bool,
}

/// One settings row: a core label, its value, and the action a press sends
/// (None for read-only rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingRow {
    pub label: String,
    pub value: String,
    pub action: Option<UiAction>,
    /// The action a confirmed removal sends (permission rules and allow or
    /// deny entries). None for rows that cannot be removed.
    pub remove: Option<UiAction>,
}

impl SettingRow {
    /// The row as the screens show it: `label: value`, or the bare label
    /// when there is no value (the compact action).
    pub fn line(&self) -> String {
        if self.value.is_empty() {
            self.label.clone()
        } else {
            format!("{}: {}", self.label, self.value)
        }
    }
}

impl NavView {
    /// What a typed secret is sent as: the value of the secret asked for, or
    /// the key of the provider whose entry is open.
    pub fn entered(&self, value: String) -> Option<UiAction> {
        if let Some(name) = self.secret_key.clone() {
            return Some(UiAction::SetSecret(SecretKey { provider: name, key: value }));
        }
        let provider = self.auth_key.clone()?;
        Some(match self.auth_key_backup {
            true => UiAction::AuthAccount(provider, AccountChange::AddKey { key: value }),
            false => UiAction::SetKey(SecretKey { provider, key: value }),
        })
    }
}

/// The credentials rows from the snapshot's provider list, in the core's
/// order. A row is OAuth-capable when the core says so.
pub fn auth_rows(s: &ViewModelSnapshot) -> Vec<AuthRow> {
    s.providers
        .iter()
        .map(|p| AuthRow {
            id: p.id.clone(),
            label: p.label.clone(),
            status: p.status.clone(),
            oauth_capable: p.oauth_capable,
            reuse: s
                .provider_setup
                .iter()
                .flat_map(|setup| &setup.reusable)
                .find(|r| r.provider == p.id)
                .map(|r| r.source.clone()),
            by_key: false,
            accounts: p.accounts.clone(),
            account: None,
        })
        .collect()
}

/// The providers most people have a key for, listed before the others.
pub const COMMON_KEYS: [&str; 3] = ["anthropic", "openai-compat", "google"];

/// The terminal's list: the subscriptions you may have, then the API keys,
/// one row for each way in.
fn auth_ways(rows: Vec<AuthRow>) -> Vec<AuthRow> {
    let mut keys: Vec<AuthRow> = rows
        .iter()
        .map(|row| AuthRow { by_key: true, oauth_capable: false, reuse: None, ..row.clone() })
        .collect();
    keys.sort_by_key(|row| COMMON_KEYS.iter().position(|id| *id == row.id).unwrap_or(9));
    let mut all: Vec<AuthRow> =
        rows.into_iter().filter(|row| row.oauth_capable).chain(keys).collect();
    for row in &mut all {
        let by_key = row.by_key;
        row.accounts.retain(|a| (a.kind == AccountKind::Key) == by_key);
    }
    all
}

/// Each provider's accounts under its row, where it has several.
fn with_accounts(rows: Vec<AuthRow>) -> Vec<AuthRow> {
    let under = |row: AuthRow| {
        let accounts: Vec<AuthRow> = row.several().collect();
        std::iter::once(row).chain(accounts)
    };
    rows.into_iter().flat_map(under).collect()
}

/// The terminal's model list: the ones you can use first, each provider's
/// together, then one row for each provider you could sign in to.
fn grouped_models(mut rows: Vec<ModelRow>) -> Vec<ModelRow> {
    let mut order: Vec<String> = Vec::new();
    for row in &rows {
        if !order.contains(&row.provider) {
            order.push(row.provider.clone());
        }
    }
    rows.sort_by_key(|row| (!row.available, order.iter().position(|p| *p == row.provider)));
    rows
}

/// One model picker row: the model name and its line (`model (role)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRow {
    pub model: String,
    /// The provider the model runs on (`persist_default_model` saves the pair).
    /// Empty for a router-default row that has no catalog entry yet.
    pub provider: String,
    pub text: String,
    /// Catalog rows that the server cannot run are dim and not selectable.
    pub available: bool,
    /// The session's current model: marked, and preselected when the picker
    /// opens.
    pub current: bool,
}

/// One invite row of the Settings share section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteLine {
    pub id: String,
    pub text: String,
}

/// The Settings share section (owner, web, a connected session).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ShareView {
    pub invites: Vec<InviteLine>,
    /// The URL of the invite just created, shown as selectable text.
    pub created: Option<String>,
    /// The shared word after a successful copy.
    pub note: Option<String>,
}

/// What the view renders.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NavView {
    /// What the last answer asks with a form (the host sets it).
    pub questions: Option<std::sync::Arc<teumi_view::questions::Questions>>,
    /// The first-run setup heading lines (step, the server's reason, the
    /// keys), shown on the credentials and model screens; empty when setup
    /// is not running.
    pub setup_lines: Vec<String>,
    /// The Settings web push row (web host only; `None` hides it).
    pub push: Option<PushView>,
    /// Bumped by every transcript scroll step; the view scrolls once per step.
    pub scroll_seq: u64,
    /// Lines the transcript is scrolled up from the newest row (0 = following).
    pub scroll_offset: usize,
    /// Rows arrived while scrolled up.
    pub new_below: bool,
    pub screen: Screen,
    pub filter: String,
    pub selected: usize,
    /// Every session the core holds (0 shows the empty state).
    pub total: usize,
    /// Why the list is empty when the server refused it (the snapshot's last
    /// error, shown only while no session is listed). None otherwise.
    pub sessions_note: Option<String>,
    /// The rows that match the filter, in the core's order.
    pub sessions: Vec<SessionRow>,
    pub settings: Vec<SettingRow>,
    /// The model rows that match the filter, and every model row.
    pub models: Vec<ModelRow>,
    pub models_total: usize,
    /// The save-as-default action for the highlighted model (web control).
    pub save_default: Option<UiAction>,
    /// Every sub-agent of the attached session, in the core's order.
    pub agents: Vec<AgentRowView>,
    /// The sub-agents of every turn, in the overview's order.
    pub helpers: Vec<HelperRow>,
    /// The agent the Agent screen shows (its last seen row).
    pub agent: Option<AgentRowView>,
    /// Whether the open agent still takes a steer or a kill.
    pub agent_live: bool,
    /// The ended agent's own session, when the core named it: the target of
    /// the open-transcript control (`o`).
    pub agent_transcript: Option<Uuid>,
    /// The inline confirmation line, when one waits for y or n.
    pub confirm: Option<String>,
    /// Whether the composer's command suggestions are hidden (Esc).
    pub slash_hidden: bool,
    pub slash_selected: usize,
    /// The tool detail panel's first visible row, while it is open.
    pub tool_panel: Option<usize>,
    /// A completed composer text, with a sequence number so the view applies
    /// each one once.
    pub completion: (u64, String),
    /// The portal list rows that match the filter.
    pub portal: Vec<PortalLine>,
    /// Every portal row the list holds (0 shows the empty state).
    pub portal_total: usize,
    /// The sign-in message from the last attempt.
    pub signin_error: Option<String>,
    /// The share section, when the owner is connected to a session.
    pub share: Option<ShareView>,
    /// The credentials rows (Auth screen).
    pub auth: Vec<AuthRow>,
    /// The provider whose key entry is open (masked input), if any.
    pub auth_key: Option<String>,
    /// The key being typed is one more, used after those that are there.
    pub auth_key_backup: bool,
    /// The secret whose value entry is open (masked input), if any.
    pub secret_key: Option<String>,
    /// The latest browser sign-in progress from the snapshot.
    pub auth_progress: Option<OAuthProgressView>,
    /// The sign-in has the credentials screen to itself (terminal).
    pub auth_shown: bool,
    /// The side panel is on (terminal).
    pub panel: bool,
    /// The task rows that match the filter, and every task's count.
    pub tasks: Vec<TaskRow>,
    pub tasks_total: usize,
    /// The end of the selected background command's output.
    pub job_output: Vec<String>,
    /// The diff on show.
    pub diff: crate::diff::DiffPane,
    /// The inline form, while one is open.
    pub form: Option<FormView>,
    /// The snapshot's last note (a task's status or merge result) while it
    /// is still fresh; the host expires it (see `Host::push`).
    pub note: Option<String>,
    /// The picker on top: its title and the rows that match the filter.
    pub picker_title: String,
    /// A note under the picker's filter line (the agent picker's clear note).
    pub picker_note: String,
    /// The first settings row on the terminal's screen, which holds
    /// [`SETTING_ROWS`]; the rest scrolls with the selection.
    pub settings_start: usize,
    /// The first row on screen: a list longer than the window scrolls with
    /// the selection.
    pub picker_start: usize,
    pub picker: Vec<PickerRow>,
    /// The theme in use, and the change the view applies once.
    pub theme: Choice,
    pub theme_change: ThemeChange,
    /// The help tab on show, its rows, and the first visible row.
    pub help_tab: HelpTab,
    pub help_rows: Vec<String>,
    pub help_scroll: usize,
    /// The Cloud screen's state (web, owner; see [`CloudView`]).
    pub cloud: CloudView,
    /// The owner's vault is here: the credentials rows show it, and the
    /// note line under them.
    pub vault: bool,
    pub vault_note: Option<String>,
    /// The portal is the root, so the Cloud screens draw as portal screens.
    pub portal_root: bool,
}

impl NavView {
    /// The open screen is about choosing a model or signing in to a
    /// provider. It says which one itself; the status surface leaves the
    /// session's model and provider out there, since they are the old ones
    /// until the choice is made.
    pub fn chooses_model(&self) -> bool {
        matches!(self.screen, Screen::Models | Screen::Auth)
    }

    /// Whether the owner portal (sign-in or the list) is the screen. The
    /// Cloud screens count when the portal is the root under them.
    pub fn is_portal(&self) -> bool {
        matches!(self.screen, Screen::SignIn | Screen::Portal)
            || (self.portal_root && matches!(self.screen, Screen::Cloud | Screen::CloudRepos))
    }

    /// The start action for the new run, when an account, a repo and a
    /// branch are set (the Cloud screen's start control).
    pub fn cloud_start_action(&self) -> Option<UiAction> {
        let (account, repo, branch) = self.cloud.start_parts()?;
        Some(UiAction::StartRun { account, repo, branch })
    }
}

/// An action held until y confirms it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pending {
    text: String,
    actions: Vec<UiAction>,
}

/// The most setup heading lines a screen shows (step, reason, reusable
/// sign-ins, keys).
pub const SETUP_SLOTS: usize = 4;

/// Which of the two first-run setup steps is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStep {
    /// Step 1: the credentials screen (a key, or a sign-in).
    Provider,
    /// Step 2: the model picker for the provider that became usable.
    Model,
}

/// First-run setup in progress: the provider, then the default model.
/// Everything else stays at its default and is reachable from Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
    pub step: SetupStep,
    /// The server's one-line reason it has no provider (step 1 shows it).
    pub reason: Option<String>,
    /// The provider that became usable (step 2 lists its models).
    pub provider: Option<String>,
    /// Sign-ins other tools hold that step 1 offers to reuse.
    pub reusable: Vec<teumi_protocol::ReusableSigninWire>,
}

/// One row of the overview of sub-agents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperRow {
    pub agent: AgentRowView,
    /// Levels under the one that started its family.
    pub depth: usize,
    /// It stands with the ones at work, its own work or a relative's.
    pub at_work: bool,
}

/// The sub-agents of the turns before and of this one, in the order of the
/// overview.
fn helper_rows(past: &[AgentRowView], now: &[AgentRowView]) -> Vec<HelperRow> {
    let before = past.iter().filter(|row| !now.iter().any(|a| a.id == row.id));
    let all: Vec<&AgentRowView> = before.chain(now).collect();
    let kin: Vec<_> =
        all.iter().map(|a| ((a.id.as_str(), a.parent_id.as_deref()), a.running)).collect();
    teumi_view::agents::overview_order(&kin)
        .into_iter()
        .map(|at| HelperRow { agent: all[at.index].clone(), depth: at.depth, at_work: at.at_work })
        .collect()
}

/// How often the work of the open sub-agent is read while it runs.
const HELPER_READ_EVERY: Duration = Duration::from_secs(1);

/// When the open sub-agent's work was last read.
#[derive(Debug)]
struct HelperRead {
    session: Uuid,
    /// Its row then, and when that last changed.
    text: String,
    changed: Instant,
    at: Instant,
}

/// The navigation state the host owns.
#[derive(Debug, Default)]
pub struct Nav {
    /// First-run setup, while it runs (see [`Nav::first_run`]).
    setup: Option<Setup>,
    /// The lists go to the view whole, in the terminal's order: its painter
    /// knows how many rows fit and keeps its own window.
    whole: bool,
    /// The side panel is on (the terminal's Settings row).
    panel: bool,
    /// A sign-in started here has the screen, and what the last one said
    /// when it started: that is not about this one.
    auth_open: bool,
    auth_stale: Option<OAuthProgressView>,
    /// Screens above Chat, oldest first. Empty means Chat.
    stack: Vec<Screen>,
    /// The snapshot's last error (see [`NavView::sessions_note`]).
    last_error: Option<String>,
    filter: String,
    selected: usize,
    /// The first row of the open list that is on screen: the list screens
    /// draw a fixed number of rows, and this window follows the selection
    /// (see [`Nav::window_first`]).
    first: usize,
    all: Vec<SessionRow>,
    settings: Vec<SettingRow>,
    models: Vec<ModelRow>,
    /// `models` holds the server's catalog, not only the router's defaults.
    catalog: bool,
    /// A `/model <text>` that waits for the catalog.
    switch_to: Option<String>,
    agents: Vec<AgentRowView>,
    /// The sub-agents of every turn, in the overview's order.
    helpers: Vec<HelperRow>,
    /// The one chosen on the overview, which stays so when the rows move.
    helper_at: Option<String>,
    /// What was last read of the open agent's work.
    helper_read: Option<HelperRead>,
    agent_id: Option<String>,
    agent_row: Option<AgentRowView>,
    pending: Option<Pending>,
    /// The command names the composer's suggestions show, in order.
    slash_items: Vec<String>,
    slash_sel: usize,
    slash_hidden: bool,
    completion: (u64, String),
    /// The screen under the stack: Chat, or the portal's sign-in or list.
    root: Screen,
    portal: Vec<PortalLine>,
    signin_error: Option<String>,
    /// The owner is signed in and the page has a session (Settings share).
    share_enabled: bool,
    session: Option<Uuid>,
    invites: Vec<InviteLine>,
    created: Option<String>,
    share_note: Option<String>,
    push: Option<PushView>,
    auth: Vec<AuthRow>,
    auth_progress: Option<OAuthProgressView>,
    /// The provider whose masked key entry is open.
    auth_key: Option<String>,
    auth_key_backup: bool,
    /// The last browser sign-in started is for one more account.
    auth_backup: bool,
    /// The secret whose masked value entry is open, on Settings.
    secret_key: Option<String>,
    /// The provider `/auth <provider>` named, until its row is on screen.
    auth_target: Option<String>,
    /// The first-run check ran (see [`Nav::first_run`]).
    first_run_done: bool,
    /// Whether this chat has a `/loop` or a `/schedule`.
    timer: bool,
    /// Sessions that carry a task branch (the Tasks screen's rows).
    tasks: Vec<TaskRow>,
    job_output: Option<JobOutputView>,
    /// The personas the core lists (the agent picker's rows).
    personas: Vec<PersonaRowView>,
    /// The session's persona (`None` when none is set).
    persona: Option<String>,
    /// The `/style` and `/skills` rows, and the line above the skills.
    styles: Vec<PersonaRowView>,
    skills: Vec<SkillRowView>,
    skills_note: String,
    /// The `/rules` rows, the rule that waits for a yes, and what was typed
    /// for it.
    house_rules: Option<Vec<HouseRule>>,
    rule_draft: Option<HouseRule>,
    rule_words: String,
    /// The `/sync` rows, and the line above them.
    sync: Vec<SyncRowView>,
    sync_note: String,
    /// The `/rewind` rows, and the line above them.
    feedback: Option<FeedbackView>,
    rewinds: Vec<RewindRowView>,
    rewind_note: String,
    diff: crate::diff::DiffState,
    /// When the last task status refresh was asked for (Tasks only).
    task_refresh_at: Option<Instant>,
    /// How many task rows the refreshes so far have been asked to cover.
    task_covered: usize,
    /// The open inline form: its kind, field texts and the active field.
    form: Option<Form>,
    form_error: Option<String>,
    /// The snapshot's last note, as the host passed it (expired by the host).
    last_note: Option<String>,
    /// The snapshot's approval mode, sandbox and effort labels (the pickers
    /// mark them as current).
    mode_label: String,
    /// It plans first.
    plans: bool,
    sandbox_label: String,
    effort_label: String,
    /// The open picker's list, while one is on top.
    picker: Option<PickerKind>,
    /// The theme in use and the last change (see [`ThemeChange`]).
    theme: Choice,
    theme_change: ThemeChange,
    /// The help tab on show and its first visible row.
    help_tab: HelpTab,
    help_scroll: usize,
    /// The Cloud screen's state (web host; see [`CloudView`]).
    cloud: CloudView,
    /// The vault's key list (`(provider, set)`), when the owner has a vault
    /// here; the credentials rows then read their state from it.
    vault: Option<Vec<(String, bool)>>,
    /// The vault's last refusal or failure (shared words), until the next try.
    vault_note: Option<String>,
}

/// The inline form's state. `values` has one text per field of the kind.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Form {
    kind: FormKind,
    values: Vec<String>,
    active: usize,
}

impl Form {
    fn new(kind: FormKind) -> Self {
        Self { kind, values: vec![String::new(); kind.labels().len()], active: 0 }
    }
}

impl Nav {
    /// The screen on top of the stack.
    pub fn top(&self) -> Screen {
        self.stack.last().copied().unwrap_or(self.root)
    }

    /// The terminal's navigation: whole lists, in its own order.
    pub fn for_terminal() -> Self {
        Self { whole: true, panel: true, ..Self::default() }
    }

    /// Whether the side panel is on, as its Settings row says.
    pub fn set_panel(&mut self, on: bool) {
        self.panel = on;
        self.set_panel_row();
    }

    pub fn panel(&self) -> bool {
        self.panel
    }

    fn set_panel_row(&mut self) {
        let value = if self.panel { PANEL_ON } else { PANEL_OFF };
        for row in self.settings.iter_mut().filter(|row| row.label == SETTING_PANEL_LABEL) {
            row.value = value.to_string();
        }
    }

    /// Whether a sign-in has the credentials screen to itself.
    fn auth_shown(&self) -> bool {
        let news = self.auth_progress.as_ref().filter(|p| Some(*p) != self.auth_stale.as_ref());
        self.whole && self.auth_open && news.is_some_and(|p| p.stage != "done")
    }

    /// A browser sign-in that waits for the browser has the screen.
    pub fn auth_waiting(&self) -> bool {
        self.top() == Screen::Auth
            && self.auth_key.is_none()
            && self.auth_shown()
            && self.auth_progress.as_ref().is_some_and(|p| p.stage != "failed")
    }

    /// What the waiting sign-in shows: its provider, address and code.
    pub fn auth_waits(&self) -> Option<&OAuthProgressView> {
        self.auth_progress.as_ref().filter(|_| self.auth_waiting())
    }

    fn start_sign_in(&mut self, provider: String, backup: bool) -> Vec<UiAction> {
        self.auth_open = true;
        self.auth_stale = self.auth_progress.clone();
        self.auth_backup = backup;
        vec![match backup {
            true => UiAction::AuthAccount(provider, AccountChange::AddSignIn),
            false => UiAction::AuthStart(provider),
        }]
    }

    /// Closes the masked entry for a key.
    fn close_key(&mut self) {
        self.auth_key = None;
        self.auth_key_backup = false;
    }

    /// Uses one account of several before the others; the cursor goes with it.
    fn use_first(&mut self, row: &AuthRow) -> Vec<UiAction> {
        let Some(account) = row.account.as_ref().filter(|a| a.number > 1) else {
            return Vec::new();
        };
        let (kind, number, label) = (account.kind, account.number, account.label.clone());
        self.selected = self.selected.saturating_sub(number as usize - 1);
        vec![UiAction::AuthAccount(row.id.clone(), AccountChange::First { kind, number, label })]
    }

    /// The provider Enter would sign in to: the row of one whose models need
    /// an account first (Models on top only).
    pub fn selected_sign_in(&self) -> Option<String> {
        if self.top() != Screen::Models || !self.whole {
            return None;
        }
        let rows = self.visible_models();
        rows.get(self.selected).filter(|row| !row.available).map(|row| row.provider.clone())
    }

    /// Whether the portal (sign-in or list) is the app's screen.
    pub fn is_portal(&self) -> bool {
        matches!(self.root, Screen::SignIn | Screen::Portal)
    }

    /// The Cloud screen's state: the bridge's accounts route answered (or not).
    /// Losing it closes the Cloud screens.
    pub fn set_cloud_available(&mut self, available: bool) {
        self.cloud.available = available;
        if !available {
            self.stack.retain(|s| !matches!(s, Screen::Cloud | Screen::CloudRepos));
        }
    }

    pub fn set_cloud_accounts(&mut self, rows: Vec<AccountRow>) {
        self.cloud.accounts = rows;
        self.cloud.account = self.cloud.account.min(self.cloud.accounts.len().saturating_sub(1));
    }

    pub fn set_cloud_runs(&mut self, rows: Vec<RunRow>) {
        self.cloud.runs = rows;
    }

    pub fn set_cloud_note(&mut self, note: Option<String>) {
        self.cloud.note = note;
    }

    /// One page of repos: the first page replaces the list, a later page
    /// follows it. `next_page` is the page after it (None at the end).
    pub fn set_cloud_repos(&mut self, rows: Vec<RepoRow>, next_page: Option<u32>, append: bool) {
        if append {
            self.cloud.repos.extend(rows);
        } else {
            self.cloud.repos = rows;
        }
        self.cloud.next_page = next_page;
        self.clamp();
    }

    /// The vault's key list (`None` when there is no vault to read).
    pub fn set_vault(&mut self, rows: Option<Vec<(String, bool)>>) {
        self.vault = rows;
        self.apply_vault();
    }

    pub fn set_vault_note(&mut self, note: Option<String>) {
        self.vault_note = note;
    }

    /// The API-key rows show the vault's state: saved, or not configured.
    /// Subscription rows keep the core's state.
    fn apply_vault(&mut self) {
        let Some(rows) = &self.vault else { return };
        // The vault keeps one key for each provider.
        self.auth.retain(|row| row.account.as_ref().is_none_or(|a| a.kind == AccountKind::SignIn));
        for row in &mut self.auth {
            row.accounts.retain(|a| a.kind == AccountKind::SignIn);
        }
        let plain = |row: &&mut AuthRow| !row.oauth_capable && row.account.is_none();
        for row in self.auth.iter_mut().filter(plain) {
            if let Some((_, set)) = rows.iter().find(|(id, _)| *id == row.id) {
                row.status = if *set {
                    teumi_mobile_core::view::VAULT_SAVED_LABEL.to_string()
                } else {
                    teumi_mobile_core::view::AUTH_NOT_CONFIGURED.to_string()
                };
            }
        }
    }

    /// The repo picker's filter, while it is on top (the host's `q`).
    pub fn cloud_query(&self) -> Option<String> {
        (self.top() == Screen::CloudRepos).then(|| self.filter.clone())
    }

    /// The chosen account's id (the repo picker's account).
    pub fn cloud_account_id(&self) -> Option<String> {
        self.cloud.chosen_account().map(|a| a.id.clone())
    }

    /// The page the repo picker needs next: the last row is selected and
    /// more pages follow.
    pub fn cloud_next_page_due(&self) -> Option<u32> {
        let at_end = self.top() == Screen::CloudRepos
            && !self.cloud.repos.is_empty()
            && self.selected + 1 >= self.cloud.repos.len();
        if at_end {
            self.cloud.next_page
        } else {
            None
        }
    }

    /// Makes `screen` the bottom of the stack and clears what is above it.
    pub fn set_root(&mut self, screen: Screen) {
        self.root = screen;
        self.stack.clear();
        self.filter.clear();
        self.selected = 0;
        self.pending = None;
        self.clamp();
    }

    /// The portal list's rows (`GET /api/sessions`, in the server's order).
    pub fn set_portal(&mut self, rows: &[PortalRow]) {
        self.portal = portal::lines(rows);
        self.clamp();
    }

    pub fn set_signin_error(&mut self, error: Option<String>) {
        self.signin_error = error;
    }

    /// The owner's share section: on when `/api/me` answered 200.
    pub fn set_share_enabled(&mut self, enabled: bool) {
        self.share_enabled = enabled;
    }

    pub fn set_invites(&mut self, invites: Vec<InviteLine>) {
        self.invites = invites;
    }

    pub fn set_created(&mut self, url: Option<String>) {
        self.created = url;
    }

    pub fn set_share_note(&mut self, note: Option<String>) {
        self.share_note = note;
    }

    /// The Settings web push row; `None` hides it.
    pub fn set_push(&mut self, row: Option<PushView>) {
        self.push = row;
    }

    /// Whether a masked entry is open: a key on the credentials screen, or a
    /// secret's value on Settings.
    pub fn auth_keying(&self) -> bool {
        match self.top() {
            Screen::Auth => self.auth_key.is_some(),
            Screen::Settings => self.secret_key.is_some(),
            _ => false,
        }
    }

    /// The session the page is attached to (from the latest snapshot).
    pub fn session(&self) -> Option<Uuid> {
        self.session
    }

    /// Whether the share section is shown.
    fn share_active(&self) -> bool {
        self.share_enabled && self.session.is_some()
    }

    /// The portal rows that match the filter (the row text).
    fn visible_portal(&self) -> Vec<&PortalLine> {
        let needle = self.filter.to_lowercase();
        self.portal
            .iter()
            .filter(|row| needle.is_empty() || row.text.to_lowercase().contains(&needle))
            .collect()
    }

    /// The filter text (Sessions and Models).
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// The selected row of the open list, as an index into the rows the
    /// view shows (the window; the same as the list index until the list is
    /// longer than its screen). The index steps ([`NavStep::AskDelete`] and
    /// the like) take this form.
    pub fn selected(&self) -> usize {
        self.selected - self.window_first().min(self.selected)
    }

    /// How many rows the top screen's list draws at once: its slot count,
    /// the same in both targets.
    fn window_slots(&self) -> usize {
        use crate::screens::{
            AUTH_SLOTS, CLOUD_REPO_SLOTS, MODEL_SLOTS, PORTAL_SLOTS, SESSION_SLOTS, TASK_SLOTS,
        };
        match self.top() {
            _ if self.whole => usize::MAX,
            Screen::Sessions => SESSION_SLOTS,
            Screen::Models => MODEL_SLOTS,
            Screen::Auth => AUTH_SLOTS,
            Screen::Portal => PORTAL_SLOTS,
            Screen::Tasks => TASK_SLOTS,
            Screen::CloudRepos => CLOUD_REPO_SLOTS,
            // Settings and the pickers keep their own window
            // (`settings_start`, `picker_start`): their rows are sent whole
            // or cut there, and `selected` stays a list row.
            _ => usize::MAX,
        }
    }

    /// The first list row on screen. The window stays where it is while the
    /// selection is inside it, moves by as little as shows the selection
    /// when it leaves, and never runs past the end of a list that shrank.
    fn window_first(&self) -> usize {
        let slots = self.window_slots();
        let len = self.list_len();
        if len <= slots {
            return 0;
        }
        let first = self.first.min(len - slots);
        if self.selected < first {
            self.selected
        } else if self.selected >= first + slots {
            self.selected + 1 - slots
        } else {
            first
        }
    }

    /// An index step from the view or the keys names a row of the window:
    /// the list row it means is that many past the window's first row.
    fn list_step(&self, step: NavStep) -> NavStep {
        let first = self.window_first();
        match step {
            NavStep::AskMerge(i) => NavStep::AskMerge(i + first),
            NavStep::AskStop(i) => NavStep::AskStop(i + first),
            NavStep::ShowTask(i) => NavStep::ShowTask(i + first),
            NavStep::AskDelete(i) => NavStep::AskDelete(i + first),
            NavStep::AskSettingRemove(i) => NavStep::AskSettingRemove(i + first),
            NavStep::AskAuthRemove(i) => NavStep::AskAuthRemove(i + first),
            NavStep::ActivateRow(i) => NavStep::ActivateRow(i + first),
            NavStep::KeyRow(i) => NavStep::KeyRow(i + first),
            NavStep::SignInRow(i) => NavStep::SignInRow(i + first),
            NavStep::ReuseRow(i) => NavStep::ReuseRow(i + first),
            NavStep::BackupRow(i, kind) => NavStep::BackupRow(i + first, kind),
            NavStep::FirstRow(i) => NavStep::FirstRow(i + first),
            NavStep::PickRow(i) => NavStep::PickRow(i + first),
            NavStep::PickRepo(i) => NavStep::PickRepo(i + first),
            NavStep::OpenPortal(i) => NavStep::OpenPortal(i + first),
            other => other,
        }
    }

    /// Takes the latest snapshot's sessions, settings, models and agents,
    /// then keeps the selection inside the list it now shows.
    pub fn observe(&mut self, snapshot: &ViewModelSnapshot) {
        self.last_error = snapshot.last_error.clone();
        self.diff.observe(snapshot.diff_seq, snapshot.diff.as_ref());
        self.all = snapshot
            .sessions
            .iter()
            .zip(snapshot.session_rows.iter())
            .map(|(meta, text)| SessionRow {
                id: meta.id,
                title: meta.title.clone(),
                text: text.clone(),
                pinned: meta.pinned,
            })
            .collect();
        // Pinned rows first; the server's order (newest first) within each.
        self.all.sort_by_key(|row| !row.pinned);
        if self.whole {
            // The terminal groups them: pinned, this folder's, the others'.
            let dir = |id: Uuid| {
                let meta = snapshot.sessions.iter().find(|meta| meta.id == id);
                meta.and_then(|meta| meta.working_dir.as_deref())
            };
            let here = snapshot.session_id.and_then(dir);
            self.all.sort_by_key(|row| (!row.pinned, here.is_some() && dir(row.id) != here));
        }
        self.session = snapshot.session_id;
        self.settings = settings_rows(snapshot);
        self.set_theme_row();
        if self.whole {
            let theme = self.settings.iter().position(|row| row.label == SETTING_THEME_LABEL);
            let panel = row(SETTING_PANEL_LABEL, String::new(), Some(UiAction::SidePanel(None)));
            self.settings.insert(theme.map_or(0, |at| at + 1), panel);
            self.set_panel_row();
        }
        self.mode_label = snapshot.approval_mode_label.clone();
        self.plans = snapshot.phase == teumi_types::Phase::Plan;
        self.sandbox_label = snapshot.sandbox.clone();
        self.effort_label = snapshot.effort_label.clone();
        self.auth = auth_rows(snapshot);
        if self.whole {
            self.auth = auth_ways(std::mem::take(&mut self.auth));
        }
        self.auth = with_accounts(std::mem::take(&mut self.auth));
        self.apply_vault();
        self.auth_progress = snapshot.oauth.clone();
        self.models = model_rows(snapshot);
        if self.whole {
            self.models = grouped_models(std::mem::take(&mut self.models));
            // One the catalog does not know can be in use all the same.
            let named = !snapshot.model.is_empty() && snapshot.model != MODEL_AUTO_NAME;
            if named && !self.models.iter().any(|row| row.current) {
                let own = ModelRow {
                    model: snapshot.model.clone(),
                    provider: snapshot.provider.clone(),
                    text: snapshot.model.clone(),
                    available: true,
                    current: true,
                };
                let at = self.models.iter().position(|row| row.provider == own.provider);
                self.models.insert(at.filter(|at| self.models[*at].available).unwrap_or(0), own);
            }
        }
        self.catalog = !snapshot.models.is_empty();
        self.agents = snapshot.agents.clone();
        self.helpers = helper_rows(&snapshot.past_agents, &snapshot.agents);
        self.choose_helper();
        self.timer = snapshot.wake.is_some();
        self.last_note = snapshot.last_note.clone();
        self.personas = snapshot.personas.clone();
        self.persona = snapshot.persona.clone();
        self.styles = snapshot.styles.clone();
        self.skills = snapshot.skills.clone();
        self.skills_note = snapshot.skills_note.clone();
        self.house_rules = snapshot.house_rules.clone();
        self.rule_draft = snapshot.rule_draft.clone();
        self.sync = snapshot.sync.clone();
        self.sync_note = snapshot.sync_note.clone();
        self.rewinds = snapshot.rewinds.clone();
        self.rewind_note = snapshot.rewind_note.clone();
        self.feedback = snapshot.feedback.clone();
        // The core's rows (text and summary): this session's timer and
        // background commands, then the task sessions, whose branch comes
        // from the session list, then the automations.
        let timer = snapshot.wake.iter().map(|wake| TaskRow {
            target: TaskTarget::Timer(wake.rounds > 0),
            text: wake.told(),
            summary: String::new(),
        });
        let jobs = snapshot.job_rows.iter().map(|row| TaskRow {
            target: TaskTarget::Job {
                id: row.id.clone(),
                command: row.command.clone(),
                running: row.running,
            },
            text: row.text.clone(),
            summary: String::new(),
        });
        let sessions = snapshot.task_rows.iter().map(|row| TaskRow {
            target: TaskTarget::Session {
                id: row.session_id,
                branch: snapshot
                    .sessions
                    .iter()
                    .find(|meta| meta.id == row.session_id)
                    .and_then(|meta| meta.task_branch.clone())
                    .unwrap_or_default(),
            },
            text: row.text.clone(),
            summary: row.summary.clone(),
        });
        let automations = snapshot.automations.iter().map(|automation| TaskRow {
            target: TaskTarget::Automation(automation.name.clone()),
            text: automation_row(automation),
            summary: teumi_view::short(&teumi_view::sanitize_display(&automation.prompt), 100),
        });
        self.tasks = timer.chain(jobs).chain(sessions).chain(automations).collect();
        self.job_output = snapshot.job_output.clone();
        if let Some(id) = &self.agent_id {
            if let Some(row) = self.helper(id) {
                self.agent_row = Some(row);
            }
        }
        self.clamp();
    }

    /// The rows that match the sessions filter: a case-insensitive substring
    /// of the row text.
    fn visible(&self) -> Vec<&SessionRow> {
        let needle = self.filter.to_lowercase();
        self.all
            .iter()
            .filter(|row| needle.is_empty() || row.text.to_lowercase().contains(&needle))
            .collect()
    }

    /// The model rows that match the filter (the model name).
    fn visible_models(&self) -> Vec<&ModelRow> {
        let needle = self.filter.to_lowercase();
        // Setup step 2 lists the models of the provider that just became
        // usable (all of them while the catalog has none for it yet).
        let only = self.setup_model_provider().filter(|provider| {
            self.models.iter().any(|row| row.available && &row.provider == provider)
        });
        self.models
            .iter()
            .filter(|row| only.as_ref().is_none_or(|p| &row.provider == p))
            .filter(|row| model_matches(&row.model, &row.provider, &needle))
            // One row stands for the models of a provider without an account.
            .filter(|row| !self.whole || row.available || self.leads(row, &needle))
            .collect()
    }

    /// Whether an unavailable `row` is the first of its provider's.
    fn leads(&self, row: &ModelRow, needle: &str) -> bool {
        self.models
            .iter()
            .find(|other| {
                !other.available
                    && other.provider == row.provider
                    && model_matches(&other.model, &other.provider, needle)
            })
            .is_some_and(|first| first.model == row.model)
    }

    /// The provider whose models setup step 2 lists, while it shows.
    fn setup_model_provider(&self) -> Option<String> {
        let setup = self.setup.as_ref()?;
        (setup.step == SetupStep::Model && self.top() == Screen::Models)
            .then(|| setup.provider.clone())
            .flatten()
    }

    /// The setup heading lines for the screen on top (empty off setup).
    fn setup_lines(&self) -> Vec<String> {
        let Some(setup) = &self.setup else {
            return Vec::new();
        };
        match (setup.step, self.top()) {
            (SetupStep::Provider, Screen::Auth) => {
                let mut lines = vec![setup_step_line(1, None)];
                lines.extend(setup.reason.clone());
                lines.extend(setup_reuse_line(&setup.reusable));
                lines.push(SETUP_PROVIDER_HINT.to_string());
                lines
            }
            (SetupStep::Model, Screen::Models) => {
                vec![setup_step_line(2, setup.provider.as_deref()), SETUP_MODEL_HINT.to_string()]
            }
            _ => Vec::new(),
        }
    }

    /// The first-run setup in progress, if any.
    pub fn setup(&self) -> Option<&Setup> {
        self.setup.as_ref()
    }

    /// Setup moves from step 1 to step 2 once a provider is usable: the
    /// server stopped reporting "no provider" and a row is signed in. The
    /// credentials screen closes and the model picker opens on that
    /// provider. Returns the actions to send.
    fn advance_setup(&mut self, snapshot: &ViewModelSnapshot) -> Vec<UiAction> {
        let Some(setup) = &self.setup else {
            return Vec::new();
        };
        if setup.step != SetupStep::Provider || snapshot.provider_setup.is_some() {
            return Vec::new();
        }
        let Some(row) = self.auth.iter().find(|r| r.signed_in()) else {
            return Vec::new();
        };
        let provider = row.id.clone();
        if let Some(setup) = self.setup.as_mut() {
            setup.step = SetupStep::Model;
            setup.provider = Some(provider);
        }
        // The credentials screen (and its key entry) closes; the picker
        // opens on top of the chat.
        self.stack.clear();
        self.close_key();
        self.secret_key = None;
        self.apply(NavStep::Open(Screen::Models))
    }

    /// The task rows that match the filter (the row text).
    fn visible_tasks(&self) -> Vec<&TaskRow> {
        let needle = self.filter.to_lowercase();
        self.tasks
            .iter()
            .filter(|row| needle.is_empty() || row.text.to_lowercase().contains(&needle))
            .collect()
    }

    /// Whether an inline form is open on the tasks or diff screen.
    pub fn form_open(&self) -> bool {
        self.form.is_some() && matches!(self.top(), Screen::Tasks | Screen::Diff)
    }

    /// Whether the Tasks screen is on top.
    pub fn on_tasks(&self) -> bool {
        self.top() == Screen::Tasks
    }

    /// The task refresh timer. True at most once every [`TASK_REFRESH_EVERY`]
    /// while the Tasks screen is on top, and never on another screen. A true
    /// answer is the request: the host sends `refresh_task_statuses`, and this
    /// records the time and the batch it covers.
    pub fn task_refresh_due(&mut self, now: Instant) -> bool {
        if !self.on_tasks() {
            return false;
        }
        if let Some(last) = self.task_refresh_at {
            if now < last + TASK_REFRESH_EVERY {
                return false;
            }
        }
        self.task_refresh_at = Some(now);
        self.task_covered = (self.task_covered + TASK_STATUS_REFRESH_BATCH).min(self.tasks.len());
        true
    }

    /// The task Enter would attach (Tasks on top only).
    pub fn selected_task(&self) -> Option<Uuid> {
        if self.top() != Screen::Tasks {
            return None;
        }
        match &self.visible_tasks().get(self.selected)?.target {
            TaskTarget::Session { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// The background command of the selected row (Tasks on top only).
    pub fn selected_job(&self) -> Option<String> {
        if self.top() != Screen::Tasks {
            return None;
        }
        match &self.visible_tasks().get(self.selected)?.target {
            TaskTarget::Job { id, .. } => Some(id.clone()),
            _ => None,
        }
    }

    /// The output shown under the list: the selected command's, once it came.
    fn shown_job_output(&self) -> Vec<String> {
        let selected = self.selected_job();
        self.job_output
            .as_ref()
            .filter(|output| Some(&output.id) == selected.as_ref())
            .map(|output| output.lines.clone())
            .unwrap_or_default()
    }

    /// What the selected row of the tasks screen needs from the server: a
    /// task's status, a background command's output.
    fn status_for_selected(&self) -> Option<UiAction> {
        self.selected_task()
            .map(UiAction::TaskStatusOf)
            .or_else(|| self.selected_job().map(UiAction::JobOutput))
    }

    /// True on the screens with a filter line.
    fn filtering(&self) -> bool {
        matches!(
            self.top(),
            Screen::Sessions
                | Screen::Models
                | Screen::Portal
                | Screen::Tasks
                | Screen::Picker
                | Screen::CloudRepos
        )
    }

    /// The session Enter would attach (Sessions on top only).
    pub fn selected_session(&self) -> Option<Uuid> {
        if self.top() != Screen::Sessions {
            return None;
        }
        self.visible().get(self.selected).map(|row| row.id)
    }

    /// The model Enter would switch to (Models on top only).
    pub fn selected_model(&self) -> Option<String> {
        if self.top() != Screen::Models {
            return None;
        }
        self.visible_models()
            .get(self.selected)
            .filter(|row| row.available)
            .map(|row| row.model.clone())
    }

    /// Shift+S (terminal) and the save control (web) on the Models screen:
    /// save the highlighted row's model and provider as the server's default
    /// for future sessions. None when the row is unavailable or has no
    /// provider (the catalog has not arrived). The current session keeps its
    /// model either way.
    pub fn save_default_action(&self) -> Option<UiAction> {
        if self.top() != Screen::Models {
            return None;
        }
        self.visible_models()
            .get(self.selected)
            .filter(|row| row.available && !row.provider.is_empty())
            .map(|row| UiAction::SaveDefaultModel {
                model: row.model.clone(),
                provider: row.provider.clone(),
            })
    }

    /// The action Enter would send for the selected settings row.
    pub fn enter_setting(&self) -> Option<UiAction> {
        if self.top() != Screen::Settings {
            return None;
        }
        self.settings.get(self.selected).and_then(|row| row.action.clone())
    }

    fn helper(&self, id: &str) -> Option<AgentRowView> {
        self.helpers.iter().map(|row| &row.agent).find(|a| a.id == id).cloned()
    }

    /// Whether a helper works, in this turn or on its own after one.
    pub fn helpers_at_work(&self) -> bool {
        self.helpers.iter().any(|row| row.agent.running)
    }

    /// The overview's selection follows the helper, not the row.
    fn choose_helper(&mut self) {
        if self.top() == Screen::Helpers {
            let chosen = |row: &HelperRow| Some(&row.agent.id) == self.helper_at.as_ref();
            self.selected = self.helpers.iter().position(chosen).unwrap_or(self.selected);
        }
    }

    /// The helper Enter opens and `k` stops: the one whose page is open, or
    /// the one chosen on the overview.
    fn chosen_helper(&self) -> Option<&AgentRowView> {
        match self.top() {
            Screen::Agent => self.agent_row.as_ref(),
            Screen::Helpers => self.helpers.get(self.selected).map(|row| &row.agent),
            _ => None,
        }
    }

    /// The sub-agent whose page is open.
    pub fn open_helper(&self) -> Option<String> {
        self.agent_id.clone().filter(|_| self.top() == Screen::Agent)
    }

    /// The agent to look at first: one that works, else the newest.
    pub fn first_agent(&self) -> Option<String> {
        let first = self.helpers.iter().find(|row| row.agent.running).or(self.helpers.first());
        first.map(|row| row.agent.id.clone())
    }

    /// The agent Ctrl+A goes to from where the user is: [`Nav::first_agent`]
    /// on Chat (the overview opens on it), and on the agent screen the agent
    /// after the open one (wrapping). None when there is no other agent.
    pub fn next_agent(&self) -> Option<String> {
        if self.top() != Screen::Agent {
            return self.first_agent();
        }
        self.agent_beside(1)
    }

    fn agent_beside(&self, by: isize) -> Option<String> {
        let all = &self.helpers;
        let open = self.agent_id.as_ref()?;
        let at = all.iter().position(|row| &row.agent.id == open)?;
        let next = &all[(at as isize + by).rem_euclid(all.len() as isize) as usize].agent;
        (&next.id != open).then(|| next.id.clone())
    }

    /// The open agent's session, when it is time to read what it did (again).
    /// A true answer is the request, as with [`Nav::task_refresh_due`].
    pub fn helper_due(&mut self, now: Instant) -> Option<Uuid> {
        let row = self.agent_row.as_ref().filter(|_| self.top() == Screen::Agent)?;
        let session = row.session_id.as_deref().and_then(|id| Uuid::parse_str(id).ok())?;
        let mut last = self.helper_read.take().filter(|read| read.session == session);
        let (text, running) = (row.text.clone(), row.running);
        let due = match &mut last {
            None => true,
            Some(read) => {
                if read.text != text {
                    read.text.clone_from(&text);
                    read.changed = now;
                }
                // The last events may come right after the row's last change.
                now >= read.at + HELPER_READ_EVERY
                    && (running || now < read.changed + 4 * HELPER_READ_EVERY)
            }
        };
        let fresh = HelperRead { session, text, changed: now, at: now };
        let mut read = last.unwrap_or(fresh);
        if due {
            read.at = now;
        }
        self.helper_read = Some(read);
        due.then_some(session)
    }

    /// Whether the open agent still takes a steer or a kill.
    pub fn agent_live(&self) -> bool {
        self.top() == Screen::Agent && self.agent_row.as_ref().is_some_and(|r| r.running)
    }

    /// The open agent's own session, once it has ended and the core named
    /// it. A running agent's session is still being written, so it stays
    /// closed until the agent ends.
    pub fn agent_transcript(&self) -> Option<Uuid> {
        if self.top() != Screen::Agent {
            return None;
        }
        let row = self.agent_row.as_ref().filter(|r| !r.running)?;
        row.session_id.as_deref().and_then(|id| Uuid::parse_str(id).ok())
    }

    /// Whether a confirmation waits for y or n.
    pub fn confirming(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the composer's command suggestions show (Chat, not hidden).
    pub fn suggestions_shown(&self) -> bool {
        self.top() == Screen::Chat && !self.slash_hidden
    }

    /// The command names the composer's text suggests now. The host sets
    /// this before every key, and the selection stays inside it.
    pub fn set_slash(&mut self, items: Vec<String>) {
        self.slash_items = items;
        self.slash_sel = self.slash_sel.min(self.slash_items.len().saturating_sub(1));
    }

    /// A typed character or a deletion changes the text: the suggestions
    /// show again with the first one selected. Returns true when that
    /// changed the state.
    pub fn reopen(&mut self) -> bool {
        let changed = self.slash_hidden || self.slash_sel != 0;
        self.slash_hidden = false;
        self.slash_sel = 0;
        changed
    }

    /// The first-run check, once per process: the first snapshot that
    /// carries provider rows (the driver requests them on connect). When
    /// nothing is signed in and Chat is showing, the credentials screen
    /// opens once. Returns the core calls to send.
    /// Moves to the `/auth <provider>` row once it is listed, and starts key
    /// entry or sign-in for it. None while the rows have not arrived. An id
    /// the list does not have is dropped (the screen stays on the list).
    fn resolve_auth_target(&mut self) -> Option<Vec<UiAction>> {
        let provider = self.auth_target.clone()?;
        if self.auth.is_empty() {
            return None;
        }
        self.auth_target = None;
        let index = self.auth.iter().position(|row| row.id == provider)?;
        self.selected = index;
        Some(self.apply(NavStep::Activate))
    }

    pub fn first_run(&mut self, snapshot: &ViewModelSnapshot) -> Vec<UiAction> {
        // `/auth <provider>` waits for the provider's row to arrive.
        if let Some(actions) = self.resolve_auth_target() {
            return actions;
        }
        // Step 1 -> 2 of an open setup (a key saved, a sign-in finished).
        let advanced = self.advance_setup(snapshot);
        if !advanced.is_empty() {
            return advanced;
        }
        // The session's provider comes with its snapshot, which can arrive
        // after the provider rows: wait for it, or a mock session would be
        // judged as having no provider at all. A server that reports its
        // no-provider setup state has no session provider to wait for: its
        // sessions start with none, so waiting would never open setup.
        let waiting_for_provider =
            snapshot.provider.is_empty() && snapshot.provider_setup.is_none();
        if self.first_run_done || snapshot.providers.is_empty() || waiting_for_provider {
            return Vec::new();
        }
        self.first_run_done = true;
        // The server says it has no usable provider: setup opens whatever
        // the rows read.
        let server_none = snapshot.provider_setup.is_some();
        let none = server_none || snapshot.providers.iter().all(|p| !auth_is_signed_in(&p.status));
        // The session's own provider decides too: a provider with no
        // credentials row (the mock, a local one) needs no sign-in, so the
        // screen must not cover a session that already runs on it.
        let active_needs_no_sign_in = !snapshot.provider.is_empty()
            && !snapshot.providers.iter().any(|p| p.id == snapshot.provider);
        // Only on a blank session: a session with history or a run in
        // progress (a share link, a resumed session, a local provider that
        // needs no sign-in) must not be covered by the credentials screen.
        let blank = snapshot.history.is_empty() && !snapshot.running;
        if none && blank && (server_none || !active_needs_no_sign_in) && self.top() == Screen::Chat
        {
            self.setup = Some(Setup {
                step: SetupStep::Provider,
                reason: snapshot.provider_setup.as_ref().map(|s| s.reason.clone()),
                provider: snapshot.provider_setup.as_ref().map(|s| s.provider.clone()),
                reusable: snapshot
                    .provider_setup
                    .as_ref()
                    .map(|s| s.reusable.clone())
                    .unwrap_or_default(),
            });
            self.apply(NavStep::Open(Screen::Auth))
        } else {
            Vec::new()
        }
    }

    fn list_len(&self) -> usize {
        match self.top() {
            Screen::Chat | Screen::Help | Screen::Agent | Screen::SignIn => 0,
            Screen::Auth => self.auth.len(),
            Screen::Portal => self.visible_portal().len(),
            Screen::Sessions => self.visible().len(),
            Screen::Models => self.visible_models().len(),
            Screen::Settings => self.settings.len(),
            Screen::Tasks => self.visible_tasks().len(),
            Screen::Diff => self.diff.len(),
            Screen::Picker => self.visible_picker().len(),
            Screen::Helpers => self.helpers.len(),
            Screen::Cloud => 0,
            Screen::CloudRepos => self.cloud.repos.len(),
        }
    }

    fn clamp(&mut self) {
        self.selected = self.selected.min(self.list_len().saturating_sub(1));
        self.first = self.window_first();
    }

    fn push(&mut self, screen: Screen) {
        self.stack.push(screen);
        self.filter.clear();
        self.selected = 0;
        self.pending = None;
        self.form = None;
        self.form_error = None;
    }

    fn leave_to_chat(&mut self) {
        self.setup = None;
        self.stack.clear();
        self.diff.close();
        self.picker = None;
        self.filter.clear();
        self.selected = 0;
        self.pending = None;
        self.agent_id = None;
        self.agent_row = None;
        self.close_key();
        self.secret_key = None;
        self.form = None;
        self.form_error = None;
    }

    /// Submits the open form: the automation (checked here against the
    /// shared interval floor; the server stays the authority) or the task.
    /// A refused form stays open with its message.
    fn submit_form(&mut self) -> Vec<UiAction> {
        let Some(form) = self.form.clone() else {
            return Vec::new();
        };
        match form.kind {
            FormKind::Automation => {
                let name = form.values[0].trim().to_string();
                let prompt = form.values[1].trim().to_string();
                let interval = form.values[2].trim().to_string();
                if name.is_empty() || prompt.is_empty() || interval.is_empty() {
                    self.form_error = Some(AUTOMATION_FIELDS_NEEDED.to_string());
                    return Vec::new();
                }
                if let Some(error) = automation_interval_error(&interval) {
                    self.form_error = Some(error);
                    return Vec::new();
                }
                let Ok(interval_minutes) = interval.parse::<u32>() else {
                    return Vec::new();
                };
                self.form = None;
                self.form_error = None;
                vec![
                    UiAction::AddAutomation { name, prompt, interval_minutes },
                    UiAction::ListAutomations,
                ]
            }
            FormKind::Task => {
                let title = form.values[0].trim().to_string();
                if title.is_empty() {
                    self.form_error = Some(TASK_TITLE_NEEDED.to_string());
                    return Vec::new();
                }
                self.leave_to_chat();
                vec![UiAction::CreateTask(title)]
            }
            FormKind::DiffNote => {
                self.form = None;
                self.diff.set_note(self.selected, &form.values[0]);
                Vec::new()
            }
        }
    }

    fn complete(&mut self, name: &str) {
        self.completion = (self.completion.0 + 1, slash::complete_text(name));
    }

    /// Replaces the composer text (recall, or an empty composer after a
    /// queue). The view applies it once per call.
    pub fn set_text(&mut self, text: &str) {
        self.completion = (self.completion.0 + 1, text.to_string());
    }

    /// `/model <text>` against the catalog: one match switches, several open
    /// the picker filtered to them, none goes to the server as typed (a local
    /// provider's model).
    fn switch_model(&mut self, text: String) -> Vec<UiAction> {
        let rows = self
            .models
            .iter()
            .map(|row| (row.model.as_str(), row.provider.as_str(), row.available));
        match find_model(rows, &text) {
            ModelMatch::One(model) => vec![UiAction::SelectModel(model)],
            // It may be a model that came out yesterday, or a slip of the pen.
            ModelMatch::Unknown => {
                let note = format!(
                    "{} is on no list here, so it is asked for by that name; /model alone shows the list",
                    text.chars().take(60).collect::<String>()
                );
                vec![UiAction::SelectModel(text), UiAction::Notice(note)]
            }
            ModelMatch::Many => {
                let actions = self.apply(NavStep::Open(Screen::Models));
                self.filter = text;
                self.selected = 0;
                actions
            }
        }
    }

    /// The switch that waited for the catalog, once it has arrived.
    pub fn switch_when_listed(&mut self) -> Vec<UiAction> {
        match self.switch_to.take_if(|_| self.catalog) {
            Some(text) => self.switch_model(text),
            None => Vec::new(),
        }
    }

    /// Performs one step and returns the core calls it implies. The host
    /// sends those and then sends the view its new [`NavView`]. A row index
    /// in the step is an index into the rows the view shows.
    pub fn apply(&mut self, step: NavStep) -> Vec<UiAction> {
        let step = self.list_step(step);
        let actions = self.step(step);
        // The window follows wherever the step left the selection.
        self.first = self.window_first();
        if self.top() == Screen::Helpers {
            self.helper_at = self.chosen_helper().map(|a| a.id.clone());
        }
        actions
    }

    /// [`Nav::apply`] with list indices (not window rows) in the step.
    fn step(&mut self, step: NavStep) -> Vec<UiAction> {
        match step {
            NavStep::Open(screen) => {
                // These two open on a helper, by steps of their own.
                let helpers = matches!(screen, Screen::Agent | Screen::Helpers);
                if self.top() == screen || screen == Screen::Chat || helpers {
                    return Vec::new();
                }
                // The Cloud screens need the bridge's accounts (and, for a
                // run, one account): without them they do not open.
                if screen == Screen::Cloud && !self.cloud.available {
                    return Vec::new();
                }
                if screen == Screen::CloudRepos && self.cloud.accounts.is_empty() {
                    return Vec::new();
                }
                self.push(screen);
                match screen {
                    Screen::Sessions => return vec![UiAction::ListSessions],
                    Screen::Models => {
                        // Preselect the current model (the first row when none).
                        self.selected =
                            self.visible_models().iter().position(|r| r.current).unwrap_or(0);
                        return vec![UiAction::ListModels];
                    }
                    Screen::Settings if self.share_active() => return vec![UiAction::ListInvites],
                    Screen::Help => self.help_scroll = 0,
                    // The accounts and runs; the host fetches the repos itself.
                    Screen::Cloud => {
                        self.cloud.adding = false;
                        return vec![UiAction::CloudRefresh];
                    }
                    Screen::CloudRepos => {
                        self.cloud.repos.clear();
                        self.cloud.next_page = None;
                    }
                    Screen::Auth => return vec![UiAction::ListAuth],
                    // The list and, when a row is selected, its status.
                    Screen::Tasks => {
                        let mut actions = vec![
                            UiAction::ListSessions,
                            UiAction::ListAutomations,
                            UiAction::RefreshTaskStatuses,
                        ];
                        actions.extend(self.status_for_selected());
                        self.task_refresh_at = Some(Instant::now());
                        self.task_covered = TASK_STATUS_REFRESH_BATCH.min(self.tasks.len());
                        return actions;
                    }
                    _ => {}
                }
            }
            NavStep::OpenHelpers if self.top() == Screen::Chat => {
                self.helper_at = self.first_agent();
                self.push(Screen::Helpers);
                self.choose_helper();
            }
            NavStep::OpenHelper if self.top() == Screen::Helpers => {
                if let Some(id) = self.chosen_helper().map(|a| a.id.clone()) {
                    return self.apply(NavStep::OpenAgent(id));
                }
            }
            NavStep::HelperStep(by) => {
                if let Some(id) = self.agent_beside(by) {
                    return self.apply(NavStep::OpenAgent(id));
                }
            }
            NavStep::OpenAgent(id) => match self.top() {
                Screen::Chat | Screen::Helpers => {
                    self.agent_row = self.helper(&id);
                    self.agent_id = Some(id);
                    self.push(Screen::Agent);
                }
                // Another agent from the agent screen replaces the open one
                // (Ctrl+A again): the stack stays one screen deep.
                Screen::Agent => {
                    if let Some(row) = self.helper(&id) {
                        self.agent_row = Some(row);
                        self.agent_id = Some(id);
                        self.pending = None;
                    }
                }
                _ => {}
            },
            NavStep::OpenDiff(what) => {
                if self.top() != Screen::Diff {
                    self.push(Screen::Diff);
                }
                self.selected = 0;
                self.diff.open();
                return vec![UiAction::Diff(what)];
            }
            NavStep::OpenPage(page) => {
                if self.top() != Screen::Diff {
                    self.push(Screen::Diff);
                }
                self.selected = 0;
                self.diff.open_page();
                return vec![UiAction::Page(page)];
            }
            NavStep::Rule(words) => {
                self.apply(NavStep::OpenPicker(PickerKind::RuleDraft));
                self.rule_draft = None;
                self.last_error = None;
                self.rule_words = words.clone();
                return vec![UiAction::DraftRule(words)];
            }
            NavStep::Feedback(text) => {
                self.apply(NavStep::OpenPicker(PickerKind::Feedback));
                self.feedback = None;
                self.last_error = None;
                return vec![UiAction::Feedback(text)];
            }
            NavStep::DiffSelect(row) if self.top() == Screen::Diff && self.form.is_none() => {
                self.selected = row.min(self.list_len().saturating_sub(1));
            }
            NavStep::DiffFile(delta) if self.top() == Screen::Diff => {
                self.selected = self.diff.file_from(self.selected, delta);
                self.diff.reveal();
            }
            NavStep::DiffDelete if self.top() == Screen::Diff => {
                self.diff.set_note(self.selected, "");
            }
            NavStep::DiffSend if self.top() == Screen::Diff => {
                if let Some(message) = self.diff.message() {
                    self.leave_to_chat();
                    return vec![UiAction::Send(message)];
                }
            }
            NavStep::DiffLeave if self.top() == Screen::Diff => {
                self.diff.close();
                return self.apply(NavStep::Back);
            }
            NavStep::Back if self.top() == Screen::Diff && self.diff.has_notes() => {
                self.pending = Some(Pending {
                    text: self.diff.drop_question(),
                    actions: vec![UiAction::Nav(NavStep::DiffLeave)],
                });
            }
            NavStep::Back => {
                if self.top() == Screen::Agent {
                    // The overview goes on at the one that was open last.
                    self.helper_at = self.agent_id.take();
                    self.agent_row = None;
                    self.helper_read = None;
                }
                self.close_key();
                self.auth_open = false;
                self.secret_key = None;
                self.form = None;
                self.form_error = None;
                if self.top() == Screen::Picker {
                    self.picker = None;
                }
                self.stack.pop();
                // Backing out of the last setup screen ends setup: the
                // chat shows (and a submit says why there is no provider).
                if self.stack.is_empty() {
                    self.setup = None;
                }
                self.filter.clear();
                self.selected = 0;
                self.pending = None;
                self.choose_helper();
            }
            NavStep::ClearFilter if self.filtering() => {
                self.filter.clear();
                self.selected = 0;
            }
            NavStep::Filter(c) if self.filtering() => {
                self.filter.push(c);
                self.selected = 0;
                return self.status_for_selected().into_iter().collect();
            }
            NavStep::FilterBack if self.filtering() => {
                self.filter.pop();
                self.selected = 0;
                return self.status_for_selected().into_iter().collect();
            }
            NavStep::Move(delta) => {
                let last = self.list_len().saturating_sub(1) as isize;
                self.selected = (self.selected as isize + delta).clamp(0, last) as usize;
                let mut actions: Vec<UiAction> = self.status_for_selected().into_iter().collect();
                if self.top() == Screen::Diff {
                    self.diff.reveal();
                }
                // Past the rows the refreshes covered so far: ask for the next batch.
                if self.top() == Screen::Tasks && self.selected >= self.task_covered {
                    actions.push(UiAction::RefreshTaskStatuses);
                    self.task_covered =
                        (self.task_covered + TASK_STATUS_REFRESH_BATCH).min(self.tasks.len());
                }
                return actions;
            }
            NavStep::OpenForm(kind) => {
                let fits = matches!(
                    (kind, self.top()),
                    (FormKind::Automation | FormKind::Task, Screen::Tasks)
                        | (FormKind::DiffNote, Screen::Diff)
                ) && (kind != FormKind::DiffNote || self.diff.takes_notes());
                if fits {
                    let mut form = Form::new(kind);
                    if kind == FormKind::DiffNote {
                        form.values[0] = self.diff.note(self.selected).to_string();
                    }
                    self.form = Some(form);
                    self.form_error = None;
                }
            }
            NavStep::FormChar(c) => {
                if let Some(form) = self.form.as_mut() {
                    form.values[form.active].push(c);
                    self.form_error = None;
                }
            }
            NavStep::FormBack => {
                if let Some(form) = self.form.as_mut() {
                    form.values[form.active].pop();
                    self.form_error = None;
                }
            }
            NavStep::FormNext => {
                if let Some(form) = self.form.as_mut() {
                    form.active = (form.active + 1).min(form.values.len() - 1);
                }
            }
            NavStep::FormEnter => {
                let last = self.form.as_ref().map(|f| f.active + 1 >= f.values.len());
                return match last {
                    Some(false) => self.step(NavStep::FormNext),
                    Some(true) => self.submit_form(),
                    None => Vec::new(),
                };
            }
            NavStep::FormSubmit => return self.submit_form(),
            NavStep::FormCancel => {
                self.form = None;
                self.form_error = None;
            }
            NavStep::AskMerge(index) if self.top() == Screen::Tasks => {
                let target = self.visible_tasks().get(index).map(|r| r.target.clone());
                if let Some(TaskTarget::Session { id, branch }) = target {
                    self.selected = index;
                    self.pending = Some(Pending {
                        text: merge_confirm_text(&branch),
                        actions: vec![UiAction::MergeTask(id), UiAction::ListSessions],
                    });
                }
            }
            NavStep::AskStop(index) if self.top() == Screen::Tasks => {
                let target = self.visible_tasks().get(index).map(|r| r.target.clone());
                let (text, actions) = match target {
                    Some(TaskTarget::Job { id, command, running: true }) => {
                        (stop_job_confirm_text(&command), vec![UiAction::StopJob(id)])
                    }
                    Some(TaskTarget::Timer(looped)) => (
                        stop_wake_confirm_text(looped),
                        vec![UiAction::Timer(looped, "off".into())],
                    ),
                    Some(TaskTarget::Automation(name)) => (
                        delete_confirm_text(&name),
                        vec![UiAction::RemoveAutomation(name), UiAction::ListAutomations],
                    ),
                    _ => return Vec::new(),
                };
                self.selected = index;
                self.pending = Some(Pending { text, actions });
            }
            NavStep::ShowTask(index) if self.top() == Screen::Tasks => {
                self.selected = index;
                return self.status_for_selected().into_iter().collect();
            }
            NavStep::ShowTimer(looped) => {
                return match self.timer {
                    // Its row is the first.
                    true => self.apply(NavStep::Open(Screen::Tasks)),
                    false => vec![UiAction::Timer(looped, String::new())],
                };
            }
            NavStep::CloudEsc => {
                if self.cloud.adding {
                    self.cloud.adding = false;
                } else if self.top() == Screen::Cloud {
                    self.stack.pop();
                    self.filter.clear();
                    self.selected = 0;
                }
            }
            NavStep::CloudAddOpen if self.top() == Screen::Cloud => self.cloud.adding = true,
            NavStep::CloudAddDone => self.cloud.adding = false,
            NavStep::CloudPickAccount if self.top() == Screen::Cloud => {
                let count = self.cloud.accounts.len();
                if count > 0 {
                    self.cloud.account = (self.cloud.account + 1) % count;
                }
            }
            NavStep::AskAccountRemove(index) if self.top() == Screen::Cloud => {
                if let Some(row) = self.cloud.accounts.get(index).cloned() {
                    self.pending = Some(Pending {
                        text: cloud_account_remove_text(&row.login),
                        actions: vec![UiAction::RemoveAccount(row.id), UiAction::CloudRefresh],
                    });
                }
            }
            NavStep::PickRepo(index) if self.top() == Screen::CloudRepos => {
                if let Some(row) = self.cloud.repos.get(index).cloned() {
                    self.cloud.branch = row.default_branch.clone();
                    self.cloud.repo = Some(row);
                    self.stack.pop();
                    self.filter.clear();
                    self.selected = 0;
                }
            }
            NavStep::CloudOpenRun(index) if self.top() == Screen::Cloud => {
                let url =
                    self.cloud.runs.get(index).and_then(|r| cloud::open_target(&r.session_url));
                if let Some(url) = url {
                    return vec![UiAction::OpenUrl(url)];
                }
            }
            NavStep::SetBranch(text) => self.cloud.branch = text,
            NavStep::OpenPortal(index) if self.top() == Screen::Portal => {
                if let Some(url) =
                    self.visible_portal().get(index).and_then(|l| portal::open_target(l))
                {
                    return vec![UiAction::OpenUrl(url)];
                }
            }
            NavStep::Attach(id) => {
                self.leave_to_chat();
                return vec![UiAction::Attach(id)];
            }
            NavStep::NewSession => {
                self.leave_to_chat();
                return vec![UiAction::NewSession];
            }
            NavStep::PickModel(model) => {
                // In setup the pick is also saved as the default for new
                // sessions (the second step's whole point), on the model's
                // own provider.
                let save = self
                    .setup
                    .as_ref()
                    .filter(|s| s.step == SetupStep::Model)
                    .and_then(|_| self.models.iter().find(|r| r.model == model))
                    .filter(|row| !row.provider.is_empty())
                    .map(|row| UiAction::SaveDefaultModel {
                        model: row.model.clone(),
                        provider: row.provider.clone(),
                    });
                self.leave_to_chat();
                let mut actions = vec![UiAction::SelectModel(model)];
                actions.extend(save);
                return actions;
            }
            // The names come from the server's catalog, asked for when first
            // needed; `switch_when_listed` goes on once it is here.
            NavStep::SwitchModel(text) if !self.catalog => {
                self.switch_to = Some(text);
                return vec![UiAction::ListModels];
            }
            NavStep::SwitchModel(text) => return self.switch_model(text),
            NavStep::TogglePin(index) if self.top() == Screen::Sessions => {
                if let Some(row) = self.visible().get(index) {
                    return vec![UiAction::PinSession(row.id, !row.pinned)];
                }
            }
            NavStep::AskDelete(index) if self.top() == Screen::Sessions => {
                if let Some(row) = self.visible().get(index).map(|r| (*r).clone()) {
                    self.selected = index;
                    self.pending = Some(Pending {
                        text: delete_confirm_text(&row.title),
                        actions: vec![UiAction::DeleteSession(row.id), UiAction::ListSessions],
                    });
                }
            }
            NavStep::AskKill => {
                if let Some(row) = self.chosen_helper().filter(|row| row.running).cloned() {
                    self.pending = Some(Pending {
                        text: kill_confirm_text(&row.label),
                        actions: vec![UiAction::KillAgent(row.id)],
                    });
                }
            }
            NavStep::AskAuthRemove(index) if self.top() == Screen::Auth => {
                if let Some(row) = self.auth.get(index).filter(|r| r.signed_in()).cloned() {
                    self.selected = index;
                    self.pending = Some(match &row.account {
                        Some(account) => {
                            let (kind, number) = (account.kind, account.number);
                            let label = account.label.clone();
                            let change = AccountChange::Remove { kind, number, label };
                            Pending {
                                text: account_remove_confirm_text(account),
                                actions: vec![UiAction::AuthAccount(row.id, change)],
                            }
                        }
                        None => {
                            // It takes the sign-ins and the keys alike.
                            let of = || self.auth.iter().filter(|r| r.id == row.id);
                            let count: usize = of().map(|r| r.accounts.len()).sum();
                            Pending {
                                text: match of().any(|r| r.account.is_some()) {
                                    true => credentials_remove_confirm_text(&row.label, count),
                                    false => credential_remove_confirm_text(&row.label),
                                },
                                actions: vec![UiAction::AuthRemove(row.id)],
                            }
                        }
                    });
                }
            }
            NavStep::Activate if self.top() == Screen::Auth && self.auth_key.is_none() => {
                if let Some(row) = self.auth.get(self.selected).cloned() {
                    if let Some(account) = &row.account {
                        if account.expired && account.kind == AccountKind::SignIn {
                            return self.start_sign_in(row.id, true);
                        }
                        return self.use_first(&row);
                    }
                    if row.oauth_capable {
                        return self.start_sign_in(row.id, false);
                    }
                    self.auth_key = Some(row.id);
                }
            }
            NavStep::AuthAgain if self.top() == Screen::Auth => {
                if let Some(progress) = self.auth_progress.clone() {
                    return self.start_sign_in(progress.provider, self.auth_backup);
                }
            }
            NavStep::AuthByKey(provider) if self.top() == Screen::Auth => {
                self.auth_open = false;
                self.auth_key = Some(provider);
            }
            NavStep::AuthHide => self.auth_open = false,
            NavStep::AuthFor(provider) => {
                self.auth_target = Some(provider);
                let mut actions = self.step(NavStep::Open(Screen::Auth));
                if let Some(resolved) = self.resolve_auth_target() {
                    actions.extend(resolved);
                }
                return actions;
            }
            NavStep::OpenToolList(allow) => {
                let label = if allow { SETTING_ALLOW_LABEL } else { SETTING_DENY_LABEL };
                let actions = self.step(NavStep::Open(Screen::Settings));
                if let Some(index) = self.settings.iter().position(|row| row.label == label) {
                    self.selected = index;
                }
                return actions;
            }
            NavStep::OpenSecrets(name) => {
                let mut actions = Vec::new();
                if self.top() != Screen::Settings {
                    actions = self.apply(NavStep::Open(Screen::Settings));
                }
                let row = self
                    .settings
                    .iter()
                    .position(|row| {
                        row.label == SETTING_SECRETS_LABEL && name.as_ref() == Some(&row.value)
                    })
                    .or_else(|| {
                        self.settings.iter().position(|row| row.label == SETTING_SECRETS_LABEL)
                    });
                if let Some(index) = row {
                    self.selected = index;
                }
                self.secret_key = name;
                return actions;
            }
            NavStep::ActivateRow(index) if self.top() == Screen::Auth => {
                self.selected = index.min(self.auth.len().saturating_sub(1));
                return self.step(NavStep::Activate);
            }
            NavStep::KeyRow(index) if self.top() == Screen::Auth && self.auth_key.is_none() => {
                self.selected = index.min(self.auth.len().saturating_sub(1));
                if let Some(row) = self.auth.get(self.selected) {
                    self.auth_key = Some(row.id.clone());
                }
            }
            NavStep::SignInRow(index) if self.top() == Screen::Auth && self.auth_key.is_none() => {
                self.selected = index.min(self.auth.len().saturating_sub(1));
                if let Some(row) = self.auth.get(self.selected).filter(|r| r.oauth_capable) {
                    return vec![UiAction::AuthStart(row.id.clone())];
                }
            }
            NavStep::FirstRow(index) if self.top() == Screen::Auth && self.auth_key.is_none() => {
                self.selected = index.min(self.auth.len().saturating_sub(1));
                if let Some(row) = self.auth.get(self.selected).cloned() {
                    return self.use_first(&row);
                }
            }
            NavStep::BackupRow(index, asked)
                if self.top() == Screen::Auth && self.auth_key.is_none() =>
            {
                let index = index.min(self.auth.len().saturating_sub(1));
                let Some(row) = self.auth.get(index).cloned() else {
                    return Vec::new();
                };
                match row.backup(asked) {
                    Some(AccountKind::SignIn) => {
                        self.selected = index;
                        return self.start_sign_in(row.id, true);
                    }
                    Some(AccountKind::Key) => {
                        self.selected = index;
                        self.auth_key = Some(row.id);
                        self.auth_key_backup = true;
                    }
                    None => {}
                }
            }
            NavStep::ReuseRow(index) if self.top() == Screen::Auth && self.auth_key.is_none() => {
                self.selected = index.min(self.auth.len().saturating_sub(1));
                if let Some(row) = self.auth.get(self.selected).filter(|r| r.reuse.is_some()) {
                    return vec![UiAction::AuthReuse(row.id.clone())];
                }
            }
            NavStep::AuthCancelKey | NavStep::AuthKeyDone => {
                self.close_key();
                self.secret_key = None;
            }
            NavStep::OpenPicker(kind) => {
                self.push(Screen::Picker);
                self.picker = Some(kind);
                let now = self.picker_now();
                self.selected = picker_rows(kind, &now).iter().position(|r| r.current).unwrap_or(0);
                match kind {
                    PickerKind::Agent | PickerKind::Style => return vec![UiAction::ListPersonas],
                    PickerKind::Skills => {
                        // Every skill the model sees is marked: start at the top.
                        self.selected = 0;
                        return vec![UiAction::ListSkills];
                    }
                    PickerKind::Rules => {
                        self.selected = 0;
                        return vec![UiAction::ListRules];
                    }
                    PickerKind::Sync => {
                        self.selected = 0;
                        return vec![UiAction::ListSync];
                    }
                    PickerKind::Rewind => {
                        // The rows of an earlier look are not shown.
                        self.rewinds.clear();
                        self.rewind_note.clear();
                        return vec![UiAction::ListRewinds];
                    }
                    _ => {}
                }
            }
            NavStep::PickRow(index) if self.top() == Screen::Picker => {
                let rows = self.visible_picker();
                let picked = rows.get(index).filter(|r| r.enabled).map(|r| r.action.clone());
                if let (Some(Some(action)), Some(PickerKind::Skills | PickerKind::Sync)) =
                    (&picked, self.picker)
                {
                    // The list stays open: the server's answer turns the row.
                    self.selected = index;
                    return vec![action.clone()];
                }
                if let Some(action) = picked {
                    // The picker closes first: the screen beneath it (Chat or
                    // Settings) is on top when the choice takes effect.
                    self.stack.pop();
                    self.picker = None;
                    self.filter.clear();
                    self.selected = 0;
                    return match action {
                        Some(UiAction::Nav(step)) => self.step(step),
                        Some(other) => vec![other],
                        // The row that picks nothing.
                        None => Vec::new(),
                    };
                }
            }
            NavStep::SetTheme(choice) => self.change_theme(choice, true),
            NavStep::AskSettingRemove(index) if self.top() == Screen::Settings => {
                let found = self
                    .settings
                    .get(index)
                    .and_then(|row| row.remove.clone().map(|action| (row.line(), action)));
                if let Some((line, action)) = found {
                    self.selected = index;
                    self.pending =
                        Some(Pending { text: remove_confirm_text(&line), actions: vec![action] });
                }
            }
            NavStep::HelpCycle(delta) if self.top() == Screen::Help => {
                self.help_tab = self.help_tab.step(delta);
                self.help_scroll = 0;
            }
            NavStep::HelpTo(tab) if self.top() == Screen::Help => {
                self.help_tab = tab;
                self.help_scroll = 0;
            }
            NavStep::HelpScroll(delta) if self.top() == Screen::Help => {
                let next = self.help_scroll as isize + delta;
                self.help_scroll = next.clamp(0, self.help_max_scroll() as isize) as usize;
            }
            NavStep::HelpEdge(top) if self.top() == Screen::Help => {
                self.help_scroll = if top { 0 } else { self.help_max_scroll() };
            }
            NavStep::Confirm => {
                return self.pending.take().map(|p| p.actions).unwrap_or_default();
            }
            NavStep::Cancel => self.pending = None,
            NavStep::SlashMove(delta) => {
                let len = self.slash_items.len() as isize;
                if len > 0 {
                    self.slash_sel = (self.slash_sel as isize + delta).rem_euclid(len) as usize;
                }
            }
            NavStep::SlashHide => self.slash_hidden = true,
            NavStep::CompleteSelected => {
                if let Some(name) = self.slash_items.get(self.slash_sel).cloned() {
                    self.complete(&name);
                }
            }
            NavStep::RunSelected => {
                let name = self.slash_items.get(self.slash_sel).cloned();
                match name {
                    Some(name) if slash::needs_words(&name) => self.complete(&name),
                    Some(name) => {
                        let line = format!("/{name}");
                        self.set_text("");
                        crate::chat::record_sent(&line);
                        return vec![crate::chat::submit_action(&line)];
                    }
                    None => {}
                }
            }
            NavStep::Complete(name) => self.complete(&name),
            _ => {}
        }
        Vec::new()
    }

    /// The picker rows that match the filter (the label), as the view shows
    /// them. Empty when no picker is open.
    fn visible_picker(&self) -> Vec<PickerRow> {
        let Some(kind) = self.picker else {
            return Vec::new();
        };
        let needle = self.filter.to_lowercase();
        // By its own word (`yolo`) or by what the row says.
        let fits = |row: &PickerRow| {
            let (name, about) = choice(picker_title(kind), &row.label);
            [&row.label, &name, &about].iter().any(|text| text.to_lowercase().contains(&needle))
        };
        picker_rows(kind, &self.picker_now())
            .into_iter()
            .filter(|row| needle.is_empty() || fits(row))
            .collect()
    }

    /// The line above a picker's rows: what `/skills` costs, and that a long
    /// list goes on past the rows on screen.
    fn picker_note(&self, rows: usize) -> String {
        let mut parts = Vec::new();
        let feedback;
        let note = match self.picker {
            Some(PickerKind::Skills) => &self.skills_note,
            Some(PickerKind::Sync) => &self.sync_note,
            Some(PickerKind::Rules) => match self.house_rules.as_deref() {
                None => RULES_LOOKING,
                Some([]) => RULES_NONE,
                Some(_) => RULES_NOTE,
            },
            Some(PickerKind::RuleWhat { at }) => {
                feedback =
                    self.house_rules.iter().flatten().nth(at).map(rule_note).unwrap_or_default();
                &feedback
            }
            Some(PickerKind::RuleDraft) => {
                feedback = match &self.rule_draft {
                    Some(rule) => rule_note(rule),
                    None => self.last_error.clone().unwrap_or_else(|| RULE_WORKING.into()),
                };
                &feedback
            }
            Some(PickerKind::Rewind) => &self.rewind_note,
            Some(PickerKind::Feedback) => {
                feedback = feedback_note(self.feedback.as_ref(), self.last_error.as_deref());
                &feedback
            }
            _ => "",
        };
        if !note.is_empty() {
            parts.push(note.to_string());
        }
        if rows > PICKER_SLOTS && !self.whole {
            parts.push(format!("{rows} rows: type to filter."));
        }
        parts.join(" ")
    }

    /// The values the pickers mark as current.
    fn picker_now(&self) -> PickerNow {
        PickerNow {
            mode: self.mode_label.clone(),
            plans: self.plans,
            sandbox: self.sandbox_label.clone(),
            effort: self.effort_label.clone(),
            theme: self.theme,
            personas: self.personas.clone(),
            persona: self.persona.clone(),
            styles: self.styles.clone(),
            skills: self.skills.clone(),
            sync: self.sync.clone(),
            rules: self.house_rules.clone().unwrap_or_default(),
            rule_draft: self.rule_draft.clone(),
            rule_words: self.rule_words.clone(),
            rule_failed: self.last_error.is_some(),
            rewinds: self.rewinds.clone(),
            feedback: self.feedback.clone(),
        }
    }

    /// Whether `d` may ask to remove the selected Settings row.
    pub fn settings_removable(&self) -> bool {
        self.top() == Screen::Settings
            && self.settings.get(self.selected).is_some_and(|row| row.remove.is_some())
    }

    /// The last help scroll position that still shows the tab's last row.
    fn help_max_scroll(&self) -> usize {
        let visible = if self.whole { help::visible() } else { HELP_VISIBLE };
        help::rows_for(self.help_tab).len().saturating_sub(visible)
    }

    /// Records a theme change: the view applies it once (see [`ThemeChange`]),
    /// the Settings row and the picker's marker follow it.
    fn change_theme(&mut self, choice: Choice, remember: bool) {
        self.theme = choice;
        self.theme_change = ThemeChange { seq: self.theme_change.seq + 1, choice, remember };
        self.set_theme_row();
    }

    /// Shows the theme in use at startup, without saving it. The view draws
    /// it on its next change (the first one arrives with the first view).
    pub fn restore_theme(&mut self, choice: Choice) {
        self.change_theme(choice, false);
    }

    fn set_theme_row(&mut self) {
        for row in self.settings.iter_mut().filter(|row| row.label == SETTING_THEME_LABEL) {
            row.value = self.theme.name().to_string();
        }
    }

    /// The state the view renders.
    pub fn view(&self) -> NavView {
        let agent_open = self.top() == Screen::Agent;
        // The top screen's list is cut to its window (the rows both targets
        // draw); `selected` is the row inside it.
        let top = self.top();
        let (first, slots) = (self.window_first(), self.window_slots());
        fn cut<T>(rows: Vec<T>, on_top: bool, first: usize, slots: usize) -> Vec<T> {
            if on_top {
                rows.into_iter().skip(first).take(slots).collect()
            } else {
                rows
            }
        }
        let mut cloud = self.cloud.clone();
        cloud.repos =
            cut(std::mem::take(&mut cloud.repos), top == Screen::CloudRepos, first, slots);
        let picker_all = if top == Screen::Picker { self.visible_picker() } else { Vec::new() };
        // The window of rows on screen follows the selection.
        let (picker_slots, setting_rows) =
            if self.whole { (usize::MAX, usize::MAX) } else { (PICKER_SLOTS, SETTING_ROWS) };
        let picker_start = (self.selected + 1).saturating_sub(picker_slots).min(picker_all.len());
        NavView {
            questions: None,
            screen: top,
            filter: self.filter.clone(),
            selected: self.selected - first.min(self.selected),
            total: self.all.len(),
            sessions_note: if self.all.is_empty() { self.last_error.clone() } else { None },
            sessions: cut(
                self.visible().into_iter().cloned().collect(),
                top == Screen::Sessions,
                first,
                slots,
            ),
            settings: self.settings.clone(),
            settings_start: (self.selected + 1).saturating_sub(setting_rows),
            models: cut(
                self.visible_models().into_iter().cloned().collect(),
                top == Screen::Models,
                first,
                slots,
            ),
            models_total: self.models.len(),
            save_default: self.save_default_action(),
            agents: self.agents.clone(),
            helpers: self.helpers.clone(),
            agent: if agent_open { self.agent_row.clone() } else { None },
            agent_live: self.agent_live(),
            agent_transcript: self.agent_transcript(),
            confirm: self.pending.as_ref().map(|p| p.text.clone()),
            slash_hidden: self.slash_hidden,
            slash_selected: self.slash_sel,
            tool_panel: None,
            completion: self.completion.clone(),
            scroll_seq: 0,
            scroll_offset: 0,
            new_below: false,
            portal: cut(
                self.visible_portal().into_iter().cloned().collect(),
                top == Screen::Portal,
                first,
                slots,
            ),
            portal_total: self.portal.len(),
            signin_error: self.signin_error.clone(),
            share: self.share_active().then(|| ShareView {
                invites: self.invites.clone(),
                created: self.created.clone(),
                note: self.share_note.clone(),
            }),
            push: self.push.clone(),
            setup_lines: self.setup_lines(),
            auth: cut(self.auth.clone(), top == Screen::Auth, first, slots),
            auth_key: self.auth_key.clone(),
            auth_key_backup: self.auth_key_backup,
            secret_key: self.secret_key.clone(),
            auth_progress: self.auth_progress.clone(),
            auth_shown: self.auth_shown(),
            panel: self.panel,
            tasks: cut(
                self.visible_tasks().into_iter().cloned().collect(),
                top == Screen::Tasks,
                first,
                slots,
            ),
            tasks_total: self.tasks.len(),
            job_output: self.shown_job_output(),
            note: self.last_note.clone(),
            picker_title: self
                .picker
                .map(|kind| picker_title(kind).to_string())
                .unwrap_or_default(),
            picker_note: self.picker_note(picker_all.len()),
            picker_start,
            picker: picker_all.into_iter().skip(picker_start).take(picker_slots).collect(),
            theme: self.theme,
            theme_change: self.theme_change,
            diff: match self.top() {
                Screen::Diff => self.diff.pane(self.selected, self.last_error.as_deref()),
                _ => crate::diff::DiffPane::default(),
            },
            help_tab: self.help_tab,
            help_rows: help::rows_for(self.help_tab),
            help_scroll: self.help_scroll.min(self.help_max_scroll()),
            cloud,
            vault: self.vault.is_some(),
            vault_note: self.vault_note.clone(),
            portal_root: self.is_portal(),
            form: self.form.as_ref().map(|f| FormView {
                kind: f.kind,
                labels: f.kind.labels(),
                values: f.values.clone(),
                active: f.active,
                error: self.form_error.clone(),
            }),
        }
    }
}

fn row(label: &str, value: String, action: Option<UiAction>) -> SettingRow {
    SettingRow { label: label.to_string(), value, action, remove: None }
}

/// A removable row: its shared label and value, and the action a confirmed
/// removal sends.
fn removable(label: &str, value: String, remove: UiAction) -> SettingRow {
    SettingRow { label: label.to_string(), value, action: None, remove: Some(remove) }
}

/// The model picker's rows. The server's catalog (`models`, from
/// `models_req`) when it has arrived: one row per entry, the core's text,
/// unavailable ones dim. Until then, the router-defaults rows: the current
/// model, the recommended cheap and strong models and the fallbacks, each
/// model once.
pub fn model_rows(s: &ViewModelSnapshot) -> Vec<ModelRow> {
    if !s.models.is_empty() {
        return s
            .models
            .iter()
            .map(|m| {
                let current = m.current;
                let text = if current {
                    format!("{} ({MODEL_ROLE_CURRENT})", m.text)
                } else {
                    m.text.clone()
                };
                ModelRow {
                    model: m.id.clone(),
                    provider: m.provider.clone(),
                    text,
                    available: m.available,
                    current,
                }
            })
            .collect();
    }
    let mut rows: Vec<ModelRow> = Vec::new();
    let mut push = |model: &str, role: &str| {
        if !model.is_empty() && !rows.iter().any(|r| r.model == model) {
            rows.push(ModelRow {
                model: model.to_string(),
                provider: if model == s.model { s.provider.clone() } else { String::new() },
                text: format!("{model} ({role})"),
                available: true,
                current: model == s.model,
            });
        }
    };
    if s.model != MODEL_AUTO_NAME {
        push(&s.model, MODEL_ROLE_CURRENT);
    }
    if let Some(d) = &s.router_defaults {
        if let Some(m) = &d.recommended_cheap {
            push(m, MODEL_ROLE_CHEAP);
        }
        if let Some(m) = &d.recommended_strong {
            push(m, MODEL_ROLE_STRONG);
        }
        for m in &d.cheap_fallback {
            push(m, MODEL_ROLE_FALLBACK);
        }
        for m in &d.strong_fallback {
            push(m, MODEL_ROLE_FALLBACK);
        }
    }
    rows
}

/// The settings rows, in screen order. Values and labels come from the
/// core's snapshot. Enter on approval mode, effort, sandbox, theme and agent
/// opens its picker (the old terminal's bare commands opened the same menus);
/// phase cycles, compact runs, auth opens the credentials screen. Permission
/// rules and the allow and deny entries follow, each removable with `d`.
pub fn settings_rows(s: &ViewModelSnapshot) -> Vec<SettingRow> {
    let effort = if s.effort_label.is_empty() {
        EFFORT_UNSET_LABEL.to_string()
    } else {
        s.effort_label.clone()
    };
    let mut rows = vec![
        row(
            SETTING_MODEL_LABEL,
            s.model.clone(),
            Some(UiAction::Nav(NavStep::Open(Screen::Models))),
        ),
        row(
            SETTING_PROVIDER_LABEL,
            if s.model == MODEL_AUTO_NAME { s.model.clone() } else { s.provider.clone() },
            None,
        ),
        row(
            SETTING_APPROVAL_LABEL,
            s.approval_mode_label.clone(),
            Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Mode))),
        ),
        row(
            SETTING_PHASE_LABEL,
            s.phase_label.clone(),
            Some(UiAction::SetPhase(phase_next(s.phase))),
        ),
        row(
            SETTING_EFFORT_LABEL,
            effort,
            Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Effort))),
        ),
        row(
            SETTING_SANDBOX_LABEL,
            s.sandbox.clone(),
            Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Sandbox))),
        ),
        row(SETTING_CONTEXT_LABEL, s.context_label.clone(), None),
        row(SETTING_COMPACT_LABEL, String::new(), Some(UiAction::Compact(String::new()))),
        row(SETTING_AUTH_LABEL, String::new(), Some(UiAction::Nav(NavStep::Open(Screen::Auth)))),
        row(
            SETTING_THEME_LABEL,
            Choice::default().name().to_string(),
            Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Theme))),
        ),
        row(
            SETTING_AGENT_LABEL,
            String::new(),
            Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Agent))),
        ),
    ];
    // The four model roles and their model ids (`router` when unset), as the
    // protocol documents for every client (ConfigPatch.roles, LiveState.roles).
    rows.extend(s.model_roles.iter().map(|(label, model)| row(label, model.clone(), None)));
    if s.rules.is_empty() {
        rows.push(row(SETTING_RULES_LABEL, RULES_NONE_LABEL.to_string(), None));
    } else {
        rows.extend(s.rules.iter().enumerate().map(|(index, rule)| {
            removable(SETTING_RULES_LABEL, rule.clone(), UiAction::RemoveRule(index))
        }));
    }
    for (label, list, allow) in
        [(SETTING_ALLOW_LABEL, &s.allow_tools, true), (SETTING_DENY_LABEL, &s.deny_tools, false)]
    {
        if list.is_empty() {
            rows.push(row(label, RULES_NONE_LABEL.to_string(), None));
        } else {
            rows.extend(list.iter().map(|tool| {
                removable(
                    label,
                    tool.clone(),
                    UiAction::RemoveToolRule { allow, tool: tool.clone() },
                )
            }));
        }
    }
    if s.secrets.is_empty() {
        rows.push(row(SETTING_SECRETS_LABEL, RULES_NONE_LABEL.to_string(), None));
    } else {
        // Enter gives the secret a new value.
        rows.extend(s.secrets.iter().map(|name| SettingRow {
            action: Some(UiAction::Nav(NavStep::OpenSecrets(Some(name.clone())))),
            ..removable(SETTING_SECRETS_LABEL, name.clone(), UiAction::ForgetSecret(name.clone()))
        }));
    }
    if s.remembered.is_empty() {
        rows.push(row(SETTING_REMEMBERED_LABEL, RULES_NONE_LABEL.to_string(), None));
    } else {
        rows.extend(s.remembered.iter().map(|entry| {
            removable(
                SETTING_REMEMBERED_LABEL,
                remembered_label(entry),
                UiAction::ForgetCommand(entry.clone()),
            )
        }));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use teumi_mobile_core::{ApprovalModeWire, SessionMetaWire};

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn snapshot() -> ViewModelSnapshot {
        let meta = |n: u128, title: &str| SessionMetaWire {
            forked_from: None,
            id: id(n),
            title: title.into(),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: 1,
            task_branch: None,
            task_state: None,
            working_dir: None,
            pinned: false,
            subagent: false,
        };
        let sessions = vec![meta(1, "Router fix"), meta(2, "docs"), meta(3, "router tests")];
        ViewModelSnapshot {
            session_rows: sessions.iter().map(|m| m.title.clone()).collect(),
            sessions,
            model: "claude-opus-5".into(),
            approval_mode: Some(ApprovalModeWire::Ask),
            approval_mode_label: "ask".into(),
            ..Default::default()
        }
    }

    fn open_sessions(nav: &mut Nav, snap: &ViewModelSnapshot) {
        nav.observe(snap);
        assert_eq!(nav.apply(NavStep::Open(Screen::Sessions)), vec![UiAction::ListSessions]);
    }

    #[test]
    fn opening_sessions_refreshes_the_list_and_stacks_over_chat() {
        let mut nav = Nav::default();
        open_sessions(&mut nav, &snapshot());
        assert_eq!(nav.top(), Screen::Sessions);
        assert_eq!(nav.view().sessions.len(), 3);
        assert!(nav.apply(NavStep::Open(Screen::Sessions)).is_empty());
    }

    #[test]
    fn the_filter_is_a_case_insensitive_substring_of_the_row_text() {
        let mut nav = Nav::default();
        open_sessions(&mut nav, &snapshot());
        for c in "ROUTER".chars() {
            nav.apply(NavStep::Filter(c));
        }
        let texts: Vec<String> = nav.view().sessions.into_iter().map(|r| r.text).collect();
        assert_eq!(texts, vec!["Router fix", "router tests"]);
        nav.apply(NavStep::FilterBack);
        assert_eq!(nav.filter(), "ROUTE");
    }

    #[test]
    fn selection_moves_within_the_visible_rows_and_attaches_the_one_chosen() {
        let mut nav = Nav::default();
        open_sessions(&mut nav, &snapshot());
        nav.apply(NavStep::Move(5));
        assert_eq!(nav.selected_session(), Some(id(3)));
        nav.apply(NavStep::Move(-9));
        assert_eq!(nav.selected_session(), Some(id(1)));
        nav.apply(NavStep::Filter('d'));
        assert_eq!(nav.selected_session(), Some(id(2)));
    }

    #[test]
    fn pinned_sessions_lead_and_p_toggles_the_selected_row() {
        let mut nav = Nav::default();
        let mut snap = snapshot();
        snap.sessions[2].pinned = true;
        open_sessions(&mut nav, &snap);
        let titles: Vec<_> = nav.view().sessions.iter().map(|r| r.title.clone()).collect();
        assert_eq!(titles, ["router tests", "Router fix", "docs"]);
        let id = |n: u128| Uuid::from_u128(n);
        assert_eq!(nav.apply(NavStep::TogglePin(0)), vec![UiAction::PinSession(id(3), false)]);
        assert_eq!(nav.apply(NavStep::TogglePin(1)), vec![UiAction::PinSession(id(1), true)]);
        assert!(nav.apply(NavStep::TogglePin(9)).is_empty());
    }

    #[test]
    fn attach_returns_to_chat_and_clears_the_filter() {
        let mut nav = Nav::default();
        open_sessions(&mut nav, &snapshot());
        nav.apply(NavStep::Filter('x'));
        let actions = nav.apply(NavStep::Attach(id(2)));
        assert_eq!(actions, vec![UiAction::Attach(id(2))]);
        assert_eq!(nav.top(), Screen::Chat);
        assert_eq!(nav.filter(), "");
    }

    #[test]
    fn new_session_goes_to_chat() {
        let mut nav = Nav::default();
        open_sessions(&mut nav, &snapshot());
        assert_eq!(nav.apply(NavStep::NewSession), vec![UiAction::NewSession]);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn back_pops_one_screen_and_never_past_chat() {
        let mut nav = Nav::default();
        nav.observe(&snapshot());
        nav.apply(NavStep::Open(Screen::Settings));
        nav.apply(NavStep::Open(Screen::Sessions));
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Settings);
        nav.apply(NavStep::Back);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn settings_rows_carry_the_core_labels_and_open_their_pickers() {
        let rows = settings_rows(&snapshot());
        let lines: Vec<String> = rows.iter().map(SettingRow::line).collect();
        assert_eq!(lines[0], "model: claude-opus-5");
        assert_eq!(lines[2], "approval mode: ask");
        assert_eq!(lines[4], "effort: unset");
        assert_eq!(lines[9], "theme: system");
        assert_eq!(
            lines[lines.len() - 4..],
            ["allow: none", "deny: none", "secrets: none", "allowed commands: none"]
        );
        assert_eq!(rows[2].action, Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Mode))));
        assert_eq!(rows[4].action, Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Effort))));
        assert_eq!(rows[5].action, Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Sandbox))));
        assert_eq!(rows[7].action, Some(UiAction::Compact(String::new())));
        assert_eq!(rows[9].action, Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Theme))));
        // The model row opens the picker (Packet C3f); provider stays read-only.
        assert_eq!(rows[0].action, Some(UiAction::Nav(NavStep::Open(Screen::Models))));
        assert_eq!(rows[1].action, None);
        assert!(rows.iter().all(|r| r.remove.is_none()), "no removable rows without rules");
    }

    #[test]
    fn enter_setting_follows_the_selected_row_on_settings_only() {
        let mut nav = Nav::default();
        nav.observe(&snapshot());
        assert_eq!(nav.enter_setting(), None);
        nav.apply(NavStep::Open(Screen::Settings));
        nav.apply(NavStep::Move(2));
        assert_eq!(nav.enter_setting(), Some(UiAction::Nav(NavStep::OpenPicker(PickerKind::Mode))));
    }
}

#[cfg(test)]
mod portal_tests {
    use super::*;
    use crate::chat::{route_key, Key, KeyFacts, Routed};
    use crate::portal::parse_sessions;
    use teumi_mobile_core::view::ModelRowView;

    const ROWS: &str = r#"[
        {"id":"a","title":"fix router","host_label":"laptop","online":true,
         "updated_at":"2026-11-15T10:20:30Z","open_url":"/app/?url=ws%3A%2F%2Fh%2Fws%2Fa"},
        {"id":"b","title":"docs","host_label":"cloud","online":false,
         "updated_at":"2026-11-14T08:00:00Z","open_url":"/app/?url=ws%3A%2F%2Fh%2Fws%2Fb"},
        {"id":"c","title":"router tests","host_label":"laptop","online":true,
         "updated_at":"","open_url":"/app/?url=ws%3A%2F%2Fh%2Fws%2Fc"}
    ]"#;

    fn portal_nav() -> Nav {
        let mut nav = Nav::default();
        nav.set_root(Screen::Portal);
        nav.set_portal(&parse_sessions(ROWS).unwrap());
        nav
    }

    #[test]
    fn the_portal_list_filters_and_opens_only_online_rows() {
        let mut nav = portal_nav();
        assert!(nav.is_portal());
        assert_eq!(nav.view().portal.len(), 3);
        assert_eq!(nav.apply(NavStep::OpenPortal(1)), Vec::new());
        assert_eq!(
            nav.apply(NavStep::OpenPortal(0)),
            vec![UiAction::OpenUrl("/app/?url=ws%3A%2F%2Fh%2Fws%2Fa".into())]
        );
        for c in "ROUTER".chars() {
            nav.apply(NavStep::Filter(c));
        }
        let view = nav.view();
        assert_eq!(view.portal.len(), 2);
        assert_eq!(view.portal_total, 3);
        assert_eq!(
            nav.apply(NavStep::OpenPortal(1)),
            vec![UiAction::OpenUrl("/app/?url=ws%3A%2F%2Fh%2Fws%2Fc".into())]
        );
    }

    #[test]
    fn enter_opens_the_selected_portal_row_and_esc_clears_the_filter_first() {
        let facts = KeyFacts { screen: Screen::Portal, selected_index: 2, ..Default::default() };
        assert_eq!(
            route_key(Key::Enter, false, false, facts.clone(), ""),
            Routed::Nav(NavStep::OpenPortal(2))
        );
        let filtering = KeyFacts { filter_active: true, ..facts };
        assert_eq!(
            route_key(Key::Escape, false, false, filtering, ""),
            Routed::Nav(NavStep::ClearFilter)
        );
    }

    #[test]
    fn the_sign_in_screen_sends_keys_to_its_input_and_ignores_esc() {
        let mut nav = Nav::default();
        nav.set_root(Screen::SignIn);
        nav.set_signin_error(Some("wrong token".into()));
        let view = nav.view();
        assert!(view.is_portal());
        assert_eq!(view.screen, Screen::SignIn);
        assert_eq!(view.signin_error.as_deref(), Some("wrong token"));
        let facts = KeyFacts { screen: Screen::SignIn, ..Default::default() };
        assert_eq!(route_key(Key::Char('x'), false, false, facts.clone(), ""), Routed::Composer);
        assert_eq!(route_key(Key::Enter, false, false, facts.clone(), ""), Routed::Composer);
        assert_eq!(route_key(Key::Escape, false, false, facts, ""), Routed::Ignored);
    }

    #[test]
    fn the_share_section_needs_an_owner_and_a_session() {
        let mut nav = Nav::default();
        let snapshot =
            ViewModelSnapshot { session_id: Some(Uuid::from_u128(7)), ..Default::default() };
        nav.observe(&snapshot);
        assert!(nav.view().share.is_none());
        nav.set_share_enabled(true);
        nav.set_invites(vec![InviteLine {
            id: "i1".into(),
            text: "viewer \u{b7} expires x".into(),
        }]);
        assert_eq!(nav.apply(NavStep::Open(Screen::Settings)), vec![UiAction::ListInvites]);
        let share = nav.view().share.expect("share section");
        assert_eq!(share.invites.len(), 1);
        nav.set_share_enabled(false);
        assert!(nav.view().share.is_none());
    }

    #[test]
    fn the_model_picker_lists_the_catalog_and_skips_unavailable_rows() {
        let snapshot = ViewModelSnapshot {
            model: "claude-opus-5".into(),
            models: vec![
                ModelRowView {
                    id: "claude-opus-5".into(),
                    provider: "anthropic".into(),
                    text: "claude-opus-5 - anthropic".into(),
                    available: true,
                    current: true,
                },
                ModelRowView {
                    id: "gpt-x".into(),
                    provider: "openai".into(),
                    text: "gpt-x - openai".into(),
                    available: false,
                    current: false,
                },
            ],
            ..Default::default()
        };
        let rows = model_rows(&snapshot);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "claude-opus-5 - anthropic (current)");
        assert!(!rows[1].available);
        let mut nav = Nav::default();
        nav.observe(&snapshot);
        nav.apply(NavStep::Open(Screen::Models));
        nav.apply(NavStep::Move(1));
        assert_eq!(nav.selected_model(), None);
        nav.apply(NavStep::Move(-1));
        assert_eq!(nav.selected_model().as_deref(), Some("claude-opus-5"));
    }

    #[test]
    fn the_model_picker_falls_back_to_the_router_defaults_while_the_catalog_is_empty() {
        let snapshot = ViewModelSnapshot { model: "claude-opus-5".into(), ..Default::default() };
        let rows = model_rows(&snapshot);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "claude-opus-5 (current)");
        assert!(rows[0].available);
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use teumi_protocol::AuthProviderWire;

    fn provider(id: &str, label: &str, status: &str, oauth: bool) -> AuthProviderWire {
        AuthProviderWire {
            id: id.into(),
            label: label.into(),
            status: status.into(),
            oauth_capable: oauth,
            accounts: Vec::new(),
        }
    }

    fn snapshot(providers: Vec<AuthProviderWire>) -> ViewModelSnapshot {
        ViewModelSnapshot { providers, ..Default::default() }
    }

    fn auth_nav(snap: &ViewModelSnapshot) -> Nav {
        let mut nav = Nav::default();
        nav.observe(snap);
        nav.apply(NavStep::Open(Screen::Auth));
        nav
    }

    #[test]
    fn the_rows_show_the_provider_name_and_a_plain_state() {
        let snap = snapshot(vec![
            provider("anthropic", "Anthropic", "subscription (oauth)", true),
            provider("openai", "OpenAI", "not configured", false),
        ]);
        let nav = auth_nav(&snap);
        let view = nav.view();
        assert_eq!(view.screen, Screen::Auth);
        let lines: Vec<String> = view.auth.iter().map(|r| r.line(None)).collect();
        assert_eq!(
            lines,
            vec!["Anthropic  signed in with your subscription", "OpenAI  not set up"]
        );
    }

    #[test]
    fn opening_the_screen_asks_for_the_provider_rows_and_settings_opens_it() {
        let snap = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        let mut nav = Nav::default();
        nav.observe(&snap);
        assert_eq!(nav.apply(NavStep::Open(Screen::Auth)), vec![UiAction::ListAuth]);
        let settings = settings_rows(&snap);
        let auth_row = settings.iter().find(|r| r.label == "auth").expect("auth row");
        assert_eq!(auth_row.action, Some(UiAction::Nav(NavStep::Open(Screen::Auth))));
    }

    fn account(kind: AccountKind, number: u32, state: &str) -> AccountWire {
        AccountWire {
            kind,
            number,
            label: format!("ac...{number}"),
            state: state.into(),
            in_use: state == "in use",
            expired: state == "needs a new sign-in",
        }
    }

    /// ChatGPT with two sign-ins and one key, Groq with one key, Claude with
    /// its one sign-in.
    fn several(second: &str) -> ViewModelSnapshot {
        use AccountKind::{Key, SignIn};
        let mut openai = provider("openai-compat", "OpenAI", "subscription (oauth)", true);
        openai.accounts = vec![
            account(SignIn, 1, "in use"),
            account(SignIn, 2, second),
            account(Key, 1, "not used while signed in"),
        ];
        let mut groq = provider("groq", "Groq", "api key", false);
        groq.accounts = vec![account(Key, 1, "in use")];
        let claude = provider("anthropic", "Anthropic", "subscription (oauth)", true);
        snapshot(vec![claude, openai, groq])
    }

    #[test]
    fn several_accounts_have_rows_of_their_own_to_order_and_remove() {
        use AccountKind::{Key, SignIn};
        let change = |change| vec![UiAction::AuthAccount("openai-compat".into(), change)];
        let mut nav = auth_nav(&several("ready"));
        let labels = |nav: &Nav| nav.auth.iter().map(|r| r.line(None)).collect::<Vec<_>>();
        let shown = labels(&nav);
        assert_eq!(shown.len(), 5, "three providers and two sign-ins: {shown:?}");
        assert_eq!(shown[2..4], ["1. ac...1  in use", "2. ac...2  ready"]);

        assert!(nav.apply(NavStep::ActivateRow(2)).is_empty(), "the first is first already");
        let label = || "ac...2".to_string();
        let first = change(AccountChange::First { kind: SignIn, number: 2, label: label() });
        assert_eq!(nav.apply(NavStep::ActivateRow(3)), first);
        assert_eq!(nav.selected, 2, "the cursor goes with it to the first place");
        assert_eq!(nav.apply(NavStep::FirstRow(3)), first, "the web's button");

        nav.apply(NavStep::AskAuthRemove(3));
        assert_eq!(nav.view().confirm.as_deref(), Some("sign out of ac...2? y / n"));
        let gone = change(AccountChange::Remove { kind: SignIn, number: 2, label: label() });
        assert_eq!(nav.apply(NavStep::Confirm), gone);
        nav.apply(NavStep::AskAuthRemove(1));
        assert_eq!(nav.view().confirm.as_deref(), Some("remove all 3 OpenAI credentials? y / n"));
        nav.apply(NavStep::Cancel);

        // One whose sign-in no longer works: Enter signs in again.
        let mut nav = auth_nav(&several("needs a new sign-in"));
        assert_eq!(nav.apply(NavStep::ActivateRow(3)), change(AccountChange::AddSignIn));

        // The web offers one more sign-in, no key beside a subscription, and
        // nothing for the one Claude sign-in.
        let offers = |i: usize, kind| nav.auth[i].offers_backup(kind);
        assert!(offers(1, SignIn) && !offers(1, Key) && offers(4, Key));
        assert!(!offers(0, SignIn) && !offers(0, Key) && !offers(3, SignIn));
    }

    #[test]
    fn b_adds_one_more_sign_in_or_key() {
        let mut nav = auth_nav(&several("ready"));
        let sign_in = vec![UiAction::AuthAccount("openai-compat".into(), AccountChange::AddSignIn)];
        for row in [1, 3] {
            assert_eq!(nav.apply(NavStep::BackupRow(row, None)), sign_in);
        }
        assert!(nav.apply(NavStep::BackupRow(0, None)).is_empty(), "one Claude sign-in");
        assert_eq!(nav.view().auth_key, None);

        assert!(nav.apply(NavStep::BackupRow(4, None)).is_empty());
        let view = nav.view();
        assert!(view.auth_key_backup);
        let add = AccountChange::AddKey { key: "gsk_more".into() };
        let sent = view.entered("gsk_more".into()).unwrap();
        assert!(!format!("{sent:?}").contains("gsk_more"));
        assert_eq!(sent, UiAction::AuthAccount("groq".into(), add));
        // The next key typed the usual way replaces again.
        nav.apply(NavStep::AuthKeyDone);
        nav.apply(NavStep::KeyRow(4));
        let sent = nav.view().entered("gsk_new".into()).unwrap();
        assert!(matches!(sent, UiAction::SetKey(_)), "{sent:?}");
    }

    #[test]
    fn a_server_that_lists_no_accounts_is_offered_nothing_new() {
        let mut nav = auth_nav(&snapshot(vec![provider("groq", "Groq", "api key", false)]));
        assert!(nav.apply(NavStep::BackupRow(0, None)).is_empty());
        assert_eq!(nav.view().auth_key, None);
        assert_eq!(nav.auth.len(), 1);
    }

    #[test]
    fn enter_on_an_oauth_row_starts_the_sign_in_and_keeps_no_entry() {
        let snap = snapshot(vec![provider("anthropic", "Anthropic", "not configured", true)]);
        let mut nav = auth_nav(&snap);
        assert_eq!(nav.apply(NavStep::Activate), vec![UiAction::AuthStart("anthropic".into())]);
        assert_eq!(nav.view().auth_key, None);
    }

    #[test]
    fn enter_on_a_key_row_opens_the_entry_and_the_submit_or_escape_closes_it() {
        let snap = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        let mut nav = auth_nav(&snap);
        assert!(nav.apply(NavStep::Activate).is_empty());
        assert_eq!(nav.view().auth_key.as_deref(), Some("openai"));
        assert!(nav.auth_keying());
        // Enter again does not reopen or act while the entry is open.
        assert!(nav.apply(NavStep::Activate).is_empty());
        nav.apply(NavStep::AuthCancelKey);
        assert_eq!(nav.view().auth_key, None);
        nav.apply(NavStep::Activate);
        nav.apply(NavStep::AuthKeyDone);
        assert!(!nav.auth_keying());
    }

    #[test]
    fn a_tap_selects_the_row_then_acts_on_it() {
        let snap = snapshot(vec![
            provider("anthropic", "Anthropic", "not configured", true),
            provider("openai", "OpenAI", "not configured", false),
        ]);
        let mut nav = auth_nav(&snap);
        assert!(nav.apply(NavStep::ActivateRow(1)).is_empty());
        assert_eq!(nav.view().auth_key.as_deref(), Some("openai"));
        assert_eq!(nav.selected(), 1);
    }

    #[test]
    fn back_drops_an_open_entry_with_the_screen() {
        let snap = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        let mut nav = auth_nav(&snap);
        nav.apply(NavStep::Activate);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
        assert_eq!(nav.view().auth_key, None);
    }

    #[test]
    fn the_chatgpt_row_starts_the_device_flow_like_the_claude_row() {
        // The server lists ChatGPT as `openai-compat` with oauth_capable, the
        // same shape as Claude's row: Enter starts the sign-in, no key entry.
        let snap = snapshot(vec![
            provider("anthropic", "Anthropic", "not configured", true),
            provider("openai-compat", "OpenAI / ChatGPT", "not configured", true),
        ]);
        let mut nav = auth_nav(&snap);
        nav.apply(NavStep::Move(1));
        assert_eq!(nav.apply(NavStep::Activate), vec![UiAction::AuthStart("openai-compat".into())]);
        assert_eq!(nav.view().auth_key, None);
    }

    #[test]
    fn an_oauth_row_has_both_actions_the_sign_in_and_the_key_entry() {
        let snap = snapshot(vec![
            provider("anthropic", "Anthropic", "not configured", true),
            provider("openai-compat", "OpenAI / ChatGPT", "not configured", true),
        ]);
        let mut nav = auth_nav(&snap);
        // The web's key button opens the entry, not the browser sign-in.
        assert!(nav.apply(NavStep::KeyRow(1)).is_empty());
        assert_eq!(nav.view().auth_key.as_deref(), Some("openai-compat"));
        assert_eq!(nav.selected(), 1);
        nav.apply(NavStep::AuthCancelKey);
        // The sign-in button starts the browser flow on that row.
        assert_eq!(
            nav.apply(NavStep::SignInRow(1)),
            vec![UiAction::AuthStart("openai-compat".into())]
        );
        assert_eq!(nav.view().auth_key, None);
        // Enter on the row still signs in, as for the Claude row.
        assert_eq!(nav.apply(NavStep::Activate), vec![UiAction::AuthStart("openai-compat".into())]);
    }

    #[test]
    fn a_key_only_row_takes_the_key_entry_and_ignores_the_sign_in() {
        let snap = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        let mut nav = auth_nav(&snap);
        assert!(nav.apply(NavStep::SignInRow(0)).is_empty());
        assert_eq!(nav.view().auth_key, None);
        assert!(nav.apply(NavStep::KeyRow(0)).is_empty());
        assert_eq!(nav.view().auth_key.as_deref(), Some("openai"));
    }

    #[test]
    fn the_key_action_does_not_switch_rows_while_a_key_is_typed() {
        let snap = snapshot(vec![
            provider("openai", "OpenAI", "not configured", false),
            provider("openai-compat", "OpenAI / ChatGPT", "not configured", true),
        ]);
        let mut nav = auth_nav(&snap);
        nav.apply(NavStep::KeyRow(0));
        nav.apply(NavStep::KeyRow(1));
        assert_eq!(nav.view().auth_key.as_deref(), Some("openai"));
        assert!(nav.apply(NavStep::SignInRow(1)).is_empty());
    }

    #[test]
    fn the_progress_block_carries_the_snapshot_fields() {
        let mut snap = snapshot(vec![provider("openai", "OpenAI", "not configured", true)]);
        snap.oauth = Some(OAuthProgressView {
            provider: "openai".into(),
            stage: "waiting".into(),
            message: "enter the code".into(),
            url: Some("https://auth.openai.com".into()),
            user_code: Some("ABCD-1234".into()),
        });
        let nav = auth_nav(&snap);
        let progress = nav.view().auth_progress.expect("progress");
        assert_eq!(progress.stage, "waiting");
        assert_eq!(progress.user_code.as_deref(), Some("ABCD-1234"));
    }

    #[test]
    fn auth_for_a_provider_waits_for_its_row_then_starts_key_entry_or_sign_in() {
        let mut nav = Nav::default();
        assert_eq!(nav.apply(NavStep::AuthFor("openai".into())), vec![UiAction::ListAuth]);
        assert_eq!(nav.top(), Screen::Auth);
        let rows = snapshot(vec![
            provider("anthropic", "Anthropic", "not configured", false),
            provider("openai", "OpenAI", "not configured", false),
        ]);
        nav.observe(&rows);
        assert!(nav.first_run(&rows).is_empty());
        assert_eq!(nav.selected(), 1, "the provider's row is selected");
        assert_eq!(nav.view().auth_key, Some("openai".into()), "key entry starts");
    }

    #[test]
    fn auth_for_an_oauth_provider_starts_sign_in_and_an_unknown_one_does_nothing() {
        let mut nav = Nav::default();
        nav.apply(NavStep::AuthFor("openai".into()));
        let rows = snapshot(vec![provider("openai", "OpenAI", "not configured", true)]);
        nav.observe(&rows);
        assert_eq!(nav.first_run(&rows), vec![UiAction::AuthStart("openai".into())]);

        let mut nav = Nav::default();
        nav.apply(NavStep::AuthFor("nope".into()));
        nav.observe(&rows);
        assert!(nav.first_run(&rows).is_empty());
        assert_eq!(nav.selected(), 0);
        assert_eq!(nav.view().auth_key, None);
    }

    #[test]
    fn first_run_asks_once_and_opens_the_screen_only_when_nothing_is_signed_in() {
        let mut nav = Nav::default();
        let empty = ViewModelSnapshot::default();
        assert!(nav.first_run(&empty).is_empty(), "rows not in yet");
        let mut none = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        none.provider = "openai".into();
        assert_eq!(nav.first_run(&none), vec![UiAction::ListAuth]);
        assert_eq!(nav.top(), Screen::Auth);
        assert!(nav.first_run(&none).is_empty());
    }

    #[test]
    fn first_run_waits_for_the_sessions_provider() {
        // The provider rows can arrive before the session's snapshot: the
        // check waits for the provider rather than judging an unknown one.
        let mut nav = Nav::default();
        let mut known = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        assert!(nav.first_run(&known).is_empty(), "provider not known yet");
        known.provider = "openai".into();
        assert_eq!(nav.first_run(&known), vec![UiAction::ListAuth]);
    }

    #[test]
    fn an_empty_sessions_list_shows_the_servers_refusal() {
        let mut nav = Nav::default();
        let refused = ViewModelSnapshot {
            last_error: Some(
                "this request is not available through a remote-control tunnel".into(),
            ),
            ..Default::default()
        };
        nav.observe(&refused);
        assert_eq!(
            nav.view().sessions_note.as_deref(),
            Some("this request is not available through a remote-control tunnel")
        );
    }

    #[test]
    fn first_run_stays_quiet_on_a_session_that_is_running() {
        let mut nav = Nav::default();
        let mut busy = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        busy.running = true;
        assert!(nav.first_run(&busy).is_empty());
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn first_run_stays_quiet_when_the_session_runs_on_a_provider_without_rows() {
        // The mock (and any local provider) has no credentials row: a blank
        // session on it is ready to use, so the screen must not open.
        let mut nav = Nav::default();
        let mut mock = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        mock.provider = "mock".into();
        assert!(nav.first_run(&mock).is_empty());
        assert_eq!(nav.top(), Screen::Chat);
        // A provider that has a row and no credentials still gets the screen.
        let mut unsigned = snapshot(vec![provider("openai", "OpenAI", "not configured", false)]);
        unsigned.provider = "openai".into();
        let mut nav = Nav::default();
        assert_eq!(nav.first_run(&unsigned), vec![UiAction::ListAuth]);
    }

    #[test]
    fn first_run_stays_quiet_when_a_provider_is_signed_in() {
        let mut nav = Nav::default();
        let signed = snapshot(vec![
            provider("openai", "OpenAI", "not configured", false),
            provider("anthropic", "Anthropic", "api key", false),
        ]);
        assert!(nav.first_run(&signed).is_empty());
        assert_eq!(nav.top(), Screen::Chat);
    }

    // ---- first-run setup: the provider, then the default model ----

    use teumi_mobile_core::view::ModelRowView;
    use teumi_protocol::ProviderSetupWire;

    /// The rows of a server with no usable provider, pinned to `anthropic`.
    fn no_provider() -> ViewModelSnapshot {
        let mut snap = snapshot(vec![
            provider("anthropic", "Anthropic", "not configured", true),
            provider("groq", "Groq", "not configured", false),
        ]);
        snap.provider = "anthropic".into();
        snap.provider_setup = Some(ProviderSetupWire {
            provider: "anthropic".into(),
            reason: "anthropic: no API key \u{2014} add one below".into(),
            reusable: Vec::new(),
        });
        snap
    }

    fn model(id: &str, provider: &str, available: bool) -> ModelRowView {
        ModelRowView {
            id: id.into(),
            provider: provider.into(),
            text: format!("{id} - {provider}"),
            available,
            current: false,
        }
    }

    #[test]
    fn a_server_without_a_provider_opens_step_one_with_the_reason_line() {
        let mut nav = Nav::default();
        let snap = no_provider();
        nav.observe(&snap);
        assert_eq!(nav.first_run(&snap), vec![UiAction::ListAuth]);
        assert_eq!(nav.top(), Screen::Auth);
        let lines = nav.view().setup_lines;
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "set up teumi - step 1 of 2: choose a provider");
        assert_eq!(lines[1], "anthropic: no API key \u{2014} add one below");
        assert!(lines[2].contains("esc skips"), "{lines:?}");
        // The same snapshot again does not reopen or restart anything.
        assert!(nav.first_run(&snap).is_empty());
    }

    /// A sign-in Claude Code holds: step 1 names it under the reason, the
    /// anthropic row carries it, and `u` on that row reuses it (another row
    /// has nothing to reuse and ignores `u`).
    #[test]
    fn step_one_offers_a_sign_in_another_tool_holds() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        if let Some(setup) = snap.provider_setup.as_mut() {
            setup.reusable = vec![teumi_protocol::ReusableSigninWire {
                provider: "anthropic".into(),
                source: "Claude Code".into(),
            }];
        }
        nav.observe(&snap);
        assert_eq!(nav.first_run(&snap), vec![UiAction::ListAuth]);
        let lines = nav.view().setup_lines;
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[2], "found your Claude Code sign-in (anthropic) - u on its row reuses it");
        assert_eq!(nav.auth[0].reuse.as_deref(), Some("Claude Code"));
        assert_eq!(nav.auth[1].reuse, None);
        assert!(nav.apply(NavStep::ReuseRow(1)).is_empty(), "groq has nothing to reuse");
        assert_eq!(nav.apply(NavStep::ReuseRow(0)), vec![UiAction::AuthReuse("anthropic".into())]);
    }

    /// A live no-provider server starts its sessions with no provider at
    /// all (the status bar shows none), so setup must not wait for one.
    #[test]
    fn a_no_provider_server_opens_setup_even_when_the_session_has_no_provider() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        snap.provider = String::new();
        nav.observe(&snap);
        assert_eq!(nav.first_run(&snap), vec![UiAction::ListAuth]);
        assert_eq!(nav.top(), Screen::Auth);
        assert_eq!(nav.view().setup_lines[1], "anthropic: no API key \u{2014} add one below");
    }

    /// Without the server's setup mark, an empty session provider still
    /// means "the snapshot has not arrived yet": nothing opens.
    #[test]
    fn an_empty_session_provider_without_the_setup_mark_still_waits() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        snap.provider = String::new();
        snap.provider_setup = None;
        nav.observe(&snap);
        assert!(nav.first_run(&snap).is_empty());
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn a_pinned_provider_without_a_key_is_one_line_not_a_log_pointer() {
        let mut nav = Nav::default();
        let snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        let text = nav.view().setup_lines.join("\n");
        assert!(text.contains("anthropic: no API key"), "{text}");
        assert!(!text.contains("log"), "no pointer to a log file: {text}");
    }

    #[test]
    fn a_saved_key_moves_setup_to_the_model_step_for_that_provider() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        // The key entry is open on the groq row when the key lands.
        nav.apply(NavStep::KeyRow(1));
        assert_eq!(nav.view().auth_key.as_deref(), Some("groq"));
        // The server's answer: groq is usable, the no-provider mark is gone.
        snap.providers[1].status = "api key".into();
        snap.provider_setup = None;
        nav.observe(&snap);
        assert_eq!(nav.first_run(&snap), vec![UiAction::ListModels]);
        assert_eq!(nav.top(), Screen::Models);
        assert_eq!(nav.view().auth_key, None, "the key field closed");
        let lines = nav.view().setup_lines;
        assert_eq!(lines[0], "set up teumi - step 2 of 2: pick the default model for groq");
        assert!(nav.setup().is_some_and(|s| s.step == SetupStep::Model));
        // Once the second step shows, further snapshots do not restart it.
        assert!(nav.first_run(&snap).is_empty());
    }

    #[test]
    fn the_model_step_lists_only_the_new_providers_models_and_picking_saves_the_default() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        snap.providers[1].status = "api key".into();
        snap.provider_setup = None;
        snap.models = vec![
            model("claude-opus-5-5", "anthropic", false),
            model("llama-3.3-70b", "groq", true),
            model("qwen-3-32b", "groq", true),
        ];
        nav.observe(&snap);
        nav.first_run(&snap);
        let rows = nav.view().models;
        let names: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(names, ["llama-3.3-70b", "qwen-3-32b"], "the groq models only");
        assert_eq!(nav.selected_model().as_deref(), Some("llama-3.3-70b"));

        nav.apply(NavStep::Move(1));
        let actions = nav.apply(NavStep::PickModel("qwen-3-32b".into()));
        assert_eq!(
            actions,
            vec![
                UiAction::SelectModel("qwen-3-32b".into()),
                UiAction::SaveDefaultModel { model: "qwen-3-32b".into(), provider: "groq".into() },
            ],
            "the pick pins this session and is saved as the default"
        );
        assert_eq!(nav.top(), Screen::Chat, "the user lands in the chat");
        assert!(nav.setup().is_none(), "setup is over");
        assert!(nav.view().setup_lines.is_empty());
    }

    #[test]
    fn a_model_pick_outside_setup_does_not_save_a_default() {
        let mut nav = Nav::default();
        let mut snap = snapshot(vec![provider("groq", "Groq", "api key", false)]);
        snap.models = vec![model("llama-3.3-70b", "groq", true)];
        nav.observe(&snap);
        nav.apply(NavStep::Open(Screen::Models));
        assert_eq!(
            nav.apply(NavStep::PickModel("llama-3.3-70b".into())),
            vec![UiAction::SelectModel("llama-3.3-70b".into())]
        );
    }

    #[test]
    fn esc_ends_setup_at_either_step() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
        assert!(nav.setup().is_none(), "skipped at step 1");

        let mut nav = Nav::default();
        snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        snap.providers[0].status = "api key".into();
        snap.provider_setup = None;
        nav.observe(&snap);
        nav.first_run(&snap);
        assert_eq!(nav.top(), Screen::Models);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
        assert!(nav.setup().is_none(), "skipped at step 2");
        assert!(nav.view().setup_lines.is_empty());
    }

    #[test]
    fn a_browser_sign_in_that_finishes_also_moves_setup_on() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        // Enter on an OAuth-capable row starts the sign-in, not a key entry.
        assert_eq!(nav.apply(NavStep::Activate), vec![UiAction::AuthStart("anthropic".into())]);
        snap.providers[0].status = "subscription (oauth)".into();
        snap.provider_setup = None;
        nav.observe(&snap);
        assert_eq!(nav.first_run(&snap), vec![UiAction::ListModels]);
        assert_eq!(nav.setup().and_then(|s| s.provider.as_deref()), Some("anthropic"));
    }

    #[test]
    fn setup_waits_while_the_server_still_reports_no_provider() {
        let mut nav = Nav::default();
        let mut snap = no_provider();
        nav.observe(&snap);
        nav.first_run(&snap);
        // A row reads signed in but the server has not cleared its mark yet.
        snap.providers[1].status = "api key".into();
        nav.observe(&snap);
        assert!(nav.first_run(&snap).is_empty());
        assert_eq!(nav.top(), Screen::Auth);
    }
}

#[cfg(test)]
mod model_mark_tests {
    use super::*;
    use teumi_mobile_core::view::model_row;
    use teumi_protocol::ModelWire;

    /// A catalog row as the core builds it: `current` is the session's model.
    fn model(id: &str, available: bool, current: &str) -> teumi_mobile_core::view::ModelRowView {
        let wire = ModelWire {
            id: id.into(),
            provider: "anthropic".into(),
            label: id.into(),
            context_window: None,
            available,
            tier: None,
        };
        model_row(&wire, current, "")
    }

    #[test]
    fn switch_model_picks_the_only_match_and_opens_the_picker_for_more() {
        let mut nav = Nav::default();
        // The first one asks for the catalog and goes on when it is here.
        let typed = |text: &str| vec![UiAction::SelectModel(text.into())];
        let ask = nav.apply(NavStep::SwitchModel("one".into()));
        assert_eq!(ask, vec![UiAction::ListModels]);
        assert!(nav.switch_when_listed().is_empty());
        nav.observe(&ViewModelSnapshot {
            models: vec![
                model("claude-one", true, ""),
                model("claude-two", true, ""),
                model("other", true, ""),
            ],
            ..ViewModelSnapshot::default()
        });
        assert_eq!(nav.switch_when_listed(), typed("claude-one"));
        assert!(nav.switch_when_listed().is_empty());
        assert_eq!(nav.apply(NavStep::SwitchModel("oth".into())), typed("other"));
        // A name nobody knows is asked for as it is, and that is said.
        let unknown = nav.apply(NavStep::SwitchModel("local:7b".into()));
        assert_eq!(unknown[..1], typed("local:7b"));
        assert!(
            matches!(&unknown[1..], [UiAction::Notice(note)] if note.starts_with("local:7b is on no list"))
        );
        assert_eq!(nav.top(), Screen::Chat);
        let asked = nav.apply(NavStep::SwitchModel("claude".into()));
        assert_eq!(asked, vec![UiAction::ListModels]);
        assert_eq!((nav.top(), nav.filter()), (Screen::Models, "claude"));
        assert_eq!(nav.view().models.len(), 2);
        assert_eq!(nav.selected_model().as_deref(), Some("claude-one"));
    }

    #[test]
    fn the_current_model_is_marked_and_preselected_when_the_picker_opens() {
        let snap = ViewModelSnapshot {
            model: "beta".into(),
            models: vec![
                model("alpha", true, "beta"),
                model("beta", true, "beta"),
                model("gamma", false, "beta"),
            ],
            ..Default::default()
        };
        let mut nav = Nav::default();
        nav.observe(&snap);
        nav.apply(NavStep::Open(Screen::Models));
        let view = nav.view();
        assert_eq!(view.selected, 1);
        assert!(view.models[1].text.ends_with("(current)"), "{}", view.models[1].text);
        assert!(!view.models[0].text.contains("current"));
        assert!(!view.models[2].available, "gamma stays dim");
    }

    #[test]
    fn the_picker_starts_on_the_first_row_when_no_current_model_is_listed() {
        let snap = ViewModelSnapshot {
            model: "zeta".into(),
            models: vec![model("alpha", true, "zeta"), model("beta", true, "zeta")],
            ..Default::default()
        };
        let mut nav = Nav::default();
        nav.observe(&snap);
        nav.apply(NavStep::Open(Screen::Models));
        assert_eq!(nav.view().selected, 0);
    }
}

#[cfg(test)]
mod list_screen_tests {
    use super::*;
    use teumi_mobile_core::view::{merge_confirm_text, TASK_TITLE_NEEDED};
    use teumi_mobile_core::{SessionMetaWire, ViewModelSnapshot};
    use teumi_protocol::AutomationWire;

    fn meta(n: u128, title: &str, branch: Option<&str>, state: Option<&str>) -> SessionMetaWire {
        SessionMetaWire {
            forked_from: None,
            id: Uuid::from_u128(n),
            title: title.into(),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: 0,
            task_branch: branch.map(String::from),
            task_state: state.map(String::from),
            working_dir: None,
            pinned: false,
            subagent: false,
        }
    }

    fn snapshot() -> ViewModelSnapshot {
        ViewModelSnapshot {
            sessions: vec![
                meta(1, "fix parser", Some("task/fix"), Some("running")),
                meta(2, "plain chat", None, None),
            ],
            session_rows: vec!["fix parser".into(), "plain chat".into()],
            task_rows: vec![teumi_mobile_core::view::TaskRowView {
                session_id: Uuid::from_u128(1),
                text: "fix parser \u{b7} task/fix \u{b7} running".into(),
                summary: String::new(),
            }],
            automations: vec![AutomationWire {
                name: "nightly".into(),
                prompt: "check the build".into(),
                interval_minutes: 30,
                last_run: None,
            }],
            ..Default::default()
        }
    }

    fn nav_on(screen: Screen) -> Nav {
        let mut nav = Nav::default();
        nav.observe(&snapshot());
        nav.apply(NavStep::Open(screen));
        nav
    }

    fn type_text(nav: &mut Nav, text: &str) {
        for c in text.chars() {
            nav.apply(NavStep::FormChar(c));
        }
    }

    #[test]
    fn the_tasks_screen_holds_all_that_runs_beside_the_chat_by_kind() {
        let mut snap = snapshot();
        snap.wake = Some(teumi_protocol::WakeWire {
            prompt: "check the build".into(),
            rounds: 3,
            ..Default::default()
        });
        snap.job_rows = vec![teumi_mobile_core::view::JobRowView {
            id: "bg1".into(),
            command: "npm run dev".into(),
            text: "npm run dev".into(),
            running: true,
        }];
        let mut nav = Nav::default();
        nav.observe(&snap);
        assert!(nav.apply(NavStep::Open(Screen::Tasks)).contains(&UiAction::ListAutomations));
        let view = nav.view();
        assert_eq!(view.tasks_total, 4);
        let rows: Vec<_> = view.tasks.iter().map(|row| (row.group(), row.control())).collect();
        assert_eq!(
            rows,
            [
                (TASK_GROUPS[0], Some("stop")),
                (TASK_GROUPS[0], Some("stop")),
                (TASK_GROUPS[1], Some("merge")),
                (TASK_GROUPS[2], Some("delete")),
            ]
        );
        assert!(view.tasks[0].text.contains("check the build"), "{}", view.tasks[0].text);
        assert_eq!(view.tasks[3].text, "nightly \u{b7} every 30 min \u{b7} last run never");
        assert_eq!(view.tasks[3].summary, "check the build");
        // The loop stops only after a yes, as `/loop off` stops it.
        nav.apply(NavStep::AskStop(0));
        assert_eq!(nav.view().confirm, Some(stop_wake_confirm_text(true)));
        assert_eq!(nav.apply(NavStep::Confirm), vec![UiAction::Timer(true, "off".into())]);
        // A task is merged, never stopped here.
        nav.apply(NavStep::AskStop(2));
        assert_eq!(nav.view().confirm, None);
    }

    #[test]
    fn a_bare_loop_shows_the_one_that_runs_or_how_one_is_written() {
        let mut nav = Nav::default();
        nav.observe(&snapshot());
        let asked = nav.apply(NavStep::ShowTimer(true));
        assert_eq!(asked, vec![UiAction::Timer(true, String::new())]);
        assert_eq!(nav.top(), Screen::Chat);
        let mut snap = snapshot();
        snap.wake = Some(teumi_protocol::WakeWire { prompt: "tidy".into(), ..Default::default() });
        nav.observe(&snap);
        nav.apply(NavStep::ShowTimer(false));
        assert_eq!(nav.top(), Screen::Tasks);
        let view = nav.view();
        assert_eq!((view.selected, &view.tasks[0].target), (0, &TaskTarget::Timer(false)));
    }

    #[test]
    fn the_automation_form_refuses_an_interval_below_the_floor_and_keeps_its_text() {
        let mut nav = nav_on(Screen::Tasks);
        assert!(nav.apply(NavStep::OpenForm(FormKind::Automation)).is_empty());
        type_text(&mut nav, "backup");
        nav.apply(NavStep::FormEnter);
        type_text(&mut nav, "run it");
        nav.apply(NavStep::FormEnter);
        type_text(&mut nav, "4");
        assert!(nav.apply(NavStep::FormEnter).is_empty());
        let form = nav.view().form.expect("form stays open");
        assert_eq!(form.error.as_deref(), Some("interval must be at least 5 minutes"));
        assert_eq!(form.values, vec!["backup", "run it", "4"]);
        assert_eq!(form.active, 2);
    }

    #[test]
    fn a_valid_automation_form_sends_the_add_then_a_refresh_and_closes() {
        let mut nav = nav_on(Screen::Tasks);
        nav.apply(NavStep::OpenForm(FormKind::Automation));
        type_text(&mut nav, "backup");
        nav.apply(NavStep::FormNext);
        type_text(&mut nav, "run it");
        nav.apply(NavStep::FormNext);
        type_text(&mut nav, "9");
        nav.apply(NavStep::FormBack);
        type_text(&mut nav, "15");
        assert_eq!(
            nav.apply(NavStep::FormSubmit),
            vec![
                UiAction::AddAutomation {
                    name: "backup".into(),
                    prompt: "run it".into(),
                    interval_minutes: 15,
                },
                UiAction::ListAutomations,
            ]
        );
        assert!(nav.view().form.is_none());
    }

    #[test]
    fn escape_closes_the_form_and_a_second_escape_leaves_the_screen() {
        let mut nav = nav_on(Screen::Tasks);
        nav.apply(NavStep::OpenForm(FormKind::Automation));
        nav.apply(NavStep::FormCancel);
        assert!(nav.view().form.is_none());
        assert_eq!(nav.top(), Screen::Tasks);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn remove_asks_first_and_the_confirmation_sends_the_remove_and_a_refresh() {
        let mut nav = nav_on(Screen::Tasks);
        // After the one task session.
        nav.apply(NavStep::AskStop(1));
        assert_eq!(nav.view().confirm.as_deref(), Some("delete nightly? y / n"));
        assert_eq!(
            nav.apply(NavStep::Confirm),
            vec![UiAction::RemoveAutomation("nightly".into()), UiAction::ListAutomations]
        );
    }

    #[test]
    fn the_tasks_screen_lists_only_sessions_with_a_branch_and_asks_for_their_status() {
        let mut nav = Nav::default();
        nav.observe(&snapshot());
        let opened = nav.apply(NavStep::Open(Screen::Tasks));
        assert_eq!(
            opened,
            vec![
                UiAction::ListSessions,
                UiAction::ListAutomations,
                UiAction::RefreshTaskStatuses,
                UiAction::TaskStatusOf(Uuid::from_u128(1)),
            ]
        );
        let view = nav.view();
        assert_eq!(view.tasks_total, 2, "the plain chat is not one");
        assert_eq!(view.tasks[0].text, "fix parser \u{b7} task/fix \u{b7} running");
        assert_eq!(nav.selected_task(), Some(Uuid::from_u128(1)));
    }

    #[test]
    fn a_task_needs_a_title_and_creating_one_goes_back_to_chat() {
        let mut nav = nav_on(Screen::Tasks);
        nav.apply(NavStep::OpenForm(FormKind::Task));
        assert!(nav.apply(NavStep::FormSubmit).is_empty());
        assert_eq!(nav.view().form.and_then(|f| f.error).as_deref(), Some(TASK_TITLE_NEEDED));
        type_text(&mut nav, "  add tests ");
        assert_eq!(nav.apply(NavStep::FormSubmit), vec![UiAction::CreateTask("add tests".into())]);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn merge_asks_first_then_sends_the_merge_and_a_refresh() {
        let mut nav = nav_on(Screen::Tasks);
        nav.apply(NavStep::AskMerge(0));
        assert_eq!(nav.view().confirm, Some(merge_confirm_text("task/fix")));
        assert_eq!(
            nav.apply(NavStep::Confirm),
            vec![UiAction::MergeTask(Uuid::from_u128(1)), UiAction::ListSessions]
        );
    }

    #[test]
    fn a_background_command_shows_its_output_and_stops_only_after_a_yes() {
        use teumi_mobile_core::view::{JobOutputView, JobRowView};
        let mut snap = snapshot();
        let row = |id: &str, running| JobRowView {
            id: id.into(),
            command: "npm run dev".into(),
            text: format!("$ npm run dev {id}"),
            running,
        };
        snap.job_rows = vec![row("bg2", true), row("bg1", false)];
        let mut nav = Nav::default();
        nav.observe(&snap);
        // Opening the screen asks for the first row's output.
        let opened = nav.apply(NavStep::Open(Screen::Tasks));
        assert!(opened.contains(&UiAction::JobOutput("bg2".into())), "{opened:?}");
        assert_eq!(
            nav.view().tasks.len(),
            4,
            "commands first, then task sessions, then automations"
        );
        assert_eq!(nav.selected_task(), None, "enter attaches nothing here");
        assert!(nav.view().job_output.is_empty());
        snap.job_output = Some(JobOutputView::new("bg2".into(), "ready on :3000\n", false));
        nav.observe(&snap);
        assert_eq!(nav.view().job_output, vec!["ready on :3000".to_string()]);
        // Another row does not show this one's output.
        assert_eq!(nav.apply(NavStep::Move(1)), vec![UiAction::JobOutput("bg1".into())]);
        assert!(nav.view().job_output.is_empty());

        nav.apply(NavStep::AskStop(1));
        assert_eq!(nav.view().confirm, None, "it has already ended");
        nav.apply(NavStep::AskMerge(0));
        assert_eq!(nav.view().confirm, None, "a command has no branch");
        nav.apply(NavStep::AskStop(0));
        assert_eq!(nav.view().confirm, Some(stop_job_confirm_text("npm run dev")));
        assert_eq!(nav.apply(NavStep::Confirm), vec![UiAction::StopJob("bg2".into())]);
        let view = nav.view();
        assert_eq!(view.tasks[0].control(), Some("stop"));
        assert_eq!(view.tasks[1].control(), None);
        assert_eq!(view.tasks[2].control(), Some("merge"));
    }

    #[test]
    fn enter_attaches_the_selected_task_and_the_filter_types() {
        let mut nav = nav_on(Screen::Tasks);
        nav.apply(NavStep::Filter('p'));
        assert_eq!(nav.view().tasks.len(), 1);
        assert_eq!(
            nav.apply(NavStep::Attach(Uuid::from_u128(1))),
            vec![UiAction::Attach(Uuid::from_u128(1))]
        );
        assert_eq!(nav.top(), Screen::Chat);
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use teumi_mobile_core::ViewModelSnapshot;

    fn base() -> ViewModelSnapshot {
        ViewModelSnapshot {
            approval_mode_label: "ask".into(),
            sandbox: "off".into(),
            model: "claude-opus-5".into(),
            provider: "anthropic".into(),
            phase_label: "build".into(),
            ..Default::default()
        }
    }

    fn labels(nav: &Nav) -> Vec<String> {
        nav.view().picker.iter().map(|r| r.label.clone()).collect()
    }

    fn settings_nav(s: &ViewModelSnapshot) -> Nav {
        let mut nav = Nav::default();
        nav.observe(s);
        nav.apply(NavStep::Open(Screen::Settings));
        nav
    }

    #[test]
    fn the_mode_picker_marks_the_current_mode_and_enter_applies_and_closes() {
        let mut nav = Nav::default();
        nav.observe(&base());
        nav.apply(NavStep::OpenPicker(PickerKind::Mode));
        let view = nav.view();
        assert_eq!(view.screen, Screen::Picker);
        assert_eq!(view.picker_title, "approval mode");
        assert_eq!(labels(&nav), ["ask", "yolo", "plan", "deny"]);
        assert!(view.picker[0].current && !view.picker[1].current);
        assert_eq!(view.selected, 0);
        nav.apply(NavStep::Move(1));
        let sent = nav.apply(NavStep::PickRow(1));
        assert_eq!(sent, vec![UiAction::SetApprovalMode(ApprovalModeWire::ApproveAll)]);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn planning_is_one_of_the_modes() {
        let mut nav = Nav::default();
        nav.observe(&base());
        nav.apply(NavStep::OpenPicker(PickerKind::Mode));
        // By what its row says, not only by its word.
        for c in "looks around".chars() {
            nav.apply(NavStep::Filter(c));
        }
        assert_eq!(labels(&nav), ["plan"]);
        let sent = nav.apply(NavStep::PickRow(0));
        assert_eq!(sent, vec![UiAction::SetPhase(teumi_types::Phase::Plan)]);

        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot { phase: teumi_types::Phase::Plan, ..base() });
        nav.apply(NavStep::OpenPicker(PickerKind::Mode));
        let view = nav.view();
        let marked: Vec<_> =
            view.picker.iter().filter(|r| r.current).map(|r| r.label.as_str()).collect();
        assert_eq!((marked, view.selected), (vec!["plan"], 2));
        let sent = nav.apply(NavStep::PickRow(0));
        assert_eq!(sent, vec![UiAction::SetApprovalMode(ApprovalModeWire::Ask)]);
    }

    #[test]
    fn a_picker_opened_from_settings_closes_back_to_settings() {
        let mut nav = settings_nav(&base());
        nav.apply(NavStep::OpenPicker(PickerKind::Sandbox));
        assert_eq!(labels(&nav), ["off", "seatbelt", "bwrap"]);
        let sent = nav.apply(NavStep::PickRow(2));
        assert_eq!(sent, vec![UiAction::SetSandbox(teumi_types::SandboxPolicy::Bubblewrap)]);
        assert_eq!(nav.top(), Screen::Settings);
    }

    #[test]
    fn typing_filters_and_esc_clears_the_filter_before_the_picker_closes() {
        let mut nav = Nav::default();
        nav.observe(&base());
        nav.apply(NavStep::OpenPicker(PickerKind::Effort));
        assert_eq!(labels(&nav), ["unset", "low", "medium", "high", "xhigh", "max"]);
        nav.apply(NavStep::Filter('x'));
        nav.apply(NavStep::Filter('h'));
        nav.apply(NavStep::Filter('i'));
        assert_eq!(labels(&nav), ["xhigh"]);
        nav.apply(NavStep::ClearFilter);
        assert_eq!(nav.top(), Screen::Picker);
        assert_eq!(labels(&nav).len(), 6);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn the_effort_picker_marks_the_set_level_and_unset_when_empty() {
        let mut s = base();
        s.effort_label = "high".into();
        let mut nav = Nav::default();
        nav.observe(&s);
        nav.apply(NavStep::OpenPicker(PickerKind::Effort));
        let marked: Vec<String> =
            nav.view().picker.iter().filter(|r| r.current).map(|r| r.label.clone()).collect();
        assert_eq!(marked, ["high"]);
        assert_eq!(nav.view().selected, 3, "the current row is preselected");
    }

    #[test]
    fn the_agent_picker_lists_none_after_the_clear_row_and_enter_on_none_does_nothing() {
        let mut nav = Nav::default();
        nav.observe(&base());
        nav.apply(NavStep::OpenPicker(PickerKind::Agent));
        let view = nav.view();
        assert_eq!(view.picker.len(), 2);
        assert_eq!(view.picker[0].label, PERSONA_CLEAR_LABEL);
        assert_eq!(view.picker[1].label, PICKER_NONE_LABEL);
        assert!(!view.picker[1].enabled);
        assert!(nav.apply(NavStep::PickRow(1)).is_empty());
        assert_eq!(nav.top(), Screen::Picker);
    }

    #[test]
    fn feedback_shows_what_goes_out_and_goes_only_where_it_is_picked() {
        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot::default());
        let asked = nav.apply(NavStep::Feedback("copy fails".into()));
        assert_eq!(asked, [UiAction::Feedback("copy fails".into())]);
        assert_eq!(nav.view().picker_note, FEEDBACK_LOOKING);
        assert!(nav.view().picker.is_empty(), "nothing to press while it looks");

        let draft = FeedbackView {
            title: "copy fails".into(),
            body: "copy fails\n\nTeumi 1".into(),
            matches: vec![teumi_protocol::FeedbackMatch {
                number: 7,
                title: "Copy".into(),
                open: false,
            }],
            can_post: true,
            note: String::new(),
        };
        let shown = |draft: &FeedbackView| ViewModelSnapshot {
            feedback: Some(draft.clone()),
            ..Default::default()
        };
        nav.observe(&shown(&draft));
        let view = nav.view();
        assert!(view.picker_note.contains(&draft.body), "{}", view.picker_note);
        let labels: Vec<&str> = view.picker.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(
            labels,
            ["add it to #7 (closed): Copy", "post a new issue", FEEDBACK_CANCEL_LABEL]
        );
        assert!(nav.apply(NavStep::PickRow(2)).is_empty(), "the last row sends nothing");
        assert_eq!(nav.top(), Screen::Chat);
        nav.apply(NavStep::Feedback("copy fails".into()));
        nav.observe(&shown(&draft));
        assert_eq!(nav.apply(NavStep::PickRow(0)), [UiAction::SendFeedback(Some(7))]);
        assert_eq!(nav.top(), Screen::Chat);

        let mut nav = Nav::default();
        nav.apply(NavStep::Feedback("copy fails".into()));
        nav.observe(&shown(&FeedbackView { can_post: false, ..draft }));
        assert!(nav.view().picker[1].label.ends_with("in the browser"));
    }

    #[test]
    fn rewind_asks_what_goes_back_only_when_files_changed() {
        let row = |at, text: &str, files| RewindRowView { at, text: text.into(), files };
        let mut snap = base();
        snap.rewinds = vec![row(9, "old rows", 1)];
        let mut nav = Nav::default();
        nav.observe(&snap);
        let asked = nav.apply(NavStep::OpenPicker(PickerKind::Rewind));
        assert_eq!(asked, vec![UiAction::ListRewinds]);
        assert!(labels(&nav).is_empty(), "an earlier look's rows are gone");
        snap.rewinds = vec![row(12, "second - 2 files changed since", 2), row(0, "first", 0)];
        snap.rewind_note = "Newest first.".into();
        nav.observe(&snap);
        assert_eq!(nav.view().picker_note, "Newest first.");

        // Nothing but the conversation can go back: no second question.
        let sent = nav.apply(NavStep::PickRow(1));
        assert_eq!(sent, vec![UiAction::Rewind { at: 0, conversation: true, files: false }]);
        assert_eq!(nav.top(), Screen::Chat);

        nav.apply(NavStep::OpenPicker(PickerKind::Rewind));
        nav.observe(&snap);
        assert!(nav.apply(NavStep::PickRow(0)).is_empty());
        assert_eq!(nav.top(), Screen::Picker);
        assert_eq!(labels(&nav), [REWIND_BOTH_LABEL, REWIND_TALK_LABEL, REWIND_FILES_LABEL]);
        assert_eq!(nav.view().selected, 0);
        let sent = nav.apply(NavStep::PickRow(0));
        assert_eq!(sent, vec![UiAction::Rewind { at: 12, conversation: true, files: true }]);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn the_skills_list_stays_open_and_turns_each_skill_over() {
        let skill = |name: &str, shown, can_toggle| SkillRowView {
            name: name.into(),
            text: format!("{name} - 20 tok each request"),
            shown,
            can_toggle,
        };
        let mut snap = base();
        snap.skills = vec![skill("ship", true, true), skill("own", false, false)];
        snap.skills_note = "2 skills".into();
        let mut nav = Nav::default();
        nav.observe(&snap);
        let asked = nav.apply(NavStep::OpenPicker(PickerKind::Skills));
        assert_eq!(asked, vec![UiAction::ListSkills]);
        assert_eq!(nav.view().picker_title, SKILLS_TITLE);
        assert_eq!(nav.view().picker_note, "2 skills");
        let hide = |hidden| vec![UiAction::SetSkillHidden { name: "ship".into(), hidden }];
        assert_eq!(nav.apply(NavStep::PickRow(0)), hide(true));
        assert_eq!(nav.top(), Screen::Picker);
        // A skill its own file keeps for the user cannot be turned over.
        assert!(nav.apply(NavStep::PickRow(1)).is_empty());
        snap.skills[0].shown = false;
        nav.observe(&snap);
        assert_eq!(nav.apply(NavStep::PickRow(0)), hide(false));
    }

    #[test]
    fn a_rule_is_looked_at_before_it_is_saved() {
        let rule = HouseRule {
            name: "no-unwrap".into(),
            text: "No unwrap:\nreturn the error.".into(),
            on: "edit".into(),
            pattern: "unwrap".into(),
            files: Some("*.rs".into()),
            breaks: "a.unwrap()".into(),
            found: "2 places, such as a.rs:1, a.rs:2".into(),
            ..HouseRule::default()
        };
        let mut nav = Nav::default();
        nav.observe(&base());
        let asked = nav.apply(NavStep::Rule("no unwrap".into()));
        assert_eq!(asked, [UiAction::DraftRule("no unwrap".into())]);
        assert_eq!(nav.view().picker_note, RULE_WORKING);
        assert!(nav.view().picker.is_empty());
        // Nothing came of it: the words are the user's again.
        let words = UiAction::OfferText("/rules no unwrap".into());
        nav.observe(&ViewModelSnapshot { last_error: Some("no pattern".into()), ..base() });
        assert_eq!(nav.view().picker_note, "no pattern");
        assert_eq!(nav.view().picker[0].action, Some(words.clone()));

        let mut snap = base();
        snap.rule_draft = Some(rule.clone());
        nav.observe(&snap);
        assert_eq!(
            nav.view().picker_note,
            "No unwrap:\nreturn the error.\n\nLooks at: edits to *.rs\nPattern: unwrap\n\
             Would catch: a.unwrap()\nIn this project today: 2 places, such as a.rs:1, a.rs:2"
        );
        let acts: Vec<_> = nav.view().picker.iter().map(|row| row.action.clone()).collect();
        let save = |personal| Some(UiAction::SaveRule { personal });
        assert_eq!(acts, [save(false), save(true), Some(words), None]);
        assert_eq!(nav.apply(NavStep::PickRow(1)), [UiAction::SaveRule { personal: true }]);
        assert_eq!(nav.top(), Screen::Chat);

        // One there is: changed in words, or removed.
        let source = ".teumi/rules/no-unwrap.md".to_string();
        let saved = HouseRule { source: source.clone(), ..rule };
        let wrong = HouseRule { wrong: Some("no words".into()), name: "b".into(), ..saved.clone() };
        snap.rule_draft = Some(saved.clone());
        snap.house_rules = Some(vec![saved, wrong]);
        nav.observe(&snap);
        assert_eq!(nav.apply(NavStep::OpenPicker(PickerKind::Rules)), [UiAction::ListRules]);
        let labels: Vec<_> = nav.view().picker.iter().map(|row| row.label.clone()).collect();
        assert_eq!(
            labels[1..],
            ["no-unwrap - No unwrap: return the error.", "b - not used: no words"]
        );
        nav.apply(NavStep::PickRow(1));
        assert!(nav.view().picker_note.ends_with("File: .teumi/rules/no-unwrap.md"));
        assert_eq!(
            nav.view().picker[0].action,
            Some(UiAction::OfferText("/rules no-unwrap: No unwrap: return the error.".into()))
        );
        assert_eq!(nav.apply(NavStep::PickRow(1)), [UiAction::DropHouseRule(source)]);
    }

    #[test]
    fn the_sync_list_stays_open_and_brings_a_row_in_or_out() {
        let one = |id: &str, on, can_toggle| SyncRowView {
            id: id.into(),
            text: format!("Codex: {id}"),
            on,
            can_toggle,
        };
        let mut snap = base();
        snap.sync = vec![one("all", false, true), one("a", true, true), one("b", false, false)];
        snap.sync_note = "Nothing is copied".into();
        let mut nav = Nav::default();
        nav.observe(&snap);
        assert_eq!(nav.apply(NavStep::OpenPicker(PickerKind::Sync)), vec![UiAction::ListSync]);
        assert_eq!(nav.view().picker_note, "Nothing is copied");
        let set = |id: &str, on| vec![UiAction::SyncSet { id: id.into(), on }];
        assert_eq!(nav.apply(NavStep::PickRow(0)), set("all", true));
        assert_eq!(nav.apply(NavStep::PickRow(1)), set("a", false));
        assert!(nav.apply(NavStep::PickRow(2)).is_empty());
        assert_eq!(nav.top(), Screen::Picker);
    }

    #[test]
    fn a_long_picker_scrolls_with_the_selection() {
        let mut snap = base();
        snap.skills = (0..PICKER_SLOTS + 4)
            .map(|i| SkillRowView {
                name: format!("s{i}"),
                text: format!("s{i}"),
                shown: true,
                can_toggle: true,
            })
            .collect();
        let mut nav = Nav::default();
        nav.observe(&snap);
        nav.apply(NavStep::OpenPicker(PickerKind::Skills));
        assert_eq!(nav.view().picker.len(), PICKER_SLOTS);
        assert!(nav.view().picker_note.contains("type to filter"));
        nav.apply(NavStep::Move(PICKER_SLOTS as isize + 1));
        let view = nav.view();
        assert_eq!(view.picker_start, 2);
        assert_eq!(view.picker[view.selected - view.picker_start].label, "s17");
        // Enter acts on the selected row, a tap on the row it shows.
        let sent = nav.apply(NavStep::PickRow(view.selected));
        assert_eq!(sent, vec![UiAction::SetSkillHidden { name: "s17".into(), hidden: true }]);
    }

    #[test]
    fn the_style_picker_lists_default_first_and_applies_on_enter() {
        let mut snap = base();
        snap.styles = teumi_mobile_core::view::style_rows(
            &[teumi_protocol::StyleWire {
                name: "concise".into(),
                summary: "Short.".into(),
                source: "built-in".into(),
            }],
            Some("concise"),
        );
        let mut nav = Nav::default();
        nav.observe(&snap);
        let asked = nav.apply(NavStep::OpenPicker(PickerKind::Style));
        assert_eq!(asked, vec![UiAction::ListPersonas]);
        assert_eq!(nav.view().selected, 1, "the current style is preselected");
        assert_eq!(labels(&nav)[1], "concise - Short.");
        assert_eq!(nav.apply(NavStep::PickRow(0)), vec![UiAction::SetStyle("default".into())]);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn the_theme_picker_applies_once_and_restore_is_not_remembered() {
        let mut nav = settings_nav(&base());
        nav.apply(NavStep::OpenPicker(PickerKind::Theme));
        assert_eq!(labels(&nav), ["oculus dark", "oculus light", "system"]);
        assert!(nav.view().picker[2].current, "the theme in use is marked");
        assert!(nav.apply(NavStep::PickRow(0)).is_empty());
        let change = nav.view().theme_change;
        assert_eq!(change, ThemeChange { seq: 1, choice: Choice::Dark, remember: true });
        assert_eq!(nav.top(), Screen::Settings);
        let view = nav.view();
        assert!(view.settings.iter().any(|r| r.line() == "theme: oculus dark"));
        nav.restore_theme(Choice::Light);
        assert_eq!(
            nav.view().theme_change,
            ThemeChange { seq: 2, choice: Choice::Light, remember: false }
        );
    }

    #[test]
    fn d_asks_before_removing_a_rule_and_the_confirmation_sends_the_remove() {
        let mut s = base();
        s.rules = vec!["allow read".into(), "deny bash(rm -rf *)".into()];
        let mut nav = settings_nav(&s);
        let row = nav.settings.iter().position(|r| r.line() == "rules: deny bash(rm -rf *)");
        let row = row.expect("the rule row");
        nav.apply(NavStep::Move(row as isize - nav.selected() as isize));
        assert!(nav.settings_removable());
        nav.apply(NavStep::AskSettingRemove(row));
        assert_eq!(nav.view().confirm.as_deref(), Some("remove rules: deny bash(rm -rf *)? y / n"));
        assert_eq!(nav.apply(NavStep::Confirm), vec![UiAction::RemoveRule(1)]);
        assert!(!nav.confirming());
    }

    #[test]
    fn bare_allow_and_deny_open_settings_on_their_list_and_d_removes_from_there() {
        let mut s = base();
        s.allow_tools = vec!["bash".into()];
        s.deny_tools = vec!["webfetch".into()];
        let mut nav = Nav::default();
        nav.observe(&s);
        nav.apply(NavStep::OpenToolList(false));
        assert_eq!(nav.top(), Screen::Settings);
        assert_eq!(nav.settings[nav.selected()].line(), "deny: webfetch");
        nav.apply(NavStep::AskSettingRemove(nav.selected()));
        assert!(nav.view().confirm.is_some(), "the removal asks first");
        nav.apply(NavStep::OpenToolList(true));
        assert_eq!(nav.settings[nav.selected()].line(), "allow: bash");
    }

    #[test]
    fn allow_and_deny_entries_are_removable_through_the_tool_lists() {
        let mut s = base();
        s.allow_tools = vec!["bash".into()];
        s.deny_tools = vec!["webfetch".into()];
        let nav = settings_nav(&s);
        let allow = nav.settings.iter().position(|r| r.line() == "allow: bash").expect("allow row");
        let deny =
            nav.settings.iter().position(|r| r.line() == "deny: webfetch").expect("deny row");
        assert_eq!(
            nav.settings[allow].remove,
            Some(UiAction::RemoveToolRule { allow: true, tool: "bash".into() })
        );
        assert_eq!(
            nav.settings[deny].remove,
            Some(UiAction::RemoveToolRule { allow: false, tool: "webfetch".into() })
        );
        assert!(nav.settings.iter().all(|r| r.label != "allow" || r.remove.is_some()));
    }

    #[test]
    fn long_settings_scroll_with_the_selection() {
        let mut s = base();
        s.remembered = (0..40).map(|i| format!("tool{i} run")).collect();
        let mut nav = settings_nav(&s);
        assert_eq!(nav.view().settings_start, 0);
        nav.apply(NavStep::Move(100));
        let view = nav.view();
        assert_eq!(view.selected, view.settings.len() - 1);
        assert_eq!(view.settings_start + SETTING_ROWS, view.settings.len());
    }

    #[test]
    fn a_secret_opens_its_field_on_settings_and_the_field_closes_first() {
        let mut s = base();
        s.secrets = vec!["A_TOKEN".into(), "B_TOKEN".into()];
        let mut nav = Nav::default();
        nav.observe(&s);
        nav.apply(NavStep::OpenSecrets(None));
        assert_eq!(nav.settings[nav.selected()].line(), "secrets: A_TOKEN");
        assert!(!nav.auth_keying());
        // Enter on a row replaces its value; `d` takes it away.
        assert_eq!(
            nav.settings[nav.selected()].action,
            Some(UiAction::Nav(NavStep::OpenSecrets(Some("A_TOKEN".into()))))
        );
        nav.apply(NavStep::OpenSecrets(Some("B_TOKEN".into())));
        assert_eq!(nav.settings[nav.selected()].line(), "secrets: B_TOKEN");
        assert!(nav.auth_keying());
        nav.apply(NavStep::AuthCancelKey);
        assert_eq!((nav.top(), nav.auth_keying()), (Screen::Settings, false));
        nav.apply(NavStep::AskSettingRemove(nav.selected()));
        assert_eq!(nav.apply(NavStep::Confirm), vec![UiAction::ForgetSecret("B_TOKEN".into())]);
        // One that does not exist yet, then back to the chat.
        nav.apply(NavStep::OpenSecrets(Some("NEW".into())));
        assert_eq!(nav.view().secret_key.as_deref(), Some("NEW"));
        nav.apply(NavStep::Back);
        assert_eq!((nav.top(), nav.view().secret_key), (Screen::Chat, None));
    }

    #[test]
    fn a_remembered_command_is_listed_in_words_and_removed_by_its_entry() {
        let mut s = base();
        s.remembered = vec!["cargo test".into(), "=rm -rf dist".into()];
        let mut nav = settings_nav(&s);
        let row = nav
            .settings
            .iter()
            .position(|r| r.line() == "allowed commands: rm -rf dist (exactly)")
            .expect("the command's row");
        nav.apply(NavStep::Move(row as isize - nav.selected() as isize));
        nav.apply(NavStep::AskSettingRemove(row));
        assert_eq!(
            nav.apply(NavStep::Confirm),
            vec![UiAction::ForgetCommand("=rm -rf dist".into())]
        );
    }

    #[test]
    fn the_help_tabs_switch_and_the_rows_scroll_within_the_tab() {
        let mut nav = Nav::default();
        nav.apply(NavStep::Open(Screen::Help));
        assert_eq!(nav.view().help_tab, HelpTab::General);
        nav.apply(NavStep::HelpCycle(1));
        assert_eq!(nav.view().help_tab, HelpTab::Commands);
        let total = nav.view().help_rows.len();
        assert!(total > HELP_VISIBLE, "the commands tab scrolls");
        nav.apply(NavStep::HelpScroll(1000));
        assert_eq!(nav.view().help_scroll, total - HELP_VISIBLE, "scroll stops at the last row");
        assert_eq!(nav.view().help_rows.len(), total);
        nav.apply(NavStep::HelpEdge(true));
        assert_eq!(nav.view().help_scroll, 0);
        nav.apply(NavStep::HelpEdge(false));
        nav.apply(NavStep::HelpTo(HelpTab::Shortcuts));
        assert_eq!(nav.view().help_scroll, 0, "a new tab starts at its top");
        nav.apply(NavStep::HelpCycle(-1));
        assert_eq!(nav.view().help_tab, HelpTab::Commands);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
    }
}

#[cfg(test)]
mod persona_task_auth_tests {
    use super::*;
    use teumi_mobile_core::view::{TaskRowView, AUTH_NOT_CONFIGURED};
    use teumi_protocol::{AuthProviderWire, SessionMetaWire};

    fn persona(name: &str, text: &str, current: bool) -> PersonaRowView {
        PersonaRowView { name: name.into(), text: text.into(), current }
    }

    #[allow(clippy::field_reassign_with_default)]
    fn task_snapshot(count: u128) -> ViewModelSnapshot {
        let mut s = ViewModelSnapshot::default();
        s.sessions = (1..=count)
            .map(|n| SessionMetaWire {
                forked_from: None,
                id: Uuid::from_u128(n),
                title: "t".into(),
                created_at: String::new(),
                updated_at: String::new(),
                message_count: 0,
                working_dir: None,
                task_branch: Some(format!("task/{n}")),
                task_state: Some("idle".into()),
                pinned: false,
                subagent: false,
            })
            .collect();
        s.task_rows = (1..=count)
            .map(|n| TaskRowView {
                session_id: Uuid::from_u128(n),
                text: format!("task {n} - task/{n} - idle"),
                summary: String::new(),
            })
            .collect();
        s
    }

    #[allow(clippy::field_reassign_with_default)]
    fn providers(status: &str) -> ViewModelSnapshot {
        let mut s = ViewModelSnapshot::default();
        s.providers = vec![AuthProviderWire {
            id: "anthropic".into(),
            label: "Anthropic".into(),
            status: status.into(),
            oauth_capable: true,
            accounts: Vec::new(),
        }];
        s
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn the_agent_picker_asks_for_personas_and_lists_their_text_with_the_current_marked() {
        let mut nav = Nav::default();
        let mut s = ViewModelSnapshot::default();
        s.personas = vec![
            persona("planner", "planner - plans the work", false),
            persona("reviewer", "reviewer", true),
        ];
        nav.observe(&s);
        assert_eq!(nav.apply(NavStep::OpenPicker(PickerKind::Agent)), vec![UiAction::ListPersonas]);
        let view = nav.view();
        let labels: Vec<&str> = view.picker.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, [PERSONA_CLEAR_LABEL, "planner - plans the work", "reviewer"]);
        assert!(!view.picker[1].current && view.picker[2].current);
        assert_eq!(nav.apply(NavStep::PickRow(1)), vec![UiAction::SetPersona("planner".into())]);
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn the_agent_clear_row_is_marked_only_when_no_persona_is_set_and_sends_an_empty_name() {
        let mut nav = Nav::default();
        let mut s = ViewModelSnapshot::default();
        s.personas = vec![persona("reviewer", "reviewer", false)];
        s.persona = Some("reviewer".into());
        nav.observe(&s);
        nav.apply(NavStep::OpenPicker(PickerKind::Agent));
        assert!(!nav.view().picker[0].current);
        assert_eq!(nav.apply(NavStep::PickRow(0)), vec![UiAction::SetPersona(String::new())]);

        s.persona = None;
        nav.observe(&s);
        nav.apply(NavStep::OpenPicker(PickerKind::Agent));
        assert!(nav.view().picker[0].current);
        assert_eq!(nav.view().picker_note, "");
    }

    #[test]
    fn the_agent_picker_shows_none_until_the_personas_arrive() {
        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot::default());
        nav.apply(NavStep::OpenPicker(PickerKind::Agent));
        let labels: Vec<String> = nav.view().picker.iter().map(|r| r.label.clone()).collect();
        assert_eq!(labels, vec![PERSONA_CLEAR_LABEL.to_string(), PICKER_NONE_LABEL.to_string()]);
        assert!(!nav.view().picker[1].enabled);
        assert!(nav.apply(NavStep::PickRow(1)).is_empty());
    }

    #[test]
    fn no_picker_shows_a_note_and_the_mode_picker_has_no_clear_row() {
        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot::default());
        nav.apply(NavStep::OpenPicker(PickerKind::Agent));
        assert_eq!(nav.view().picker_note, "");
        nav.apply(NavStep::Back);
        nav.apply(NavStep::OpenPicker(PickerKind::Mode));
        assert_eq!(nav.view().picker_note, "");
        assert!(nav.view().picker.iter().all(|r| r.label != PERSONA_CLEAR_LABEL));
    }

    #[test]
    fn the_tasks_screen_shows_the_core_rows_and_their_summaries() {
        let mut s = task_snapshot(1);
        s.task_rows[0].summary = "ahead 3 - 1 file (+120 -14)".into();
        let mut nav = Nav::default();
        nav.observe(&s);
        nav.apply(NavStep::Open(Screen::Tasks));
        let view = nav.view();
        assert_eq!(view.tasks[0].text, "task 1 - task/1 - idle");
        assert_eq!(view.tasks[0].summary, "ahead 3 - 1 file (+120 -14)");
    }

    #[test]
    fn the_refresh_timer_waits_five_seconds_and_runs_only_on_the_tasks_screen() {
        let mut nav = Nav::default();
        nav.observe(&task_snapshot(2));
        assert!(nav.apply(NavStep::Open(Screen::Tasks)).contains(&UiAction::RefreshTaskStatuses));
        let base = Instant::now();
        assert!(!nav.task_refresh_due(base + Duration::from_secs(4)), "the open just asked");
        assert!(nav.task_refresh_due(base + Duration::from_secs(6)));
        assert!(!nav.task_refresh_due(base + Duration::from_secs(7)));
        assert!(nav.task_refresh_due(base + Duration::from_secs(12)));
    }

    #[test]
    fn no_refresh_is_issued_while_another_screen_is_showing() {
        let mut nav = Nav::default();
        nav.observe(&task_snapshot(2));
        let base = Instant::now();
        assert!(!nav.task_refresh_due(base + Duration::from_secs(60)));
        nav.apply(NavStep::Open(Screen::Sessions));
        assert!(!nav.task_refresh_due(base + Duration::from_secs(120)));
    }

    #[test]
    fn a_move_past_the_refreshed_batch_asks_for_the_next_batch() {
        let mut nav = Nav::default();
        nav.observe(&task_snapshot(12));
        nav.apply(NavStep::Open(Screen::Tasks));
        assert!(!nav.apply(NavStep::Move(5)).contains(&UiAction::RefreshTaskStatuses));
        assert!(nav.apply(NavStep::Move(5)).contains(&UiAction::RefreshTaskStatuses));
    }

    #[test]
    fn d_on_a_signed_in_credential_asks_then_removes_it() {
        let mut nav = Nav::default();
        nav.observe(&providers("configured"));
        nav.apply(NavStep::Open(Screen::Auth));
        nav.apply(NavStep::AskAuthRemove(0));
        assert_eq!(nav.view().confirm.as_deref(), Some("remove Anthropic credentials? y / n"));
        assert_eq!(nav.apply(NavStep::Confirm), vec![UiAction::AuthRemove("anthropic".into())]);
        assert!(!nav.confirming());
    }

    #[test]
    fn a_row_that_is_not_signed_in_offers_no_removal() {
        let mut nav = Nav::default();
        nav.observe(&providers(AUTH_NOT_CONFIGURED));
        nav.apply(NavStep::Open(Screen::Auth));
        nav.apply(NavStep::AskAuthRemove(0));
        assert_eq!(nav.view().confirm, None);
    }
}

#[cfg(test)]
mod cloud_nav_tests {
    use super::*;
    use crate::cloud::{AccountRow, RepoRow};
    use teumi_mobile_core::view::VAULT_SAVED_LABEL;

    fn account(id: &str, login: &str) -> AccountRow {
        AccountRow { id: id.into(), login: login.into(), text: format!("{login} \u{b7} token") }
    }

    fn repo(full_name: &str, branch: &str) -> RepoRow {
        RepoRow {
            full_name: full_name.into(),
            default_branch: branch.into(),
            text: full_name.into(),
        }
    }

    /// A portal-root nav with the bridge answering and one linked account.
    fn cloud_nav() -> Nav {
        let mut nav = Nav::default();
        nav.set_root(Screen::Portal);
        nav.set_cloud_available(true);
        nav.set_cloud_accounts(vec![account("a1", "octocat")]);
        nav
    }

    #[test]
    fn the_cloud_screen_opens_only_when_the_bridge_answered() {
        let mut nav = Nav::default();
        assert!(nav.apply(NavStep::Open(Screen::Cloud)).is_empty());
        assert_eq!(nav.top(), Screen::Chat);
        nav.set_cloud_available(true);
        assert_eq!(nav.apply(NavStep::Open(Screen::Cloud)), vec![UiAction::CloudRefresh]);
        assert_eq!(nav.top(), Screen::Cloud);
        // A refusal later closes the Cloud screens.
        nav.set_cloud_available(false);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn the_repo_picker_needs_an_account_and_a_pick_fills_the_run() {
        let mut nav = Nav::default();
        nav.set_cloud_available(true);
        assert!(nav.apply(NavStep::Open(Screen::CloudRepos)).is_empty(), "no account yet");
        nav = cloud_nav();
        nav.apply(NavStep::Open(Screen::Cloud));
        nav.apply(NavStep::Open(Screen::CloudRepos));
        assert_eq!(nav.top(), Screen::CloudRepos);
        nav.set_cloud_repos(vec![repo("acme/app", "main")], None, false);
        nav.apply(NavStep::PickRepo(0));
        assert_eq!(nav.top(), Screen::Cloud, "a pick closes the picker");
        let view = nav.view();
        assert_eq!(view.cloud.branch, "main", "the branch starts at the default");
        assert_eq!(
            view.cloud_start_action(),
            Some(UiAction::StartRun {
                account: "a1".into(),
                repo: "acme/app".into(),
                branch: "main".into()
            })
        );
        nav.apply(NavStep::SetBranch("dev".into()));
        assert_eq!(
            nav.view().cloud_start_action(),
            Some(UiAction::StartRun {
                account: "a1".into(),
                repo: "acme/app".into(),
                branch: "dev".into()
            })
        );
        nav.apply(NavStep::SetBranch(" ".into()));
        assert_eq!(nav.view().cloud_start_action(), None, "a blank branch starts nothing");
    }

    #[test]
    fn esc_closes_the_token_entry_before_it_leaves_the_screen() {
        let mut nav = cloud_nav();
        nav.apply(NavStep::Open(Screen::Cloud));
        nav.apply(NavStep::CloudAddOpen);
        assert!(nav.view().cloud.adding);
        nav.apply(NavStep::CloudEsc);
        assert!(!nav.view().cloud.adding);
        assert_eq!(nav.top(), Screen::Cloud);
        nav.apply(NavStep::CloudEsc);
        assert_eq!(nav.top(), Screen::Portal, "back to the portal list");
    }

    #[test]
    fn removing_an_account_asks_first_and_then_sends_the_remove() {
        let mut nav = cloud_nav();
        nav.apply(NavStep::Open(Screen::Cloud));
        nav.apply(NavStep::AskAccountRemove(0));
        assert_eq!(nav.view().confirm.as_deref(), Some("remove octocat? y / n"));
        assert_eq!(
            nav.apply(NavStep::Confirm),
            vec![UiAction::RemoveAccount("a1".into()), UiAction::CloudRefresh]
        );
    }

    #[test]
    fn the_repo_filter_is_the_query_and_it_pages_at_the_last_row() {
        let mut nav = cloud_nav();
        nav.apply(NavStep::Open(Screen::Cloud));
        nav.apply(NavStep::Open(Screen::CloudRepos));
        assert_eq!(nav.cloud_query().as_deref(), Some(""));
        nav.apply(NavStep::Filter('a'));
        assert_eq!(nav.cloud_query().as_deref(), Some("a"));
        nav.apply(NavStep::ClearFilter);
        assert_eq!(nav.cloud_query().as_deref(), Some(""));
        nav.set_cloud_repos(
            vec![repo("acme/app", "main"), repo("acme/api", "dev")],
            Some(2),
            false,
        );
        assert_eq!(nav.cloud_next_page_due(), None, "the first row is not the end");
        nav.apply(NavStep::Move(1));
        assert_eq!(nav.cloud_next_page_due(), Some(2), "the last row asks for the next page");
        nav.set_cloud_repos(vec![repo("acme/web", "main")], None, true);
        assert_eq!(nav.view().cloud.repos.len(), 3, "a later page appends");
        assert_eq!(nav.cloud_next_page_due(), None);
    }

    #[test]
    fn the_vault_sets_the_api_key_rows_and_leaves_subscriptions_alone() {
        let rows = vec![
            AuthRow {
                id: "openai".into(),
                label: "OpenAI".into(),
                status: "not configured".into(),
                oauth_capable: false,
                reuse: None,
                by_key: false,
                accounts: Vec::new(),
                account: None,
            },
            AuthRow {
                id: "anthropic".into(),
                label: "Anthropic".into(),
                status: "subscription (oauth)".into(),
                oauth_capable: true,
                reuse: None,
                by_key: false,
                accounts: Vec::new(),
                account: None,
            },
        ];
        let mut nav = Nav { auth: rows, ..Nav::default() };
        nav.set_vault(Some(vec![("openai".into(), true), ("anthropic".into(), true)]));
        assert_eq!(nav.auth[0].status, VAULT_SAVED_LABEL);
        assert_eq!(nav.auth[1].status, "subscription (oauth)");
        assert!(nav.view().vault);
        nav.set_vault(Some(vec![("openai".into(), false)]));
        assert_eq!(nav.auth[0].status, "not configured");
        nav.set_vault(None);
        assert!(!nav.view().vault);
    }
}

/// Regression tests for the 2026-11-23 review: the list window (A5), the
/// model role rows (A7) and Ctrl+A across agents (A9a).
#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::screens::{MODEL_SLOTS, SESSION_SLOTS};
    use teumi_mobile_core::view::{AgentRowView, ModelRowView};
    use teumi_mobile_core::SessionMetaWire;

    fn models(count: usize) -> ViewModelSnapshot {
        ViewModelSnapshot {
            models: (0..count)
                .map(|i| ModelRowView {
                    id: format!("model-{i:02}"),
                    provider: "p".into(),
                    text: format!("model-{i:02} - p"),
                    available: true,
                    current: i == 0,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn sessions(count: u128) -> ViewModelSnapshot {
        let sessions: Vec<SessionMetaWire> = (0..count)
            .map(|n| SessionMetaWire {
                forked_from: None,
                id: Uuid::from_u128(n + 1),
                title: format!("session {n:02}"),
                created_at: String::new(),
                updated_at: String::new(),
                message_count: 1,
                task_branch: None,
                task_state: None,
                working_dir: None,
                pinned: false,
                subagent: false,
            })
            .collect();
        ViewModelSnapshot {
            session_rows: sessions.iter().map(|m| m.title.clone()).collect(),
            sessions,
            ..Default::default()
        }
    }

    fn shown_ids(nav: &Nav) -> Vec<String> {
        nav.view().models.into_iter().map(|m| m.model).collect()
    }

    /// The view holds one screen of rows around the selection, and its
    /// `selected` is the row inside that window.
    #[test]
    fn the_model_list_window_follows_the_selection() {
        let mut nav = Nav::default();
        nav.observe(&models(40));
        nav.apply(NavStep::Open(Screen::Models));
        let view = nav.view();
        assert_eq!(view.models.len(), MODEL_SLOTS);
        assert_eq!((view.models[0].model.as_str(), view.selected), ("model-00", 0));
        // Inside the window nothing scrolls.
        nav.apply(NavStep::Move(MODEL_SLOTS as isize - 1));
        assert_eq!(nav.view().models[0].model, "model-00");
        assert_eq!(nav.view().selected, MODEL_SLOTS - 1);
        // One past the last row scrolls by one; the selection stays on the
        // last drawn row.
        nav.apply(NavStep::Move(1));
        let view = nav.view();
        assert_eq!(view.models[0].model, "model-01");
        assert_eq!(view.selected, MODEL_SLOTS - 1);
        assert_eq!(view.models[view.selected].model, format!("model-{MODEL_SLOTS:02}"));
        assert_eq!(
            nav.selected_model().as_deref(),
            Some(view.models[view.selected].model.as_str())
        );
        assert_eq!(nav.selected(), view.selected, "the keys' index is the window row");
        // The end of the list, then back up: the window moves only when the
        // selection leaves it.
        nav.apply(NavStep::Move(100));
        assert_eq!(shown_ids(&nav).last().map(String::as_str), Some("model-39"));
        assert_eq!(nav.view().selected, MODEL_SLOTS - 1);
        nav.apply(NavStep::Move(-3));
        assert_eq!(shown_ids(&nav).last().map(String::as_str), Some("model-39"));
        assert_eq!(nav.view().selected, MODEL_SLOTS - 4);
        nav.apply(NavStep::Move(-100));
        assert_eq!((nav.view().models[0].model.as_str(), nav.view().selected), ("model-00", 0));
    }

    /// The filter shrinks the list: the window returns to its start.
    #[test]
    fn a_shorter_list_resets_the_window() {
        let mut nav = Nav::default();
        nav.observe(&models(40));
        nav.apply(NavStep::Open(Screen::Models));
        nav.apply(NavStep::Move(39));
        for c in "model-0".chars() {
            nav.apply(NavStep::Filter(c));
        }
        let view = nav.view();
        assert_eq!(view.models.len(), 10);
        assert_eq!(view.models[0].model, "model-00");
        assert!(view.selected < view.models.len());
    }

    /// Sessions use the same window; a list on a screen below the top one
    /// is left whole.
    #[test]
    fn the_session_list_window_follows_the_selection_too() {
        let snapshot = sessions(30);
        let mut nav = Nav::default();
        nav.observe(&snapshot);
        assert_eq!(nav.view().sessions.len(), 30, "not on top: not cut");
        nav.apply(NavStep::Open(Screen::Sessions));
        nav.apply(NavStep::Move(20));
        let view = nav.view();
        assert_eq!(view.sessions.len(), SESSION_SLOTS);
        assert_eq!(view.total, 30);
        assert_eq!(view.selected, SESSION_SLOTS - 1);
        assert_eq!(view.sessions[view.selected].text, "session 20");
        assert_eq!(nav.selected_session(), Some(Uuid::from_u128(21)));
    }

    /// A row index from the view (a tap, or the selected row's key) names
    /// a row of the window, not of the whole list.
    #[test]
    fn a_row_index_of_a_scrolled_list_is_the_row_shown_there() {
        let mut nav = Nav::default();
        nav.observe(&sessions(30));
        nav.apply(NavStep::Open(Screen::Sessions));
        nav.apply(NavStep::Move(25));
        let view = nav.view();
        let third = view.sessions[2].clone();
        assert_ne!(third.text, "session 02", "the list is scrolled");
        nav.apply(NavStep::AskDelete(2));
        assert_eq!(
            nav.apply(NavStep::Confirm),
            vec![UiAction::DeleteSession(third.id), UiAction::ListSessions]
        );
    }

    /// A7: Settings lists the four model roles, unset ones as `router`.
    #[test]
    fn settings_show_the_four_model_roles() {
        let roles =
            teumi_types::ModelRoles { plan: Some("plan-model".into()), ..Default::default() };
        let snapshot = ViewModelSnapshot {
            model_roles: teumi_mobile_core::view::model_role_rows(&roles),
            ..Default::default()
        };
        let rows: Vec<String> = settings_rows(&snapshot).iter().map(SettingRow::line).collect();
        for want in [
            "plan model: plan-model",
            "subagent model: router",
            "critic model: router",
            "summary model: router",
        ] {
            assert!(rows.iter().any(|r| r == want), "{want} missing from {rows:?}");
        }
    }

    /// A9a: Ctrl+A on the agent screen moves to the next agent and wraps.
    #[test]
    fn ctrl_a_walks_every_agent() {
        let agent = |id: &str, running: bool| AgentRowView {
            id: id.into(),
            label: id.into(),
            text: id.into(),
            state: Default::default(),
            state_word: String::new(),
            running,
            session_id: None,
            ..Default::default()
        };
        let snapshot = ViewModelSnapshot {
            agents: vec![agent("a", false), agent("b", true), agent("c", true)],
            ..Default::default()
        };
        let mut nav = Nav::default();
        nav.observe(&snapshot);
        // From Chat: the first running agent.
        assert_eq!(nav.next_agent().as_deref(), Some("b"));
        nav.apply(NavStep::OpenAgent("b".into()));
        assert_eq!(nav.top(), Screen::Agent);
        for want in ["c", "a", "b"] {
            let next = nav.next_agent().expect("another agent");
            assert_eq!(next, want);
            nav.apply(NavStep::OpenAgent(next));
            assert_eq!(nav.view().agent.map(|a| a.id), Some(want.to_string()));
        }
        // Still one screen deep: Back returns to Chat.
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
        // A lone agent has no next one.
        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot { agents: vec![agent("a", true)], ..Default::default() });
        nav.apply(NavStep::OpenAgent("a".into()));
        assert_eq!(nav.next_agent(), None);
    }

    #[test]
    fn a_helpers_work_is_read_while_it_runs_and_stays_at_hand_after_the_turn() {
        let session = Uuid::from_u128(7);
        let agent = |running: bool, text: &str| AgentRowView {
            id: "a".into(),
            text: text.into(),
            running,
            session_id: Some(session.to_string()),
            ..Default::default()
        };
        let live =
            |row: AgentRowView| ViewModelSnapshot { agents: vec![row], ..Default::default() };
        let mut nav = Nav::default();
        let at = Instant::now();
        let after = |ms: u64| at + Duration::from_millis(ms);
        nav.observe(&live(agent(true, "1 turn")));
        assert_eq!(nav.helper_due(at), None, "its page is not open");
        nav.apply(NavStep::OpenHelpers);
        assert_eq!(nav.helper_due(at), None, "the overview needs its row only");
        nav.apply(NavStep::OpenHelper);
        assert_eq!(nav.helper_due(at), Some(session));
        assert_eq!(nav.helper_due(after(400)), None, "a second apart");
        assert_eq!(nav.helper_due(after(1100)), Some(session));
        // It ends: its last words are read too, and then no more.
        nav.observe(&live(agent(false, "2 turns")));
        assert_eq!(nav.helper_due(after(2200)), Some(session));
        assert_eq!(nav.helper_due(after(9000)), None);
        // The turn ends as well: its row moves, and its page stays open.
        let past =
            ViewModelSnapshot { past_agents: vec![agent(false, "2 turns")], ..Default::default() };
        nav.observe(&past);
        assert_eq!(nav.view().helpers.len(), 1);
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Helpers, "back to the overview");
        nav.apply(NavStep::OpenHelper);
        assert_eq!(nav.top(), Screen::Agent);
        assert_eq!(nav.helper_due(after(9100)), Some(session), "opened again, read again");
    }

    #[test]
    fn the_overview_lists_every_helper_and_keeps_the_chosen_one() {
        let agent = |id: &str, parent: Option<&str>, running: bool| AgentRowView {
            id: id.into(),
            label: id.into(),
            running,
            parent_id: parent.map(Into::into),
            ..Default::default()
        };
        let past = vec![agent("old", None, false), agent("newer", None, false)];
        let snap = |now| ViewModelSnapshot {
            past_agents: past.clone(),
            agents: now,
            ..Default::default()
        };
        let mut nav = Nav::default();
        nav.observe(&snap(vec![
            agent("done", None, false),
            agent("lead", None, true),
            agent("child", Some("lead"), true),
        ]));
        nav.apply(NavStep::OpenHelpers);
        let rows = |nav: &Nav| -> Vec<(String, usize, bool)> {
            let rows = nav.view().helpers;
            rows.into_iter().map(|r| (r.agent.id, r.depth, r.at_work)).collect()
        };
        let row = |id: &str, depth, at_work| (id.to_string(), depth, at_work);
        assert_eq!(
            rows(&nav),
            [
                row("lead", 0, true),
                row("child", 1, true),
                row("done", 0, false),
                row("newer", 0, false),
                row("old", 0, false),
            ]
        );
        // The second is chosen, and asks before it is stopped.
        nav.apply(NavStep::Move(1));
        nav.apply(NavStep::AskKill);
        assert!(nav.view().confirm.is_some_and(|text| text.contains("child")));
        assert_eq!(nav.apply(NavStep::Confirm), vec![UiAction::KillAgent("child".into())]);
        // The rows move as the two end: the choice stays with the helper.
        nav.observe(&snap(vec![
            agent("done", None, false),
            agent("lead", None, false),
            agent("child", Some("lead"), false),
            agent("next", None, true),
        ]));
        let view = nav.view();
        assert_eq!(view.helpers[0].agent.id, "next");
        assert_eq!(view.helpers[view.selected].agent.id, "child");
        nav.apply(NavStep::AskKill);
        assert_eq!(nav.view().confirm, None, "one that is over is not stopped");
        // Its page, then the one after it, and back on that one's row.
        nav.apply(NavStep::OpenHelper);
        assert_eq!(nav.view().agent.map(|a| a.id).as_deref(), Some("child"));
        nav.apply(NavStep::HelperStep(1));
        nav.apply(NavStep::Back);
        let view = nav.view();
        assert_eq!(view.helpers[view.selected].agent.id, "done");
        nav.apply(NavStep::Back);
        assert_eq!(nav.top(), Screen::Chat);
    }

    #[test]
    fn an_overview_without_helpers_opens_and_does_nothing() {
        let mut nav = Nav::default();
        nav.observe(&ViewModelSnapshot::default());
        nav.apply(NavStep::OpenHelpers);
        assert_eq!(nav.top(), Screen::Helpers);
        for step in [NavStep::Move(1), NavStep::AskKill, NavStep::OpenHelper] {
            assert_eq!(nav.apply(step), Vec::new());
            assert_eq!(nav.top(), Screen::Helpers);
        }
    }
}
