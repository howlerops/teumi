//! Every screen but the conversation: a title, what it is for, its rows
//! (as many as fit, around the chosen one) and the keys that work here.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use teumi_mobile_core::view::{
    AuthState, OAuthProgressView, MODEL_AUTO_NAME, ROLE_CRITIC_LABEL, ROLE_PLAN_LABEL,
    ROLE_SUBAGENT_LABEL, ROLE_SUMMARY_LABEL, ROLE_UNSET_LABEL, SETTING_AGENT_LABEL,
    SETTING_ALLOW_LABEL, SETTING_AUTH_LABEL, SETTING_DENY_LABEL, SETTING_REMEMBERED_LABEL,
    SETTING_SECRETS_LABEL, SETTING_THEME_LABEL,
};
use teumi_mobile_core::{
    Phase, EFFORT_UNSET_LABEL, RULES_NONE_LABEL, SETTING_APPROVAL_LABEL, SETTING_COMPACT_LABEL,
    SETTING_CONTEXT_LABEL, SETTING_EFFORT_LABEL, SETTING_MODEL_LABEL, SETTING_PHASE_LABEL,
    SETTING_PROVIDER_LABEL, SETTING_RULES_LABEL, SETTING_SANDBOX_LABEL,
};

use teumi_types::AgentState;
use teumi_view::agents::{
    agent_tokens, agents_count, AGENTS_AT_WORK, AGENTS_NONE, AGENTS_NONE_HINT, AGENTS_OVER,
    AGENTS_TITLE,
};

use super::dock::{answer_rows, answers, typing_box, Question, Typing};
use super::editor::{self, Editor};
use super::ink::{Band, Ink, Palette};
use super::row::{clip_text, gap, row, runs_width, t, width, wrap, wrapped, Row, Run};
use super::{talk, words, Scene};
use crate::chat::UiAction;
use crate::diff::DiffTone;
use crate::help::HELP_TABS;
use crate::mascot::Sprite;
use crate::nav::{
    HelperRow, NavStep, Screen, SettingRow, COMMON_KEYS, RULES_TITLE, RULE_DRAFT_TITLE, RULE_TITLE,
    SETTING_PANEL_LABEL,
};

/// A screen before it is fitted to the window.
#[derive(Default)]
pub struct Page {
    pub head: Vec<Row>,
    /// The rows that scroll, and the ones of the chosen entry.
    pub list: Vec<Row>,
    pub at: Option<(usize, usize)>,
    /// Stays under the list.
    pub tail: Vec<Row>,
    pub keys: String,
    /// The box in the head, with rows counted from the head's first.
    pub typing: Option<Typing>,
    /// The list keeps its own first row (the steps).
    pub first: Option<usize>,
    /// The help scrolls by entries, and one may take several rows: the first
    /// row of each.
    pub entries: Vec<usize>,
}

/// The rows the page of the steps has room for, as last drawn.
static STEPS: AtomicUsize = AtomicUsize::new(12);

pub fn steps_room() -> usize {
    STEPS.load(Ordering::SeqCst)
}

/// A page's rows, fitted to `rows`: the list's window follows the choice and
/// moves no more than it must.
pub fn fit(page: &mut Page, screen: Screen, rows: usize) -> Vec<Row> {
    static FIRST: Mutex<Option<(Screen, usize)>> = Mutex::new(None);
    let mut out = std::mem::take(&mut page.head);
    let tail = std::mem::take(&mut page.tail);
    let room = rows.saturating_sub(out.len() + tail.len()).max(1);
    if page.first.is_some() && page.entries.is_empty() {
        STEPS.store(room, Ordering::SeqCst);
    }
    let list = std::mem::take(&mut page.list);
    let last = list.len().saturating_sub(room);
    if !page.entries.is_empty() {
        let fit = page.entries.iter().filter(|from| **from >= last).count();
        crate::help::set_visible(fit);
        page.first = page.first.map(|at| page.entries.get(at).copied().unwrap_or(last));
    }
    let mut kept = FIRST.lock().unwrap_or_else(|e| e.into_inner());
    let was = kept.filter(|(on, _)| *on == screen).map_or(0, |(_, first)| first);
    let first = match (page.first, page.at) {
        (Some(first), _) => first,
        (None, Some((from, to))) => {
            // A heading above the first entries stays with them.
            let from = if from <= 2 { 0 } else { from.saturating_sub(1) };
            let to = (to + 1).min(list.len());
            if from < was {
                from
            } else if to > was + room {
                to - room
            } else {
                was
            }
        }
        (None, None) => 0,
    }
    .min(last);
    *kept = Some((screen, first));
    let below = list.len().saturating_sub(first + room);
    let shown = list.len().min(room);
    out.extend(list.into_iter().skip(first).take(room));
    // What is out of sight is counted at the edge.
    let mark = |row: &mut Row, text: String| {
        // The row's own ground may reach the edge: the blanks at its end go.
        while row.left.last().is_some_and(|run| run.text.trim().is_empty()) {
            row.left.pop();
        }
        if row.right.is_empty() {
            row.right = vec![t(text).ink(Ink::Faint)];
        }
    };
    let top = out.len() - shown;
    if first > 0 && shown > 0 {
        mark(&mut out[top], format!("\u{2191} {first} more  "));
    }
    if below > 0 && shown > 1 {
        let at = out.len() - 1;
        mark(&mut out[at], format!("\u{2193} {below} more  "));
    }
    out.extend(tail);
    out
}

fn title(text: impl Into<String>, sub: &str, cols: usize) -> Vec<Row> {
    let mut out = wrapped(&[t(text).bold()], cols, 2);
    if !sub.is_empty() {
        out.extend(wrapped(&[t(sub).muted()], cols, 2));
    }
    out.push(gap());
    out
}

fn heading(text: &str) -> Row {
    row([t(text).muted()]).pad(2)
}

/// An entry of a list: its name in a column, then what goes with it.
fn entry(on: bool, name: Run, wide: usize, more: Vec<Run>, cols: usize) -> Row {
    entry_in(on, name, wide, more, cols.min(96))
}

