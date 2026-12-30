//! The terminal target's screens.
//!
//! The host hands over what there is to show as one [`Scene`] ([`show`]);
//! the app's root on the terminal is one native view ([`COMPONENT`]) that
//! turns it into rows and draws them over the whole window. Every screen is
//! a function from the scene and a width to rows ([`row`]), so nothing on
//! screen has a state of its own but the lists' first row and the message
//! box ([`editor`]). What a frame put where ([`Frame`]) is kept for the
//! cursor, the links, the mouse and the repairs.

pub mod chart;
pub mod dock;
pub mod editor;
pub mod ink;
pub mod pages;
pub mod rich;
pub mod row;
pub mod side;
pub mod talk;
pub mod waiting;
pub mod words;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use nsh_platform_tui::{AppView, ComponentFactory, NativeComponent};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use teumi_mobile_core::view::AgentRowView;
use teumi_mobile_core::{ConnectionState, ViewModelSnapshot};
use teumi_view::steps::FileChange;

use crate::chat::UiAction;
use crate::nav::{NavStep, NavView, Screen};
use dock::{Question, Typing};
use ink::{Ink, Palette};
use row::{gap, paint, row, t, wrapped, Marks, Row};

/// The native view's registered name.
pub const COMPONENT: &str = "teumi/screen";

/// Everything a frame is drawn from.
#[derive(Clone, Default)]
pub struct Scene {
    pub snap: Arc<ViewModelSnapshot>,
    pub nav: NavView,
    /// Changes with the committed conversation.
    pub rev: u64,
    /// What waits for an answer, and the chosen one.
    pub question: Option<(String, Question)>,
    pub choice: usize,
    /// The error the last turn ended with.
    pub failed: Option<String>,
    /// How long the last turn ran, when the user stopped it.
    pub stopped: Option<String>,
    /// How long it ran, when it took a while.
    pub took: Option<String>,
    pub spinner: &'static str,
    pub elapsed: String,
    /// Images that go with the next message.
    pub staged: Vec<crate::chat::Staged>,
    /// Something new to know about, in the bottom line.
    pub notice: Option<String>,
    /// The commands or files that fit are listed.
    pub menu: bool,
    /// The user's own status line.
    pub custom: String,
    pub folder: Option<PathBuf>,
    /// `orders-api on main`.
    pub place: String,
}

impl Scene {
    /// An error that is not about the last turn. The notice of the first run
    /// sits in the same place; the welcome and the bottom line say it here.
    pub fn other_error(&self) -> Option<&str> {
        let error = self.snap.last_error.as_deref()?;
        let known =
            self.failed.as_deref() == Some(error) || error == teumi_view::YOLO_FIRST_RUN_NOTE;
        (!known).then_some(error)
    }
}

/// What the last frame put where.
#[derive(Clone, Default)]
pub struct Frame {
    pub marks: Marks,
    /// The cell of the caret, when something takes text.
    pub caret: Option<Position>,
    /// Where the typed text is, and which of its lines are shown.
    pub typing: Option<(Rect, Typing)>,
    /// The first row of what is under the conversation.
    pub dock: Option<u16>,
    /// The columns a drag stays in, by the cell it starts on.
    pub panes: Vec<Rect>,
}

/// The conversation as rows, kept while nothing about it changes.
struct Talk {
    key: (u64, usize, bool, bool),
    rows: Vec<Row>,
}

#[derive(Default)]
struct Stage {
    scene: Option<Scene>,
    frame: Frame,
    talk: Option<Talk>,
    files: Option<(u64, Vec<FileChange>)>,
}

static STAGE: Mutex<Option<Stage>> = Mutex::new(None);

fn stage() -> MutexGuard<'static, Option<Stage>> {
    STAGE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hands over what the next frame shows.
pub fn show(scene: Scene) {
    stage().get_or_insert_with(Stage::default).scene = Some(scene);
}

/// A new link: nothing to show yet.
pub fn reset() {
    *stage() = None;
}

/// What the last frame put where.
pub fn frame() -> Frame {
    stage().as_ref().map(|stage| stage.frame.clone()).unwrap_or_default()
}

/// The app's root on the terminal.
struct ScreenView;

impl NativeComponent for ScreenView {
    fn render(&mut self, area: Rect, buffer: &mut Buffer) {
        let mut slot = stage();
        let stage = slot.get_or_insert_with(Stage::default);
        let palette = ink::palette(stage.scene.as_ref().map(|s| s.nav.theme).unwrap_or_default());
        stage.draw(area, buffer, &palette);
    }

