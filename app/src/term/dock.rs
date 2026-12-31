//! What sits under the conversation: a question that waits for you, the
//! commands you are typing, what is queued, and the box you type in. Below
//! it one line says what is going on and which keys matter now.

use teumi_mobile_core::ask::{answer_text, ask_title};
use teumi_mobile_core::view::{approval_deadline_note, StatusKind};
use teumi_mobile_core::{PendingApprovalView, ViewModelSnapshot};
use teumi_protocol::Decision;
use teumi_view::errors::{explain, Failure, Fix};

use super::editor::{self, Editor};
use super::ink::{Band, Ink, Palette};
use super::row::{boxed, clip_text, gap, row, runs_width, t, width, wrap, wrapped, Row, Run};
use super::{waiting, words, Scene};
use crate::chat::UiAction;
use crate::mascot::Sprite;
use crate::nav::{NavStep, NavView, Screen};
use crate::suggest;

/// Rows of commands on show.
pub const MENU: usize = 8;
/// The typing box grows to this many lines.
const BOX_LINES: usize = 12;
/// Columns of the box that are not text: the margins, the mark, the edges and
/// what is inside them.
const BOX_EDGE: usize = 8;

/// One answer to what waits: its words, its key, and what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    pub key: &'static str,
    pub action: UiAction,
}

/// What waits for you, and answers to Up, Down and Enter.
#[derive(Clone, Debug)]
pub enum Question {
    Approval,
    Plan,
    Failed(Failure),
    /// The browser sign-in of this provider ended without one.
    SignIn(String),
}

/// The question on `nav`'s screen, with a key that tells it from the next.
/// `failed` is the error the last turn ended with.
pub fn question(
    s: &ViewModelSnapshot,
    nav: &NavView,
    failed: Option<&str>,
) -> Option<(String, Question)> {
    if nav.screen == Screen::Auth {
        let progress = nav.auth_progress.as_ref().filter(|p| p.stage == "failed")?;
        let open = nav.auth_shown && nav.auth_key.is_none();
        return open.then(|| {
            (format!("signin:{}", progress.message), Question::SignIn(progress.provider.clone()))
        });
    }
    if nav.screen != Screen::Chat {
        return None;
    }
    if let Some(p) = &s.pending_approval {
        return Some((format!("approval:{}", p.request_id), Question::Approval));
    }
    if s.plan_pending.is_some() {
        return Some(("plan".into(), Question::Plan));
    }
    let line = failed.filter(|_| !s.running && s.side.is_none())?;
    // The words of the provider say more than the one line made of them.
    let raw = s.raw_error.as_deref().filter(|_| s.last_error.as_deref() == Some(line));
    let raw = raw.unwrap_or(line);
    let failure = explain(raw, |id| words::provider_in(s, id));
    Some((format!("failed:{}:{raw}", s.history.len()), Question::Failed(failure)))
}

/// The keys of an approval's answers, in the protocol's order.
fn approval_key(decision: Decision) -> &'static str {
    match decision {
        Decision::AllowOnce => "y",
        Decision::AllowAll => "a",
        Decision::AllowTool => "s",
        Decision::AllowCommand => "c",
        Decision::Deny => "n",
    }
}