fn entry_in(on: bool, name: Run, wide: usize, more: Vec<Run>, cols: usize) -> Row {
    let text = clip_text(&name.text, wide.saturating_sub(1));
    let space = " ".repeat(wide.saturating_sub(width(&text)));
    let name = if on { name.with(text).bold() } else { name.with(text) };
    let mut runs =
        vec![t("  "), if on { t("\u{276f} ").gold().bold() } else { t("  ") }, name, t(space)];
    runs.extend(more);
    picked(row(runs), on, cols)
}

/// The question before something goes: `Delete the chat x?   y yes   n no`.
pub fn confirm_row(text: &str) -> Row {
    let text = text.trim_end_matches(" y / n").trim();
    row([t(words::sentence(text)).gold().bold(), t("   y yes   n no").muted()])
}

/// The box that narrows a list down.
fn search(filter: &str, hint: &str, cols: usize, palette: &Palette) -> (Vec<Row>, Typing) {
    let mut e = Editor::default();
    e.set(filter);
    typing_box(&mut e, hint, cols.min(98), 1, false, palette)
}

fn settle(page: &mut Page, box_: (Vec<Row>, Typing)) {
    let (rows, mut typing) = box_;
    typing.y += page.head.len();
    typing.caret.0 += page.head.len();
    page.head.extend(rows);
    page.head.push(gap());
    page.typing = Some(typing);
}

/// The open screen.
pub fn page(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let nav = &scene.nav;
    let mut page = match nav.screen {
        Screen::Sessions => sessions(scene, cols, palette),
        Screen::Settings => settings(scene, cols, palette),
        Screen::Models => models(scene, cols, palette),
        Screen::Picker => picker(scene, cols, palette),
        Screen::Auth => auth(scene, cols, palette),
        Screen::Help => help(scene, cols),
        Screen::Diff => diff(scene, cols),
        Screen::Automations | Screen::Tasks => jobs(scene, cols, palette),
        Screen::Helpers => helpers(scene, cols),
        _ => Page::default(),
    };
    if let Some(form) = &nav.form {
        page.tail.push(gap());
        for (n, (label, value)) in form.labels.iter().zip(&form.values).enumerate() {
            let on = n == form.active;
            let caret = if on { t("\u{2588}").gold() } else { t("") };
            page.tail.push(
                row([
                    if on { t("\u{276f} ").gold().bold() } else { t("  ") },
                    t(format!("{}: ", words::sentence(label))).muted(),
                    t(value),
                    caret,
                ])
                .pad(2),
            );
        }
        if let Some(error) = &form.error {
            page.tail.extend(wrapped(&[t(words::sentence(error)).ink(Ink::Bad)], cols, 4));
        }
        page.keys = if form.labels.len() > 1 {
            "tab next   enter saves it   esc back".into()
        } else {
            "enter saves it   esc back".into()
        };
    }
    if let Some(confirm) = &nav.confirm {
        page.tail.push(gap());
        page.tail.push(confirm_row(confirm).pad(2));
        page.keys = "y yes   n no".into();
    }
    if let Some(error) = scene.other_error().filter(|_| nav.screen != Screen::Diff) {
        page.tail.push(gap());
        let line = words::trouble(error);
        page.tail.extend(wrapped(&[t("\u{2717} ").ink(Ink::Bad), t(line)], cols, 2));
    }
    if let Some(note) = nav.note.as_ref().filter(|note| !words::noise(note)) {
        page.tail.push(gap());
        page.tail.extend(wrapped(
            &[t(words::sentence(&teumi_view::terminal_text(note))).muted()],
            cols,
            2,
        ));
    }
    page
}

/// The bottom line of a page: the badge and its keys.
pub fn foot(keys: &str, cols: usize) -> Row {
    let keys = super::row::keys(keys, cols.saturating_sub(Sprite::Badge.cols() + 2));
    Row { sprite: Some((Sprite::Badge, 0)), ..row([t(keys).muted()]).pad(1) }
}

