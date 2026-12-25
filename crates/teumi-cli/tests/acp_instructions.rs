//! `AGENTS.md` and `CLAUDE.md` over ACP: a run may change them only with the
//! yes of a person to that very change. Here for the file tools; what a shell
//! command does is in `acp_instructions_shell.rs`.

#![cfg(unix)]

mod acp_rig;

use acp_rig::*;
use serde_json::{json, Value};

/// Yolo mode, and a yes to the first change: each write is asked about, with
/// the change, and the answer holds for that one only.
#[test]
fn each_write_is_asked_about_in_yolo_mode() {
    let rig = Rig::new(&[
        calls(&[write("notes.txt", "free\n"), write("AGENTS.md", "one\n")]),
        calls(&[
            ("read", json!({"path": "AGENTS.md"})),
            (
                "edit",
                json!({"path": "AGENTS.md", "old_string": "one", "new_string": "two"}),
            ),
            write("docs/CLAUDE.md", "deep\n"),
        ]),
        calls(&[(
            "bash",
            json!({"command": "cat > AGENTS.md <<'EOF'\nshell\nEOF"}),
        )]),
    ]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, stop) = client.prompt("note it down", &[Yes, No, Dismiss, No]);
    assert_eq!(stop, "end_turn");
    assert_eq!(asked.len(), 4, "{asked:#?}");

    // The whole of what a client goes by.
    let path = rig.path("AGENTS.md");
    let first = &asked[0]["params"];
    let expected = json!({MARKER: {"path": path, "file": "AGENTS.md", "timeoutMs": 600_000}});
    assert_eq!(first["_meta"], expected);
    let call = &first["toolCall"];
    let diff = json!([{"type": "diff", "path": path, "newText": "one\n"}]);
    assert_eq!(call["content"], diff);
    assert_eq!(call["kind"], "edit");
    assert_eq!(call["title"], "Write AGENTS.md");
    assert_eq!(call["locations"], json!([{"path": path}]));
    let options: Vec<&Value> = first["options"].as_array().unwrap().iter().collect();
    let kinds: Vec<&Value> = options.iter().map(|o| &o["kind"]).collect();
    assert_eq!(kinds, ["allow_once", "reject_once"]);
    // It is about the step that the client knows.
    let known = |id: &Value| {
        let of = |m: &&Value| m["params"]["update"]["sessionUpdate"] == "tool_call";
        let mut starts = client.others.iter().filter(of);
        starts.any(|m| m["params"]["update"]["toolCallId"] == *id)
    };
    assert!(asked
        .iter()
        .all(|q| known(&q["params"]["toolCall"]["toolCallId"])));

    let diff = json!([{"type": "diff", "path": path, "oldText": "one\n", "newText": "two\n"}]);
    assert_eq!(asked[1]["params"]["toolCall"]["content"], diff);
    assert_eq!(marker(&asked[2])["file"], "docs/CLAUDE.md");
    let diff = json!([{"type": "diff", "path": path, "oldText": "one\n", "newText": "shell\n"}]);
    assert_eq!(asked[3]["params"]["toolCall"]["content"], diff);

    assert_eq!(rig.holds("notes.txt").as_deref(), Some("free\n"));
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("one\n"));
    assert!(!rig.path("docs").exists(), "not even the folder");
    let told = rig.told_model();
    assert!(
        told.contains("denied by the user: nothing was written to `AGENTS.md`"),
        "{told}"
    );
    assert!(
        told.contains("nothing was written to `docs/CLAUDE.md`"),
        "{told}"
    );
}

