//! What Teumi is doing, told to the terminal it runs in, so that a terminal
//! that lists its programs (Herdr, for one) can say which of them works and
//! which waits for you. The words are those of the Program Status Protocol
//! (OSC 7501, <https://control-codes.page/osc/program-status/>), revision 0.4.
//!
//! [`Watch`] turns the snapshots into a [`Report`]; [`Reports`] turns that
//! into bytes, once per change. The terminal's host writes them from its UI
//! loop only, between two frames, and takes the last one back when it gives
//! the terminal away. A terminal that does not know the sequence ignores it.
//! So does tmux, which keeps it from the terminal around it.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use uuid::Uuid;

use crate::clock::Instant;

/// What the program does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Report {
    /// At rest: it waits for your next message.
    Idle = 1,
    /// The model or a tool runs.
    Working,
    /// An approval is open.
    Permission,
    /// A plan waits for your decision.
    Question,
    /// A turn finished, and you have not been back since.
    Done,
    /// A turn failed, and you have not been back since.
    Error,
}

impl Report {
    /// The bytes that say so. The application's name goes with every one: a
    /// report replaces all of the one before it.
    pub fn sequence(self) -> &'static str {
        match self {
            Self::Idle => "\x1b]7501;state=idle:app=teumi\x1b\\",
            Self::Working => "\x1b]7501;state=working:app=teumi\x1b\\",
            Self::Permission => "\x1b]7501;state=blocked:kind=permission:app=teumi\x1b\\",
            Self::Question => "\x1b]7501;state=blocked:kind=question:app=teumi\x1b\\",
            Self::Done => "\x1b]7501;state=done:app=teumi\x1b\\",
            Self::Error => "\x1b]7501;state=error:app=teumi\x1b\\",
        }
    }
}

/// Takes back all that was said.
pub const CLEAR: &str = "\x1b]7501;state=clear:app=teumi\x1b\\";

/// What the terminal was told last. No lock: a panic and a signal's thread
/// take it back too.
#[derive(Default)]
pub struct Reports {
    /// The [`Report`] that stands, 0 for none.
    said: AtomicU8,
    over: AtomicBool,
}

impl Reports {
    pub const fn new() -> Self {
        Self { said: AtomicU8::new(0), over: AtomicBool::new(false) }
    }

    /// What to write for `report`: nothing when it stands already.
    pub fn say(&self, report: Report) -> &'static str {
        let code = report as u8;
        if self.over.load(Ordering::SeqCst) || self.said.swap(code, Ordering::SeqCst) == code {
            return "";
        }
        report.sequence()
    }

    /// What to write when the terminal goes to someone else: nothing when
    /// nothing stands.
    pub fn clear(&self) -> &'static str {
        if self.said.swap(0, Ordering::SeqCst) == 0 {
            return "";
        }
        CLEAR
    }

    /// The program ends: from here on only [`Reports::clear`] says something.
    pub fn end(&self) {
        self.over.store(true, Ordering::SeqCst);
    }
}

/// How long a finished turn is still called working. The server starts a
/// queued message, or proposes the plan, right after the end of the turn: to
/// call that done would call you for nothing.
pub const SETTLE: Duration = Duration::from_millis(400);

/// How long a connection may be gone before a turn counts as failed: nobody
/// here knows any more whether it runs.
pub const LOST_AFTER: Duration = Duration::from_secs(10);

/// What one snapshot says about the work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub session: Option<Uuid>,
    pub connected: bool,
    pub running: bool,
    /// The run is held (`/pause`).
    pub paused: bool,
    /// A `/subtask`, a `/review` or a workflow works beside the run.
    pub beside: bool,
    /// The last turn finished (not: failed or was stopped).
    pub finished: bool,
    /// A turn failed since the last snapshot.
    pub failed: bool,
    /// An approval is open.
    pub approval: bool,
    /// A plan waits for a decision.
    pub plan: bool,
}

/// Follows the snapshots of one window.
#[derive(Debug, Default)]
pub struct Watch {
    last: Facts,
    /// How the last work ended and when, until the user is back.
    ended: Option<(Report, Instant)>,
    lost: Option<Instant>,
}

impl Watch {
    /// Takes in a snapshot.
    pub fn observe(&mut self, next: Facts, now: Instant) {
        let last = std::mem::replace(&mut self.last, next);
        if next.connected {
            self.lost = None;
        } else if last.connected {
            self.lost = Some(now);
        }
        // Another chat: what ended in the one before is not its news. (A new
        // chat gets its id with the first message.)
        if last.session.is_some() && last.session != next.session {
            self.ended = None;
            return;
        }
        if next.running {
            self.ended = None;
        } else if next.failed {
            self.ended = Some((Report::Error, now));
        } else if (last.running && next.finished) || (last.beside && !next.beside) {
            self.ended = Some((Report::Done, now));
        }
    }