/// Every helper of the chat: the ones at work with what each does now, then
/// the ones that are over. In a narrow window what it does has its own row.
fn helpers(scene: &Scene, cols: usize) -> Page {
    let nav = &scene.nav;
    let all = &nav.helpers;
    let mut page = Page { keys: "esc goes back".into(), ..Page::default() };
    if all.is_empty() {
        page.head = title(AGENTS_TITLE, "", cols);
        page.list = wrapped(&[t(AGENTS_NONE)], cols, 2);
        page.list.extend(wrapped(&[t(AGENTS_NONE_HINT).muted()], cols, 2));
        return page;
    }
    let sum = agents_count(all.iter().map(|row| row.agent.state));
    page.head = title(AGENTS_TITLE, &sum, cols);
    let live = all.get(nav.selected).is_some_and(|row| row.agent.running);
    let stop = if live { "k stops it   " } else { "" };
    page.keys = format!("enter opens it   {stop}\u{2191} \u{2193} choose   esc goes back");

    let now = teumi_view::now_epoch_ms();
    let room = cols.min(130);
    let one_row = room >= 84;
    // `  \u{21b3} ` before a helper that another one started.
    let lead = |row: &HelperRow| match row.depth {
        0 => String::new(),
        n => format!("{}\u{21b3} ", "  ".repeat(n - 1)),
    };
    let name = |row: &HelperRow| talk::helper_name(&row.agent);
    let widest = all.iter().map(|row| width(&lead(row)) + width(&name(row))).max().unwrap_or(0);
    let names = (widest + 3).clamp(16, room * 2 / 5);
    for (n, one) in all.iter().enumerate() {
        if n == 0 || all[n - 1].at_work != one.at_work {
            if n > 0 {
                page.list.push(gap());
            }
            page.list.push(heading(if one.at_work { AGENTS_AT_WORK } else { AGENTS_OVER }));
        }
        let (agent, on) = (&one.agent, n == nav.selected);
        let lead = lead(one);
        let mut label = t(name(one));
        if on {
            label = label.bold();
        } else if !agent.running {
            label = label.muted();
        }
        let mut left = vec![
            t("  "),
            if on { t("\u{276f} ").gold().bold() } else { t("  ") },
            t(&lead).ink(Ink::Faint),
            talk::helper_mark(agent, scene.spinner),
        ];
        let tokens = match agent.tokens {
            0 => String::new(),
            n if one_row => format!("{} tokens", agent_tokens(n)),
            n => agent_tokens(n),
        };
        let time = t(agent.time(now)).muted();
        let doing = talk::helper_doing(agent);
        let rows = if one_row {
            let text = clip_text(&label.text, names.saturating_sub(width(&lead) + 2));
            let space = names.saturating_sub(width(&lead) + width(&text));
            left.extend([label.with(text), t(" ".repeat(space)), doing]);
            let size = t(format!("{:>9}{tokens:>14}", time.text)).muted();
            vec![row(left).right([t("  "), size])]
        } else if agent.state == AgentState::Done {
            // Its mark says that it is done.
            left.push(label);
            vec![row(left).right([time.with(format!("{}{tokens:>8}", time.text))])]
        } else {
            left.push(label);
            let under = [t("  "), t(" ".repeat(4 + width(&lead))), doing];
            vec![row(left).right([time]), row(under).right([t(tokens).muted()])]
        };
        let from = page.list.len();
        if on {
            page.at = Some((from, from + rows.len()));
        }
        let open = UiAction::Nav(NavStep::OpenAgent(agent.id.clone()));
        page.list.extend(rows.into_iter().map(|row| picked(row, on, room).hit(open.clone())));
    }
    // The question itself stands in the chat.
    if scene.snap.pending_approval.is_some() || scene.snap.plan_pending.is_some() {
        page.tail.push(gap());
        let text = "Something waits for your answer. Esc goes back to it.";
        page.tail.extend(wrapped(&[t(text).gold()], cols, 2));
    }
    page
}

/// `line` in `cols`, on the ground of the chosen entry when it is `on`: as
/// wide as the text column, not the window.
fn picked(line: Row, on: bool, cols: usize) -> Row {
    let band = if on { Band::Pick } else { Band::None };
    let runs = line.flat(cols.saturating_sub(2)).into_iter().enumerate();
    row(runs.map(|(n, run)| if n == 0 { run } else { run.on(band) }).collect::<Vec<_>>())
}