/// The answers, in the order they are listed: the narrowest yes first, and
/// no last. The protocol's order stays the keys'.
pub fn answers(s: &ViewModelSnapshot, question: &Question) -> Vec<Answer> {
    match question {
        Question::Approval => {
            let Some(p) = &s.pending_approval else { return Vec::new() };
            let mut out: Vec<Answer> = p
                .options
                .iter()
                .map(|option| Answer {
                    text: answer_text(option.decision, &p.tool, &option.label),
                    key: approval_key(option.decision),
                    action: UiAction::Decide {
                        request_id: p.request_id.clone(),
                        decision: option.decision,
                    },
                })
                .collect();
            out.sort_by_key(|answer| "ycsan".find(answer.key));
            out
        }
        Question::Plan => vec![
            Answer {
                text: "Yes, start working".into(),
                key: "y",
                action: UiAction::DecidePlan { approve: true, note: None },
            },
            Answer {
                text: "No, plan it again".into(),
                key: "r",
                action: UiAction::DecidePlan { approve: false, note: None },
            },
        ],
        Question::Failed(failure) => failure
            .fixes
            .iter()
            .map(|fix| {
                let provider = failure.provider.clone().unwrap_or_default();
                let (text, action) = match fix {
                    Fix::SignIn => (
                        format!("Sign in to {} again", words::provider_in(s, &provider)),
                        UiAction::Nav(match s.providers.iter().any(|p| p.id == provider) {
                            true => NavStep::AuthFor(provider),
                            false => NavStep::Open(Screen::Auth),
                        }),
                    ),
                    Fix::OtherModel => {
                        ("Use another model".into(), UiAction::Nav(NavStep::Open(Screen::Models)))
                    }
                    Fix::Retry => ("Try again".into(), UiAction::Retry),
                    Fix::Compact => {
                        ("Make room and go on".into(), UiAction::Compact(String::new()))
                    }
                };
                Answer { text, key: "", action }
            })
            .collect(),
        Question::SignIn(provider) => {
            let answer = |text: &str, step| Answer {
                text: text.into(),
                key: "",
                action: UiAction::Nav(step),
            };
            vec![
                answer("Try again", NavStep::AuthAgain),
                answer("Use an API key instead", NavStep::AuthByKey(provider.clone())),
                answer("Choose another account", NavStep::AuthHide),
            ]
        }
    }
}

/// The answers as rows, the chosen one marked.
pub fn answer_rows(answers: &[Answer], chosen: usize, cols: usize) -> Vec<Row> {
    let wide = answers.iter().map(|a| width(&a.text)).max().unwrap_or(0) + 4;
    let wide = wide.min(cols.saturating_sub(4));
    answers
        .iter()
        .enumerate()
        .map(|(n, answer)| {
            let on = n == chosen;
            let text = clip_text(&answer.text, wide);
            let space = " ".repeat(wide.saturating_sub(width(&text)));
            let mut runs = vec![if on { t("\u{276f} ").gold().bold() } else { t("  ") }];
            runs.push(if on { t(text).bold() } else { t(text) });
            if !answer.key.is_empty() {
                runs.push(t(format!("{space}{}", answer.key)).muted());
            }
            row(runs).on(if on { Band::Pick } else { Band::None }).hit(answer.action.clone())
        })
        .collect()
}

fn change_run(line: &str) -> Run {
    match line.get(..2) {
        Some("- ") => t(line.replacen('-', "\u{2212}", 1)).ink(Ink::Bad),
        Some("+ ") => t(line).ink(Ink::Good),
        _ => t(line).muted(),
    }
}

/// What the call would do, in at most `max` rows.
fn preview(p: &PendingApprovalView, cols: usize, max: usize) -> Vec<Row> {
    let max = max.max(1);
    let lines: Vec<Run> = if p.tool == "bash" {
        let command =
            p.arguments.get("command").and_then(|c| c.as_str()).unwrap_or(&p.args_summary);
        let clean = teumi_view::terminal_text(command).into_owned();
        clean.lines().map(|line| t(teumi_view::sanitize_display(line))).collect()
    } else {
        let change = teumi_mobile_core::view::approval_preview(&p.tool, &p.arguments, 400);
        if change.is_empty() {
            vec![t(&p.args_summary)]
        } else {
            change.iter().map(|line| change_run(&teumi_view::sanitize_display(line))).collect()
        }
    };
    let all: Vec<Vec<Run>> =
        lines.iter().flat_map(|run| wrap(std::slice::from_ref(run), cols)).collect();
    let hidden = all.len().saturating_sub(max);
    let shown = if hidden > 0 { max - 1 } else { all.len() };
    let more = all.len() - shown;
    let mut out: Vec<Row> = all.into_iter().take(shown).map(row).collect();
    if more > 0 {
        out.push(row([t(format!("\u{2026} {more} more lines")).muted()]));
    }
    out
}

