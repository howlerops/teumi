//! Filling in the forms of an answer ([`GenUi::Form`]). Several forms in one
//! answer are sets of questions, each a tab, and are sent together.
//!
//! Every client that can take answers keeps one [`Questions`] and sends it
//! [`Step`]s: the terminal opens one question after the other, the web shows
//! every field at once, with the same choices and the same check. What comes out is an ordinary message of the
//! user, so it goes where messages go (the model, `/compact`, `/handoff`, a
//! reopened chat, a client that never saw the form).

use std::ops::Range;

use crate::gen_ui::{field_label, GenField, GenFieldKind, GenUi};

/// What the user did with the question on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// This is the answer to the open question, a choice or words of the
    /// user's own: on to the next.
    Say(String),
    /// The answer to this question, whichever is open; empty takes it back.
    Put(usize, String),
    /// No answer to this one.
    Skip,
    /// To the question before or after.
    Move(isize),
    /// To this question.
    At(usize),
    /// To the set before or after; with one set, to the question.
    Set(isize),
    /// Send the answers there are.
    Send,
    /// Put the questions away, or bring them back.
    Fold(bool),
}

/// One row to choose from: its words and what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub text: String,
    pub step: Step,
    /// The answer given before.
    pub given: bool,
}

/// A set of questions: one form of the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Set {
    title: String,
    /// Its questions, counted through all sets.
    fields: Range<usize>,
}

/// The questions of one answer and what was said so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Questions {
    sets: Vec<Set>,
    send: String,
    fields: Vec<GenField>,
    said: Vec<Option<String>>,
    /// The open question; past the last one, the end, where they are sent.
    at: usize,
    /// The question whose answer cannot be one, and why.
    wrong: Option<(usize, String)>,
    /// Put away: the message box is for anything again.
    pub folded: bool,
}

