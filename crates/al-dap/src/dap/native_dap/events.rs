//! Forwarding BC push events to the client.
//!
//! BC sends Break and output events over SignalR at any time, not only in
//! reply to an invocation, so a background task polls for them and writes the
//! DAP events into the same channel the stdio loop drains.

use std::path::{Path, PathBuf};

use crate::dap::bc_debug::BcEvent;

use super::{make_event, NativeDapState, ResolvedObject};

impl<F, Fut, R, P, C, CompileFut, A> NativeDapState<F, R, P, C, A>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
    R: Fn(&str, i64) -> Option<ResolvedObject> + Send + Sync + 'static,
    P: Fn(i32, i32) -> Option<super::ResolvedSource> + Send + Sync + 'static,
    C: Fn(PathBuf, bool) -> CompileFut + Send + Sync + 'static,
    CompileFut: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
    A: Fn(&Path) -> std::result::Result<Option<PathBuf>, String> + Send + Sync + 'static,
{
    /// Spawn background task to forward BC push events to Zed.
    ///
    /// BC sends Break events via SignalR push at any time (not just in
    /// response to our invocations). This task polls `try_drain_push_events()`
    /// which uses try_lock() on event_rx — if an invoke() is running it skips,
    /// knowing the event will be captured in pending_events and forwarded after
    /// the invoke returns via flush_pending_events().
    ///
    /// Cancellation: send a new value on cancel_tx before spawning a new task
    /// so the old task exits cleanly on reconnect (prevents task leaks).
    pub(super) fn spawn_event_forwarder(&self) {
        let generation = *self.cancel_tx.borrow() + 1;
        let _ = self.cancel_tx.send(generation);
        let mut cancel_rx_clone = self.cancel_rx.clone();
        let session_clone = self.session.clone();
        let event_tx_clone = self.dap_event_tx.clone();
        let seq_clone = self.seq.clone();
        tokio::spawn(async move {
            // Snapshot the generation we were spawned in.
            // If cancel_rx_clone sees a newer value, the task exits.
            let my_generation = generation;
            let mut initialized_sent = false;
            loop {
                if *cancel_rx_clone.borrow() != my_generation {
                    return;
                }

                // Clone the Arc<BcDebugSession> while holding the mutex,
                // then immediately drop the guard so async methods on the
                // session are not called while the mutex is held (deadlock).
                let session_arc = session_clone.lock().await.clone();
                let bc_session = match session_arc {
                    Some(s) => s,
                    None => return, // session ended
                };

                // `initialized` goes out once, when BC reports
                // OnAttachedToConnection (Microsoft: DebuggerService.cs:119-122).
                if !initialized_sent && bc_session.is_attached().await {
                    initialized_sent = true;
                    let evt = make_event(&seq_clone, "initialized", None);
                    if let Ok(body) = serde_json::to_vec(&evt) {
                        if event_tx_clone.try_send(body).is_err() {
                            tracing::warn!("could not queue the initialized event");
                        }
                    }
                }

                // All async calls happen without holding the session mutex.
                let mut bc_events = bc_session.try_drain_push_events().await;
                // Also flush pending events buffered during invoke() calls.
                bc_events.extend(bc_session.flush_pending_events().await);

                for bc_event in bc_events {
                    let dap_evt = match &bc_event {
                        BcEvent::Break {
                            reason,
                            thread_id,
                            text,
                            ..
                        } => {
                            let mut body = serde_json::json!({
                                "reason": reason,
                                "threadId": thread_id,
                                "allThreadsStopped": true,
                            });
                            // DAP's `stopped` event carries exception/error
                            // detail in `text`; surface the Break message BC
                            // sent instead of discarding it.
                            if let Some(text) = text {
                                body["text"] = serde_json::json!(text);
                            }
                            make_event(&seq_clone, "stopped", Some(body))
                        }
                        BcEvent::Detached { terminate } => {
                            if *terminate {
                                make_event(&seq_clone, "terminated", None)
                            } else {
                                continue;
                            }
                        }
                        BcEvent::FatalError { message } => make_event(
                            &seq_clone,
                            "output",
                            Some(serde_json::json!({
                                "category": "stderr",
                                "output": format!("Fatal debugger error: {message}\r\n"),
                            })),
                        ),
                        BcEvent::Other { .. } => continue,
                    };
                    let Ok(body) = serde_json::to_vec(&dap_evt) else {
                        continue;
                    };
                    // try_send + warn-log preserves the producer side's
                    // back-pressure semantics: if Zed is wedged and the
                    // 1024-slot channel fills, drop the event with a log
                    // rather than block this task forever.
                    match event_tx_clone.try_send(body) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            tracing::warn!(
                                "DAP event channel saturated (1024) — \
                                                     dropping event; client appears to be stuck"
                            );
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            return; // receiver dropped — DAP server shut down
                        }
                    }
                }

                tokio::select! {
                    _ = cancel_rx_clone.changed() => {
                        if *cancel_rx_clone.borrow() != my_generation {
                            return;
                        }
                    }
                    _ = tokio::time::sleep(tokio::time::Duration::from_millis(50)) => {}
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::test_state;
    use std::sync::Arc;

    /// Microsoft emits `initialized` only on OnAttachedToConnection
    /// (DebuggerService.cs:119-122), so the forwarder holds it back until then.
    #[tokio::test]
    async fn initialized_follows_the_attached_callback_and_is_sent_once() {
        let mut state = test_state();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        state.dap_event_tx = tx;
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        *state.session.lock().await = Some(Arc::new(session));

        state.spawn_event_forwarder();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(rx.try_recv().is_err(), "no event before the hub attaches");

        fake.push_callback("OnAttachedToConnection", serde_json::Value::Null);
        let body = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("initialized arrives")
            .expect("channel open");
        let event: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(event["event"], "initialized");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(rx.try_recv().is_err(), "sent once");
    }

    /// Recorded on the CDX Sandbox (2026-11-27, BC 29.0): after a launch, the
    /// web client opened with the debug URL makes BC send `HubConnected` with
    /// no arguments, not `OnAttachedToConnection`. Microsoft handles it in
    /// HubBasedDebuggerService.cs:117-120, which sends `initialized`.
    #[tokio::test]
    async fn initialized_follows_hub_connected_as_recorded_on_a_cloud_launch() {
        let mut state = test_state();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        state.dap_event_tx = tx;
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        *state.session.lock().await = Some(Arc::new(session));

        state.spawn_event_forwarder();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(rx.try_recv().is_err(), "no event before the hub connects");

        fake.push_callback("HubConnected", serde_json::Value::Null);
        let body = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("initialized arrives")
            .expect("channel open");
        let event: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(event["event"], "initialized");
    }
}
