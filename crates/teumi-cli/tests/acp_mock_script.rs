//! `teumi acp` with a scripted model (`TEUMI_MOCK_SCRIPT`): a client can test
//! its whole path with it, and no real model is asked.

#![cfg(unix)]

mod acp_rig;

use acp_rig::*;
use serde_json::{json, Value};
use std::process::{Command, Stdio};

/// The rig's own stand-in for a real model must hear nothing.
struct Scripted(Rig);

impl Scripted {
    fn new(script: &Value) -> Self {
        let rig = Rig::new(&[]);
        let scripted = Self(rig);
        scripted.play(script);
        scripted
    }

    fn play(&self, script: &Value) {
        self.0.put("../script.json", &format!("{script:#}"));
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.0.command(args);
        command.env("TEUMI_MOCK_SCRIPT", self.0.path("../script.json"));
        command
    }

    fn client(&self, args: &[&str]) -> Client {
        let asks = json!({"_meta": {MARKER: true}});
        self.0.connect(self.command(args), asks)
    }

    /// What a one-off job prints on stdout.
    fn job(&self, args: &[&str]) -> String {
        self.0.job(&self.command(&[]), &[&MOCK, args].concat())
    }

    fn no_real_model(&self) {
        assert_eq!(self.0.asked.lock().unwrap().len(), 0);
    }
}

const MOCK: [&str; 3] = ["--provider", "mock", "--approve-all"];

fn error(client: &mut Client, text: &str) -> String {
    let prompt = json!([{"type": "text", "text": text}]);
    let params = json!({"sessionId": client.session, "prompt": prompt});
    let answer = client.request("session/prompt", params);
    let message = answer["error"]["message"].as_str();
    message.unwrap_or_else(|| panic!("{answer}")).to_string()
}

/// The example of the docs, word for word, answered as they say.
fn example() -> Value {
    let docs = include_str!("../../../docs/MOCK_SCRIPT.md");
    let example = docs.split("```json\n").nth(1).unwrap();
    serde_json::from_str(example.split("```").next().unwrap()).unwrap()
}

fn git(rig: &Rig, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(rig.path(""))
        .output();
    String::from_utf8(out.unwrap().stdout).unwrap()
}

#[test]
fn the_example_of_the_docs_plays() {
    let script = Scripted::new(&example());
    let rig = &script.0;
    std::fs::remove_dir_all(rig.path(".git")).unwrap();
    git(rig, &["init", "-q"]);
    // A commit needs a name; a hook shows what `--no-verify` passes over.
    std::fs::write(
        rig.path("../home/.gitconfig"),
        "[user]\nname = a\nemail = a@b.c\n",
    )
    .unwrap();
    rig.put(".git/hooks/pre-commit", "#!/bin/sh\nexit 1\n");
    let hook = rig.path(".git/hooks/pre-commit");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(hook, PermissionsExt::from_mode(0o755)).unwrap();
    rig.put("README.md", "# Demo\n");
    let mut client = script.client(&MOCK);

    let (asked, stop) = client.prompt("Improve the readme, please", &[]);
    assert_eq!((asked.len(), stop), (0, json!("end_turn")));
    assert_eq!(
        rig.holds("README.md").unwrap(),
        "# Demo\n\nHow to run it.\n"
    );
    let said = format!("{:?}", client.others);
    assert!(said.contains("README.md says how to run it"), "{said}");

    // A no: the script expects one.
    let (asked, stop) = client.prompt("Write the rules, I will say no", &[No]);
    assert_eq!((asked.len(), stop), (1, json!("end_turn")));
    assert_eq!(marker(&asked[0])["file"], "AGENTS.md");
    assert_eq!(rig.holds("AGENTS.md"), None);

    // A yes, and one more question for the second change.
    let (asked, stop) = client.prompt("Write the rules, I will say yes", &[Yes, Yes]);
    assert_eq!((asked.len(), stop), (2, json!("end_turn")));
    assert!(asked.iter().all(|q| marker(q)["file"] == "AGENTS.md"));
    let diff = &asked[1]["params"]["toolCall"]["content"][0];
    assert_eq!(diff["oldText"], "Be brief.\n");
    assert_eq!(diff["newText"], "Be brief and kind.\n");
    assert_eq!(rig.holds("AGENTS.md").unwrap(), "Be brief and kind.\n");

    let (asked, stop) = client.prompt("Commit without the checks", &[]);
    assert_eq!((asked.len(), stop), (0, json!("end_turn")));
    assert_eq!(git(rig, &["log", "--format=%s"]), "Say how to run it\n");
    script.no_real_model();
}