/// The card of an approval or a plan.
fn card(scene: &Scene, question: &Question, cols: usize, max: usize) -> Vec<Row> {
    let s = &scene.snap;
    let inner = cols.saturating_sub(6).max(8);
    let answers = answers(s, question);
    let (title, body, hint) = match question {
        Question::Approval => {
            let Some(p) = &s.pending_approval else { return Vec::new() };
            // Title, answers, hint, their gaps and the box.
            let room = max.saturating_sub(answers.len() + 8);
            let mut body = Vec::new();
            if let Some((who, _)) = p.args_summary.strip_prefix('[').and_then(|r| r.split_once(']'))
            {
                body.push(row([t(format!("The helper {who} wants to do this.")).muted()]));
            }
            body.extend(preview(p, inner - 2, room).into_iter().map(|row| row.pad(2)));
            let title = ask_title(&p.tool, &p.arguments);
            (title, body, "Or type what to do instead")
        }
        Question::Plan => {
            let lines = s.plan_pending.as_ref().map(|p| p.lines.clone()).unwrap_or_default();
            let mut body: Vec<Row> =
                lines.iter().flat_map(|line| wrapped(&[t(line)], inner, 0)).collect();
            let room = max.saturating_sub(answers.len() + 8).max(2);
            if body.len() > room {
                let more = body.len() - room + 1;
                body.truncate(room - 1);
                body.push(row([t(format!("\u{2026} {more} more lines")).muted()]));
            }
            ("Go ahead with this plan?".into(), body, "Or type what to change")
        }
        _ => return Vec::new(),
    };
    let mut rows: Vec<Row> = wrap(&[t(title).bold()], inner).into_iter().map(row).collect();
    if !body.is_empty() {
        rows.push(gap());
        rows.extend(body);
    }
    rows.push(gap());
    rows.extend(answer_rows(&answers, scene.choice, inner));
    rows.push(gap());
    rows.push(row([t(hint).muted()]));
    boxed(rows, Ink::Gold, cols.saturating_sub(2)).into_iter().map(|row| row.pad(1)).collect()
}

/// The error a turn ended with: what happened, what to do, and the
/// provider's own words last.
pub fn failure_rows(scene: &Scene, failure: &Failure, cols: usize) -> Vec<Row> {
    let inner = cols.saturating_sub(6).max(8);
    let title = [t("\u{2717} ").ink(Ink::Bad), t(&failure.title).ink(Ink::Bad).bold()];
    let mut out = wrapped(&title, cols.saturating_sub(2), 2);
    out.extend(wrapped(&[t(&failure.what)], inner + 4, 4));
    out.push(gap());
    let answers = answers(&scene.snap, &Question::Failed(failure.clone()));
    out.extend(answer_rows(&answers, scene.choice, inner).into_iter().map(|row| {
        let band = row.band;
        let left = row.flat(runs_width(&row.left).max(38).min(inner));
        let left: Vec<Run> = left.into_iter().map(|run| run.on(band)).collect();
        Row { hit: row.hit, ..super::row::row(left) }.pad(4)
    }));
    if let Some(said) = &failure.said {
        let who = failure.provider.as_deref().map(|id| words::provider_in(&scene.snap, id));
        let who = who.map(|who| format!("{who} said: ")).unwrap_or_default();
        out.push(gap());
        let said = teumi_view::short(&teumi_view::terminal_text(said), 400);
        out.extend(wrapped(&[t(format!("{who}{said}")).muted()], inner + 4, 4));
    }
    out
}

/// Where the typed text is in the dock, for the caret and for clicks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Typing {
    /// The dock row and the column of the first shown character.
    pub y: usize,
    pub x: usize,
    /// The first shown line of the text, and how many are shown.
    pub first: usize,
    pub shown: usize,
    pub cols: usize,
    /// The caret, as a dock row and a column.
    pub caret: (usize, usize),
}

#[derive(Default)]
pub struct Dock {
    pub rows: Vec<Row>,
    pub typing: Option<Typing>,
}

impl Dock {
    fn add(&mut self, rows: Vec<Row>) {
        self.rows.extend(rows);
    }
}

/// The look of byte `at` of the message.
fn runs_of(text: &str, from: usize, to: usize, marks: &[(usize, usize, Ink)]) -> Vec<Run> {
    let mut out = Vec::new();
    let mut at = from;
    while at < to {
        let inside = marks.iter().find(|(a, b, _)| (*a..*b).contains(&at));
        let end = match inside {
            Some((_, b, _)) => *b,
            None => marks.iter().map(|(a, ..)| *a).filter(|a| *a > at).min().unwrap_or(to),
        };
        let end = end.min(to);
        let run = t(&text[at..end]);
        out.push(match inside {
            Some((.., ink)) => run.ink(*ink),
            None => run,
        });
        at = end;
    }
    out
}