fn sessions(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let (nav, s) = (&scene.nav, &scene.snap);
    let mut page = Page { head: title("Earlier chats", "", cols), ..Page::default() };
    settle(&mut page, search(&nav.filter, "Type to search", cols, palette));
    page.keys = if nav.filter.is_empty() {
        "enter opens it   n new chat   p pins   d deletes   esc back".into()
    } else {
        "enter opens it   esc clears the search".into()
    };
    if nav.sessions.is_empty() {
        let text = match (&nav.sessions_note, nav.total) {
            // The page says what went wrong at its end.
            (Some(note), 0) if scene.other_error() == Some(note) => String::new(),
            (Some(note), 0) => words::trouble(note),
            (None, 0) => "No chats here yet.".into(),
            _ => "No chat fits that.".into(),
        };
        if !text.is_empty() {
            page.list = wrapped(&[t(text).muted()], cols, 2);
        }
        return page;
    }
    let meta = |id| s.sessions.iter().find(|meta| meta.id == id);
    let here = s.session_id.and_then(meta).and_then(|m| m.working_dir.clone());
    let now = teumi_view::now_epoch_ms().unwrap_or(0);
    let room = cols.min(120);
    let wide = room.saturating_sub(44).clamp(16, 60);
    let mut group = String::new();
    let home = std::env::var("HOME").ok();
    for (n, session) in nav.sessions.iter().enumerate() {
        let info = meta(session.id);
        let dir = info.and_then(|m| m.working_dir.clone());
        let name = if session.pinned {
            "Pinned"
        } else if dir == here {
            "This folder"
        } else {
            "Other folders"
        };
        if name != group {
            if !page.list.is_empty() {
                page.list.push(gap());
            }
            page.list.push(heading(name));
            group = name.into();
        }
        let mut more = Vec::new();
        if session.text.contains(teumi_mobile_core::view::RUNNING_LABEL)
            && !session.title.contains(teumi_mobile_core::view::RUNNING_LABEL)
        {
            more.push(t("working, ").gold());
        } else if s.session_id == Some(session.id) {
            more.push(t("open now, ").ink(Ink::Good));
        }
        let open = s.session_id == Some(session.id);
        if let Some(info) = info {
            let count = match info.message_count {
                1 => "1 message".to_string(),
                n => format!("{n} messages"),
            };
            let ago = if open { String::new() } else { words::ago(&info.updated_at, now) };
            let mut text = [ago, count]
                .iter()
                .filter(|p| !p.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if dir != here {
                if let Some(dir) = &dir {
                    let dir = teumi_mobile_core::view::display_folder(dir, home.as_deref());
                    text = format!("{text}, {dir}");
                }
            }
            if let Some(origin) = &info.forked_from {
                let from =
                    teumi_mobile_core::view::fork_origin_text(origin.session_id, origin.turn);
                text = format!("{text}, {from}");
            }
            more.push(t(text).muted());
        }
        let on = n == nav.selected;
        if on {
            page.at = Some((page.list.len(), page.list.len() + 1));
        }
        let name = if session.title.trim().is_empty() { "Untitled chat" } else { &session.title };
        page.list.push(
            entry_in(on, t(teumi_view::terminal_text(name)), wide, more, room)
                .hit(UiAction::Nav(NavStep::Attach(session.id))),
        );
    }
    page
}

/// A settings row in plain words: its group, name and value.
fn setting(scene: &Scene, at: &SettingRow) -> (&'static str, String, String) {
    const CHAT: &str = "This chat";
    const LOOK: &str = "Accounts and look";
    const PARTS: &str = "Models for the parts of a job";
    const PERMISSIONS: &str = "Permissions";
    let s = &scene.snap;
    let value = at.value.clone();
    let none =
        |text: &str| if value == RULES_NONE_LABEL { "none yet".into() } else { text.to_string() };
    let part = |name: &str| {
        let value =
            if value == ROLE_UNSET_LABEL { "chosen for you".into() } else { words::model(&value) };
        (PARTS, name.to_string(), value)
    };
    match at.label.as_str() {
        SETTING_MODEL_LABEL => (CHAT, "Model".into(), words::model(&value)),
        SETTING_PROVIDER_LABEL if s.model == MODEL_AUTO_NAME => {
            (CHAT, "From".into(), "the accounts you have".into())
        }
        SETTING_PROVIDER_LABEL => (CHAT, "From".into(), words::provider_in(s, &value)),
        SETTING_APPROVAL_LABEL => {
            (CHAT, "Before it acts".into(), words::mode(s.approval_mode, Phase::Build).into())
        }
        SETTING_PHASE_LABEL => {
            let text = match s.phase {
                Phase::Plan => "plans first, changes nothing",
                Phase::Build => "starts right away",
            };
            (CHAT, "Given a task, it".into(), text.into())
        }
        SETTING_EFFORT_LABEL => {
            let text = if value == EFFORT_UNSET_LABEL { "the model's own".into() } else { value };
            (CHAT, "Thinking effort".into(), text)
        }
        SETTING_SANDBOX_LABEL => (CHAT, "Sandbox".into(), value),
        SETTING_CONTEXT_LABEL => {
            let text = match s.context_gauge.filter(|g| g.window > 0) {
                Some(g) => format!("{}% full", g.used * 100 / g.window),
                None => "empty".into(),
            };
            (CHAT, "Memory".into(), text)
        }
        SETTING_COMPACT_LABEL => {
            (CHAT, "Make room now".into(), "sums up the older messages".into())
        }
        SETTING_AUTH_LABEL => {
            let names: Vec<String> = s
                .providers
                .iter()
                .filter(|p| teumi_mobile_core::view::auth_is_signed_in(&p.status))
                .map(|p| words::provider_in(s, &p.id))
                .collect();
            let text = if names.is_empty() { "no account yet".into() } else { names.join(", ") };
            (LOOK, "Signed in".into(), text)
        }
        SETTING_THEME_LABEL => (LOOK, "Theme".into(), theme_name(&value).into()),
        SETTING_PANEL_LABEL => (LOOK, "Side panel".into(), value),
        SETTING_AGENT_LABEL => {
            (LOOK, "Persona".into(), s.persona.clone().unwrap_or_else(|| "none".into()))
        }
        ROLE_PLAN_LABEL => part("Planning"),
        ROLE_SUBAGENT_LABEL => part("Helpers"),
        ROLE_CRITIC_LABEL => part("Review"),
        ROLE_SUMMARY_LABEL => part("Summaries"),
        SETTING_RULES_LABEL => (PERMISSIONS, "Rules".into(), none(&value)),
        SETTING_ALLOW_LABEL => (PERMISSIONS, "Tools it may always use".into(), none(&value)),
        SETTING_DENY_LABEL => (PERMISSIONS, "Tools it never uses".into(), none(&value)),
        SETTING_SECRETS_LABEL => (PERMISSIONS, "Secrets for commands".into(), none(&value)),
        SETTING_REMEMBERED_LABEL => {
            (PERMISSIONS, "Commands it may always run".into(), none(&value))
        }
        other => (PERMISSIONS, words::sentence(other), value),
    }
}

fn theme_name(name: &str) -> &'static str {
    match crate::theme::Choice::parse(name) {
        Some(crate::theme::Choice::Dark) => "dark",
        Some(crate::theme::Choice::Light) => "light",
        _ => "same as the terminal",
    }
}

fn settings(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let nav = &scene.nav;
    if let Some(name) = &nav.secret_key {
        return entry_page(
            format!("A value for {name}"),
            "Commands can use it. The model never sees it.",
            "Paste or type the value",
            cols,
            palette,
        );
    }
    let mut page = Page { head: title("Settings", "", cols), ..Page::default() };
    let mut group = "";
    for (n, setting_row) in nav.settings.iter().enumerate() {
        let (name, label, value) = setting(scene, setting_row);
        if name != group {
            if !page.list.is_empty() {
                page.list.push(gap());
            }
            page.list.push(heading(name));
            group = name;
        }
        let on = n == nav.selected;
        if on {
            page.at = Some((page.list.len(), page.list.len() + 1));
        }
        let fixed = setting_row.action.is_none() && setting_row.remove.is_none();
        let value = t(value);
        let more = vec![if fixed { value.muted() } else { value }];
        let mut line = entry(on, t(label), 30.min(cols / 2), more, cols);
        if let Some(action) = &setting_row.action {
            line = line.hit(action.clone());
        }
        page.list.push(line);
    }
    let chosen = nav.settings.get(nav.selected);
    page.keys = match chosen {
        Some(row) if row.remove.is_some() => {
            "d takes it away   \u{2191} \u{2193} choose   esc back"
        }
        Some(row) if row.action.is_none() => "\u{2191} \u{2193} choose   esc back",
        _ => "\u{2191} \u{2193} choose   enter changes it   esc back",
    }
    .into();
    page
}