    fn set_props(&mut self, _: &[(Arc<str>, Option<nsh_core::JsonValue>)]) {}

    fn command(&mut self, _: &nsh_core::Command) -> bool {
        false
    }
}

/// Registers the terminal's own views with `view`, before it loads the app.
pub fn register(view: &mut AppView) {
    let factory: ComponentFactory = Box::new(|| Box::new(ScreenView));
    let _ = view.register_component(COMPONENT, factory);
}

/// The top line: where this is, and what is wrong or changed.
fn top_line(scene: &Scene, files: usize) -> Row {
    let mut place = vec![t(&scene.place).muted()];
    if !scene.snap.goal.is_empty() {
        let lead = if scene.place.is_empty() { "Goal: " } else { "   Goal: " };
        place.push(t(lead).muted());
        place.push(t(teumi_view::terminal_text(&scene.snap.goal)));
    }
    let right = match scene.snap.connection {
        ConnectionState::Connected if files == 1 => t("1 file changed").muted(),
        ConnectionState::Connected if files > 1 => t(format!("{files} files changed")).muted(),
        ConnectionState::Connected => return row(place).pad(talk::LEAD),
        // The start is quick, and the reason stands in the rows below it.
        _ => t(words::connection(&scene.snap.connection_label)).ink(Ink::Warn),
    };
    let row = row(place).pad(talk::LEAD).right([right, t(" ".repeat(talk::LEAD))]);
    if files > 0 {
        row.hit(UiAction::Nav(NavStep::OpenDiff(String::new())))
    } else {
        row
    }
}

/// `area` without its first `top` and last `bottom` rows.
fn inner(area: Rect, top: usize, bottom: usize) -> Rect {
    let top = (top as u16).min(area.height);
    let height = (area.height - top).saturating_sub(bottom as u16);
    Rect { y: area.y + top, height, ..area }
}

/// The caret and the typing area of a box whose rows start at `y0`.
fn typed(typing: &Typing, area: Rect, y0: u16) -> (Position, Rect) {
    let x = |col: usize| area.x.saturating_add(col as u16).min(area.right().saturating_sub(1));
    let y = |row: usize| y0.saturating_add(row as u16).min(area.bottom().saturating_sub(1));
    let caret = Position::new(x(typing.caret.1), y(typing.caret.0));
    let text = Rect::new(x(typing.x), y(typing.y), typing.cols as u16, typing.shown as u16);
    (caret, text.intersection(area))
}

impl Stage {
    fn draw(&mut self, area: Rect, buffer: &mut Buffer, palette: &Palette) {
        self.frame = Frame::default();
        let Some(scene) = self.scene.take() else { return };
        if area.width > 0 && area.height > 0 {
            self.compose(&scene, area, buffer, palette);
        }
        self.scene = Some(scene);
    }

    /// The files this chat changed.
    fn changed(&mut self, scene: &Scene) -> &[FileChange] {
        if self.files.as_ref().is_none_or(|(rev, _)| *rev != scene.rev) {
            self.files = Some((scene.rev, talk::all_files(&scene.snap.history)));
        }
        self.files.as_ref().map(|(_, files)| files.as_slice()).unwrap_or_default()
    }

