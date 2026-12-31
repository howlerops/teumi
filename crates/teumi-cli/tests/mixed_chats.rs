//! Chats as people have them: many short messages in one session, with a
//! change of mind, a stop, a word thrown in, `/compact`, `/rewind`, a server
//! that dies, a connection that breaks and a file changed by hand, in an order
//! nobody thought of. The real `teumi serve` and the app's own client play
//! them against a stand-in model that writes every request down.
//!
//! Each feature has tests of its own. This one is for two of them that meet.
//! After every step:
//!
//! - what was sent to the model before stands in the next request as it was,
//!   so the provider's cache holds, but for `/compact` and `/rewind`;
//! - every word of the user is there, and on the screen;
//! - every call has its result, and no command ran twice;
//! - what the user wrote into a file is still in it.
//!
//! The chats are drawn from fixed seeds. For more of them, or one again:
//!
//! ```sh
//! TEUMI_CHATS=200 cargo test -p teumi-cli --test mixed_chats
//! TEUMI_CHAT_SEED=17 cargo test -p teumi-cli --test mixed_chats
//! ```
//!
//! Left out, since they are known faults or choices of today. A chat that has
//! one of them does not hold all of the above:
//!
//! - `/rewind` with the files takes back what the user wrote into them too.

#![cfg(unix)]

mod acp_rig;

use acp_rig::app::{complete, on_screen, serve, wait_for};
use acp_rig::{asks_for_summary, breaks_off, calls, write, Rig, WAIT};
use serde_json::{json, Value};
use std::process::Child;
use std::time::{Duration, Instant};
use teumi_mobile_core::{RemoteClient, ViewModelSnapshot};

const STEPS: usize = 14;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// A question that needs no tool.
    Ask,
    /// A command.
    Run,
    /// A small change of a file.
    Edit,
    /// A file written whole.
    Rewrite,
    /// The user changes that file in an editor, and `AGENTS.md`.
    ByHand,
    /// The connection breaks in the middle of an answer.
    Break,
    /// A word thrown in while a command runs.
    Steer,
    /// A stop while a command runs.
    Stop,
    /// A stop before the model reads the word that was thrown in.
    Unread,
    Compact,
    Rewind,
    /// The server dies, between two messages.
    Die,
    /// The server dies while a command runs.
    DieAtWork,
}
use Step::*;

/// How often each comes, out of all of these.
const MIX: [Step; 21] = [
    Ask, Ask, Run, Run, Run, Edit, Edit, Rewrite, Rewrite, Rewrite, ByHand, ByHand, Break, Break,
    Steer, Stop, Unread, Compact, Rewind, Die, DieAtWork,
];

/// The same numbers for a seed on every machine (splitmix64).
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

struct Chat {
    rig: Rig,
    server: Child,
    app: RemoteClient,
    session: uuid::Uuid,
    /// The steps so far, for the one who reads a failure.
    steps: Vec<Step>,
    /// The user's messages that count, as sent.
    said: Vec<String>,
    /// How many messages there were, for a new word in each.
    n: usize,
    /// Requests looked at, and the last conversation among them.
    looked: usize,
    before: Option<Value>,
    /// `/compact` or `/rewind` came since: the conversation may be another.
    rebuilt: bool,
    /// The system prompt lacks what the user wrote into `AGENTS.md`.
    untold: bool,
    /// The server started, or the chat was summed up, before these requests:
    /// the first one from there on may tell what `AGENTS.md` holds by now.
    reads_from: Vec<usize>,
    /// Words of commands that ran to their end, and of those cut off.
    ran: Vec<String>,
    cut: Vec<String>,
    /// `notes.txt` as the model last saw it, and what the user wrote into it.
    notes: String,
    by_hand: Vec<String>,
    edits: usize,
}

impl Drop for Chat {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        if std::thread::panicking() {
            eprintln!("the chat: {:?}", self.steps);
        }
    }
}

fn answer(text: &str) -> Value {
    json!({"role": "assistant", "content": text})
}

fn command(line: &str) -> Value {
    calls(&[("bash", json!({"command": line}))])
}