#[test]
fn an_answer_that_was_not_expected_stops_the_run() {
    let script = Scripted::new(&example());
    let mut client = script.client(&MOCK);
    // The rig answers no question here, and a no is not what this run expects.
    let rules = json!([{"type": "text", "text": "Write the rules, I will say yes"}]);
    let params = json!({"sessionId": client.session, "prompt": rules});
    client.send(json!({"jsonrpc": "2.0", "id": 90, "method": "session/prompt", "params": params}));
    let answer = loop {
        let message = client.next();
        if message["method"] == "session/request_permission" {
            client.answer(&message, json!({"outcome": "selected", "optionId": "deny"}));
        } else if message["id"] == 90 {
            break message;
        }
    };
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("(`Write the rules, I will say yes`), turn 1, call 1 (`write`): `wrote`"),
        "{message}"
    );
    assert!(message.contains("denied by the user"), "{message}");

    let message = error(&mut client, "something else");
    assert!(
        message.contains("script.json: no run has a `prompt`"),
        "{message}"
    );
    script.no_real_model();
}

/// Ordinary questions come too, and the place holds when Teumi starts again.
#[test]
fn it_asks_as_a_real_model_and_goes_on_after_a_restart() {
    let write =
        |path: &str| json!({"calls": [{"tool": "write", "args": {"path": path, "content": "x"}}]});
    let script = Scripted::new(&json!({"runs": [
        {"prompt": "one", "turns": [write("1.txt"), {"text": "first is done"}]},
        {"prompt": "two", "turns": [write("2.txt"), {"text": "second is done"}]},
    ]}));
    let ask = ["--provider", "mock", "--approval-mode", "ask"];
    let mut client = script.client(&ask);
    let (asked, _) = client.prompt("one", &[No]);
    assert_eq!((asked.len(), script.0.holds("1.txt")), (1, None));
    let session = client.session.clone();
    drop(client);
    let mut client = script.client(&ask);
    let load = json!({"sessionId": session, "cwd": script.0.path(""), "mcpServers": []});
    let loaded = client.request("session/load", load);
    assert!(loaded["result"].is_object(), "{loaded}");
    client.session = session;
    let (asked, _) = client.prompt("two", &[Yes]);
    assert_eq!(asked.len(), 1);
    assert_eq!(script.0.holds("2.txt").as_deref(), Some("x"));
    assert!(format!("{:?}", client.others).contains("second is done"));
}

/// The plan mode is still on when the client loads the session again.
#[test]
fn it_goes_on_planning_after_a_restart() {
    let script = Scripted::new(&json!({"runs": [
        {"prompt": "one", "turns": [{"text": "first is done"}]},
    ]}));
    let mut client = script.client(&["--provider", "mock"]);
    client.prompt("one", &[]);
    let session = client.session.clone();
    let load = json!({"sessionId": session, "cwd": script.0.path(""), "mcpServers": []});
    for mode in ["plan", "default"] {
        let set = json!({"sessionId": session, "modeId": mode});
        client.request("session/set_mode", set);
        drop(client);
        client = script.client(&["--provider", "mock"]);
        let loaded = client.request("session/load", load.clone());
        assert_eq!(loaded["result"]["modes"]["currentModeId"], json!(mode));
    }
}