    /// The user answered the open approval: the next snapshot will say so.
    pub fn answered(&mut self) {
        self.last.approval = false;
    }

    /// The user is back: a key, a click, a paste. What ended is no news.
    pub fn seen(&mut self) {
        self.ended = None;
    }

    pub fn report(&self, now: Instant) -> Report {
        let s = &self.last;
        // A turn that was stopped, here or in another window, just rests.
        match self.ended {
            _ if s.approval => Report::Permission,
            _ if s.plan => Report::Question,
            Some((Report::Done, at)) if now.since(at) < SETTLE => Report::Working,
            Some((ended, _)) => ended,
            None if !(s.running || s.beside) || s.paused => Report::Idle,
            None if self.lost.is_some_and(|at| now.since(at) >= LOST_AFTER) => Report::Error,
            None => Report::Working,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Past [`SETTLE`].
    const SETTLED: Duration = Duration::from_millis(900);

    /// A chat that rests, in a window that is connected.
    fn rest() -> Facts {
        Facts { session: Some(Uuid::from_u128(1)), connected: true, ..Facts::default() }
    }

    fn runs() -> Facts {
        Facts { running: true, ..rest() }
    }

    fn finished() -> Facts {
        Facts { finished: true, ..rest() }
    }

    /// What is reported once the snapshots came in, one a second, and the
    /// last of them has settled.
    fn after(snapshots: &[Facts]) -> Report {
        let (watch, now) = watched(snapshots);
        watch.report(now + SETTLED)
    }

    fn watched(snapshots: &[Facts]) -> (Watch, Instant) {
        let (mut watch, mut now) = (Watch::default(), Instant::now());
        for facts in snapshots {
            now = now + Duration::from_secs(1);
            watch.observe(*facts, now);
        }
        (watch, now)
    }

    #[test]
    fn a_report_is_the_protocols_and_names_the_app() {
        let all = [
            (Report::Idle, "state=idle"),
            (Report::Working, "state=working"),
            (Report::Permission, "state=blocked:kind=permission"),
            (Report::Question, "state=blocked:kind=question"),
            (Report::Done, "state=done"),
            (Report::Error, "state=error"),
        ];
        for (report, fields) in all {
            let sequence = report.sequence();
            assert_eq!(sequence, format!("\x1b]7501;{fields}:app=teumi\x1b\\"));
            let value = |c: char| c.is_ascii_alphanumeric() || "_.,+/=-".contains(c);
            let body = &sequence["\x1b]7501;".len()..sequence.len() - 2];
            assert!(body.split(':').all(|pair| pair.chars().all(value)), "{body}");
        }
        assert_eq!(CLEAR, "\x1b]7501;state=clear:app=teumi\x1b\\");
    }

    #[test]
    fn only_a_change_is_written() {
        let reports = Reports::new();
        assert_eq!(reports.clear(), "", "nothing was said");
        assert_eq!(reports.say(Report::Idle), Report::Idle.sequence());
        assert_eq!(reports.say(Report::Idle), "");
        assert_eq!(reports.say(Report::Permission), Report::Permission.sequence());
        assert_eq!(reports.say(Report::Question), Report::Question.sequence());
        // The shell has the terminal for a while (suspend), then it is ours.
        assert_eq!(reports.clear(), CLEAR);
        assert_eq!(reports.clear(), "", "every way out may call it");
        assert_eq!(reports.say(Report::Question), Report::Question.sequence());
    }

    #[test]
    fn nothing_follows_the_last_clear() {
        let reports = Reports::new();
        assert_eq!(reports.say(Report::Working), Report::Working.sequence());
        reports.end();
        assert_eq!(reports.say(Report::Error), "");
        assert_eq!(reports.clear(), CLEAR);
        assert_eq!(reports.say(Report::Working), "");
        assert_eq!(reports.clear(), "");
    }

    #[test]
    fn a_turn_works_then_is_done_until_you_are_back() {
        assert_eq!(after(&[]), Report::Idle, "at the start");
        assert_eq!(after(&[rest()]), Report::Idle);
        assert_eq!(after(&[rest(), runs()]), Report::Working);
        let (mut watch, now) = watched(&[rest(), runs(), finished()]);
        assert_eq!(watch.report(now + SETTLED), Report::Done);
        assert_eq!(watch.report(now + Duration::from_secs(600)), Report::Done);
        // The same end again (a note, a new list) is no news.
        watch.observe(finished(), now + SETTLED);
        assert_eq!(watch.report(now + SETTLED), Report::Done);
        watch.seen();
        assert_eq!(watch.report(now + SETTLED), Report::Idle);
        watch.observe(finished(), now + SETTLED);
        assert_eq!(watch.report(now + SETTLED * 2), Report::Idle);
    }

    #[test]
    fn a_turn_right_behind_another_is_one_piece_of_work() {
        let (mut watch, now) = watched(&[runs(), finished()]);
        assert_eq!(watch.report(now), Report::Working);
        watch.observe(runs(), now + SETTLE / 2);
        assert_eq!(watch.report(now + SETTLED), Report::Working);
        // A plan comes right behind the turn that made it.
        let (mut watch, now) = watched(&[runs(), finished()]);
        watch.observe(Facts { plan: true, ..finished() }, now);
        assert_eq!(watch.report(now), Report::Question);
    }

    #[test]
    fn what_waits_for_an_answer_is_blocked() {
        let asks = Facts { approval: true, ..runs() };
        assert_eq!(after(&[runs(), asks]), Report::Permission);
        let (mut watch, now) = watched(&[runs(), asks]);
        watch.seen();
        assert_eq!(watch.report(now), Report::Permission, "a key is not an answer");
        watch.answered();
        assert_eq!(watch.report(now), Report::Working);
        // A subtask may ask while the chat rests.
        assert_eq!(after(&[Facts { approval: true, beside: true, ..rest() }]), Report::Permission);
        let plan = Facts { plan: true, ..finished() };
        assert_eq!(after(&[runs(), plan]), Report::Question);
        assert_eq!(after(&[runs(), plan, runs()]), Report::Working);
    }

    #[test]
    fn a_failed_turn_is_an_error_until_you_are_back() {
        let failed = Facts { failed: true, ..rest() };
        let (mut watch, now) = watched(&[runs(), failed]);
        assert_eq!(watch.report(now), Report::Error);
        watch.seen();
        assert_eq!(watch.report(now), Report::Idle);
        assert_eq!(after(&[runs(), failed, runs()]), Report::Working, "tried again");
        // So quick that no snapshot saw it run, in a chat it started.
        assert_eq!(after(&[Facts { session: None, ..rest() }, failed]), Report::Error);
    }

    #[test]
    fn a_stopped_turn_rests() {
        assert_eq!(after(&[runs(), rest()]), Report::Idle);
        assert_eq!(after(&[runs(), Facts { paused: true, ..runs() }]), Report::Idle);
    }

    #[test]
    fn work_beside_the_chat_counts() {
        let beside = Facts { beside: true, ..finished() };
        // The turn is done and you can go on, though a subtask still works.
        let (mut watch, now) = watched(&[Facts { beside: true, ..runs() }, beside]);
        assert_eq!(watch.report(now + SETTLED), Report::Done);
        watch.seen();
        assert_eq!(watch.report(now + SETTLED), Report::Working);
        watch.observe(finished(), now);
        assert_eq!(watch.report(now + SETTLED), Report::Done);
    }

    #[test]
    fn another_chat_starts_from_its_own_state() {
        let other = |facts| Facts { session: Some(Uuid::from_u128(2)), ..facts };
        // Resumed: how it ended last time is no news.
        assert_eq!(after(&[finished()]), Report::Idle);
        assert_eq!(after(&[runs(), finished(), other(finished())]), Report::Idle);
        assert_eq!(after(&[runs(), other(finished())]), Report::Idle);
        assert_eq!(after(&[runs(), other(Facts { failed: true, ..rest() })]), Report::Idle);
        // One that another window drives: this one shows its turn as well.
        assert_eq!(after(&[finished(), other(runs())]), Report::Working);
        assert_eq!(after(&[finished(), other(runs()), other(finished())]), Report::Done);
    }

    #[test]
    fn a_lost_connection_does_not_work_for_ever() {
        let gone = Facts { connected: false, ..runs() };
        let (mut watch, now) = watched(&[runs(), gone]);
        // Every try to connect is a snapshot too.
        watch.observe(gone, now + LOST_AFTER / 2);
        assert_eq!(watch.report(now + LOST_AFTER / 2), Report::Working);
        let late = now + LOST_AFTER * 2;
        assert_eq!(watch.report(late), Report::Error);
        // Back again: the server says how it went.
        watch.observe(finished(), late);
        assert_eq!(watch.report(late + SETTLED), Report::Done);
        // At rest there is nothing to lose.
        let (watch, now) = watched(&[rest(), Facts { connected: false, ..rest() }]);
        assert_eq!(watch.report(now + LOST_AFTER * 2), Report::Idle);
    }
}
