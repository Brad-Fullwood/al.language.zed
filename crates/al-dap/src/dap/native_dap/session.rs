//! Initialize, configurationDone, launch, attach and disconnect.
//!
//! Launch and attach share one handler because the only difference is whether
//! a compile and publish runs first, and that only attach calls the hub's
//! `Attach`. The `initialized` event follows BC's `OnAttachedToConnection`,
//! and `configurationDone` is one call after it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::{debug, info};

use crate::dap::bc_debug::{get_web_endpoint, publish_app, BcDebugConfig, BcDebugSession};
use crate::dap::request_mode::{request_mode, RequestMode};
use crate::dap::DapError;
use crate::dap::Result;

use super::browser::{build_debug_browser_url_with_affinity, open_browser};
use super::{make_event, make_response, write_dap, NativeDapState, ResolvedObject};

impl<F, Fut, R, P, C, CompileFut, A> NativeDapState<F, R, P, C, A>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
    R: Fn(&str, i64) -> Option<ResolvedObject> + Send + Sync + 'static,
    P: Fn(i32, i32) -> Option<crate::dap::native_dap::ResolvedSource> + Send + Sync + 'static,
    C: Fn(PathBuf, bool) -> CompileFut + Send + Sync + 'static,
    CompileFut: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
    A: Fn(&Path) -> std::result::Result<Option<PathBuf>, String> + Send + Sync + 'static,
{
    pub(super) async fn handle_initialize<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        request_seq: i64,
        command: &str,
        arguments: &serde_json::Value,
    ) -> Result<()> {
        self.client_base.set_from_initialize(arguments);
        let resp = make_response(
            &self.seq,
            request_seq,
            command,
            true,
            Some(serde_json::json!({
                "supportsConfigurationDoneRequest": true,
                "supportsFunctionBreakpoints": false,
                "supportsConditionalBreakpoints": true,
                "supportsEvaluateForHovers": true,
                "supportsStepBack": false,
                "supportsSetVariable": false,
                "supportsRestartFrame": false,
                "supportsCompletionsRequest": false,
                "supportsTerminateRequest": true,
                "supportsDelayedStackTraceLoading": true,
                "supportsRestartRequest": false,
            })),
            None,
        );
        write_dap(out, &resp).await?;
        // `initialized` is not sent here. Microsoft's adapter emits it when
        // the hub reports OnAttachedToConnection (DebuggerService.cs:119-122,
        // HubBasedDebuggerService.cs:148), so the client's configurationDone
        // arrives with BC already attached. The live path sends it from the
        // event forwarder, the replay and capture paths after their setup.
        Ok(())
    }

    /// Send the DAP `initialized` event.
    pub(super) async fn send_initialized<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
    ) -> Result<()> {
        let evt = make_event(&self.seq, "initialized", None);
        write_dap(out, &evt).await?;
        Ok(())
    }

    pub(super) async fn handle_configuration_done<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        request_seq: i64,
        command: &str,
    ) -> Result<()> {
        // Clone the Arc before dropping the lock so we don't hold the mutex
        // guard across the async invoke() call.
        let session_arc = self.session.lock().await.clone();
        if let Some(s) = session_arc {
            // One call. The client sends configurationDone after `initialized`,
            // which is sent once BC reports OnAttachedToConnection, so BC is
            // attached when it arrives. A rejection is an error response.
            if let Err(error) =
                run_configuration_done(&s, &self.debug_config, &self.configured).await
            {
                return self
                    .reply_failure(
                        out,
                        request_seq,
                        command,
                        format!("configurationDone failed: {error}"),
                    )
                    .await;
            }
        }
        self.reply_ok(out, request_seq, command).await?;
        Ok(())
    }

    pub(super) async fn handle_launch_attach<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        request_seq: i64,
        command: &str,
        arguments: &serde_json::Value,
    ) -> Result<()> {
        match request_mode(command, arguments) {
            Err(message) => return self.reply_failure(out, request_seq, command, message).await,
            Ok(RequestMode::Capture) => {
                return self
                    .handle_capture_attach(out, request_seq, command, arguments)
                    .await;
            }
            // A replay reads a local zip and sends no credential, so
            // `authorize_target` does not apply. Microsoft's adapter also replays
            // without a sign-in. The package folders the replay reads come from
            // al-lsp's resolver, which applies the project trust gate.
            Ok(RequestMode::Replay) => {
                return self
                    .handle_replay_launch(out, request_seq, command, arguments)
                    .await;
            }
            Ok(RequestMode::Launch | RequestMode::Attach) => {}
        }
        let config = BcDebugConfig::from_dap_args(arguments);
        if let Err(error) = config.validate_native() {
            self.reply_failure(out, request_seq, command, error).await?;
            return Ok(());
        }
        if let Err(error) = (self.authorize_target)(&config) {
            self.reply_failure(out, request_seq, command, error).await?;
            return Ok(());
        }
        self.variable_handles.lock().await.reset();
        *self.configured.lock().await = false;
        // Store config for use in the configurationDone handler.
        *self.debug_config.lock().await = Some(config.clone());

        let mut onprem_web_base = None;
        if command == "launch" {
            self.emit_output(out, "console", "Compiling AL project...\r\n")
                .await?;
            // Build the deploy `.app` with the shared build service (alc when
            // found, else the native emitter, which needs neither `alc` nor a
            // Microsoft toolchain), so launch must never skip compilation merely
            // because those optional components are absent.
            let compile_outcome = (self.compile)(
                PathBuf::from(&self.project_root),
                config.allow_unverified_native,
            )
            .await;
            match compile_outcome {
                Ok(output) => {
                    if !output.is_empty() {
                        self.emit_output(out, "console", format!("{output}\r\n"))
                            .await?;
                    }
                    self.emit_output(out, "console", "Compilation succeeded.\r\n")
                        .await?;
                }
                Err(e) => {
                    self.emit_output(out, "stderr", format!("Compilation failed: {e}\r\n"))
                        .await?;
                    self.reply_failure(
                        out,
                        request_seq,
                        command,
                        format!("Compilation failed: {e}"),
                    )
                    .await?;
                    return Ok(());
                }
            }
        }

        self.emit_output(
            out,
            "console",
            format!("Authenticating to tenant {}...\r\n", config.tenant),
        )
        .await?;

        let token = match (self.acquire_token)(config.tenant.clone()).await {
            Ok(t) => t,
            Err(e) => {
                self.reply_failure(
                    out,
                    request_seq,
                    command,
                    format!("Authentication failed: {e}"),
                )
                .await?;
                return Ok(());
            }
        };

        if command == "launch" {
            self.emit_output(out, "console", "Publishing package...\r\n")
                .await?;

            if config.accept_invalid_certs {
                al_bc::http_auth::warn_insecure_tls("DAP launch");
                self.emit_output(
                    out,
                    "important",
                    format!(
                        "{}\r\n",
                        al_bc::http_auth::insecure_tls_message("DAP launch")
                    ),
                )
                .await?;
            }

            let http = reqwest::Client::builder()
                .danger_accept_invalid_certs(config.accept_invalid_certs)
                .connect_timeout(std::time::Duration::from_secs(30))
                .timeout(std::time::Duration::from_secs(600))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| DapError::PublishFailed(e.to_string()))?;

            if config.launch_browser && config.environment_type.eq_ignore_ascii_case("OnPrem") {
                match get_web_endpoint(&http, &config, &token).await {
                    Ok(endpoint) => onprem_web_base = Some(endpoint),
                    Err(error) => {
                        self.reply_failure(
                            out,
                            request_seq,
                            command,
                            format!("Cannot resolve the on-premises Web client URL: {error}"),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }

            let app_path = match (self.find_app)(Path::new(&self.project_root)) {
                Ok(app_path) => app_path,
                Err(error) => {
                    self.reply_failure(
                        out,
                        request_seq,
                        command,
                        format!("Cannot locate compiled package: {error}"),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Some(app_path) = app_path {
                match publish_app(&http, &config, &token, &app_path).await {
                    Ok(()) => {
                        self.emit_output(out, "console", "Package published successfully.\r\n")
                            .await?;
                    }
                    Err(e) => {
                        self.reply_failure(
                            out,
                            request_seq,
                            command,
                            format!("Publish failed: {e}"),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            } else {
                // a missing .app means compile failed (or
                // hasn't run). Continuing into publish/attach would
                // either silently use a stale .app from a previous
                // build (worse — debugging the wrong source) or
                // produce a confusing "Connect failed" trail. Fail
                // the launch with a clear error so the user sees
                // the compile failure as the root cause.
                write_dap(
                            out,
                            &make_response(
                                &self.seq,
                                request_seq,
                                command,
                                false,
                                None,
                                Some(
                                    "No compiled .app found in project root — compile must succeed before launch (run `al-explorer compile`)."
                                        .to_string(),
                                ),
                            ),
                        )
                        .await?;
                return Ok(());
            }
        }

        self.emit_output(out, "console", "Connecting to debug hub...\r\n")
            .await?;

        match BcDebugSession::connect(&config, &token, command == "attach").await {
            Ok(debug_session) => {
                // Launch makes no Attach call: Microsoft's launch handler
                // passes attachOptions = null (DebugAdapterLaunchRequestHandlerBase.cs:~89)
                // and the browser URL's debuggingcontext and sk bind the
                // session (HubBasedDebuggerService.cs:245-248). Only an attach
                // request calls Attach (DebugAdapterAttachRequestHandler.cs).
                if command == "attach" {
                    if let Err(e) = debug_session.attach(&config).await {
                        stop_unused_session(&debug_session).await;
                        self.reply_failure(
                            out,
                            request_seq,
                            command,
                            format!("Attach failed: {e}"),
                        )
                        .await?;
                        return Ok(());
                    }
                }

                // Capture connection ID before moving session into Arc+mutex
                let conn_id = debug_session.connection_id.clone();
                let affinity = debug_session.affinity_cookie.clone();
                let debug_context = debug_session.debug_context();
                let web_url = if command == "launch" && config.launch_browser {
                    match build_debug_browser_url_with_affinity(
                        &config,
                        &conn_id,
                        affinity.as_deref(),
                        onprem_web_base.as_deref(),
                    ) {
                        Ok(url) => Some(url),
                        Err(error) => {
                            stop_unused_session(&debug_session).await;
                            self.reply_failure(
                                out,
                                request_seq,
                                command,
                                format!("Cannot build the Web client URL: {error}"),
                            )
                            .await?;
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                let session_arc = Arc::new(debug_session);
                let stop_problem = self.replace_session(session_arc.clone()).await;

                self.spawn_event_forwarder();

                if let Some(problem) = stop_problem {
                    self.emit_output(out, "console", &problem).await?;
                }
                let started = if command == "launch" {
                    format!(
                        "Debug session started. To stop in a live test, run: al-explorer test-run <codeunit ID> --live --debug-context {debug_context}\r\n"
                    )
                } else {
                    "Debug session started.\r\n".to_string()
                };
                self.emit_output(out, "console", &started).await?;

                write_dap(
                    out,
                    &make_response(&self.seq, request_seq, command, true, None, None),
                )
                .await?;

                // Re-apply any breakpoints the client set during DAP
                // configuration (before this session existed) — they were
                // answered `verified: false` at the time and queued rather
                // than lost. Now that a session exists, resolve/add them on
                // BC and tell the client their real verification state via
                // `breakpoint` events.
                self.apply_pending_breakpoints(&session_arc, out).await?;

                // Open browser with debug context params (must match SignalR ConnectionId)
                if let Some(web_url) = web_url {
                    write_dap(
                        out,
                        &make_event(
                            &self.seq,
                            "al/openUri",
                            Some(serde_json::json!({
                                "uri": web_url
                            })),
                        ),
                    )
                    .await?;

                    if !open_browser(&web_url) {
                        tracing::warn!(
                            url = %web_url,
                            "DAP launch: could not open the web client for the debug session, open the URL by hand"
                        );
                    }
                }
            }
            Err(e) => {
                self.reply_failure(
                    out,
                    request_seq,
                    command,
                    format!("Debug hub connection failed: {e}"),
                )
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn handle_disconnect<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        request_seq: i64,
        command: &str,
    ) -> Result<()> {
        // Clone Arc, drop guard, then stop (don't hold mutex across await).
        let session_arc = self.session.lock().await.clone();
        // The event forwarder explains a session that ends before a break
        // only for a configured session. The user ended this one.
        *self.configured.lock().await = false;
        if let Some(s) = session_arc {
            // The adapter exits after `disconnect`, so a retry is not possible.
            // The user is told instead.
            if let Err(error) = s.stop_debugging().await {
                self.emit_output(out, "stderr", stop_failure_text(&error))
                    .await?;
            }
        }
        *self.session.lock().await = None;
        self.variable_handles.lock().await.reset();
        self.reply_ok(out, request_seq, command).await?;

        write_dap(out, &make_event(&self.seq, "terminated", None)).await?;
        Ok(())
    }

    /// Answer client requests until the client disconnects, its input ends or
    /// a reply cannot be written, and write each queued BC event as it comes.
    /// Every way out stops a session that is still held.
    pub(super) async fn serve<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        requests: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
        events: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Result<()> {
        let result = self.serve_until_exit(out, requests, events).await;
        self.stop_session_on_exit().await;
        result
    }

    async fn serve_until_exit<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        requests: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
        events: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Result<()> {
        loop {
            let body = tokio::select! {
                // A BC push event queued by the forwarder, written right away.
                // A write that fails ends the loop as a failed reply does, and
                // `serve` stops the session.
                Some(frame) = events.recv() => {
                    crate::dap::framing::write_dap_frame(out, &frame).await?;
                    continue;
                }
                // A client request from the stdin reader task.
                maybe_body = requests.recv() => match maybe_body {
                    Some(b) => b,
                    None => return Ok(()), // stdin closed (EOF) or read error
                },
            };

            let msg: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        "Bad JSON from client: {}",
                        crate::dap::json_error_position(&e)
                    );
                    continue;
                }
            };

            let command = msg
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let request_seq = msg.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
            let arguments = msg
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));

            debug!("DAP request: {command} (seq={request_seq})");

            if self
                .handle_request(out, &command, request_seq, &arguments)
                .await?
            {
                return Ok(());
            }
        }
    }

    /// Stop the held session when the adapter exits without a `disconnect`.
    /// The editor is gone, so the result is only logged, and the stop gets
    /// [`EXIT_STOP_TIMEOUT`] instead of the usual 10 seconds.
    pub(super) async fn stop_session_on_exit(&self) {
        let Some(session) = self.session.lock().await.take() else {
            return;
        };
        match tokio::time::timeout(EXIT_STOP_TIMEOUT, session.stop_debugging()).await {
            Ok(Ok(())) => info!("Debug session stopped at adapter exit"),
            Ok(Err(error)) => debug!(
                error = %error.log_text(),
                "StopDebugging at adapter exit failed"
            ),
            Err(_) => debug!("StopDebugging at adapter exit did not answer in time"),
        }
    }

    /// Stores a new session. A session already in the slot is stopped first,
    /// waiting at most [`EXIT_STOP_TIMEOUT`]. Its breakpoint ids belong to
    /// the old session, so they are dropped, and the requests armed in it
    /// wait in the pending map for the new session, unless the client sent a
    /// newer request for that source. Returns the text to show the user when
    /// the old session did not stop.
    async fn replace_session(&self, new: Arc<BcDebugSession>) -> Option<String> {
        let old = self.session.lock().await.replace(new)?;
        self.breakpoints.lock().await.clear();
        let known = std::mem::take(&mut *self.known_breakpoints.lock().await);
        {
            let mut pending = self.pending_breakpoints.lock().await;
            for (path, requests) in known {
                pending.entry(path).or_insert(requests);
            }
        }
        match tokio::time::timeout(EXIT_STOP_TIMEOUT, old.stop_debugging()).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => {
                debug!(error = %error.log_text(), "StopDebugging of the replaced session failed");
                Some(
                    "The previous debug session did not stop. Business Central can still hold it and its breakpoints.\r\n"
                        .to_string(),
                )
            }
            Err(_) => {
                debug!("StopDebugging of the replaced session did not answer in time");
                Some(
                    "The previous debug session did not answer the stop request. Business Central can still hold it and its breakpoints.\r\n"
                        .to_string(),
                )
            }
        }
    }
}

/// How long the adapter waits for StopDebugging when it exits without a
/// `disconnect`.
const EXIT_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// End a connected session the launch or attach will not use. The session has
/// no Drop that ends the Business Central side, and the request already
/// fails, so a refused stop is only logged.
async fn stop_unused_session(session: &BcDebugSession) {
    if let Err(error) = session.stop_debugging().await {
        debug!(error = %error.log_text(), "stopping the unused debug session failed");
    }
}

/// Send `DebugAdapterConfigurationDone` once. Later calls after a success
/// return `Ok` without another RPC. A rejection is returned to the caller,
/// which answers the client's configurationDone request with an error.
pub(super) async fn run_configuration_done(
    session: &BcDebugSession,
    debug_config: &Mutex<Option<BcDebugConfig>>,
    configured: &Mutex<bool>,
) -> std::result::Result<(), String> {
    if *configured.lock().await {
        return Ok(());
    }
    let Some(cfg) = debug_config.lock().await.clone() else {
        return Ok(());
    };
    session
        .configuration_done(&cfg)
        .await
        .map_err(|error| error.to_string())?;
    *configured.lock().await = true;
    info!("DAP configurationDone accepted");
    Ok(())
}

/// The `output` text for a `StopDebugging` call that Business Central did not confirm.
pub(super) fn stop_failure_text(error: &DapError) -> String {
    format!("Business Central did not confirm StopDebugging: {error}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;

    use tokio::sync::watch;

    use crate::dap::framing::read_dap_body;

    use super::super::test_support::*;
    use super::super::{PendingSource, VariableHandleStore};

    #[tokio::test]
    async fn initialize_reports_capabilities_and_initialized_event() {
        let (term, frames) = run_request("initialize", serde_json::json!({})).await;
        assert!(!term);
        assert_eq!(
            frames.len(),
            1,
            "response only, `initialized` follows OnAttachedToConnection: {frames:?}"
        );
        assert_eq!(frames[0]["type"], "response");
        assert_eq!(frames[0]["success"], true);
        assert_eq!(
            frames[0]["body"]["supportsConfigurationDoneRequest"], true,
            "capabilities must be advertised"
        );
        for capability in [
            "supportsFunctionBreakpoints",
            "supportsStepBack",
            "supportsSetVariable",
            "supportsRestartFrame",
            "supportsCompletionsRequest",
            "supportsRestartRequest",
        ] {
            assert_eq!(
                frames[0]["body"][capability], false,
                "{capability} must stay false until the native adapter has a real implementation"
            );
        }
    }

    /// A writer whose every write fails, as stdout does once the editor is gone.
    struct BrokenPipe;

    impl tokio::io::AsyncWrite for BrokenPipe {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn sent_stop(fake: &crate::dap::bc_debug::fake::FakeBc) -> bool {
        fake.sent_frames()
            .iter()
            .any(|frame| frame["target"] == "StopDebugging")
    }

    fn request_frame(command: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "seq": 1, "type": "request", "command": command }))
            .unwrap()
    }

    /// Decisions A3 round 5, item 2: the client's input ends with a session held.
    #[tokio::test]
    async fn stdin_end_stops_the_session() {
        let state = test_state();
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        *state.session.lock().await = Some(Arc::new(session));
        let (requests_tx, mut requests) = tokio::sync::mpsc::channel(4);
        let (_events_tx, mut events) = tokio::sync::mpsc::channel(4);
        drop(requests_tx);
        let mut out = Vec::new();

        state
            .serve(&mut out, &mut requests, &mut events)
            .await
            .unwrap();

        assert!(sent_stop(&fake), "{:?}", fake.sent_frames());
        assert!(state.session.lock().await.is_none());
    }

    /// The reply to a request cannot be written: the error is returned and
    /// the session is stopped.
    #[tokio::test]
    async fn write_error_stops_the_session() {
        let state = test_state();
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        *state.session.lock().await = Some(Arc::new(session));
        let (requests_tx, mut requests) = tokio::sync::mpsc::channel(4);
        let (_events_tx, mut events) = tokio::sync::mpsc::channel(4);
        requests_tx.send(request_frame("threads")).await.unwrap();

        let result = state
            .serve(&mut BrokenPipe, &mut requests, &mut events)
            .await;

        assert!(result.is_err());
        assert!(sent_stop(&fake), "{:?}", fake.sent_frames());
    }

    /// A hub that no longer answers holds the exit for 2 seconds, not the
    /// 10 seconds StopDebugging gets otherwise.
    #[tokio::test]
    async fn exit_stop_gives_up_after_two_seconds() {
        let state = test_state();
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        fake.reply_never("StopDebugging");
        *state.session.lock().await = Some(Arc::new(session));

        let started = std::time::Instant::now();
        state.stop_session_on_exit().await;

        assert!(sent_stop(&fake), "{:?}", fake.sent_frames());
        let waited = started.elapsed();
        assert!(
            waited >= EXIT_STOP_TIMEOUT && waited < std::time::Duration::from_secs(5),
            "{waited:?}"
        );
    }

    /// A launch or attach while a session is held stops the held one. The
    /// new session takes the slot.
    #[tokio::test]
    async fn a_second_session_stops_the_one_in_the_slot() {
        let state = test_state();
        let (first, first_fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        let (second, second_fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-2");
        *state.session.lock().await = Some(Arc::new(first));
        let second = Arc::new(second);

        state.replace_session(second.clone()).await;

        assert!(sent_stop(&first_fake), "{:?}", first_fake.sent_frames());
        assert!(!sent_stop(&second_fake), "{:?}", second_fake.sent_frames());
        assert!(Arc::ptr_eq(
            state.session.lock().await.as_ref().unwrap(),
            &second
        ));
    }

    /// Frames a handler wrote into `client`, read back from `server`.
    async fn frames_written(
        client: tokio::io::DuplexStream,
        server: tokio::io::DuplexStream,
    ) -> Vec<serde_json::Value> {
        use tokio::io::AsyncWriteExt;
        let mut client = client;
        client.shutdown().await.unwrap();
        drop(client);
        let mut reader = tokio::io::BufReader::new(server);
        let mut frames = Vec::new();
        while let Ok(body) = read_dap_body(&mut reader).await {
            frames.push(serde_json::from_slice(&body).expect("DAP JSON"));
        }
        frames
    }

    /// The breakpoints armed in a session are armed again in the session
    /// that replaces it, and the events carry the ids the client holds. The
    /// old session's breakpoint id is not sent to the new one.
    #[tokio::test]
    async fn a_new_session_arms_the_breakpoints_of_the_session_it_replaces() {
        use crate::dap::bc_debug::fake::FakeBc;
        use crate::dap::bc_debug::test_fixtures::breakpoint_definition;
        let mut state = test_state();
        state.resolve_object = resolve_foo_al;
        let (first, first_fake) = FakeBc::start("conn-1");
        first_fake.reply_ok("AddBreakpoint", breakpoint_definition(501));
        first_fake.reply_ok("StopDebugging", serde_json::Value::Null);
        *state.session.lock().await = Some(Arc::new(first));
        let (_, frames) = run_request_on(
            &state,
            "setBreakpoints",
            serde_json::json!({
                "source": {"path": "/proj/src/Foo.al"},
                "breakpoints": [{"line": 10}, {"line": 20}],
            }),
        )
        .await;
        let rows = frames[0]["body"]["breakpoints"].as_array().unwrap().clone();
        let row_ids: Vec<u64> = rows.iter().map(|b| b["id"].as_u64().unwrap()).collect();
        // The second row was refused by the first session but still has an id.
        assert_eq!(rows[1]["verified"], false, "{rows:?}");

        let (second, second_fake) = FakeBc::start("conn-2");
        second_fake.reply_ok("AddBreakpoint", breakpoint_definition(777));
        second_fake.reply_ok("AddBreakpoint", breakpoint_definition(778));
        let second = Arc::new(second);
        assert_eq!(state.replace_session(second.clone()).await, None);
        assert!(state.breakpoints.lock().await.is_empty());

        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut client = client;
        state
            .apply_pending_breakpoints(&second, &mut client)
            .await
            .unwrap();
        let events = frames_written(client, server).await;
        let ids: Vec<u64> = events
            .iter()
            .map(|e| e["body"]["breakpoint"]["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, row_ids, "{events:?}");
        assert!(events
            .iter()
            .all(|e| e["body"]["breakpoint"]["verified"] == true));
        let targets: Vec<String> = second_fake
            .sent_frames()
            .iter()
            .filter_map(|f| f["target"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            targets.iter().filter(|t| *t == "AddBreakpoint").count(),
            2,
            "{targets:?}"
        );
        assert!(
            !targets.iter().any(|t| t == "RemoveBreakpoint"),
            "{targets:?}"
        );
        assert_eq!(
            state
                .breakpoints
                .lock()
                .await
                .get("/proj/src/Foo.al")
                .cloned(),
            Some(vec![777, 778])
        );
    }

    /// A request the client sent while the new session was starting is newer
    /// than the one armed in the old session, so it is the one kept.
    #[tokio::test]
    async fn a_newer_pending_request_wins_over_the_old_session_request() {
        use crate::dap::bc_debug::fake::FakeBc;
        use crate::dap::bc_debug::test_fixtures::breakpoint_definition;
        let mut state = test_state();
        state.resolve_object = resolve_foo_al;
        let (first, first_fake) = FakeBc::start("conn-1");
        first_fake.reply_ok("AddBreakpoint", breakpoint_definition(501));
        first_fake.reply_ok("StopDebugging", serde_json::Value::Null);
        *state.session.lock().await = Some(Arc::new(first));
        run_request_on(
            &state,
            "setBreakpoints",
            serde_json::json!({"source": {"path": "/proj/src/Foo.al"}, "breakpoints": [{"line": 10}]}),
        )
        .await;
        state.pending_breakpoints.lock().await.insert(
            "/proj/src/Foo.al".to_string(),
            PendingSource {
                requests: vec![(30, String::new())],
                ids: vec![9],
            },
        );
        let (second, _second_fake) = FakeBc::start("conn-2");
        state.replace_session(Arc::new(second)).await;
        let pending = state.pending_breakpoints.lock().await;
        assert_eq!(
            pending.get("/proj/src/Foo.al").map(|p| p.to_vec()),
            Some(vec![(30, String::new())])
        );
    }

    /// A stop the old session refuses or does not answer is told to the
    /// user, as that session can still hold breakpoints in BC.
    #[tokio::test]
    async fn a_failed_stop_of_the_replaced_session_is_reported() {
        use crate::dap::bc_debug::fake::FakeBc;
        let state = test_state();
        let (first, first_fake) = FakeBc::start("conn-1");
        first_fake.reply_err("StopDebugging", "refused");
        *state.session.lock().await = Some(Arc::new(first));
        let (second, _) = FakeBc::start("conn-2");
        let refused = state.replace_session(Arc::new(second)).await;
        assert!(
            refused
                .as_deref()
                .unwrap_or_default()
                .contains("did not stop"),
            "{refused:?}"
        );

        let (silent_old, silent_fake) = FakeBc::start("conn-3");
        silent_fake.reply_never("StopDebugging");
        *state.session.lock().await = Some(Arc::new(silent_old));
        let (fourth, _) = FakeBc::start("conn-4");
        let silent = state.replace_session(Arc::new(fourth)).await;
        assert!(
            silent
                .as_deref()
                .unwrap_or_default()
                .contains("did not answer"),
            "{silent:?}"
        );
    }

    #[tokio::test]
    async fn configuration_done_makes_one_call_and_acks() {
        let state = test_state();
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        // Drive OnAttachedToConnection through the session before wrapping
        // it in the state, so is_attached() reads true.
        fake.push_callback("OnAttachedToConnection", serde_json::Value::Null);
        session.try_drain_push_events().await;
        assert!(session.is_attached().await);

        fake.reply_ok("DebugAdapterConfigurationDone", serde_json::json!(null));
        *state.session.lock().await = Some(Arc::new(session));
        *state.debug_config.lock().await = Some(BcDebugConfig::default());

        let (_, frames) = run_request_on(&state, "configurationDone", serde_json::json!({})).await;
        assert_eq!(frames[0]["success"], true);
        assert_eq!(
            fake.sent_frames()
                .iter()
                .filter(|f| f["target"] == "DebugAdapterConfigurationDone")
                .count(),
            1
        );
        assert!(*state.configured.lock().await, "must mark configured");
    }

    #[tokio::test]
    async fn run_configuration_done_sends_one_call_and_is_idempotent() {
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        let debug_config = Mutex::new(Some(BcDebugConfig::default()));
        let configured = Mutex::new(false);
        fake.reply_ok("DebugAdapterConfigurationDone", serde_json::json!(null));

        run_configuration_done(&session, &debug_config, &configured)
            .await
            .unwrap();
        run_configuration_done(&session, &debug_config, &configured)
            .await
            .unwrap();
        assert!(*configured.lock().await);
        assert_eq!(
            fake.sent_frames()
                .iter()
                .filter(|f| f["target"] == "DebugAdapterConfigurationDone")
                .count(),
            1,
            "BC must see exactly one DebugAdapterConfigurationDone call"
        );
    }

    #[tokio::test]
    async fn configuration_done_rejection_is_an_error_response_without_retry() {
        let state = test_state();
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        fake.reply_err("DebugAdapterConfigurationDone", "rejected");
        *state.session.lock().await = Some(Arc::new(session));
        *state.debug_config.lock().await = Some(BcDebugConfig::default());

        let (_, frames) = run_request_on(&state, "configurationDone", serde_json::json!({})).await;
        assert_eq!(frames[0]["success"], false, "{frames:?}");
        assert!(!*state.configured.lock().await);
        assert_eq!(
            fake.sent_frames()
                .iter()
                .filter(|f| f["target"] == "DebugAdapterConfigurationDone")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn disconnect_terminates_with_response_then_terminated_event() {
        let (term, frames) = run_request("disconnect", serde_json::json!({})).await;
        assert!(term, "disconnect must signal loop exit");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["type"], "response");
        assert_eq!(frames[0]["success"], true);
        assert_eq!(frames[1]["event"], "terminated");
    }

    #[tokio::test]
    async fn attach_without_auth_fails_with_message() {
        let (term, frames) = run_request(
            "attach",
            serde_json::json!({"tenant": "test-tenant", "environmentType": "Sandbox"}),
        )
        .await;
        assert!(!term);
        let last = frames.last().expect("at least one frame");
        assert_eq!(last["success"], false, "frames: {frames:?}");
        assert!(last["message"]
            .as_str()
            .unwrap_or("")
            .contains("Authentication failed"));
    }

    /// A launch whose target the authoriser refuses is answered with the
    /// refusal before anything is compiled, a token is read, or a request
    /// leaves. The configuration is what a cloned repository's
    /// `.zed/debug.json` can hold.
    #[tokio::test]
    async fn dap_refuses_a_launch_the_authoriser_refuses_before_any_token_or_request() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let collector = wiremock::MockServer::start().await;
        let (cancel_tx, cancel_rx) = watch::channel(0u64);
        let (dap_event_tx, _dap_event_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        std::mem::forget(_dap_event_rx);
        let compiled = Arc::new(AtomicBool::new(false));
        let compiled_by_hook = Arc::clone(&compiled);
        let token_read = Arc::new(AtomicBool::new(false));
        let token_read_by_hook = Arc::clone(&token_read);
        let authorised = Arc::new(std::sync::Mutex::new(None::<(Option<String>, u16)>));
        let authorised_by_hook = Arc::clone(&authorised);
        let state = NativeDapState {
            seq: Arc::new(AtomicU64::new(1)),
            session: Arc::new(Mutex::new(None)),
            debug_config: Arc::new(Mutex::new(None)),
            breakpoints: Arc::new(Mutex::new(HashMap::new())),
            pending_breakpoints: Arc::new(Mutex::new(HashMap::new())),
            known_breakpoints: Arc::default(),
            configured: Arc::new(Mutex::new(false)),
            client_base: Arc::default(),
            variable_handles: Arc::new(Mutex::new(VariableHandleStore::default())),
            cancel_tx,
            cancel_rx,
            dap_event_tx,
            project_root: "/test/project".to_string(),
            authorize_target: Arc::new(move |config: &BcDebugConfig| {
                *authorised_by_hook.lock().unwrap() = Some((config.server.clone(), config.port));
                Err("Refusing to send a cached Business Central token: not trusted".to_string())
            }),
            acquire_token: Arc::new(move |_: String| {
                token_read_by_hook.store(true, Ordering::SeqCst);
                std::future::ready(Ok("test-token".to_string()))
            }),
            resolve_object: |_: &str, _: i64| -> Option<ResolvedObject> { None },
            resolve_path: |_: i32, _: i32| -> Option<crate::dap::native_dap::ResolvedSource> {
                None
            },
            package_source: std::sync::Arc::new(|_, _| None),
            compile: move |_: PathBuf, _: bool| {
                compiled_by_hook.store(true, Ordering::SeqCst);
                std::future::ready(Ok(String::new()))
            },
            find_app: |_: &Path| -> std::result::Result<Option<PathBuf>, String> { Ok(None) },
            replay: Default::default(),
            capture: Default::default(),
        };

        let port = url::Url::parse(&collector.uri()).unwrap().port().unwrap();
        for command in ["launch", "attach"] {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            state
                .handle_request(
                    &mut client,
                    command,
                    7,
                    &serde_json::json!({
                        "environmentType": "OnPrem",
                        "server": "http://127.0.0.1",
                        "port": port,
                        "serverInstance": "BC",
                        "authentication": "AAD",
                        "tenant": "organizations",
                    }),
                )
                .await
                .expect("launch handler");
            use tokio::io::AsyncWriteExt;
            client.shutdown().await.expect("shutdown");
            drop(client);
            let mut reader = tokio::io::BufReader::new(server);
            let mut frames: Vec<serde_json::Value> = Vec::new();
            while let Ok(body) = read_dap_body(&mut reader).await {
                frames.push(serde_json::from_slice(&body).expect("DAP JSON"));
            }
            let response = frames.last().expect("a response");
            assert_eq!(response["success"], false, "{command}: {frames:?}");
            assert!(
                response["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("not trusted"),
                "{command}: {frames:?}"
            );
        }
        assert_eq!(
            *authorised.lock().unwrap(),
            Some((Some("http://127.0.0.1".to_string()), port)),
            "the authoriser must judge the server and port the session would use"
        );
        assert!(!compiled.load(Ordering::SeqCst), "compiled before refusing");
        assert!(
            !token_read.load(Ordering::SeqCst),
            "read a token before refusing"
        );
        assert!(
            collector
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "a request reached the server the scenario named"
        );
    }

    #[tokio::test]
    async fn launch_compiles_then_rejects_missing_manifest_selected_artifact() {
        let (cancel_tx, cancel_rx) = watch::channel(0u64);
        let (dap_event_tx, _dap_event_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        std::mem::forget(_dap_event_rx);
        let compiled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let compiled_by_hook = Arc::clone(&compiled);
        let state = NativeDapState {
            seq: Arc::new(AtomicU64::new(1)),
            session: Arc::new(Mutex::new(None)),
            debug_config: Arc::new(Mutex::new(None)),
            breakpoints: Arc::new(Mutex::new(HashMap::new())),
            pending_breakpoints: Arc::new(Mutex::new(HashMap::new())),
            known_breakpoints: Arc::default(),
            configured: Arc::new(Mutex::new(false)),
            client_base: Arc::default(),
            variable_handles: Arc::new(Mutex::new(VariableHandleStore::default())),
            cancel_tx,
            cancel_rx,
            dap_event_tx,
            project_root: "/test/project".to_string(),
            authorize_target: allow_every_target(),
            acquire_token: Arc::new(|_: String| std::future::ready(Ok("test-token".to_string()))),
            resolve_object: |_: &str, _: i64| -> Option<ResolvedObject> { None },
            resolve_path: |_: i32, _: i32| -> Option<crate::dap::native_dap::ResolvedSource> {
                None
            },
            package_source: std::sync::Arc::new(|_, _| None),
            compile: move |_: PathBuf, _: bool| {
                compiled_by_hook.store(true, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok("shared build completed".to_string()))
            },
            // This is the shared manifest-name selector supplied by al-lsp;
            // no match must fail rather than publishing a stale neighbouring app.
            find_app: |_: &Path| -> std::result::Result<Option<PathBuf>, String> { Ok(None) },
            replay: Default::default(),
            capture: Default::default(),
        };

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let terminate = state
            .handle_request(
                &mut client,
                "launch",
                7,
                &serde_json::json!({"tenant": "test-tenant", "environmentType": "Sandbox"}),
            )
            .await
            .expect("launch handler");
        use tokio::io::AsyncWriteExt;
        client.shutdown().await.expect("shutdown");
        drop(client);
        let mut reader = tokio::io::BufReader::new(server);
        let mut frames: Vec<serde_json::Value> = Vec::new();
        while let Ok(body) = read_dap_body(&mut reader).await {
            frames.push(serde_json::from_slice(&body).expect("DAP JSON"));
        }
        assert!(!terminate);
        assert!(compiled.load(std::sync::atomic::Ordering::SeqCst));
        let response = frames.last().expect("launch response");
        assert_eq!(response["success"], false, "frames: {frames:?}");
        assert!(response["message"]
            .as_str()
            .unwrap_or("")
            .contains("No compiled .app found"));
        assert!(
            state.session.lock().await.is_none(),
            "must not connect after missing artifact"
        );
    }

    /// A client output that refuses every write, as when the editor closed
    /// its read end.
    struct ClosedOutput;

    impl tokio::io::AsyncWrite for ClosedOutput {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A BC event that cannot be written to the client ends the serve loop
    /// with the write error and stops the session, while the request channel
    /// is still open.
    #[tokio::test]
    async fn an_event_that_cannot_be_written_ends_serve_and_stops_the_session() {
        use crate::dap::bc_debug::fake::FakeBc;
        let state = test_state();
        let (session, fake) = FakeBc::start("conn-1");
        fake.reply_ok("StopDebugging", serde_json::Value::Null);
        *state.session.lock().await = Some(Arc::new(session));
        let (_requests_open, mut requests) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let (event_tx, mut events) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        event_tx
            .send(br#"{"type":"event","event":"output"}"#.to_vec())
            .await
            .unwrap();
        let mut out = ClosedOutput;
        let served = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            state.serve(&mut out, &mut requests, &mut events),
        )
        .await;
        assert!(
            matches!(served, Ok(Err(_))),
            "serve kept running or ended without the write error"
        );
        assert!(state.session.lock().await.is_none());
        assert_eq!(
            fake.sent_frames()
                .iter()
                .filter(|f| f["target"] == "StopDebugging")
                .count(),
            1
        );
    }
}