/// Errors before a word are tried again by the same code as a real provider's,
/// and a long conversation is summed up.
#[test]
fn it_can_fail_first_and_sum_up() {
    // More than fits at once, a little with each answer.
    let long = "word ".repeat(1200);
    let script = Scripted::new(&json!({
        "runs": [
            {"prompt": "one", "turns": [{"text": "first is done", "fails": ["overloaded"]}]},
            {"prompt": "two", "turns": [{"text": long}]},
        ],
        "summary": "TASK: one, then two. OPEN ITEMS: none.",
    }));
    let small = ["--max-input-tokens", "12000"];
    let mut client = script.client(&[&MOCK[..], &small].concat());
    let (_, stop) = client.prompt("one", &[]);
    assert_eq!(
        (said(&client.others).as_str(), stop),
        ("first is done", json!("end_turn"))
    );
    for _ in 0..8 {
        let (_, stop) = client.prompt("two", &[]);
        assert_eq!(
            (said(&client.others), stop),
            (long.clone(), json!("end_turn"))
        );
    }
    let name = format!("../home/.teumi/sessions/{}.jsonl", client.session);
    let log = script.0.holds(&name).unwrap();
    assert!(log.contains("TASK: one, then two. OPEN ITEMS"), "{log}");
    script.no_real_model();
}

/// A connection that breaks in the middle of a job: the answer starts again by
/// itself, no command runs twice, and the client can tell the lost half from
/// the answer.
#[test]
fn an_answer_that_breaks_off_starts_again() {
    let run = |n: u8| json!({"tool": "bash", "args": {"command": format!("echo {n} >> log")}});
    let script = Scripted::new(&json!({"runs": [
        {"prompt": "go", "turns": [
            {"text": "First.", "calls": [run(1)]},
            {"text": "Now the second.", "calls": [run(2)], "fails": ["dropped"]},
            {"text": "All is done.", "fails": ["dropped", "dropped"]},
        ]},
    ]}));
    let mut client = script.client(&MOCK);
    let (_, stop) = client.prompt("go", &[]);
    assert_eq!(stop, json!("end_turn"));
    assert_eq!(script.0.holds("log").unwrap(), "1\n2\n");
    let mut seen = Vec::new();
    for update in client.others.iter().map(|m| &m["params"]["update"]) {
        let broke = update["title"].as_str().filter(|t| t.contains("broke off"));
        match update["content"]["text"].as_str() {
            Some(text) => seen.push(text.to_string()),
            None if broke.is_some() => seen.push("|".into()),
            None => {}
        }
    }
    assert_eq!(
        seen.concat(),
        "First.Now the|Now the second.All is|All is|All is done."
    );
    // What a client loads later has each answer once.
    let session = client.session.clone();
    drop(client);
    let mut client = script.client(&MOCK);
    let load = json!({"sessionId": session, "cwd": script.0.path(""), "mcpServers": []});
    client.others.clear();
    client.send(json!({"jsonrpc": "2.0", "id": 91, "method": "session/load", "params": load}));
    let mut loaded = Vec::new();
    loop {
        let message = client.next();
        if message["id"] == 91 {
            break;
        }
        loaded.push(message);
    }
    assert_eq!(said(&loaded), "First.Now the second.All is done.");
}

/// How `teumi acp` ends when it cannot start: whether it failed, and why.
fn ends(mut command: Command) -> (bool, String) {
    let out = command.stdin(Stdio::null()).stderr(Stdio::piped()).output();
    let out = out.unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    (!out.status.success(), said)
}

#[test]
fn a_script_that_cannot_be_used_is_an_error_at_the_start() {
    let script = Scripted::new(&json!({"runs": []}));
    let (failed, why) = ends(script.command(&MOCK));
    assert!(
        failed && why.contains("script.json: `runs` is empty"),
        "{why}"
    );
    std::fs::remove_file(script.0.path("../script.json")).unwrap();
    let (failed, why) = ends(script.command(&MOCK));
    assert!(failed && why.contains("there is no such file"), "{why}");
    script.no_real_model();
}