impl Questions {
    /// The questions of the forms in `drawings`, `None` when they ask nothing.
    pub fn of<'a>(drawings: impl IntoIterator<Item = &'a GenUi>) -> Option<Self> {
        let mut send = None;
        let mut fields: Vec<GenField> = Vec::new();
        let mut sets: Vec<Set> = Vec::new();
        for drawing in drawings {
            let GenUi::Form {
                title,
                submit_label,
                fields: more,
            } = drawing
            else {
                continue;
            };
            if more.is_empty() {
                continue;
            }
            let first = fields.len();
            fields.extend(more.iter().cloned());
            sets.push(Set {
                title: title.clone(),
                fields: first..fields.len(),
            });
            send = send.or(submit_label.clone());
        }
        (!fields.is_empty()).then(|| Self {
            sets,
            send: send
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Send".into()),
            said: vec![None; fields.len()],
            fields,
            at: 0,
            wrong: None,
            folded: false,
        })
    }

    /// The open question, `None` at the end.
    pub fn current(&self) -> Option<&GenField> {
        self.fields.get(self.at)
    }

    /// Where the user is, counted from 0.
    pub fn at(&self) -> usize {
        self.at
    }

    pub fn len(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// How many sets there are.
    pub fn sets(&self) -> usize {
        self.sets.len()
    }

    /// The open set, `None` at the end.
    pub fn set(&self) -> Option<usize> {
        self.sets
            .iter()
            .position(|set| set.fields.contains(&self.at))
    }

    pub fn set_title(&self, set: usize) -> &str {
        self.sets
            .get(set)
            .map(|set| set.title.as_str())
            .unwrap_or_default()
    }

    /// The questions of `set`.
    pub fn in_set(&self, set: usize) -> Range<usize> {
        self.sets
            .get(set)
            .map(|set| set.fields.clone())
            .unwrap_or_default()
    }

    /// How many questions of `set` have an answer.
    pub fn answered_in(&self, set: usize) -> usize {
        self.said[self.in_set(set)].iter().flatten().count()
    }

    /// Why the words in question `at` cannot be its answer.
    pub fn wrong(&self, at: usize) -> Option<&str> {
        self.wrong
            .as_ref()
            .filter(|(n, _)| *n == at)
            .map(|(_, why)| why.as_str())
    }

    /// Whether something typed has to be put right before it can be sent.
    pub fn is_wrong(&self) -> bool {
        self.wrong.is_some()
    }

    /// How many have an answer.
    pub fn answered(&self) -> usize {
        self.said.iter().flatten().count()
    }

    /// The words of the control that sends them.
    pub fn send_label(&self) -> &str {
        &self.send
    }

    pub fn label(&self, at: usize) -> String {
        self.fields.get(at).map(field_label).unwrap_or_default()
    }

    pub fn said(&self, at: usize) -> Option<&str> {
        self.said.get(at)?.as_deref()
    }

    /// What stands in the empty field of question `at`.
    pub fn about(&self, at: usize) -> Option<String> {
        let field = self.fields.get(at)?;
        let about = field
            .placeholder
            .clone()
            .filter(|text| !text.trim().is_empty());
        // A number on its own would look like the answer.
        let about = about.map(|text| match text.trim().parse::<f64>() {
            Ok(_) => format!("For example {}", text.trim()),
            Err(_) => text,
        });
        about.or_else(|| (field.kind == GenFieldKind::Number).then(|| "A number".into()))
    }

    /// What question `at` can be answered with; empty when only words can.
    pub fn options(&self, at: usize) -> Vec<&str> {
        match self.fields.get(at) {
            Some(field) if field.kind == GenFieldKind::Check => vec!["Yes", "No"],
            Some(field) if field.kind == GenFieldKind::Select => {
                field.options.iter().map(String::as_str).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The rows to choose from at the open question, in order.
    pub fn choices(&self) -> Vec<Choice> {
        if self.current().is_none() {
            return vec![Choice {
                text: self.send.clone(),
                step: Step::Send,
                given: false,
            }];
        }
        let said = self.said(self.at);
        let options = self.options(self.at);
        let mut out: Vec<Choice> = options
            .iter()
            .map(|text| Choice {
                text: (*text).into(),
                step: Step::Say((*text).into()),
                given: said == Some(text),
            })
            .collect();
        // Words of the user's own, given before.
        if let Some(own) = said.filter(|own| !options.is_empty() && !options.contains(own)) {
            out.push(Choice {
                text: own.into(),
                step: Step::Say(own.into()),
                given: true,
            });
        }
        out.push(Choice {
            text: "Skip this one".into(),
            step: Step::Skip,
            given: false,
        });
        out
    }

    /// Takes a step. The message to send, once the user is done.
    pub fn step(&mut self, step: Step) -> Option<String> {
        if step == Step::Send && self.wrong.is_some() {
            return None;
        }
        self.wrong = self.wrong.take().filter(|(at, _)| {
            // Another field does not put this one right.
            matches!(step, Step::Put(other, _) if other != *at)
        });
        match step {
            Step::Say(words) => {
                let Some(field) = self.current() else {
                    // No question is left: the words go along.
                    let message = self.message();
                    return Some(format!("{message}\n\n{}", words.trim()));
                };
                match read(field, &words) {
                    Ok(said) => self.said[self.at] = Some(said),
                    Err(wrong) => {
                        self.wrong = Some((self.at, wrong));
                        return None;
                    }
                }
                self.next()
            }
            Step::Put(at, words) => {
                let field = self.fields.get(at)?;
                match read(field, &words) {
                    _ if words.trim().is_empty() => self.said[at] = None,
                    Ok(said) => self.said[at] = Some(said),
                    Err(wrong) => self.wrong = Some((at, wrong)),
                }
                None
            }
            Step::Skip => {
                *self.said.get_mut(self.at)? = None;
                self.next()
            }
            Step::Move(by) => {
                let last = if self.len() == 1 { 0 } else { self.len() };
                self.at = self.at.saturating_add_signed(by).min(last);
                None
            }
            Step::At(at) => {
                self.at = at.min(self.len());
                None
            }
            Step::Set(by) if self.sets() == 1 => self.step(Step::Move(by)),
            Step::Set(by) => {
                // The end counts as one more.
                let open = self.set().unwrap_or(self.sets());
                let to = open.saturating_add_signed(by).min(self.sets());
                self.at = self.sets.get(to).map_or(self.len(), |set| set.fields.start);
                None
            }
            Step::Send => Some(self.message()),
            Step::Fold(folded) => {
                self.folded = folded;
                None
            }
        }
    }

    /// On to the next question. A single one is sent at once.
    fn next(&mut self) -> Option<String> {
        if self.len() == 1 {
            return Some(self.message());
        }
        self.at += 1;
        None
    }

    /// The answers as the user's message: every question with its words, so
    /// that it can be read without the form.
    pub fn message(&self) -> String {
        let one = |set: &Set| {
            let mut out = match set.title.trim() {
                "" => "My answers:".to_string(),
                title => format!("My answers to \"{title}\":"),
            };
            for at in set.fields.clone() {
                let said = self.said(at).unwrap_or(SKIPPED);
                out.push_str(&format!("\n- {}", pair(&self.label(at), said)));
            }
            out
        };
        self.sets.iter().map(one).collect::<Vec<_>>().join("\n\n")
    }
}

/// What a question that has no answer says.
const SKIPPED: &str = "(skipped)";

/// `Env: prod`, `Which one? this one`.
fn pair(label: &str, said: &str) -> String {
    let label = label.trim();
    let mark = if label.ends_with(['?', ':', '.', '!']) {
        ""
    } else {
        ":"
    };
    format!("{label}{mark} {said}")
}

/// `words` as the answer to `field`, or what is wrong with them. A choice may
/// always be answered in other words; only a number has to hold one.
fn read(field: &GenField, words: &str) -> Result<String, String> {
    let words = words.trim();
    if words.is_empty() {
        return Err("Type an answer, or skip this one".into());
    }
    match field.kind {
        GenFieldKind::Number if !words.contains(|c: char| c.is_ascii_digit()) => {
            Err(format!("\"{words}\" is not a number"))
        }
        GenFieldKind::Check => Ok(match words.to_lowercase().as_str() {
            "y" | "yes" => "Yes".into(),
            "n" | "no" => "No".into(),
            _ => words.into(),
        }),
        GenFieldKind::Select => {
            let same = field
                .options
                .iter()
                .find(|option| option.eq_ignore_ascii_case(words));
            Ok(same.map_or(words, String::as_str).into())
        }
        GenFieldKind::Text | GenFieldKind::Number => Ok(words.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked() -> Questions {
        let form = r#"{"type":"form","title":"Release","fields":[
            {"name":"env","label":"Where to?","kind":"select","options":["dev","prod"]},
            {"name":"copies","label":"Copies","kind":"number"},
            {"name":"tell","label":"Tell the team","kind":"check"},
            {"name":"note","kind":"text","placeholder":"for the log"}]}"#;
        Questions::of(&crate::gen_ui::read(form).unwrap()).unwrap()
    }

    fn texts(q: &Questions) -> Vec<String> {
        q.choices().into_iter().map(|c| c.text).collect()
    }

    fn say(q: &mut Questions, words: &str) -> Option<String> {
        q.step(Step::Say(words.into()))
    }

    #[test]
    fn answers_become_one_message_that_reads_without_the_form() {
        let mut q = asked();
        assert_eq!(texts(&q), ["dev", "prod", "Skip this one"]);
        assert_eq!(say(&mut q, "PROD"), None);
        assert_eq!(say(&mut q, "3"), None);
        assert_eq!(say(&mut q, "y"), None);
        assert_eq!(
            (q.label(3).as_str(), q.about(3).as_deref()),
            ("note", Some("for the log"))
        );
        assert_eq!(texts(&q), ["Skip this one"]);
        assert_eq!(q.step(Step::Skip), None);
        assert_eq!((texts(&q), q.answered()), (vec!["Send".to_string()], 3));
        let message = "My answers to \"Release\":\n- Where to? prod\n- Copies: 3\n\
                       - Tell the team: Yes\n- note: (skipped)";
        assert_eq!(q.step(Step::Send).as_deref(), Some(message));
        // Words at the end go along with the answers.
        assert_eq!(
            say(&mut q, "and hurry"),
            Some(format!("{message}\n\nand hurry"))
        );
    }

    #[test]
    fn a_wrong_answer_stays_on_its_question_and_says_why() {
        let mut q = asked();
        q.step(Step::At(1));
        assert_eq!(say(&mut q, "a few"), None);
        assert_eq!((q.at(), q.wrong(1)), (1, Some("\"a few\" is not a number")));
        assert_eq!(q.step(Step::Send), None);
        assert_eq!(say(&mut q, "20 GB"), None);
        assert_eq!((q.at(), q.is_wrong()), (2, false));
    }

    #[test]
    fn a_choice_can_be_answered_in_other_words_and_changed() {
        let mut q = asked();
        say(&mut q, "staging, then prod");
        q.step(Step::Move(-1));
        assert_eq!(
            texts(&q),
            ["dev", "prod", "staging, then prod", "Skip this one"]
        );
        assert!(q.choices()[2].given);
        say(&mut q, "dev");
        q.step(Step::Move(9));
        assert_eq!((q.at(), q.said(0)), (4, Some("dev")));
    }

    #[test]
    fn every_field_can_be_filled_in_any_order() {
        let mut q = asked();
        q.step(Step::Put(3, "hello".into()));
        q.step(Step::Put(2, "No".into()));
        assert_eq!(
            (q.at(), q.said(3), q.said(2)),
            (0, Some("hello"), Some("No"))
        );
        q.step(Step::Put(3, " ".into()));
        assert_eq!(q.said(3), None);
        q.step(Step::Put(1, "lots".into()));
        q.step(Step::Put(3, "more".into()));
        assert_eq!((q.said(1), q.wrong(1).is_some()), (None, true));
        assert_eq!(q.step(Step::Send), None);
        q.step(Step::Put(1, "".into()));
        assert!(q.step(Step::Send).is_some());
    }

    #[test]
    fn one_question_is_sent_at_once() {
        let form =
            r#"{"type":"form","title":"Ship it?","fields":[{"name":"Ship","kind":"check"}]}"#;
        let mut q = Questions::of(&crate::gen_ui::read(form).unwrap()).unwrap();
        q.step(Step::Move(1));
        assert_eq!(q.at(), 0);
        assert_eq!(
            say(&mut q, "No").as_deref(),
            Some("My answers to \"Ship it?\":\n- Ship: No")
        );
    }

    #[test]
    fn an_answer_without_a_form_asks_nothing() {
        assert_eq!(Questions::of(&[]), None);
        let empty = GenUi::Form {
            title: "x".into(),
            submit_label: None,
            fields: Vec::new(),
        };
        assert_eq!(Questions::of(&[empty]), None);
    }

    #[test]
    fn several_forms_are_sets_that_are_sent_together() {
        let forms = r#"[{"type":"form","title":"Where","fields":[
              {"name":"env","kind":"select","options":["dev","prod"]},{"name":"zone","kind":"text"}]},
            {"type":"form","title":"Limits","fields":[{"name":"copies","kind":"number"}]}]"#;
        let mut q = Questions::of(&crate::gen_ui::read(forms).unwrap()).unwrap();
        assert_eq!((q.sets(), q.set(), q.in_set(1)), (2, Some(0), 2..3));
        q.step(Step::Set(1));
        assert_eq!((q.set(), q.at()), (Some(1), 2));
        say(&mut q, "2");
        assert_eq!((q.set(), q.answered_in(0), q.answered_in(1)), (None, 0, 1));
        q.step(Step::Set(-2));
        // The last question of a set goes on to the next set.
        say(&mut q, "prod");
        say(&mut q, "b");
        assert_eq!(q.set(), Some(1));
        assert_eq!(
            q.step(Step::Send).unwrap(),
            "My answers to \"Where\":\n- env: prod\n- zone: b\n\n\
             My answers to \"Limits\":\n- copies: 2"
        );
    }
}