    fn compose(&mut self, scene: &Scene, area: Rect, buffer: &mut Buffer, palette: &Palette) {
        let cols = usize::from(area.width);
        // A short window keeps its rows for the conversation.
        let top = if area.height >= 14 { 2 } else { 0 };
        let changed = self.changed(scene).len();
        let chat = matches!(scene.nav.screen, Screen::Chat | Screen::Agent)
            && scene.nav.tool_panel.is_none();
        let panel = chat && panel_shown(scene, cols);
        if top > 0 {
            let files = if panel { 0 } else { changed };
            let line = match &scene.nav.agent {
                Some(open) if scene.nav.screen == Screen::Agent => {
                    talk::helper_strip(&scene.nav.helpers, Some(&open.id), cols, scene.spinner)
                }
                _ => top_line(scene, files),
            };
            paint(&[line], inner(area, 0, 0), buffer, palette, &mut self.frame.marks);
        }
        let bottom =
            Rect { x: area.x + 2.min(area.width), width: area.width.saturating_sub(4), ..area };
        let last = usize::from(area.height) - 1;
        let foot_at = inner(bottom, last, 0);
        if !chat {
            let body = inner(area, top, if area.height > 6 { 2 } else { 1 });
            let mut page = match scene.nav.tool_panel {
                Some(at) if scene.nav.screen == Screen::Chat => pages::steps(scene, at, cols),
                _ => pages::page(scene, cols, palette),
            };
            let keys = std::mem::take(&mut page.keys);
            let typing = page.typing;
            let rows = pages::fit(&mut page, scene.nav.screen, usize::from(body.height));
            paint(&rows, body, buffer, palette, &mut self.frame.marks);
            if let Some(typing) = typing {
                let (caret, text) = typed(&typing, body, body.y);
                self.frame.caret = Some(caret);
                self.frame.typing = Some((text, typing));
            }
            self.frame.panes = vec![body];
            paint(
                &[pages::foot(&keys, usize::from(foot_at.width))],
                foot_at,
                buffer,
                palette,
                &mut self.frame.marks,
            );
            return;
        }
        let custom = usize::from(!scene.custom.is_empty() && area.height >= 10);
        if custom > 0 {
            let line = row([t(teumi_view::terminal_text(&scene.custom)).muted()]);
            paint(&[line], inner(bottom, last - 1, 1), buffer, palette, &mut self.frame.marks);
        }
        let body = inner(area, top, 1 + custom);
        let left = if panel {
            let side_cols = side::width(cols);
            let left = Rect { width: area.width - side_cols as u16, ..body };
            let rule = Rect { x: left.right(), width: 1, ..body };
            let text = Rect { x: rule.x + 2, width: side_cols as u16 - 4, ..body };
            let rules = vec![row([t("\u{2502}").ink(Ink::Faint)]); usize::from(body.height)];
            paint(&rules, rule, buffer, palette, &mut self.frame.marks);
            let files = self.changed(scene).to_vec();
            let rows = side::rows(scene, &files, usize::from(text.width), usize::from(text.height));
            paint(&rows, text, buffer, palette, &mut self.frame.marks);
            self.frame.panes = vec![left, text];
            left
        } else {
            self.frame.panes = vec![body];
            body
        };
        self.conversation(scene, left, panel, buffer, palette);
        let foot = editor::with(|e| dock::foot(scene, e, usize::from(foot_at.width)));
        paint(&[foot], foot_at, buffer, palette, &mut self.frame.marks);
    }

    /// The talk and what is under it, in `area`.
    fn conversation(
        &mut self,
        scene: &Scene,
        area: Rect,
        panel: bool,
        buffer: &mut Buffer,
        palette: &Palette,
    ) {
        let (cols, height) = (usize::from(area.width), usize::from(area.height));
        // A row of the talk stays in sight over anything.
        let mut dock =
            editor::with(|e| dock::dock(scene, e, cols, height.saturating_sub(2).max(1), palette));
        if dock.rows.len() > height {
            // Too short a window for all of it: what you type stays.
            let cut = dock.rows.len() - height;
            dock.rows.drain(..cut);
            if let Some(typing) = &mut dock.typing {
                typing.y = typing.y.saturating_sub(cut);
                typing.caret.0 = typing.caret.0.saturating_sub(cut);
            }
        }
        let dock_y = area.bottom() - dock.rows.len() as u16;
        self.frame.dock = Some(dock_y);
        let under = Rect { y: dock_y, height: dock.rows.len() as u16, ..area };
        let room = height - dock.rows.len();
        // One blank row between the talk and the box.
        let visible = room.saturating_sub(1);
        let (total, tail) = self.talk(scene, cols, panel);
        let offset = crate::chat::laid_out(total, visible);
        let kept = self.talk.as_ref().map(|talk| talk.rows.as_slice()).unwrap_or_default();
        let kept = if matches!(tail.1, Whole::Tail) { &[] } else { kept };
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(visible);
        let rows: Vec<Row> =
            kept.iter().chain(&tail.0).skip(start).take(end - start).cloned().collect();
        let talk_at =
            Rect { y: area.y + (visible - rows.len()) as u16, height: rows.len() as u16, ..area };
        paint(&rows, talk_at, buffer, palette, &mut self.frame.marks);
        if offset > 0 && room > 0 {
            let above = crate::chat::lines_above(total, offset, visible);
            let text = match above {
                0 => "The start of the chat".to_string(),
                1 => "1 line above".to_string(),
                n => format!("{n} lines above"),
            };
            let new = if crate::chat::new_below() { "new output below   " } else { "" };
            let line =
                row([t(text).muted()]).right([t(new).gold(), t("esc goes to the end").muted()]);
            let line = row(line.flat(cols.saturating_sub(4))).pad(2);
            let at = Rect { y: dock_y - 1, height: 1, ..area };
            paint(&[line], at, buffer, palette, &mut self.frame.marks);
        }
        paint(&dock.rows, under, buffer, palette, &mut self.frame.marks);
        if let Some(typing) = dock.typing {
            let (caret, text) = typed(&typing, area, dock_y);
            let takes = scene.nav.screen == Screen::Chat || scene.nav.agent_live;
            self.frame.caret = takes.then_some(caret);
            self.frame.typing = Some((text, typing));
        }
    }