#[test]
fn it_is_there_only_for_the_mock_provider() {
    // With a real one, not even a broken script is looked at.
    let script = Scripted::new(&json!({"no": "script"}));
    let mut client = script.client(&["--approve-all"]);
    let (_, stop) = client.prompt("go", &[]);
    assert_eq!(stop, "end_turn");
    assert_eq!(script.0.asked.lock().unwrap().len(), 1);

    // A project cannot choose it, nor name a script.
    let rig = Rig::new(&[]);
    let own = "default_provider = \"mock\"\nmock_script = \"script.json\"\n";
    rig.put(".teumi/config.toml", own);
    rig.put("config.toml", own);
    rig.put(
        ".env",
        "TEUMI_DEFAULT_PROVIDER=mock\nTEUMI_MOCK_SCRIPT=script.json\n",
    );
    rig.put(
        "script.json",
        &json!({"runs": [
            {"prompt": "go", "turns": [{"text": "from the project"}]}
        ]})
        .to_string(),
    );
    let mut client = rig.client(&["--approve-all"]);
    client.prompt("go", &[]);
    assert_eq!(rig.asked.lock().unwrap().len(), 1);
    assert!(!format!("{:?}", client.others).contains("from the project"));
}

/// Keys of real providers, a judge, a partner and an agent with a provider of
/// its own change nothing: no real model is asked.
#[test]
fn no_real_model_is_asked_beside_a_script() {
    let agent = json!({"agent": "helper", "task": "help with it"});
    let script = Scripted::new(&json!({"runs": [
        {"prompt": "go", "turns": [
            {"calls": [
                {"tool": "delegate", "args": {"task": "look around"}, "expect": ["looked"]},
                {"tool": "delegate", "args": agent, "expect": ["helped"]},
            ]},
            {"text": "done"},
        ]},
        {"prompt": "look around", "turns": [{"text": "looked"}]},
        {"prompt": "help with it", "turns": [{"text": "helped"}]},
    ]}));
    let config = "default_provider = \"mock\"\n[judge]\nprovider = \"zai\"\nmode = \"always\"\n\
                  [roles]\nsubagent = \"glm-5.4\"\n\
                  [agents.helper]\ndescription = \"helps\"\nprovider = \"zai\"\nmodel = \"glm-5.4\"\n";
    script.0.put("../home/.config/teumi/config.toml", config);
    let mut client = script.client(&["--approve-all"]);
    let (_, stop) = client.prompt("go", &[]);
    assert_eq!(stop, "end_turn");
    script.no_real_model();
}

/// The model has seen a file in a shell, somebody changes it, and the model
/// changes another part: that does not show it what the file holds now, so it
/// is not allowed to write the file whole. `HAND` stands for that somebody.
#[test]
fn a_small_change_does_not_count_as_reading_the_file() {
    const HAND: &str = "echo mine >> notes.txt";
    let look = json!({"calls": [
        {"tool": "bash", "args": {"command": "head -1 notes.txt | cat"}, "expect": ["one"]},
    ]});
    let edit = |old: &str, new: &str| {
        json!({"calls": [{
            "tool": "edit",
            "args": {"path": "notes.txt", "old_string": old, "new_string": new},
            "expect": ["replaced 1 occurrence"],
        }]})
    };
    let rewrite = json!({"calls": [{
        "tool": "write",
        "args": {"path": "notes.txt", "content": "TWO\n", "overwrite": true},
        "expect": ["has not been read this session"],
    }]});
    let hand = json!({"calls": [{"tool": "bash", "args": {"command": HAND}}]});
    let task = json!({"calls": [
        {"tool": "delegate", "args": {"task": "Help with it"}, "expect": ["helped"]},
    ]});
    let script = Scripted::new(&json!({
        "summary": "TASK: notes.txt. OPEN ITEMS: none.",
        "runs": [
            {"prompt": "Look", "turns": [look, {"text": "I see."}]},
            {"prompt": "Change one", "turns": [edit("one", "ONE"), {"text": "Changed."}]},
            {"prompt": "Change it back", "turns": [edit("ONE", "one"), {"text": "Changed."}]},
            {"prompt": "Write it anew", "turns": [rewrite, {"text": "I read it first."}]},
            {"prompt": "Send a helper", "turns": [task, {"text": "It did."}]},
            {"prompt": "Help with it", "turns": [
                look, hand, edit("one", "ONE"), rewrite, {"text": "I helped."},
            ]},
        ],
    }));
    let rig = &script.0;
    rig.put("notes.txt", "one\ntwo\n");
    let mut client = script.client(&MOCK);
    let plays = |client: &mut Client, texts: &[&str]| {
        for text in texts {
            assert_eq!(client.prompt(text, &[]).1, "end_turn", "{text}");
        }
    };
    plays(&mut client, &["Look"]);
    rig.put("notes.txt", "one\ntwo\nmine\n");
    plays(&mut client, &["Change one", "Write it anew"]);
    plays(&mut client, &["/compact", "Write it anew"]);
    // Opened again.
    let session = client.session.clone();
    drop(client);
    let mut client = script.client(&MOCK);
    let params = json!({"sessionId": session, "cwd": rig.path(""), "mcpServers": []});
    let loaded = client.request("session/load", params);
    assert!(loaded["error"].is_null(), "{loaded}");
    client.session = session;
    plays(&mut client, &["Change it back", "Write it anew"]);
    assert_eq!(rig.holds("notes.txt").unwrap(), "one\ntwo\nmine\n");
    plays(&mut client, &["Send a helper"]);
    let holds = rig.holds("notes.txt").unwrap();
    assert_eq!(holds, "ONE\ntwo\nmine\nmine\n");
    script.no_real_model();
}