impl Chat {
    fn new() -> Self {
        let rig = Rig::new(&[]);
        rig.put("code.txt", "v=0\n");
        rig.put("notes.txt", "start\n");
        let (server, app) = serve(&rig);
        app.new_session(None).unwrap();
        wait_for("the session", || app.state().session_id.is_some());
        let session = app.state().session_id.unwrap();
        app.attach(session, 0).unwrap();
        wait_for("its model", || !app.state().model.is_empty());
        Self {
            rig,
            server,
            app,
            session,
            steps: Vec::new(),
            said: Vec::new(),
            n: 0,
            looked: 0,
            before: None,
            rebuilt: false,
            untold: false,
            reads_from: vec![0],
            ran: Vec::new(),
            cut: Vec::new(),
            notes: String::new(),
            by_hand: Vec::new(),
            edits: 0,
        }
    }

    /// The model takes these turns next, and says "done" after them.
    fn model(&self, turns: Vec<Value>) {
        *self.rig.turns.lock().unwrap() = turns.into();
    }

    /// Sends a message; the word in it that no other one has.
    fn send(&mut self, turns: impl FnOnce(&str) -> Vec<Value>) -> String {
        self.n += 1;
        let word = format!("w{}w", self.n);
        self.model(turns(&word));
        let text = format!("Please do {word}");
        self.app.clear_local_error();
        self.app.send_message(text.clone()).unwrap();
        self.said.push(text);
        word
    }

    /// Until the answer to the last message has ended well.
    fn answered(&self) {
        let text = self.said.last().unwrap();
        self.settled(|s| s.turn_finished == Some(true) && on_screen(s, text));
        let state = self.app.state();
        assert_eq!(state.last_error, None);
    }

