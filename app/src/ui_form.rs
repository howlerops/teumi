//! The web's form: the questions an answer asks (`teumi_view::questions`),
//! filled in on a card over the message box. Every field is one of its own:
//! a set of radios, a text field, or both. A set of questions is a tab.

use std::sync::Arc;

use nsh_core::element::{input, Input};
use nsh_core::prelude::*;
use teumi_view::questions::{Questions, Step};
use tokio::sync::mpsc::UnboundedSender;

use crate::chat::{token_ink, UiAction};
use crate::nav::NavView;
use crate::ui::{self, tok, Size, Variant};

/// The questions scroll past this height, and on a short window sooner, so
/// that the answer above and the controls below stay in sight.
const MOST: f32 = 360.0;
const LEAST: f32 = 120.0;
/// The card without its questions: with tabs, and with one title.
const CARD_TABS_H: f32 = 183.0;
const CARD_TITLE_H: f32 = 152.0;
const ROW_H: f32 = 44.0;
const LINE_H: f32 = 24.0;
const GAP: f32 = 8.0;
const LATER_LABEL: &str = "Not now";
const OPEN_LABEL: &str = "Open the form";

type Actions = UnboundedSender<UiAction>;

fn send(actions: &Actions, step: Step) {
    let _ = actions.send(UiAction::Answers(step));
}

/// What `read` says of the form on screen now.
fn ask<T: Default>(nav: Signal<NavView>, read: impl Fn(&Questions) -> T) -> T {
    nav.with(|n| n.questions.as_deref().map(&read)).unwrap_or_default()
}

/// Whether a form waits and is open.
pub fn open(nav: Signal<NavView>) -> bool {
    ask(nav, |form| !form.folded)
}

/// How tall the questions of the open set are drawn, in a window of `size`
/// (width, height). The transcript gives way by hand (`transcript_px`), so the
/// height is said and not left to the content.
fn questions_px(form: &Questions, size: (f32, f32)) -> f32 {
    let cols = ((size.0.min(ui::LIST_WIDTH) - 80.0) / 8.2).max(12.0) as usize;
    let more = |text: &str| (text.chars().count().div_ceil(cols).max(1) - 1) as f32 * LINE_H;
    let field = |at: usize| {
        let options = form.options(at);
        let mut tall = LINE_H + more(&form.label(at)) + GAP + ROW_H;
        if !options.is_empty() {
            let rows: f32 = options.iter().map(|option| ROW_H + 4.0 + more(option)).sum();
            tall += rows - 4.0 + GAP;
            tall += form.about(at).map_or(0.0, |about| LINE_H + more(&about) + GAP);
        }
        tall + form.wrong(at).map_or(0.0, |_| LINE_H + GAP)
    };
    let fields = form.in_set(form.set().unwrap_or(0));
    let gaps = fields.len().saturating_sub(1) as f32 * 2.0 * GAP;
    let tall = fields.map(field).sum::<f32>() + gaps;
    tall.min((size.1 - crate::ui_chat::AROUND_FORM_H - CARD_TABS_H).clamp(LEAST, MOST))
}

fn window_size() -> (f32, f32) {
    let size = window();
    (size.width.into(), size.height.into())
}

/// The height the form takes in the dock.
pub fn form_px(nav: Signal<NavView>) -> f32 {
    ask(nav, |form| match (form.folded, form.sets() > 1) {
        (true, _) => ROW_H + GAP,
        (_, true) => CARD_TABS_H + questions_px(form, window_size()),
        (_, false) => CARD_TITLE_H + questions_px(form, window_size()),
    })
}

/// The form, or the control that brings it back.
pub fn sheet(nav: Signal<NavView>, actions: Actions) -> impl IntoElement {
    let folded = actions.clone();
    view()
        .flex_col()
        .w_full()
        .child(when(
            move || open(nav),
            move || {
                nav.with_untracked(|n| n.questions.clone())
                    .map(|form| card(nav, &form, actions.clone()).into_element())
            },
        ))
        .child(when(
            move || ask(nav, |form| form.folded),
            move || ui::action(OPEN_LABEL, folded.clone(), UiAction::Answers(Step::Fold(false))),
        ))
}

