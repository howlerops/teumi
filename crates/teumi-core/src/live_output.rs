//! What a running command printed last, for whoever watches the session.
//!
//! The engine names the call a tool runs for ([`within`]); the `bash` tool
//! asks for that name ([`call_id`]) and tells
//! [`EngineConfig::on_output`](crate::EngineConfig::on_output) the end of the
//! output every so often while the command runs. Nothing of it is saved or
//! goes to the model: the result, once there is one, says it all.

use std::future::Future;

/// Told the id of the call and the last lines it printed, without terminal
/// escapes and without the session's secrets.
pub type OutputSink = dyn Fn(&str, &str) + Send + Sync;

tokio::task_local! {
    static CALL: String;
}

/// Runs `work` as what the call `id` does.
pub(crate) async fn within<F: Future>(id: &str, work: F) -> F::Output {
    CALL.scope(id.to_string(), work).await
}

/// The call that runs here; `None` outside of one, and for one without an id.
pub fn call_id() -> Option<String> {
    let id = CALL.try_with(Clone::clone).ok()?;
    (!id.is_empty()).then_some(id)
}
