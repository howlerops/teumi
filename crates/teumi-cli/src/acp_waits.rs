//! What an ACP client is told while a prompt shows nothing else: that the model
//! writes a long tool call, and that its provider lets the run wait. Both are
//! steps, which every client shows.

use std::time::Duration;

use teumi_core::{AccountSeen, StreamDelta};
use tokio::time::Instant;

/// How long a call may be written before the client is told of it. Most are
/// written, and start, in less.
const WRITING_TOLD: Duration = Duration::from_secs(3);
/// The shortest pause before another try that the client is told of.
const PAUSE_TOLD: Duration = Duration::from_secs(5);

/// A call that the model writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Writing {
    pub call_id: String,
    pub name: String,
}

/// What `delta` means for the steps that a client sees.
#[derive(Debug, PartialEq)]
pub enum Told {
    /// The provider makes the run wait: the step's title.
    Pause(String),
    /// It does no longer.
    GoesOn,
    Nothing,
}

#[derive(Default)]
pub struct Waits {
    /// The call that is being written and not told of yet, and when it is.
    writing: Option<(Writing, Instant)>,
    /// The ones told of that have not started, by the model's id for them.
    told: Vec<String>,
    /// The turn that wrote those is over: one that has not started when the
    /// next one speaks never will.
    turn_over: bool,
    paused: bool,
    /// The client has text of the answer that streams now.
    shown: bool,
    accounts: AccountSeen,
}

impl Waits {
    /// Takes in `delta`. The calls it shows to be given up are in `never`.
    pub fn follow(&mut self, delta: &StreamDelta, now: Instant, never: &mut Vec<String>) -> Told {
        let speaks = match delta {
            StreamDelta::Text(text) | StreamDelta::Reasoning(text) => !text.is_empty(),
            StreamDelta::ToolCallBegun { .. } | StreamDelta::ToolCallReady(_) => true,
            StreamDelta::Retrying { .. } => {
                self.turn_over = true;
                true
            }
            StreamDelta::Done => {
                self.writing = None;
                self.turn_over = true;
                false
            }
            StreamDelta::Account { .. } => false,
        };
        if speaks {
            self.writing = None;
            if std::mem::take(&mut self.turn_over) {
                never.append(&mut self.told);
            }
        }
        let shown = self.shown;
        self.shown = match delta {
            StreamDelta::Text(text) => shown || !text.is_empty(),
            StreamDelta::Done | StreamDelta::Retrying { .. } => false,
            _ => shown,
        };
        match delta {
            StreamDelta::ToolCallBegun { id, name } => {
                let (call_id, name) = (id.clone(), name.clone());
                let due = now + WRITING_TOLD;
                self.writing = (!id.is_empty()).then_some((Writing { call_id, name }, due));
                self.goes_on()
            }
            StreamDelta::Retrying {
                wait_ms, reason, ..
            } => {
                let pause = Duration::from_millis(*wait_ms);
                // A client cannot take text back. The step says that what
                // stands above it broke off, and parts it from the answer.
                if !self.paused && !shown && pause < PAUSE_TOLD {
                    return Told::Nothing;
                }
                self.paused = true;
                Told::Pause(pause_title(reason, pause, shown))
            }
            // A step of its own, which ends when the account answers.
            StreamDelta::Account { .. } => match self.accounts.line(delta) {
                Some(line) => {
                    self.paused = true;
                    Told::Pause(line)
                }
                None => Told::Nothing,
            },
            _ if speaks || *delta == StreamDelta::Done => self.goes_on(),
            _ => Told::Nothing,
        }
    }

    fn goes_on(&mut self) -> Told {
        match std::mem::take(&mut self.paused) {
            true => Told::GoesOn,
            false => Told::Nothing,
        }
    }

    /// When the call that is being written is to be told of.
    pub fn due(&self) -> Option<Instant> {
        self.writing.as_ref().map(|(_, due)| *due)
    }

    /// The call to tell of now.
    pub fn take_due(&mut self, now: Instant) -> Option<Writing> {
        let due = self.due().is_some_and(|due| due <= now);
        let (writing, _) = self.writing.take_if(|_| due)?;
        self.told.push(writing.call_id.clone());
        Some(writing)
    }

    /// The call starts: whether the client knows of it already.
    pub fn starts(&mut self, call_id: Option<&str>) -> bool {
        self.writing = None;
        let at = self.told.iter().position(|id| Some(id.as_str()) == call_id);
        at.map(|at| self.told.remove(at)).is_some()
    }

    /// The run is over. The calls that never started.
    pub fn end(&mut self) -> (Vec<String>, Told) {
        self.writing = None;
        self.turn_over = false;
        (std::mem::take(&mut self.told), self.goes_on())
    }
}

