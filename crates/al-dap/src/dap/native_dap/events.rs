//! Forwarding BC push events to the client.
//!
//! BC sends Break and output events over SignalR at any time, not only in
//! reply to an invocation, so a background task polls for them and writes the
//! DAP events into the same channel the stdio loop drains.

use std::path::{Path, PathBuf};

use crate::dap::bc_debug::BcEvent;

use super::{make_event, NativeDapState, ResolvedObject};

/// Shown when BC ends the debugged session before it stopped at a breakpoint.
/// On the CDX Sandbox the first web service request after a publish that runs
/// the new app on the debugger's server instance binds, gets
/// `OnDetachedFromConnection(true)` about 40 ms after configurationDone and
/// completes without a Break. The next attach stops.
pub(super) const NO_STOP_NOTE: &str =
    "The debugger attached to a session, but the session ended before \
Business Central stopped at a breakpoint. If the app was published just before, \
Business Central does not stop in the first request that runs the new version: \
start the debugger again and repeat the request.\r\n";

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
        let configured_clone = self.configured.clone();
        let breakpoints_clone = self.breakpoints.clone();
        tokio::spawn(async move {
            // Snapshot the generation we were spawned in.
            // If cancel_rx_clone sees a newer value, the task exits.
            let my_generation = generation;
            let mut initialized_sent = false;
            let mut stopped_once = false;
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
                            stopped_once = true;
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
                                let armed = breakpoints_clone
                                    .lock()
                                    .await
                                    .values()
                                    .any(|ids| !ids.is_empty());
                                if !stopped_once && armed && *configured_clone.lock().await {
                                    let note = make_event(
                                        &seq_clone,
                                        "output",
                                        Some(serde_json::json!({
                                            "category": "console",
                                            "output": NO_STOP_NOTE,
                                        })),
                                    );
                                    if let Ok(body) = serde_json::to_vec(&note) {
                                        let _ = event_tx_clone.try_send(body);
                                    }
                                }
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

    /// Collects the events the forwarder sends until `terminated`.
    async fn events_until_terminated(
        rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Vec<serde_json::Value> {
        let mut events = Vec::new();
        loop {
            let body = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("an event arrives")
                .expect("channel open");
            let event: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let done = event["event"] == "terminated";
            events.push(event);
            if done {
                return events;
            }
        }
    }

    /// A configured session with one breakpoint armed on BC, as after
    /// AddBreakpoint and DebugAdapterConfigurationDone were accepted.
    async fn armed_state(
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> (
        super::super::test_support::TestState,
        crate::dap::bc_debug::fake::FakeBc,
    ) {
        let mut state = test_state();
        state.dap_event_tx = tx;
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        *state.session.lock().await = Some(Arc::new(session));
        *state.configured.lock().await = true;
        state
            .breakpoints
            .lock()
            .await
            .insert("LiveContractApi.Page.al".into(), vec![7626021249331757058]);
        (state, fake)
    }

    /// Hub trace recorded on the CDX Sandbox (2026-12-20) for the first attach
    /// after a publish: OnAttachedToConnection, AddBreakpoint and
    /// configurationDone accepted, then OnDetachedFromConnection(true) 43 ms
    /// later with no Break. The client is told why it did not stop.
    #[tokio::test]
    async fn a_session_that_ends_without_a_break_tells_the_client_why() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let (state, fake) = armed_state(tx).await;
        state.spawn_event_forwarder();
        fake.push_callback("OnAttachedToConnection", serde_json::Value::Null);
        fake.push_callback("OnDetachedFromConnection", serde_json::json!([true]));

        let events = events_until_terminated(&mut rx).await;
        let outputs: Vec<&serde_json::Value> =
            events.iter().filter(|e| e["event"] == "output").collect();
        assert_eq!(outputs.len(), 1, "one note before terminated: {events:?}");
        assert_eq!(outputs[0]["body"]["output"], super::NO_STOP_NOTE);
    }

    /// Hub trace recorded on the same Sandbox with no publish before the
    /// attach: Break, then OnDetachedFromConnection(true) after continue.
    /// A session that stopped gets no note.
    #[tokio::test]
    async fn a_session_that_stopped_ends_without_the_note() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let (state, fake) = armed_state(tx).await;
        state.spawn_event_forwarder();
        fake.push_callback("OnAttachedToConnection", serde_json::Value::Null);
        fake.push_callback(
            "Break",
            serde_json::Value::Array(crate::dap::bc_debug::test_fixtures::break_args(
                vec![crate::dap::bc_debug::test_fixtures::stack_frame(
                    "OnAfterGetRecord",
                    (56, 0),
                    (56, 10),
                )],
                "",
            )),
        );
        fake.push_callback("OnDetachedFromConnection", serde_json::json!([true]));

        let events = events_until_terminated(&mut rx).await;
        assert!(
            events.iter().any(|e| e["event"] == "stopped"),
            "the Break arrives: {events:?}"
        );
        assert!(
            !events.iter().any(|e| e["event"] == "output"),
            "no note after a stop: {events:?}"
        );
    }

    /// The user pressed Stop with a breakpoint armed and no break yet, and BC
    /// answers the stop with OnDetachedFromConnection(true). The user ended
    /// the session, so the client gets no note about a missed break.
    #[tokio::test]
    async fn a_session_the_user_stopped_ends_without_the_note() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let (state, fake) = armed_state(tx).await;
        state.spawn_event_forwarder();
        fake.push_callback("OnAttachedToConnection", serde_json::Value::Null);
        fake.reply_never("StopDebugging");

        let mut out = Vec::new();
        let disconnect = state.handle_disconnect(&mut out, 1, "disconnect");
        let events = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            fake.push_callback("OnDetachedFromConnection", serde_json::json!([true]));
            events_until_terminated(&mut rx).await
        };
        let events = tokio::select! {
            _ = disconnect => panic!("the stop was not answered"),
            events = events => events,
        };
        assert!(
            !events.iter().any(|e| e["event"] == "output"),
            "no note after a stop the user chose: {events:?}"
        );
    }
}