/// Files, a command and folded pastes stand out in what is typed.
fn marks(e: &Editor) -> Vec<(usize, usize, Ink)> {
    let text = e.text();
    let mut out: Vec<(usize, usize, Ink)> =
        e.chips().into_iter().map(|(from, to)| (from, to, Ink::Info)).collect();
    if text.starts_with('/') {
        let end = text.find(char::is_whitespace).unwrap_or(text.len());
        let known = crate::slash::is_exact(&text[..end]);
        out.push((0, end, if known { Ink::Gold } else { Ink::Muted }));
        return out;
    }
    if text.starts_with('!') {
        return out;
    }
    let mut from = 0;
    for word in text.split_inclusive(char::is_whitespace) {
        let name = word.trim_end();
        if name.len() > 1 && name.starts_with('@') {
            out.push((from, from + name.len(), Ink::Info));
        }
        from += word.len();
    }
    out
}

/// The box you type in: a soft band three rows tall, or an outlined box
/// where the terminal has no grounds to give. `masked` draws dots.
pub fn typing_box(
    e: &mut Editor,
    placeholder: &str,
    cols: usize,
    max_lines: usize,
    masked: bool,
    palette: &Palette,
) -> (Vec<Row>, Typing) {
    let room = cols.saturating_sub(BOX_EDGE).max(4);
    e.set_cols(room);
    let dots = "\u{2022}".repeat(e.text().chars().count());
    let shell = !masked && e.text().starts_with('!');
    let text = if masked { dots.as_str() } else { e.text() };
    let caret = if masked { dots.len() } else { e.caret() };
    let lines = editor::lines(text, room);
    let (at, x) = editor::place(text, &lines, caret);
    let shown = lines.len().min(max_lines.clamp(1, BOX_LINES));
    // The caret's line is always on show.
    let first = (at + 1).saturating_sub(shown).min(lines.len() - shown);
    let marks = if masked { Vec::new() } else { marks(e) };
    let mark = if shell { t("! ").ink(Ink::Violet).bold() } else { t("\u{276f} ").gold().bold() };
    let mut rows: Vec<Row> = Vec::new();
    for (n, (from, to)) in lines[first..first + shown].iter().enumerate() {
        let mut runs = vec![if n == 0 { mark.clone() } else { t("  ") }];
        if text.is_empty() {
            runs.push(t(clip_text(placeholder, room)).muted());
        } else {
            runs.extend(runs_of(text, *from, *to, &marks));
        }
        rows.push(row(runs));
    }
    // More of it above or below: the edge says how much.
    let more = |n: usize, arrow: &str| match n {
        0 => String::new(),
        n => format!(" {arrow} {n} more "),
    };
    let above = more(first, "\u{2191}");
    let below = more(lines.len() - first - shown, "\u{2193}");
    let wide = cols.saturating_sub(2);
    let rows = if palette.banded() {
        let band = |row: Row| {
            let flat: Vec<Run> =
                row.pad(1).flat(wide).into_iter().map(|run| run.on(Band::Soft)).collect();
            super::row::row(flat).pad(1)
        };
        let edge = |said: String| band(super::row::row([t(" ")]).right([t(said).muted()]));
        let mut out = vec![edge(above)];
        out.extend(rows.into_iter().map(band));
        out.push(edge(below));
        out
    } else {
        let ink = if shell { Ink::Violet } else { Ink::Muted };
        let mut out = boxed(rows, ink, wide);
        let last = out.len() - 1;
        for (n, said, [from, to]) in [
            (0, above, ["\u{256d}", "\u{2500}\u{256e}"]),
            (last, below, ["\u{2570}", "\u{2500}\u{256f}"]),
        ] {
            if !said.is_empty() {
                let line = "\u{2500}".repeat(wide.saturating_sub(3 + width(&said)));
                out[n] = row([t(format!("{from}{line}{said}{to}")).ink(ink)]);
            }
        }
        out.into_iter().map(|row| row.pad(1)).collect()
    };
    // Both looks have one row above the text, and it starts at column 5
    // (the band has a column less before it).
    let x0 = if palette.banded() { 4 } else { 5 };
    let typing =
        Typing { y: 1, x: x0, first, shown, cols: room, caret: (1 + at - first, x0 + x.min(room)) };
    (rows, typing)
}