fn models(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let (nav, s) = (&scene.nav, &scene.snap);
    let head = if nav.setup_lines.is_empty() {
        title("Choose a model", "It answers from your next message on.", cols)
    } else {
        let who = nav.models.first().map(|m| words::provider_in(s, &m.provider));
        let mut head = wrapped(
            &[
                t("\u{2713} ").ink(Ink::Good),
                t(match who {
                    Some(who) if !who.is_empty() => format!("You're signed in to {who}"),
                    _ => "You're signed in".to_string(),
                })
                .bold(),
            ],
            cols,
            2,
        );
        head.extend(wrapped(
            &[t("Which model should answer? You can change it any time with /model.").muted()],
            cols,
            2,
        ));
        head.push(gap());
        head
    };
    let mut page = Page { head, ..Page::default() };
    settle(&mut page, search(&nav.filter, "Type to search", cols, palette));
    let mut group: Option<String> = None;
    let mut away = false;
    let strong = s.router_defaults.as_ref().and_then(|d| d.recommended_strong.clone());
    let wide =
        nav.models.iter().map(|m| width(&words::model(&m.model))).max().unwrap_or(0).clamp(16, 40)
            + 4;
    for (n, model) in nav.models.iter().enumerate() {
        let on = n == nav.selected;
        if !model.available && !away {
            away = true;
            if !page.list.is_empty() {
                page.list.push(gap());
            }
            page.list.push(heading("Sign in to use these"));
        } else if model.available && group.as_ref() != Some(&model.provider) {
            if !page.list.is_empty() {
                page.list.push(gap());
            }
            let who = words::provider_in(s, &model.provider);
            let who =
                if who.is_empty() { "Models".to_string() } else { format!("{who}, signed in") };
            page.list.push(heading(&who));
            group = Some(model.provider.clone());
        }
        if on {
            page.at = Some((page.list.len(), page.list.len() + 1));
        }
        if !model.available {
            let count = s.models.iter().filter(|m| m.provider == model.provider).count();
            let name = words::provider_in(s, &model.provider);
            let what = match count {
                0 | 1 => words::model(&model.model),
                n => format!("{n} models"),
            };
            page.list.push(
                entry(on, t(name).muted(), wide, vec![t(what).muted()], cols)
                    .hit(UiAction::Nav(NavStep::AuthFor(model.provider.clone()))),
            );
            continue;
        }
        let mut more = Vec::new();
        if model.current {
            more.push(t("in use now").ink(Ink::Good));
        }
        let mut about: Vec<String> = Vec::new();
        if let Some(size) = model
            .text
            .split(" - ")
            .find_map(|part| part.split(" ctx").next().filter(|_| part.contains(" ctx")))
        {
            about.push(format!("{size} context"));
        }
        if strong.as_deref() == Some(&model.model) {
            about.push("recommended".into());
        }
        let shown = words::model(&model.model);
        // Two ids that read the same are told apart by the id.
        if shown != model.model
            && nav.models.iter().filter(|m| words::model(&m.model) == shown).count() > 1
        {
            about.push(model.model.clone());
        }
        if !about.is_empty() {
            let lead = if more.is_empty() { "" } else { ", " };
            more.push(t(format!("{lead}{}", about.join(", "))).muted());
        }
        page.list.push(
            entry(on, t(shown), wide, more, cols)
                .hit(UiAction::Nav(NavStep::PickModel(model.model.clone()))),
        );
    }
    if nav.models.is_empty() {
        let text = if nav.models_total == 0 {
            "Asking for the models\u{2026}"
        } else {
            "No model fits that."
        };
        page.list = wrapped(&[t(text).muted()], cols, 2);
    }
    let away = nav.models.get(nav.selected).is_some_and(|m| !m.available);
    page.keys = if away {
        "enter signs in   esc back"
    } else if nav.save_default.is_some() && nav.setup_lines.is_empty() {
        "enter uses it here   shift+s makes it the default   esc back"
    } else {
        "enter uses it   esc back"
    }
    .into();
    page
}

/// A picker's row in plain words: its name and what it means.
fn choice(kind: &str, label: &str) -> (String, String) {
    let (name, about) = match (kind, label) {
        (SETTING_APPROVAL_LABEL, "ask") => {
            ("Ask me first", "before it edits files or runs commands")
        }
        (SETTING_APPROVAL_LABEL, "yolo") => ("Work without asking", "edits and commands go ahead"),
        (SETTING_APPROVAL_LABEL, "deny") => ("Only read", "it changes nothing"),
        (SETTING_SANDBOX_LABEL, "off") => ("Off", "commands can reach the whole computer"),
        (SETTING_SANDBOX_LABEL, "seatbelt") => {
            ("Seatbelt", "for a Mac: commands stay in this folder")
        }
        (SETTING_SANDBOX_LABEL, "bwrap") => {
            ("Bubblewrap", "for Linux: commands stay in this folder")
        }
        (SETTING_EFFORT_LABEL, EFFORT_UNSET_LABEL) => ("The model's own", ""),
        (RULES_TITLE, label) if !label.starts_with("add ") => {
            let (name, about) = label.split_once(" - ").unwrap_or((label, ""));
            return (name.to_string(), about.to_string());
        }
        (SETTING_THEME_LABEL, name) => {
            return (words::capital(theme_name(name)), String::new());
        }
        _ => match label.split_once(" - ") {
            Some((name, about)) => return (words::sentence(name), about.to_string()),
            None => return (words::sentence(label), String::new()),
        },
    };
    (name.into(), about.into())
}

