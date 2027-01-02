//! The real `teumi serve` and the client of the apps, beside the rig's model.

use std::os::unix::net::UnixStream;
use std::process::Child;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use teumi_mobile_core::{ConnectionState, RemoteClient, ViewModelSnapshot};
use teumi_view::TranscriptEntry;

use super::{Rig, WAIT};

pub fn wait_for(what: &str, holds: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !holds() {
        assert!(Instant::now() < end, "never came: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn serve(rig: &Rig) -> (Child, RemoteClient) {
    serve_with(rig, &["--no-mcp", "--approve-all"])
}

pub fn serve_with(rig: &Rig, flags: &[&str]) -> (Child, RemoteClient) {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let socket = rig.dir.path().join(format!("{n}.sock"));
    let mut command = rig.program();
    command
        .args(flags)
        .arg("serve")
        .args(["--listen", "disabled", "--socket"])
        .arg(&socket);
    let server = command.spawn().unwrap();
    wait_for("the server", || UnixStream::connect(&socket).is_ok());
    let app = RemoteClient::connect(&format!("unix:{}", socket.display()), None).unwrap();
    wait_for("the connection", || {
        app.state().connection == ConnectionState::Connected
    });
    (server, app)
}

/// Whether the message of the user stands in the conversation.
pub fn on_screen(state: &ViewModelSnapshot, text: &str) -> bool {
    let is = |entry: &TranscriptEntry| matches!(entry, TranscriptEntry::Task { text: shown } if shown == text);
    state.history.iter().any(|row| is(&row.entry))
}

/// What providers refuse: a call without its result, or a result without its
/// call.
pub fn complete(request: &Value) {
    let mut open: Vec<&Value> = Vec::new();
    for message in request["messages"].as_array().unwrap() {
        if message["role"] == "tool" {
            let of = open.iter().position(|id| **id == message["tool_call_id"]);
            open.remove(of.unwrap_or_else(|| panic!("a result without its call: {message}")));
            continue;
        }
        assert!(open.is_empty(), "calls without a result: {open:?}");
        let calls = message["tool_calls"].as_array().into_iter().flatten();
        open.extend(calls.map(|call| &call["id"]));
    }
    assert!(open.is_empty(), "calls without a result: {open:?}");
}