/// The line where the commands would be when none fits the word.
fn no_command(draft: &str, cols: usize) -> Vec<Row> {
    let text = format!("No command fits {draft}. /help lists them all.");
    let rows = vec![row([t(clip_text(&text, cols.saturating_sub(6).max(8))).muted()])];
    boxed(rows, Ink::Muted, cols.saturating_sub(2)).into_iter().map(|row| row.pad(1)).collect()
}

/// The commands or files that fit what is typed.
fn menu(items: &suggest::Items, nav: &NavView, draft: &str, cols: usize) -> Vec<Row> {
    let inner = cols.saturating_sub(6).max(8);
    let len = items.names.len();
    let start = crate::chat::slash_start(len, nav.slash_selected, MENU);
    let names: Vec<&str> = items.columns.iter().map(|(usage, _)| usage.as_str()).collect();
    let shown = start..len.min(start + MENU);
    let wide = names.get(shown.clone()).unwrap_or_default().iter().map(|n| width(n)).max();
    let wide = wide.unwrap_or(0).clamp(12, (inner / 2).max(12)) + 2;
    let mut rows: Vec<Row> = shown
        .map(|n| {
            let on = n == nav.slash_selected;
            let mark = if on { t("\u{276f} ").gold().bold() } else { t("  ") };
            let runs = match items.columns.get(n) {
                Some((usage, about)) => {
                    let usage = clip_text(usage, wide - 1);
                    let space = " ".repeat(wide.saturating_sub(width(&usage)));
                    let name = t(format!("{usage}{space}"));
                    vec![
                        mark,
                        if on { name.bold() } else { name },
                        t(words::sentence(about)).muted(),
                    ]
                }
                None => {
                    let name = t(&items.names[n]);
                    vec![mark, if on { name.bold() } else { name }]
                }
            };
            row(runs)
                .on(if on { Band::Pick } else { Band::None })
                .hit(UiAction::Nav(NavStep::Complete(items.names[n].clone())))
        })
        .collect();
    if len > MENU {
        rows.push(gap());
        let text = if items.file {
            format!("Keep typing to narrow down {len} files")
        } else if draft == "/" {
            format!("Keep typing to search all {len}")
        } else {
            format!("{len} fit, keep typing")
        };
        rows.push(row([t(text).muted()]));
    }
    boxed(rows, Ink::Muted, cols.saturating_sub(2)).into_iter().map(|row| row.pad(1)).collect()
}

fn placeholder(scene: &Scene) -> &'static str {
    let s = &scene.snap;
    if scene.nav.screen == Screen::Agent {
        return if scene.nav.agent_live {
            "Tell this helper something"
        } else {
            "This helper is done"
        };
    }
    if s.side.is_some() {
        return "Ask on the side";
    }
    match &scene.question {
        Some((_, Question::Approval)) => return "Type what to do instead",
        Some((_, Question::Plan)) => return "Type what to change",
        Some((_, Question::Failed(_))) => return "Ask something else",
        _ => {}
    }
    if s.running {
        "Add something while it works"
    } else if s.history.is_empty() {
        "What should we work on?"
    } else if s.turn_finished == Some(false) {
        "Say what to do instead"
    } else {
        "Ask for the next change"
    }
}

