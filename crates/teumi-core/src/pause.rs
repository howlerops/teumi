//! Holding a session still (`/pause`): the lead agent and every sub-agent
//! stop before their next model request or tool call, and go on where they
//! were. A request or a command that is already under way ends first.

use std::sync::Arc;
use tokio::sync::watch;

/// The switch of one session, shared by its sub-agents.
#[derive(Clone)]
pub struct PauseGate(Arc<watch::Sender<bool>>);

impl Default for PauseGate {
    fn default() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }
}

impl PauseGate {
    /// Hold or release; whether that changed anything.
    pub fn set(&self, paused: bool) -> bool {
        self.0.send_replace(paused) != paused
    }

    pub fn is_paused(&self) -> bool {
        *self.0.borrow()
    }

    /// Returns once the session is not held (at once, as a rule).
    pub async fn wait(&self) {
        let mut state = self.0.subscribe();
        // The sender lives in `self`, so this ends only when released.
        let _ = state.wait_for(|paused| !paused).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_clone_waits_until_the_gate_is_released() {
        let gate = PauseGate::default();
        gate.wait().await;
        assert!(gate.set(true) && !gate.set(true));
        let held = gate.clone();
        let mut waiting = tokio::spawn(async move { held.wait().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut waiting)
                .await
                .is_err()
        );
        assert!(gate.is_paused() && gate.set(false));
        waiting.await.unwrap();
    }
}