fn picker(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let nav = &scene.nav;
    let kind = nav.picker_title.as_str();
    let heading = match kind {
        SETTING_APPROVAL_LABEL => "Before it acts".to_string(),
        SETTING_EFFORT_LABEL => "Thinking effort".to_string(),
        SETTING_AGENT_LABEL => "Persona".to_string(),
        other => words::sentence(other),
    };
    let mut page = Page { head: title(heading, "", cols), ..Page::default() };
    if !nav.picker_note.is_empty() {
        // Of a rule, the words and what sets it off are the page.
        let rule = [RULE_TITLE, RULE_DRAFT_TITLE].contains(&kind) && !nav.picker.is_empty();
        let mut told = false;
        for line in nav.picker_note.lines().take(14) {
            told |= line.is_empty();
            let line = teumi_view::terminal_text(line);
            let line = match line.split_once(": ").filter(|_| rule && told) {
                Some((name, value)) => {
                    vec![t(format!("{name}: ")).muted(), t(value.to_string())]
                }
                None if rule => vec![t(line)],
                None => vec![t(line).muted()],
            };
            page.head.extend(wrapped(&line, cols.min(96), 2));
        }
        page.head.push(gap());
    }
    if nav.picker.len() > 8 || !nav.filter.is_empty() {
        settle(&mut page, search(&nav.filter, "Type to search", cols, palette));
    }
    let rows: Vec<(String, String)> =
        nav.picker.iter().map(|row| choice(kind, &teumi_view::terminal_text(&row.label))).collect();
    let abouts = rows.iter().any(|(_, about)| !about.is_empty());
    let wide = rows.iter().map(|(name, _)| width(name)).max().unwrap_or(0);
    let wide =
        if abouts { wide.min(cols / 3).max(16) + 3 } else { wide.min(cols.saturating_sub(24)) + 3 };
    let sync = kind == teumi_mobile_core::view::SYNC_TITLE;
    let toggles = sync || kind == teumi_mobile_core::view::SKILLS_TITLE;
    for (n, (item, (name, about))) in nav.picker.iter().zip(rows).enumerate() {
        let on = n == nav.selected;
        let mut more = Vec::new();
        if item.current {
            let text = if toggles { "on" } else { "in use now" };
            more.push(t(text).ink(Ink::Good));
            if !about.is_empty() {
                more.push(t(", ").muted());
            }
        }
        more.push(t(about).muted());
        if on {
            page.at = Some((page.list.len(), page.list.len() + 1));
        }
        let name = if item.enabled { t(name) } else { t(name).muted() };
        page.list.push(entry(on, name, wide, more, cols).hit(UiAction::Nav(NavStep::PickRow(n))));
    }
    if nav.picker.is_empty() && !nav.filter.is_empty() {
        page.list = wrapped(&[t("Nothing fits that.").muted()], cols, 2);
    }
    page.keys = if toggles {
        "\u{2191} \u{2193} choose   enter turns it on or off   esc back".into()
    } else {
        "\u{2191} \u{2193} choose   enter picks it   esc back".into()
    };
    page
}

/// A masked entry: a key, or a secret's value.
fn entry_page(name: String, sub: &str, hint: &str, cols: usize, palette: &Palette) -> Page {
    let mut page = Page { head: title(name, sub, cols), ..Page::default() };
    let typing = editor::with_secret(|e| typing_box(e, hint, cols.min(98), 2, true, palette));
    settle(&mut page, typing);
    page.keys = "enter saves it   esc back".into();
    page
}

/// Where a provider's API keys are made.
fn key_address(id: &str) -> Option<&'static str> {
    Some(match id {
        "anthropic" => "https://platform.claude.com/settings/keys",
        "openai-compat" => "https://platform.openai.com/api-keys",
        "google" => "https://aistudio.google.com/apikey",
        "groq" => "https://console.groq.com/keys",
        "openrouter" => "https://openrouter.ai/settings/keys",
        "mistral" => "https://console.mistral.ai/api-keys",
        "cerebras" => "https://cloud.cerebras.ai",
        "nvidia" => "https://build.nvidia.com",
        "zai" => "https://z.ai/manage-apikey/apikey-list",
        _ => return None,
    })
}

fn auth(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let nav = &scene.nav;
    let label = |id: &str| {
        nav.auth.iter().find(|r| r.id == id).map(|r| r.label.clone()).unwrap_or_default()
    };
    if let Some(id) = &nav.auth_key {
        let name = words::provider(id, &label(id), true);
        let mut page = entry_page(
            format!("Paste your {name} API key"),
            "It is saved on this computer only.",
            "The key stays hidden",
            cols,
            palette,
        );
        if let Some(url) = key_address(id) {
            let shown = url.trim_start_matches("https://");
            page.list = vec![row([
                t("Make one at ").muted(),
                t(shown).ink(Ink::Info).link(Some(url.into())),
            ])
            .pad(2)];
        }
        return page;
    }
    if let Some(progress) = nav.auth_progress.as_ref().filter(|_| nav.auth_shown) {
        let name = words::provider(&progress.provider, &label(&progress.provider), false);
        return if progress.stage == "failed" {
            sign_in_failed(scene, progress, &name, cols)
        } else {
            sign_in(scene, progress, &name, cols, palette)
        };
    }
    let setup = !nav.setup_lines.is_empty();
    let mut page = Page {
        head: if setup {
            title(
                "Connect an AI account",
                "Teumi needs one to work with. You can add more later.",
                cols,
            )
        } else {
            title("Your AI accounts", "Use a subscription you have, or an API key.", cols)
        },
        ..Page::default()
    };
    if nav.auth.is_empty() {
        page.list = wrapped(&[t("Asking what you can sign in to\u{2026}").muted()], cols, 2);
        page.keys = "esc back".into();
        return page;
    }
    let mut group = "";
    for (n, way) in nav.auth.iter().enumerate() {
        let name = if !way.by_key {
            "Use a subscription you have"
        } else if COMMON_KEYS.contains(&way.id.as_str()) {
            "Use an API key"
        } else {
            "Or a key from another provider"
        };
        if name != group {
            if !page.list.is_empty() {
                page.list.push(gap());
            }
            page.list.push(heading(name));
            group = name;
        }
        let on = n == nav.selected;
        if on {
            page.at = Some((page.list.len(), page.list.len() + 1));
        }
        let state = way.state(nav.auth_progress.as_ref());
        let has = holds(way, state);
        let more = if has {
            let text = if way.by_key { "key saved" } else { "signed in" };
            vec![t("\u{2713} ").ink(Ink::Good), t(text).muted()]
        } else if way.by_key {
            Vec::new()
        } else if let Some(source) = &way.reuse {
            vec![t(format!("u uses the sign-in {source} has here")).muted()]
        } else if state == AuthState::SigningIn {
            vec![t("waiting for the browser").gold()]
        } else {
            vec![t("opens your browser").muted()]
        };
        page.list.push(
            entry(on, t(words::provider(&way.id, &way.label, way.by_key)), 24, more, cols)
                .hit(UiAction::Nav(NavStep::ActivateRow(n))),
        );
    }
    let signed = nav.auth.get(nav.selected);
    let signed = signed.is_some_and(|way| holds(way, way.state(nav.auth_progress.as_ref())));
    page.keys = match (setup, signed) {
        (true, _) => "\u{2191} \u{2193} choose   enter goes on   esc skips for now",
        (false, true) => "enter signs in again   d signs out   esc back",
        (false, false) => "\u{2191} \u{2193} choose   enter goes on   esc back",
    }
    .into();
    page
}