/// Notes, what is queued, the question or the menu, and the box.
/// `line` stands right above it, unless a menu does.
pub fn dock(
    scene: &Scene,
    e: &mut Editor,
    cols: usize,
    max: usize,
    line: Option<Row>,
    palette: &Palette,
) -> Dock {
    let s = &scene.snap;
    let mut out = Dock::default();
    let text = cols.saturating_sub(4).max(8);
    let error = scene.other_error();
    if let Some(error) = error {
        let line = words::trouble(error);
        out.add(wrapped(&[t("\u{2717} ").ink(Ink::Bad), t(line)], text + 2, 2));
    }
    if let Some(note) = s.last_note.as_ref().filter(|note| !words::noise(note)) {
        let link = note.split_whitespace().find(|w| w.starts_with("https://")).map(Into::into);
        let runs = crate::md::inline(&words::sentence(&teumi_view::terminal_text(note)))
            .into_iter()
            .map(|span| {
                let linked = span.link.is_some();
                let run = t(span.text).link(span.link.or_else(|| link.clone().filter(|_| linked)));
                if linked {
                    run.ink(Ink::Info)
                } else {
                    run.muted()
                }
            })
            .collect::<Vec<_>>();
        for line in note_lines(runs, text) {
            out.add(vec![line.pad(2)]);
        }
    }
    for (n, item) in s.queued.iter().enumerate() {
        let last = n + 1 == s.queued.len();
        let first = item.lines().next().unwrap_or_default();
        let left = vec![t("Next: ").muted(), t(teumi_view::terminal_text(first))];
        let hint = if last && e.is_empty() && scene.staged.is_empty() {
            vec![t("backspace drops it").ink(Ink::Faint)]
        } else {
            Vec::new()
        };
        out.add(vec![row(row(left).right(hint).flat(text)).pad(2)]);
    }
    let chat = scene.nav.screen == Screen::Chat;
    if let Some(confirm) = &scene.nav.confirm {
        out.add(vec![super::pages::confirm_row(confirm).pad(2), gap()]);
    }
    if !out.rows.is_empty() && !out.rows.last().is_some_and(Row::is_blank) {
        out.add(vec![gap()]);
    }
    let asks = scene.question.as_ref().map(|(_, q)| q);
    let card_shown = chat && matches!(asks, Some(Question::Approval | Question::Plan));
    if card_shown {
        if let Some(question) = asks {
            let left = max.saturating_sub(out.rows.len() + if e.is_empty() { 0 } else { 4 });
            out.add(card(scene, question, cols, left));
        }
        // Once you type, the box is there; until then the card says you can.
        if e.is_empty() && e.search.is_none() {
            return out;
        }
    }
    let items = suggest::for_draft(e.text());
    let menu_shown =
        chat && !scene.nav.slash_hidden && !items.names.is_empty() && e.search.is_none();
    if menu_shown {
        out.add(menu(&items, &scene.nav, e.text(), cols));
    } else if chat
        && !scene.nav.slash_hidden
        && e.search.is_none()
        && crate::slash::fits_none(e.text())
    {
        out.add(no_command(e.text(), cols));
    }
    // The box keeps three lines, and a part of the window is the talk's.
    let used = out.rows.len();
    let half = if crate::picture::large() { max } else { max * 3 / 5 };
    let waiting = waiting::rows(&scene.staged, e, text, half.saturating_sub(used + 5));
    out.add(waiting.into_iter().map(|r| r.pad(2)).collect());
    out.add(line.filter(|_| !menu_shown).into_iter().collect());
    let lines = max.saturating_sub(out.rows.len() + 2).max(1);
    let (rows, mut typing) = typing_box(e, placeholder(scene), cols, lines, false, palette);
    typing.y += out.rows.len();
    typing.caret.0 += out.rows.len();
    out.add(rows);
    out.typing = Some(typing);
    out
}

fn note_lines(runs: Vec<Run>, cols: usize) -> Vec<Row> {
    wrap(&runs, cols).into_iter().take(6).map(row).collect()
}