/// `reason` is a few words of the provider layer: "anthropic rate limited
/// (429)".
fn pause_title(reason: &str, pause: Duration, broke_off: bool) -> String {
    let why = match reason {
        "" => "the model did not answer",
        reason => reason,
    };
    let seconds = pause.as_secs_f64().ceil().max(1.0) as u64;
    let s = if seconds == 1 { "" } else { "s" };
    match broke_off {
        true => format!("The answer broke off: {why}. It starts again after {seconds} second{s}"),
        false => format!("Waiting: {why}. Next try after {seconds} second{s}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begun(id: &str) -> StreamDelta {
        StreamDelta::ToolCallBegun {
            id: id.into(),
            name: "write".into(),
        }
    }

    fn retrying(wait_ms: u64) -> StreamDelta {
        StreamDelta::Retrying {
            retry: 1,
            wait_ms,
            reason: "anthropic rate limited (429)".into(),
        }
    }

    #[test]
    fn a_move_to_another_account_is_a_step_until_it_answers() {
        let asked = |account: &str, first| StreamDelta::Account {
            provider: "chatgpt".into(),
            account: account.into(),
            first,
            line: format!("going on with {account}"),
        };
        let (mut waits, now, never) = (Waits::default(), Instant::now(), &mut Vec::new());
        assert_eq!(waits.follow(&asked("a", true), now, never), Told::Nothing);
        assert_eq!(
            waits.follow(&asked("b", false), now, never),
            Told::Pause("going on with b".into())
        );
        let word = StreamDelta::Text("hi".into());
        assert_eq!(waits.follow(&word, now, never), Told::GoesOn);
        assert_eq!(waits.follow(&asked("b", false), now, never), Told::Nothing);
    }

    #[test]
    fn only_a_call_that_takes_long_to_write_is_told_of() {
        let mut waits = Waits::default();
        let mut now = Instant::now();
        let never = &mut Vec::new();
        waits.follow(&begun("quick"), now, never);
        now += Duration::from_secs(2);
        assert_eq!(waits.take_due(now), None);
        // The next one: the first is written.
        waits.follow(&begun("long"), now, never);
        now += Duration::from_secs(2);
        assert_eq!(waits.take_due(now), None);
        now += Duration::from_secs(2);
        assert_eq!(waits.take_due(now).unwrap().call_id, "long");
        assert_eq!(waits.due(), None);
        waits.follow(&StreamDelta::Done, now, never);
        assert!(!waits.starts(Some("quick")));
        assert!(waits.starts(Some("long")));
        assert!(!waits.starts(Some("long")));
        // The next turn finds nothing to give up.
        waits.follow(&StreamDelta::Text("done".into()), now, never);
        assert!(never.is_empty());
    }

    #[test]
    fn a_call_that_never_starts_is_given_up_when_the_next_turn_speaks() {
        for next in [
            StreamDelta::Text("so".into()),
            begun("other"),
            retrying(500),
        ] {
            let mut waits = Waits::default();
            let mut now = Instant::now();
            let never = &mut Vec::new();
            waits.follow(&begun("cut"), now, never);
            now += WRITING_TOLD;
            assert!(waits.take_due(now).is_some());
            // More of its own turn says nothing about it.
            waits.follow(&StreamDelta::Text("and".into()), now, never);
            waits.follow(&StreamDelta::Done, now, never);
            assert!(never.is_empty());
            waits.follow(&next, now, never);
            assert_eq!(*never, ["cut"]);
        }
    }

    #[test]
    fn a_long_pause_is_one_step_until_the_model_speaks() {
        let mut waits = Waits::default();
        let now = Instant::now();
        let never = &mut Vec::new();
        assert_eq!(waits.follow(&retrying(2_000), now, never), Told::Nothing);
        let title = "Waiting: anthropic rate limited (429). Next try after 60 seconds";
        assert_eq!(
            waits.follow(&retrying(59_100), now, never),
            Told::Pause(title.into())
        );
        assert!(matches!(
            waits.follow(&retrying(900), now, never),
            Told::Pause(title) if title.ends_with("after 1 second")
        ));
        let word = StreamDelta::Text("hi".into());
        assert_eq!(waits.follow(&word, now, never), Told::GoesOn);
        assert_eq!(waits.follow(&word, now, never), Told::Nothing);
        waits.follow(&retrying(60_000), now, never);
        assert_eq!(waits.end(), (Vec::new(), Told::GoesOn));
    }

    /// However short the pause: the client keeps the half it has.
    #[test]
    fn an_answer_that_broke_off_is_always_told_of() {
        let (now, never) = (Instant::now(), &mut Vec::new());
        let mut waits = Waits::default();
        let word = StreamDelta::Text("half an".into());
        waits.follow(&word, now, never);
        waits.follow(&begun("a"), now, never);
        let title = "The answer broke off: anthropic rate limited (429). It starts again after \
                     1 second";
        assert_eq!(
            waits.follow(&retrying(500), now, never),
            Told::Pause(title.into())
        );
        assert_eq!(waits.follow(&word, now, never), Told::GoesOn);
        // The next turn has shown nothing yet.
        waits.follow(&StreamDelta::Done, now, never);
        assert_eq!(waits.follow(&retrying(500), now, never), Told::Nothing);
    }
}