/// Whether this way in is the one the account is signed in by.
fn holds(way: &crate::nav::AuthRow, state: AuthState) -> bool {
    match state {
        AuthState::Subscription => !way.by_key,
        AuthState::ApiKey | AuthState::Other => way.by_key,
        _ => false,
    }
}

/// `ABCD-1234` with air between its characters, so it can be read across.
fn spaced(code: &str) -> String {
    code.chars().map(String::from).collect::<Vec<_>>().join(" ")
}

fn sign_in(
    scene: &Scene,
    progress: &OAuthProgressView,
    name: &str,
    cols: usize,
    palette: &Palette,
) -> Page {
    let sub = match progress.user_code {
        Some(_) => "A browser window has opened. Type this code there:",
        None => "A browser window has opened. Say yes there.",
    };
    let mut page = Page { head: title(format!("Sign in to {name}"), sub, cols), ..Page::default() };
    if let Some(code) = &progress.user_code {
        let code = spaced(code);
        let code = if width(&code) + 16 > cols {
            progress.user_code.clone().unwrap_or_default()
        } else {
            code
        };
        let run = t(code).gold().bold();
        if palette.banded() {
            let wide = run.width() + 12;
            let line = |runs: Vec<Run>| {
                let flat: Vec<Run> =
                    row(runs).flat(wide).into_iter().map(|r| r.on(Band::Soft)).collect();
                row(flat).pad(4)
            };
            page.list.push(line(vec![t(" ")]));
            page.list.push(line(vec![t(" ".repeat(6)), run]));
            page.list.push(line(vec![t(" ")]));
        } else {
            let wide = run.width() + 8;
            let boxed = super::row::boxed(vec![row([t("  "), run])], Ink::Gold, wide);
            page.list.extend(boxed.into_iter().map(|row| row.pad(4)));
        }
        page.list.push(gap());
    }
    page.list.push(
        row([
            t(format!("{} ", scene.spinner)).gold(),
            t("Waiting for you to finish in the browser"),
        ])
        .pad(2),
    );
    page.list.push(row([t("This page moves on by itself.").muted()]).pad(2));
    if let Some(url) = &progress.url {
        page.list.push(gap());
        // A long address breaks anywhere: the whole of it is the link, and
        // `c` copies it when there is no code to copy.
        let link: std::sync::Arc<str> = url.as_str().into();
        let shown = url.trim_start_matches("https://");
        let runs = [t("No window? Open ").muted(), t(shown).ink(Ink::Info).link(Some(link))];
        let lines = wrap(&runs, cols.saturating_sub(4).min(96));
        page.list.extend(lines.into_iter().take(6).map(|line| row(line).pad(2)));
    }
    let what = if progress.user_code.is_some() { "code" } else { "address" };
    page.keys = if cols < 84 {
        format!("c copies the {what}   k use a key   esc back")
    } else {
        format!("c copies the {what}   o opens the page again   k use an API key   esc back")
    };
    page
}

fn sign_in_failed(scene: &Scene, progress: &OAuthProgressView, name: &str, cols: usize) -> Page {
    let why = words::sentence(&teumi_view::terminal_text(&progress.message));
    let expired = ["expire", "timed out", "timeout"].iter().any(|w| why.to_lowercase().contains(w));
    let (heading, sub) = if expired && progress.user_code.is_some() {
        (
            "That code ran out".to_string(),
            format!("{name} codes only last a few minutes. Nothing was saved."),
        )
    } else if expired {
        ("The sign-in took too long".to_string(), "Nothing was saved.".to_string())
    } else {
        (
            format!("You're not signed in to {name} yet"),
            "Something stopped it. Nothing was saved.".to_string(),
        )
    };
    let mut page = Page { head: title(heading, &sub, cols), ..Page::default() };
    let list = answers(&scene.snap, &Question::SignIn(progress.provider.clone()));
    page.list = answer_rows(&list, scene.choice, cols)
        .into_iter()
        .map(|r| {
            let band = r.band;
            let wide = runs_width(&r.left).max(34);
            let flat: Vec<Run> = r.flat(wide).into_iter().map(|run| run.on(band)).collect();
            Row { hit: r.hit, ..row(flat) }.pad(2)
        })
        .collect();
    if !expired && !why.is_empty() {
        page.list.push(gap());
        page.list.extend(wrapped(&[t(format!("{name} said: {why}")).muted()], cols.min(96), 2));
    }
    page.keys = "\u{2191} \u{2193} choose   enter picks   esc back".into();
    page
}