/// Nothing that allows writes in general allows these: a flag, the mode, rules
/// and hooks of a config file, or a yes to all that came before.
#[test]
fn no_setting_answers_for_the_person() {
    let loose = "[pair]\nenabled = false\n\
                 [permissions]\nmode = \"yolo\"\nallow = [\"write\", \"write(AGENTS.md)\"]\n\
                 [hooks]\npre_tool = \"exit 0\"\n";
    let flags: [&[&str]; 4] = [
        &[],
        &["--allow", "write"],
        &["--approve-all"],
        &["--approval-mode", "ask", "--allow", "write"],
    ];
    for flags in flags {
        let rig = Rig::new(&[
            calls(&[write("a.txt", "a"), write("AGENTS.md", "one\n")]),
            calls(&[write("CLAUDE.md", "mine\n"), write("AGENTS.md", "two\n")]),
        ]);
        // Of the repo, and even of the user.
        rig.put(".teumi/config.toml", loose);
        rig.put("../home/.config/teumi/config.toml", loose);
        let mut client = rig.client(flags);
        let (asked, _) = client.prompt("go", &[Yes, No, No]);
        let files: Vec<&Value> = asked.iter().map(|q| &marker(q)["file"]).collect();
        assert_eq!(files, ["AGENTS.md", "CLAUDE.md", "AGENTS.md"], "{flags:?}");
        assert_eq!(rig.holds("a.txt").as_deref(), Some("a"));
        assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("one\n"));
        assert_eq!(rig.holds("CLAUDE.md"), None);
    }
}

/// In ask mode there is one question, not two, and only that about an
/// instruction file has the mark.
#[test]
fn ask_mode_asks_once() {
    let turn = calls(&[write("a.txt", "a"), write("AGENTS.md", "mine\n")]);
    let rig = Rig::new(&[turn]);
    let mut client = rig.client(&["--approval-mode", "ask"]);
    let (asked, _) = client.prompt("go", &[Yes, Yes]);
    assert_eq!(asked.len(), 2);
    assert!(asked[0]["params"].get("_meta").is_none());
    assert_eq!(marker(&asked[1])["file"], "AGENTS.md");
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("mine\n"));

    // Where nothing may be written, nobody is asked.
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
    let mut client = rig.client(&["--approve-all", "--deny", "write"]);
    assert_eq!(client.prompt("go", &[]).0.len(), 0);
    assert_eq!(rig.holds("AGENTS.md"), None);
}

#[test]
fn no_answer_is_a_no() {
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
    let promise = json!({"_meta": {MARKER: true}});
    let mut client = rig.start(&["--approve-all"], promise, Some("1"));
    let (asked, stop) = client.prompt("go", &[Nothing]);
    assert_eq!((asked.len(), stop), (1, json!("end_turn")));
    assert_eq!(marker(&asked[0])["timeoutMs"], 1000);
    // The client can take the question away.
    let over = client
        .others
        .iter()
        .find(|m| m["method"] == "$/cancel_request");
    assert_eq!(over.unwrap()["params"]["requestId"], asked[0]["id"]);
    let told = rig.told_model();
    assert!(
        told.contains("timed out (no answer from the user): nothing was written"),
        "{told}"
    );

    // A yes that comes too late changes nothing, also for the next question.
    let late = json!({"outcome": "selected", "optionId": "allow"});
    client.answer(&asked[0], late);
    let again = calls(&[write("AGENTS.md", "mine\n")]);
    rig.turns.lock().unwrap().push_back(again);
    let (asked, _) = client.prompt("again", &[No]);
    assert_eq!(asked.len(), 1);
    assert_eq!(rig.holds("AGENTS.md"), None);
}

#[test]
fn a_cancelled_prompt_writes_nothing() {
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, stop) = client.prompt("go", &[Stop]);
    assert_eq!((asked.len(), stop), (1, json!("cancelled")));
    client.prompt("and now?", &[]);
    assert_eq!(rig.holds("AGENTS.md"), None);
    // A turn that is cut off may be gone from the conversation. If it is
    // there, it says that nothing was written.
    let told = rig.told_model();
    assert!(
        told.is_empty() || told.contains("nothing was written"),
        "{told}"
    );
}