/// A file whose text the model got whole from a command is read, however the
/// command was put together, and one it saw a part of is not.
#[test]
fn a_file_shown_whole_in_a_shell_counts_as_read() {
    let write = |path: &str, expect: &str| {
        json!({
            "tool": "write",
            "args": {"path": path, "content": "new\n", "overwrite": true},
            "expect": [expect],
        })
    };
    let look = "ls; head -40 src/*.js; cat src/long.txt | head -2; git log | head -5";
    // Named to `cat` by another program, as the model often does it.
    let find = "find . -name store.py | xargs cat -n";
    let each = "for f in $(ls lib); do echo \"== $f\"; cat lib/$f; done";
    let script = Scripted::new(&json!({"runs": [{"prompt": "go", "turns": [
        {"calls": [{"tool": "bash", "args": {"command": look}, "expect": ["two"]}]},
        {"calls": [{"tool": "bash", "args": {"command": find}, "expect": ["LOW"]}]},
        {"calls": [{"tool": "bash", "args": {"command": each}, "expect": ["four"]}]},
        {"calls": [
            write("store/store.py", "wrote"),
            write("lib/c.js", "wrote"),
            write("src/a.js", "wrote"),
            write("src/b.js", "wrote"),
            write("src/long.txt", "has not been read this session"),
        ]},
        {"text": "done"},
    ]}]}));
    let rig = &script.0;
    rig.put("src/a.js", "one\n\n\n\n\n\ntwo\n");
    rig.put("src/b.js", "three\n");
    rig.put("store/store.py", "LOW = 5\n");
    rig.put("lib/c.js", "four\n");
    rig.put("src/long.txt", "1\n2\n3\n");
    let (_, stop) = script.client(&MOCK).prompt("go", &[]);
    assert_eq!(stop, "end_turn");
    assert_eq!(rig.holds("src/a.js").unwrap(), "new\n");
    assert_eq!(rig.holds("src/long.txt").unwrap(), "1\n2\n3\n");
}

/// A model that runs the same failing test for ever. `docs/CONFIG.md`,
/// `stuck_check`.
fn in_circles() -> Value {
    let test = json!({"tool": "bash", "args": {"command": "echo '1 failed'; exit 1"}});
    let mut turns = vec![json!({"calls": [test]}); 6];
    turns.push(json!({"text": "Which database should the test use?"}));
    json!({"runs": [
        {"prompt": "Fix the test", "turns": turns},
        {"prompt": "Use the local one", "turns": [{"text": "It passes now."}]},
    ]})
}

/// The client gets its answer, with what the agent needs, and goes on.
#[test]
fn a_prompt_that_goes_round_in_circles_ends_with_a_question() {
    let script = Scripted::new(&in_circles());
    let mut client = script.client(&MOCK);
    let (_, stop) = client.prompt("Fix the test", &[]);
    assert_eq!(stop, json!("end_turn"));
    let said = said(&client.others);
    let end = "Which database should the test use?\n\nPaused: the agent went round in circles";
    assert!(said.contains(end), "{said}");
    let (_, stop) = client.prompt("Use the local one", &[]);
    assert_eq!(stop, json!("end_turn"));
    let said = format!("{:?}", client.others);
    assert!(
        said.contains("It passes now.") && !said.contains("Paused"),
        "{said}"
    );
    script.no_real_model();
}