/// Built once per form: what changes while it is filled in is read from
/// `nav`, so a field keeps its focus.
fn card(nav: Signal<NavView>, form: &Arc<Questions>, actions: Actions) -> impl IntoElement {
    // What is typed in each field, also while another tab is open.
    let typed: Vec<Signal<String>> = (0..form.len())
        .map(|at| {
            let own = form.said(at).filter(|said| !form.options(at).contains(said));
            signal(own.unwrap_or_default().to_string())
        })
        .collect();
    let head = if form.sets() > 1 {
        let mut tabs = view().flex_row().flex_1();
        for set in 0..form.sets() {
            let (title, all) = (form.set_title(set).to_string(), form.in_set(set));
            let (first, all) = (all.start, all.len());
            let label = move || match ask(nav, |form| form.answered_in(set)) {
                0 => title.clone(),
                done if done == all => format!("{title} \u{2713}"),
                done => format!("{title} {done}/{all}"),
            };
            let actions = actions.clone();
            tabs = tabs.child(ui::tab(
                label,
                move || ask(nav, |form| form.set()) == Some(set),
                move || send(&actions, Step::At(first)),
            ));
        }
        ui::tab_list(tabs).into_element()
    } else {
        ui::card_title(form.set_title(0).to_string()).into_element()
    };
    let mut sets = view().flex_col();
    for set in 0..form.sets() {
        let (form, typed, actions) = (form.clone(), typed.clone(), actions.clone());
        sets = sets.child(when(
            move || ask(nav, |form| form.set()) == Some(set),
            move || {
                let mut fields = view().flex_col().gap(px(16.0));
                for at in form.in_set(set) {
                    fields = fields.child(field(nav, &form, at, typed[at], actions.clone()));
                }
                fields
            },
        ));
    }
    let (later, done) = (actions.clone(), actions);
    ui::card_list(view().flex_col().gap(px(12.0)).p(px(ui::GUTTER)).child(head).child(
        scroll().h(move || px(ask(nav, |form| questions_px(form, window_size())))).child(sets),
    ))
    .child(ui::card_footer(
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .child(
                ui::caption(move || {
                    let (said, all) = ask(nav, |form| (form.answered(), form.len()));
                    format!("{said} of {all} answered")
                })
                .flex_1(),
            )
            .child(ui::button(LATER_LABEL, Variant::Ghost, Size::Default, move || {
                send(&later, Step::Fold(true))
            }))
            .child(
                ui::button_text(
                    form.send_label().to_string(),
                    Variant::Default,
                    Size::Default,
                    move || send(&done, Step::Send),
                )
                .disabled(move || ask(nav, Questions::is_wrong)),
            ),
    ))
}

/// One question: its words, what can be chosen, and the field for words.
fn field(
    nav: Signal<NavView>,
    form: &Questions,
    at: usize,
    typed: Signal<String>,
    actions: Actions,
) -> impl IntoElement {
    let options: Vec<String> = form.options(at).into_iter().map(String::from).collect();
    let mut out = view()
        .flex_col()
        .gap(px(8.0))
        .child(ui::body(form.label(at)).font_weight(FontWeight::MEDIUM));
    let about = form.about(at).unwrap_or_default();
    let hint = match options.is_empty() {
        true => about,
        false => {
            if !about.is_empty() {
                out = out.child(ui::caption(about));
            }
            let mut group = nsh_base::radio_group().flex_col().gap(px(4.0));
            for option in &options {
                group = group.child(choice(nav, at, option.clone(), typed, actions.clone()));
            }
            out = out.child(group);
            "Or an answer of your own".to_string()
        }
    };
    let control: Input =
        input().placeholder(hint).value(move || typed.get()).on_change(move |s: &str| {
            typed.set(s.to_string());
            send(&actions, Step::Put(at, s.to_string()));
        });
    out.child(ui::text_field("", "", control)).child(when(
        move || ask(nav, |form| form.wrong(at).is_some()),
        move || {
            text(move || ask(nav, |form| form.wrong(at).unwrap_or_default().to_string()))
                .text_size(px(13.0))
                .text_color(tok("destructive"))
        },
    ))
}

/// One choice: a radio as wide as the card, so a thumb finds it.
fn choice(
    nav: Signal<NavView>,
    at: usize,
    option: String,
    typed: Signal<String>,
    actions: Actions,
) -> impl IntoElement {
    let words = option.clone();
    let given = move || ask(nav, |form| form.said(at) == Some(words.as_str()));
    let dot = given.clone();
    let said = option.clone();
    nsh_base::radio()
        .checked(given)
        .on_change(move |_: &bool| {
            typed.set(String::new());
            send(&actions, Step::Put(at, said.clone()));
        })
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .min_h(px(44.0))
        .px(px(12.0))
        .rounded(px(ui::radius()))
        .border_1()
        .border_color(tok("border"))
        .cursor_pointer()
        .hover(|s| s.bg(tok("accent")))
        .focus_visible(|s| s.ring(px(2.0)).ring_color(tok("ring")))
        .child(
            view()
                .size(px(16.0))
                .flex_shrink_0()
                .rounded_full()
                .border_2()
                .border_color(tok("muted-foreground"))
                .bg(move || token_ink(if dot() { "primary" } else { "background" })),
        )
        .child(ui::body(option).flex_1())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_questions_leave_room_for_what_is_around_them() {
        let forms = r#"[{"type":"form","title":"a","fields":[
              {"name":"env","kind":"select","options":["dev","prod"]},{"name":"n","kind":"text"}]},
            {"type":"form","title":"b","fields":[{"name":"n","kind":"text"}]}]"#;
        let mut form = Questions::of(&teumi_view::gen_ui::read(forms).unwrap()).unwrap();
        let first = questions_px(&form, (390.0, 844.0));
        assert!((260.0..290.0).contains(&first), "{first}");
        form.step(Step::Set(1));
        assert!(questions_px(&form, (390.0, 844.0)) < 100.0);
        form.step(Step::Set(-1));
        let short = questions_px(&form, (390.0, 700.0));
        assert!(short > LEAST && short < first, "{short}");
        assert!(short + CARD_TABS_H + crate::ui_chat::AROUND_FORM_H <= 700.0);
        assert_eq!(questions_px(&form, (390.0, 500.0)), LEAST);
    }
}