    fn settled(&self, holds: impl Fn(&ViewModelSnapshot) -> bool) {
        let end = Instant::now() + WAIT;
        loop {
            let state = self.app.state();
            if !state.running && holds(&state) {
                return;
            }
            let (error, over) = (&state.last_error, Instant::now() > end);
            assert!(error.is_none() && !over, "it ended with {error:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A message whose command writes a word at once, and one more at its end.
    fn at_work(&mut self, seconds: &str) -> String {
        let word = self.send(|word| {
            vec![
                command(&format!(
                    "touch {word}; sleep {seconds}; echo {word} >> ran.log"
                )),
                answer(&format!("It ran, {word}.")),
            ]
        });
        let begun = self.rig.path(&word);
        wait_for("the command", || begun.exists());
        word
    }

    fn die(&mut self) {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        let (server, app) = serve(&self.rig);
        app.attach(self.session, 0).unwrap();
        let last = self.said.last().cloned();
        wait_for("the conversation", || {
            let state = app.state();
            !state.model.is_empty() && last.iter().all(|text| on_screen(&state, text))
        });
        (self.server, self.app) = (server, app);
        self.reads_from.push(self.rig.asked.lock().unwrap().len());
        // A new server asks for a read before it lets a file be written whole.
        self.notes.clear();
    }

    fn play(&mut self, step: Step, dice: &mut Dice) {
        self.steps.push(step);
        match step {
            Ask => {
                self.send(|word| vec![answer(&format!("That is {word}."))]);
                self.answered();
            }
            Run => {
                let word = self.send(|word| {
                    vec![
                        command(&format!("echo {word} >> ran.log")),
                        answer(&format!("It ran, {word}.")),
                    ]
                });
                self.answered();
                self.ran.push(word);
            }
            Edit => {
                let (old, new) = (format!("v={}", self.edits), format!("v={}", self.edits + 1));
                let args = json!({"path": "code.txt", "old_string": old, "new_string": new});
                self.send(|_| vec![calls(&[("edit", args)]), answer("Changed.")]);
                self.answered();
                self.edits += 1;
                assert_eq!(self.rig.holds("code.txt").unwrap(), format!("{new}\n"));
            }
            Rewrite => self.rewrite(),
            ByHand => {
                let line = format!("by hand {}\n", self.by_hand.len());
                let now = self.rig.holds("notes.txt").unwrap();
                self.rig.put("notes.txt", &(now + &line));
                self.rig.put("AGENTS.md", &format!("Mind {line}"));
                self.untold = true;
                self.by_hand.push(line);
            }
            Break => {
                let word = self.send(|word| {
                    vec![
                        breaks_off(&format!("HALF {word}")),
                        command(&format!("echo {word} >> ran.log")),
                        breaks_off(&format!("HALF {word}")),
                        answer(&format!("It ran, {word}.")),
                    ]
                });
                self.answered();
                self.ran.push(word);
            }
            Steer => {
                let word = self.at_work("0.4");
                let text = format!("And mind {word}");
                self.app.steer(text.clone()).unwrap();
                self.said.push(text);
                self.answered();
                self.ran.push(word);
            }
            Stop => {
                let word = self.at_work("5");
                self.app.interrupt(self.session).unwrap();
                self.settled(|s| s.turn_finished == Some(false));
                self.cut.push(word);
            }
            Unread => {
                let word = self.at_work("5");
                let text = format!("Not {word} but the other");
                self.app.steer(text.clone()).unwrap();
                let waits = |s: &ViewModelSnapshot| s.pending_steers == [text.clone()];
                wait_for("the word", || waits(&self.app.state()));
                self.app.interrupt(self.session).unwrap();
                self.settled(|s| s.turn_finished == Some(false));
                assert_eq!(self.app.take_unread(), Some(text.clone()));
                assert!(!on_screen(&self.app.state(), &text), "it was not sent");
                self.cut.push(word);
            }
            Compact => {
                let notes = self.app.state().note_seq;
                self.model(Vec::new());
                self.app.compact("").unwrap();
                wait_for("the summary", || self.app.state().note_seq > notes);
                self.rebuilt = true;
                self.reads_from.push(self.rig.asked.lock().unwrap().len());
            }
            Rewind => self.rewind(dice),
            Die => self.die(),
            DieAtWork => {
                let word = self.at_work("0.2");
                self.die();
                self.cut.push(word);
            }
        }
        self.check();
    }

    /// The model writes `notes.txt` whole, from what it saw of it last. When
    /// the user has changed the file since, that must not go through, and it
    /// does so again from what the file holds now.
    fn rewrite(&mut self) {
        if self.notes.is_empty() {
            self.change_unread();
        }
        let line = format!("by the model {}\n", self.n);
        let now = self.rig.holds("notes.txt").unwrap();
        let from = |seen: &str| calls(&[write("notes.txt", &format!("{seen}{line}"))]);
        let mut turns = vec![from(&now), answer("Written.")];
        if self.notes != now {
            if !self.notes.is_empty() {
                let blind = from(&self.notes);
                self.send(|_| vec![blind, answer("I look again.")]);
                self.answered();
                let holds = self.rig.holds("notes.txt").unwrap();
                assert_eq!(holds, now, "written over what the user wrote");
            }
            turns.insert(0, calls(&[("read", json!({"path": "notes.txt"}))]));
        }
        self.send(|_| turns);
        self.answered();
        self.notes = now + &line;
        assert_eq!(self.rig.holds("notes.txt").unwrap(), self.notes);
    }

    /// The model has seen `notes.txt` in a shell only, the user adds a line,
    /// and the model changes another one. It has not seen the user's by that,
    /// so it may not write the file whole.
    fn change_unread(&mut self) {
        let saw = self.rig.holds("notes.txt").unwrap();
        self.send(|_| vec![command("head -n 99 notes.txt | cat"), answer("I see.")]);
        self.answered();
        let line = format!("by hand {}\n", self.by_hand.len());
        self.rig.put("notes.txt", &format!("{saw}{line}"));
        self.by_hand.push(line);
        let args = json!({"path": "notes.txt", "old_string": "start", "new_string": "start."});
        self.send(|_| vec![calls(&[("edit", args)]), answer("Changed.")]);
        self.answered();
        let now = self.rig.holds("notes.txt").unwrap();
        assert!(now.starts_with("start."), "{now}");
        self.send(|_| vec![calls(&[write("notes.txt", &saw)]), answer("I look again.")]);
        self.answered();
        let holds = self.rig.holds("notes.txt").unwrap();
        assert_eq!(holds, now, "written over what the user wrote");
    }

    /// Back to before one of the last messages; the files stay.
    fn rewind(&mut self, dice: &mut Dice) {
        if self.said.is_empty() {
            return;
        }
        self.app.request_rewind_points().unwrap();
        let last = self.said.last().unwrap().clone();
        wait_for("the places", || {
            let state = self.app.state();
            state
                .rewinds
                .first()
                .is_some_and(|r| r.text.contains(&last))
        });
        let rows = self.app.state().rewinds;
        let back = dice.below(self.said.len().min(3));
        let text = self.said[self.said.len() - 1 - back].clone();
        let row = rows.iter().find(|r| r.text.contains(&text)).unwrap();
        self.app.rewind(row.at, true, false).unwrap();
        wait_for("the message to be back", || {
            self.app.take_rewind_prompt().as_deref() == Some(&text)
        });
        self.said.truncate(self.said.len() - 1 - back);
        self.rebuilt = true;
    }

    fn check(&mut self) {
        let asked = self.rig.asked.lock().unwrap().clone();
        for (at, request) in asked.iter().enumerate().skip(self.looked) {
            // A title or a summary is asked for beside the conversation.
            if asks_for_summary(request) || request["tools"].as_array().is_none_or(Vec::is_empty) {
                continue;
            }
            complete(request);
            let starts = self.reads_from.len();
            self.reads_from.retain(|from| *from > at);
            let reads = self.reads_from.len() < starts;
            if let Some(before) = &self.before {
                let of = |r: &Value| r["messages"].as_array().unwrap().clone();
                let (old, new) = (of(before), of(request));
                assert_eq!(before["tools"], request["tools"], "other tools");
                if old[0] != new[0] {
                    assert!(self.untold && reads, "another system prompt");
                    self.untold = false;
                }
                if !self.rebuilt {
                    for (n, (old, new)) in old.iter().zip(&new).enumerate().skip(1) {
                        assert_eq!(old, new, "message {n} was sent as another one before");
                    }
                    assert!(old.len() <= new.len(), "messages are gone");
                }
            }
            self.before = Some(request.clone());
            self.rebuilt = false;
        }
        self.looked = asked.len();

        let state = self.app.state();
        assert_eq!(state.streaming_text, "", "half an answer stands there");
        let shown = format!("{:?}", state.history);
        assert!(!shown.contains("HALF"), "half an answer was kept");
        for text in &self.said {
            assert!(on_screen(&state, text), "`{text}` is not on the screen");
        }
        if let Some(request) = self.before.as_ref().filter(|_| !self.rebuilt) {
            let sent = request["messages"].to_string();
            assert!(!sent.contains("HALF"), "half an answer was sent back");
            for text in &self.said {
                assert!(sent.contains(text), "the model is not told `{text}`");
            }
        }

        let ran = self.rig.holds("ran.log").unwrap_or_default();
        let times = |word: &String| ran.lines().filter(|line| line == word).count();
        for word in &self.ran {
            assert_eq!(times(word), 1, "how often {word} ran");
        }
        for word in &self.cut {
            assert!(times(word) <= 1, "{word} ran twice");
        }
        let notes = self.rig.holds("notes.txt").unwrap();
        for line in &self.by_hand {
            assert!(notes.contains(line), "lost: {line}");
        }
    }
}

fn play(seed: u64) {
    eprintln!("chat {seed}");
    let mut dice = Dice(seed);
    let mut chat = Chat::new();
    for _ in 0..STEPS {
        let step = MIX[dice.below(MIX.len())];
        chat.play(step, &mut dice);
    }
    // Whatever came last, the conversation goes on.
    chat.play(Ask, &mut dice);
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// Every step at least once, in an order that makes sense to a reader.
#[test]
fn one_chat_with_everything() {
    let mut chat = Chat::new();
    let mut dice = Dice(0);
    for step in [
        Ask, Run, Edit, Rewrite, ByHand, Rewrite, Break, Steer, Stop, Unread, Run, DieAtWork, Run,
        Compact, ByHand, Rewrite, Rewind, Edit, Die, Ask,
    ] {
        chat.play(step, &mut dice);
    }
}

#[test]
fn chats_in_any_order() {
    if let Some(seed) = number("TEUMI_CHAT_SEED") {
        return play(seed);
    }
    let chats = number("TEUMI_CHATS").unwrap_or(12);
    // Four at a time: each has a server of its own and mostly waits.
    std::thread::scope(|scope| {
        for lane in 0..4 {
            scope.spawn(move || (1..=chats).filter(|n| n % 4 == lane).for_each(play));
        }
    });
}