fn help(scene: &Scene, cols: usize) -> Page {
    let nav = &scene.nav;
    let mut tabs = vec![t("  ")];
    for tab in HELP_TABS {
        let on = tab == nav.help_tab;
        let label = t(format!(" {} ", tab.label()));
        tabs.push(if on {
            label.bold().on(Band::Pick).mods(ratatui::style::Modifier::UNDERLINED)
        } else {
            label.muted()
        });
        tabs.push(t(" "));
    }
    let mut page = Page { head: vec![row(tabs), gap()], ..Page::default() };
    let two: Vec<(&str, &str)> = nav
        .help_rows
        .iter()
        .map(|line| line.split_once("   ").or_else(|| line.split_once(" - ")).unwrap_or((line, "")))
        .collect();
    let wide = two.iter().filter(|(_, what)| !what.is_empty()).map(|(key, _)| width(key)).max();
    let wide = wide.unwrap_or(0).clamp(10, (cols / 3).max(10)) + 2;
    for (key, what) in two {
        page.entries.push(page.list.len());
        if what.is_empty() {
            page.list.extend(wrapped(&[t(key).bold()], cols.min(98), 2));
            continue;
        }
        let name = clip_text(key, wide - 1);
        let space = " ".repeat(wide - width(&name));
        let lines =
            wrap(&[t(words::sentence(what)).muted()], cols.min(110).saturating_sub(wide + 4));
        for (n, line) in lines.into_iter().enumerate() {
            let mut runs = if n == 0 {
                vec![t("  "), t(&name), t(&space)]
            } else {
                vec![t(" ".repeat(wide + 2))]
            };
            runs.extend(line);
            page.list.push(row(runs));
        }
    }
    page.first = Some(nav.help_scroll);
    page.keys = "tab next page   \u{2191} \u{2193} scroll   esc back".into();
    page
}

fn diff(scene: &Scene, cols: usize) -> Page {
    let pane = &scene.nav.diff;
    let mut page = Page { head: title(words::sentence(&pane.title), "", cols), ..Page::default() };
    if let Some(message) = &pane.message {
        page.list = wrapped(&[t(words::sentence(message)).muted()], cols, 2);
        page.keys = "esc back".into();
        return page;
    }
    page.list = pane
        .lines
        .iter()
        .enumerate()
        .map(|(n, line)| {
            let ink = match line.tone {
                DiffTone::File => Ink::Text,
                DiffTone::Dim => Ink::Muted,
                DiffTone::Plain => Ink::Text,
                DiffTone::Added => Ink::Good,
                DiffTone::Removed => Ink::Bad,
                DiffTone::Note => Ink::Gold,
            };
            let run = t(&line.text).ink(ink);
            let run = if line.tone == DiffTone::File { run.bold() } else { run };
            let on = n == pane.at && !pane.page;
            let mark = if on { t("\u{276f} ").gold().bold() } else { t("  ") };
            row([mark, run])
                .on(if on { Band::Pick } else { Band::None })
                .hit(UiAction::Nav(NavStep::DiffSelect(line.row)))
        })
        .collect();
    page.at = Some((pane.at, pane.at + 1));
    page.keys = if pane.page {
        "\u{2191} \u{2193} scroll   ] [ sections   esc back".into()
    } else if pane.notes > 0 {
        "n note   d takes it off   s sends the notes   ] [ files   esc back".into()
    } else {
        "\u{2191} \u{2193} move   n puts a note on a line   ] [ files   esc back".into()
    };
    page
}

fn jobs(scene: &Scene, cols: usize, palette: &Palette) -> Page {
    let nav = &scene.nav;
    let automations = nav.screen == Screen::Automations;
    let (name, sub) = if automations {
        ("On a schedule", "Teumi runs these by itself, every so often.")
    } else {
        ("Tasks", "Work in its own copy of the folder, and commands in the background.")
    };
    let mut page = Page { head: title(name, sub, cols), ..Page::default() };
    let total = if automations { nav.automations_total } else { nav.tasks_total };
    if total > 6 || !nav.filter.is_empty() {
        settle(&mut page, search(&nav.filter, "Type to search", cols, palette));
    }
    let texts: Vec<(String, String, Option<UiAction>)> = if automations {
        nav.automations.iter().map(|a| (a.text.clone(), String::new(), None)).collect()
    } else {
        let step = |(n, task): (usize, &crate::nav::TaskRow)| {
            (task.text.clone(), task.summary.clone(), Some(UiAction::Nav(task.tap_step(n))))
        };
        nav.tasks.iter().enumerate().map(step).collect()
    };
    if texts.is_empty() {
        let text = match (automations, total) {
            (true, 0) => "Nothing yet. Press a to add one.",
            (false, 0) => "Nothing yet. Press n to start one.",
            _ => "Nothing fits that.",
        };
        page.list = wrapped(&[t(text).muted()], cols, 2);
    }
    for (n, (text, summary, action)) in texts.into_iter().enumerate() {
        let on = n == nav.selected;
        let from = page.list.len();
        let text = teumi_view::terminal_text(&text).into_owned();
        let mut line = entry(on, t(text), cols.saturating_sub(6), Vec::new(), cols);
        if let Some(action) = action {
            line = line.hit(action);
        }
        page.list.push(line);
        if !summary.is_empty() {
            page.list.push(row([t(summary).muted()]).pad(6));
        }
        if on {
            page.at = Some((from, page.list.len()));
        }
    }
    if !automations && !nav.job_output.is_empty() {
        page.tail.push(gap());
        page.tail.push(heading("What it printed last"));
        for line in &nav.job_output {
            let line = teumi_view::terminal_text(line).into_owned();
            page.tail.push(
                super::rich::block(
                    vec![t(" "), t(line).muted()],
                    Vec::new(),
                    cols.saturating_sub(4),
                )
                .pad(2),
            );
        }
    }
    page.keys = if automations {
        "a adds one   d removes it   esc back".into()
    } else {
        "enter opens it   n new   m merges   x stops it   esc back".into()
    };
    page
}

/// Everything the last steps did, in full (Ctrl+T).
pub fn steps(scene: &Scene, top: usize, cols: usize) -> Page {
    let s = &scene.snap;
    let mut page = Page { head: title("What it did", "", cols), ..Page::default() };
    page.list = s
        .tool_detail
        .iter()
        .map(|line| {
            let line = teumi_view::terminal_text(line).into_owned();
            let trimmed = line.trim_start();
            let run = if trimmed.starts_with("+ ") {
                t(line).ink(Ink::Good)
            } else if trimmed.starts_with("- ") {
                t(line).ink(Ink::Bad)
            } else if line.starts_with(' ') {
                t(line).muted()
            } else {
                t(line)
            };
            row([run]).pad(2)
        })
        .collect();
    page.first = Some(top);
    page.keys = "\u{2191} \u{2193} scroll   esc back".into();
    page
}