    /// The rows of the talk: how many in all, and the ones after the kept
    /// conversation.
    fn talk(&mut self, scene: &Scene, cols: usize, panel: bool) -> (usize, (Vec<Row>, Whole)) {
        let s = &scene.snap;
        let folder = scene.folder.as_deref();
        let at = talk::At { cols, folder, panel, running: s.running, open: false };
        let alone = |rows: Vec<Row>| (rows.len(), (rows, Whole::Tail));
        if scene.nav.screen == Screen::Agent {
            let log = |agent: &AgentRowView| {
                let log = s.agent_log.as_ref()?;
                (agent.session_id.as_deref() == Some(log.agent.to_string().as_str())).then_some(log)
            };
            return alone(match &scene.nav.agent {
                Some(agent) => talk::helper(agent, log(agent), &at, scene.spinner),
                None => wrapped(&[t("There is no helper here.").muted()], cols, 2),
            });
        }
        if let Some(side) = &s.side {
            let mut rows = wrapped(&[t("On the side").bold()], cols, 2);
            let about = "What you ask here is not part of the chat.";
            rows.extend(wrapped(&[t(about).muted()], cols, 2));
            rows.push(gap());
            rows.extend(talk::history(
                &side.rows,
                &talk::At { panel: false, running: false, ..at },
            ));
            if side.waiting {
                rows.push(gap());
                rows.push(
                    row([t(format!("{} ", scene.spinner)).gold(), t("Thinking").muted()]).pad(2),
                );
            }
            return alone(rows);
        }
        let mut tail = talk::live(s, &scene.nav.helpers, &at, scene.spinner);
        if s.history.is_empty() && tail.is_empty() {
            return alone(talk::welcome(s, &scene.place, &at));
        }
        tail.extend(ending(scene, cols));
        let key = (scene.rev, cols, panel, s.running);
        if self.talk.as_ref().is_none_or(|talk| talk.key != key) {
            self.talk = Some(Talk { key, rows: talk::history(&s.history, &at) });
        }
        let kept = self.talk.as_ref().map_or(0, |talk| talk.rows.len());
        (kept + tail.len(), (tail, Whole::Kept))
    }
}

/// Whether the kept conversation stands before the rows.
enum Whole {
    Kept,
    Tail,
}

/// Whether the side panel shows in a window of `cols`.
fn panel_shown(scene: &Scene, cols: usize) -> bool {
    let s = &scene.snap;
    scene.nav.panel
        && scene.nav.screen == Screen::Chat
        && cols >= side::FROM
        && s.side.is_none()
        && !(s.history.is_empty() && s.live_tools.is_empty())
}

/// How a turn ended: how long a longer one took, the error, or that you
/// stopped it.
fn ending(scene: &Scene, cols: usize) -> Vec<Row> {
    let s = &scene.snap;
    if s.running {
        return Vec::new();
    }
    let mut out = vec![gap()];
    if let Some((_, Question::Failed(failure))) = &scene.question {
        out.extend(dock::failure_rows(scene, failure, cols));
        return out;
    }
    if s.history.is_empty() {
        return Vec::new();
    }
    if s.turn_finished != Some(false) {
        let done = |took: &String| row([t(format!("Done in {took}")).ink(Ink::Faint)]).pad(2);
        return scene.took.iter().flat_map(|took| [gap(), done(took)]).collect();
    }
    let text = match &scene.stopped {
        Some(after) => format!("\u{25a0} You stopped this after {after}"),
        None => "\u{25a0} This turn didn't finish".to_string(),
    };
    out.push(row([t(text).muted()]).pad(2));
    out.push(gap());
    let how = match &scene.stopped {
        Some(_) => "/retry goes on from here.",
        None => "Enter goes on from here.",
    };
    out.extend(wrapped(&[t(how).muted()], cols, 2));
    out
}