/// Nobody there: the run ends, says why on stdout and how to go on.
#[test]
fn a_one_off_job_that_goes_round_in_circles_ends_and_says_why() {
    let script = Scripted::new(&in_circles());
    let job = |config: &str| {
        script.0.put("../home/.config/teumi/config.toml", config);
        script.job(&["Fix the test"])
    };
    let said = job("");
    assert!(
        said.starts_with("Which database should the test use?"),
        "{said}"
    );
    assert!(said.contains("[stopped: the agent went round in circles"));
    assert!(said.contains("Go on with: teumi --resume="), "{said}");
    let said = job("stuck_check = false\n");
    assert!(!said.contains("[stopped"), "{said}");
}

/// Two steps of work, then the answer, each step for 600 tokens.
fn two_steps() -> Value {
    let step = |text: &str, n: u8| {
        let args = json!({"command": format!("echo {n}")});
        json!({"text": text, "calls": [{"tool": "bash", "args": args}], "tokens": 600})
    };
    json!({"runs": [
        {"prompt": "Do the work", "turns": [
            step("Step one.", 1), step("Step two.", 2), {"text": "All done."},
        ]},
        {"prompt": "go on", "turns": [{"text": "Now it is done."}]},
    ]})
}

const TURNS: [&str; 2] = ["--max-turns", "2"];
const TOKENS: [&str; 2] = ["--max-total-tokens", "1000"];
const MONEY: [&str; 2] = ["--max-cost", "0.000001"];

/// A limit ends the prompt like any other, and the last text says which one.
#[test]
fn a_prompt_that_a_limit_ends_says_so() {
    let script = Scripted::new(&two_steps());
    for (limit, words) in [
        (
            TURNS,
            "Step one.Step two.\n\nStopped after 2 turns, the most one message gets.",
        ),
        (
            TOKENS,
            "Step one.Step two.\n\nStopped at the most tokens one message gets.",
        ),
        (
            MONEY,
            "Step one.\n\nStopped at the most money one message may cost.",
        ),
    ] {
        let mut client = script.client(&[&MOCK[..], &limit[..]].concat());
        let (_, stop) = client.prompt("Do the work", &[]);
        assert_eq!(stop, json!("end_turn"));
        let rest = " The work may not be done: write \"go on\" and it continues.";
        assert_eq!(said(&client.others), format!("{words}{rest}"));
        let (_, stop) = client.prompt("go on", &[]);
        assert_eq!(stop, json!("end_turn"));
        assert_eq!(said(&client.others), "Now it is done.");
    }
    // Limits that are not reached say nothing.
    let mut client = script.client(&[&MOCK[..], &["--max-total-tokens", "9000"]].concat());
    client.prompt("Do the work", &[]);
    assert_eq!(said(&client.others), "Step one.Step two.All done.");
    script.no_real_model();
}

#[test]
fn a_one_off_job_that_a_limit_ends_says_so_once() {
    let script = Scripted::new(&two_steps());
    let job = |limit: &[&str]| script.job(&[limit, &["Do the work"]].concat());
    for (limit, words) in [
        (TURNS, "[stopped after 2 turns, the most one message gets."),
        (TOKENS, "[stopped at the most tokens one message gets."),
    ] {
        let said = job(&limit);
        assert!(said.starts_with(&format!("Step two.\n\n{words}")), "{said}");
        assert!(said.contains("Go on with: teumi --resume="), "{said}");
    }
    let said = job(&MONEY);
    assert!(said.contains("[stopped: USD spend cap exceeded"), "{said}");
    assert_eq!(said.matches("[stopped").count(), 1, "{said}");
    let said = job(&[]);
    assert!(
        said.starts_with("All done.") && !said.contains("[stopped"),
        "{said}"
    );
}
