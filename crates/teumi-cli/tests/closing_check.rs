//! What a run ends on after the look at its own work: in an editor (ACP), in
//! a session that is opened again, and in what a one-off job prints.

#![cfg(unix)]

mod acp_rig;

use acp_rig::*;
use serde_json::{json, Value};

const SUMMARY: &str = "The port and the name are in.\n\nYou named no port, so I took 8080.";
const FINE: &str = "Everything matches the original request.";

/// Two files that nothing ran and a summary, then what comes after "Before finishing: ...".
fn rig(check: &[Value]) -> Rig {
    let mut turns = vec![
        calls(&[
            write("port.py", "PORT = 8080"),
            write("name.py", "NAME = 1"),
        ]),
        text(SUMMARY),
    ];
    turns.extend_from_slice(check);
    Rig::new(&turns)
}

fn text(words: &str) -> Value {
    json!({"role": "assistant", "content": words})
}

/// What an editor shows of the job, and what it shows when it opens the
/// session again.
fn in_an_editor(check: &[Value]) -> (String, String) {
    let rig = rig(check);
    let mut client = rig.client(&["--approve-all"]);
    let (_, stop) = client.prompt("Build it", &[]);
    assert_eq!(stop, "end_turn");
    let live = said(&client.others);
    assert_eq!(rig.asked.lock().unwrap().len(), 2 + check.len());

    let session = client.session.clone();
    drop(client);
    let mut client = rig.client(&["--approve-all"]);
    let load = json!({"sessionId": session, "cwd": rig.path(""), "mcpServers": []});
    client.send(json!({"jsonrpc": "2.0", "id": 90, "method": "session/load", "params": load}));
    let mut told = Vec::new();
    while told.last().is_none_or(|m: &Value| m["id"] != 90) {
        told.push(client.next());
    }
    (live, said(&told))
}

fn printed(check: &[Value]) -> String {
    let rig = rig(check);
    let out = rig.job(&rig.command(&[]), &["--approve-all", "Build it"]);
    // The usage table comes after the answer.
    out.split("\n\nusage per model")
        .next()
        .unwrap()
        .trim()
        .into()
}

#[test]
fn it_ends_on_the_summary_when_all_is_well() {
    let look = calls(&[("read", json!({"path": "port.py"}))]);
    for check in [vec![text(FINE)], vec![look, text(FINE)]] {
        assert_eq!(in_an_editor(&check), (SUMMARY.into(), SUMMARY.into()));
        assert_eq!(printed(&check), SUMMARY);
    }
}

#[test]
fn a_fix_is_told_with_the_whole_job() {
    let fix = calls(&[write("port.py", "PORT = 9090")]);
    let whole = "The port and the name are in.\n\nThe port is 9090, as the task says.";
    let check = [fix.clone(), text(whole)];
    assert_eq!(printed(&check), whole);
    let (live, again) = in_an_editor(&check);
    assert!(live.ends_with(whole) && again.ends_with(whole), "{live}");

    // A model that tells only of the fix does not cost the summary.
    let check = [fix, text("The port is now 9090.")];
    assert_eq!(
        printed(&check),
        format!("{SUMMARY}\n\nThe port is now 9090.")
    );
    let (live, again) = in_an_editor(&check);
    let both = |said: &str| said.contains(SUMMARY) && said.ends_with("The port is now 9090.");
    assert!(both(&live) && both(&again), "{live}\n{again}");
}

/// A client puts what comes together as it is, and no step stands between the
/// summary and a word that is added to it.
#[test]
fn a_word_added_to_the_summary_begins_a_paragraph() {
    let added = "The old test is gone:\nit asked for port 80.";
    let (live, _) = in_an_editor(&[text(added)]);
    assert_eq!(live, format!("{SUMMARY}\n\n{added}"));
}