/// A client that does not know the mark could answer by itself: as before,
/// nothing asks it and nothing is written.
#[test]
fn without_the_clients_promise_it_stays_blocked() {
    for capabilities in [json!({}), json!({"_meta": {MARKER: "yes"}})] {
        let rig = Rig::new(&[calls(&[write("AGENTS.md", "mine\n")])]);
        let mut client = rig.start(&["--approve-all"], capabilities, None);
        let (asked, _) = client.prompt("/init", &[]);
        assert_eq!(asked.len(), 0);
        assert_eq!(rig.holds("AGENTS.md"), None);
        assert!(rig.told_model().contains("write-protected"));
    }
}

#[test]
fn init_asks_the_same_way() {
    let rig = Rig::new(&[calls(&[write("AGENTS.md", "# Rules\n")])]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("/init", &[Yes]);
    assert_eq!(marker(&asked[0])["file"], "AGENTS.md");
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("# Rules\n"));
}

/// The folders that hold settings stay closed, and no other way leads to an
/// instruction file: a link, a tool that changes many files, letter case.
#[test]
fn what_was_closed_stays_closed() {
    let replace = json!({"pattern": "old", "replacement": "new", "path": "AGENTS.md"});
    let rig = Rig::new(&[calls(&[
        write(".git/config", "x"),
        write(".git/AGENTS.md", "x"),
        write(".claude/CLAUDE.md", "x"),
        write(".teumi/config.toml", "x"),
        write(".teumi/skills/a/SKILL.md", "x"),
        write("../AGENTS.md", "x"),
        write("CLAUDE.md", "x"),
        write("agents.md", "x"),
        ("replace", replace),
    ])]);
    rig.put("AGENTS.md", "old\n");
    std::os::unix::fs::symlink("AGENTS.md", rig.path("CLAUDE.md")).unwrap();
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("go", &[]);
    assert_eq!(asked.len(), 0, "{asked:#?}");
    assert_eq!(rig.holds("AGENTS.md").as_deref(), Some("old\n"));
    for name in [
        ".git/config",
        ".git/AGENTS.md",
        ".claude",
        ".teumi",
        "../AGENTS.md",
    ] {
        assert!(!rig.path(name).exists(), "{name}");
    }
    assert_eq!(rig.told_model().matches("write-protected").count(), 9);
}

/// A call that would fail, and a change that nobody could see in full, are
/// answered without a question.
#[test]
fn a_person_is_asked_only_about_what_can_be_seen_and_done() {
    let rig = Rig::new(&[calls(&[
        write("CLAUDE.md", "blind\n"),
        (
            "edit",
            json!({"path": "AGENTS.md", "old_string": "none", "new_string": "x"}),
        ),
        write("sub/AGENTS.md", "be good\u{e0041}\n"),
        write("sub/CLAUDE.md", &"long line\n".repeat(12_000)),
    ])]);
    rig.put("CLAUDE.md", "kept\n");
    rig.put("AGENTS.md", "old\n");
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("go", &[]);
    assert_eq!(asked.len(), 0, "{asked:#?}");
    assert!(!rig.path("sub").exists());
    let told = rig.told_model();
    for why in [
        "has not been read",
        "`old_string` was not found",
        "U+E0041",
        "cannot be shown to the user",
    ] {
        assert!(told.contains(why), "{why}: {told}");
    }
}

#[test]
fn a_sub_agents_write_is_asked_about_too() {
    let rig = Rig::new(&[
        calls(&[("delegate", json!({"task": "write the rules down"}))]),
        calls(&[write("AGENTS.md", "from below\n")]),
        calls(&[write("CLAUDE.md", "from below\n")]),
    ]);
    let mut client = rig.client(&["--approve-all"]);
    let (asked, _) = client.prompt("go", &[No, Yes]);
    let files: Vec<&Value> = asked.iter().map(|q| &marker(q)["file"]).collect();
    assert_eq!(files, ["AGENTS.md", "CLAUDE.md"], "{}", rig.told_model());
    let call = &asked[0]["params"]["toolCall"];
    assert!(call["title"].as_str().unwrap().starts_with('['), "{call}");
    assert_eq!(call["content"][0]["newText"], "from below\n");
    assert_eq!(rig.holds("AGENTS.md"), None);
}