/// The bottom line: Teumi's badge, what is going on or the keys that matter
/// now, and at the right edge the model and what it may do. `file`: a file is
/// open in place of the conversation.
pub fn foot(scene: &Scene, e: &Editor, file: bool, cols: usize) -> Row {
    let s = &scene.snap;
    let narrow = cols < 84;
    let keys = |text: &str| vec![t(text).muted()];
    let left = if let Some(search) = &e.search {
        let found =
            if search.at.is_some() || search.query.is_empty() { "" } else { "  nothing found" };
        vec![
            t("Search: ").gold().bold(),
            t(&search.query),
            t(format!("{found}   ctrl+r older   enter takes it   esc")).muted(),
        ]
    } else if matches!(scene.question, Some((_, Question::Approval | Question::Plan)))
        && e.is_empty()
    {
        let mut runs = vec![t("Waiting for you").gold().bold()];
        let deadline = s.pending_approval.as_ref().and_then(|p| p.deadline_ms);
        match approval_deadline_note(deadline, teumi_view::now_epoch_ms().unwrap_or(0)) {
            Some(note) => runs.push(t(format!(", {note}")).ink(Ink::Warn)),
            None => runs.push(t("   \u{2191} \u{2193} choose   enter picks").muted()),
        }
        runs
    } else if matches!(scene.question, Some((_, Question::Approval))) {
        // With a file on show Esc closes that first.
        let esc = if file { "closes the file" } else { "says no" };
        keys(&format!("enter says no and sends this   esc {esc}"))
    } else if matches!(scene.question, Some((_, Question::Plan))) {
        keys("enter sends it as a change to the plan")
    } else if scene.menu {
        if suggest::for_draft(e.text()).file {
            keys("\u{2191} \u{2193} choose   tab puts it in   esc closes")
        } else {
            keys("\u{2191} \u{2193} choose   enter takes it   esc closes")
        }
    } else if scene.nav.screen == Screen::Agent {
        let more =
            if scene.nav.helpers.len() > 1 { "\u{2190} \u{2192} other helpers   " } else { "" };
        let own = match (&scene.nav, e.is_empty()) {
            (nav, true) if nav.agent_live => "k stops it   ",
            (nav, false) if nav.agent_live => "enter tells it   ",
            (nav, _) if nav.agent_transcript.is_some() => "o opens its own chat   ",
            _ => "",
        };
        let more = if e.is_empty() { more } else { "" };
        keys(&format!("{more}{own}esc goes back"))
    } else if s.running {
        let mut runs = vec![t("Working").bold()];
        if s.running_label != "running" && !s.running_label.is_empty() {
            runs = vec![t(words::sentence(&s.running_label)).ink(Ink::Warn).bold()];
        }
        let helpers = scene.nav.helpers.iter().any(|row| row.agent.running);
        let esc = if file { "closes the file" } else { "stops it" };
        let queue = match (e.is_empty(), narrow) {
            (_, true) => "",
            (true, _) if helpers => "   ctrl+a shows the helpers",
            (true, _) => "",
            (false, _) => "   alt+enter keeps it for after",
        };
        runs.push(t(format!(", {}   esc {esc}{queue}", scene.elapsed)).muted());
        runs
    } else if matches!(scene.question, Some((_, Question::Failed(_)))) && e.is_empty() {
        keys("\u{2191} \u{2193} choose   enter picks")
    } else if e.text().starts_with("!!") {
        keys("runs in your shell, and the model never sees it")
    } else if e.text().starts_with('!') {
        keys("runs in your shell   !! keeps it from the model")
    } else if s.side.is_some() {
        keys("enter asks   esc goes back to the chat")
    } else if let Some(notice) = scene.notice.as_ref().filter(|_| e.is_empty()) {
        vec![t(notice).gold()]
    } else if file {
        keys("enter sends   pgup pgdn scroll the file   esc closes it")
    } else if narrow {
        keys("enter sends   / commands")
    } else if e.is_empty() {
        keys("enter sends   / commands   @ files   ? keys")
    } else {
        keys("enter sends   shift+enter new line   ctrl+r old messages")
    };
    let mut right = Vec::new();
    for part in &s.status_parts {
        let text = match part.kind {
            StatusKind::Warning => words::sentence(&part.text),
            StatusKind::ContextHigh => part.text.replacen("ctx", "Memory", 1),
            _ => continue,
        };
        right.push(t(format!("{text}   ")).ink(Ink::Warn));
    }
    let does = words::mode(s.approval_mode, s.phase);
    let model = words::shown_model(s);
    let left_width = runs_width(&left) + 8;
    let long = if model.is_empty() { does.to_string() } else { format!("{model}, {does}") };
    let fits = |text: &str| left_width + runs_width(&right) + width(text) + 5 <= cols;
    let text =
        [long.as_str(), &model, does].into_iter().find(|text| !text.is_empty() && fits(text));
    right.push(t(text.unwrap_or_default()).muted());
    // Without colours there is no badge, and no room kept for one.
    if !crate::mascot::enabled() {
        return row(left).pad(2).right(right);
    }
    Row { sprite: Some((Sprite::Badge, 0)), ..row(left).pad(1).right(right) }
}
