//! Native BC debug session over SignalR: connection setup, the SignalR
//! `invoke()` request/response loop, and every public debug operation.
//! Split out of the former monolithic `bc_debug.rs` (pure move, no behavior change).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use reqwest::header::AUTHORIZATION;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, error, info, warn};

use crate::dap::{DapError, Result};

use super::events::{fatal_exception_message, signalr_to_bc_event, BcEvent};
use super::session_config::BcDebugConfig;
use super::version::{
    configuration_done_takes_options, debug_options, debugger_major_from_metadata,
    get_watch_node_takes_option, ATTACH_MIN_MAJOR,
};
use super::wire::{
    default_invoke_timeout, negotiate_body_excerpt, percent_encode_url,
    resolve_negotiate_connection, validate_signalr_handshake_response, SignalRMessage,
};

/// Capacity of the channel carrying SignalR completion replies to `invoke`.
///
/// Exactly one `invoke` consumes from it at a time and it discards any
/// invocation id it did not ask for, so replies queued beyond the one in
/// flight are stale by construction. The reader never waits on this channel:
/// see [`route_signalr_message`].
const COMPLETION_CHANNEL_CAPACITY: usize = 32;

/// Capacity of the SignalR event channel that the reader task forwards
/// server-push messages into. A misbehaving (or malicious) BC server
/// flooding the daemon used to grow this channel unboundedly, since the
/// previous channel was `mpsc::unbounded_channel`.
///
/// 4096 messages × ~few-KB-each = ~MB-scale bound. Variable-expansion
/// responses can be large (deep AL records); Break / step-complete events
/// are small. If the channel ever fills, the reader task drops the
/// offending push message with a `warn!` log — that's preferable to OOM.
/// Break events have a *separate* dedicated channel (`break_event_*`)
/// that stays unbounded because each entry is a single `bool` and a
/// dropped Break event leaves the debugger silently stuck.
const EVENT_CHANNEL_CAPACITY: usize = 4096;

mod transport;

use transport::*;

/// A log text for a frame that did not parse as a SignalR message, with no
/// text of the frame: `type=<n> length=<bytes>` when the frame is a JSON
/// object whose `type` is a number, else `length=<bytes>`. The parse error
/// position is logged beside it by [`parse_error_position`].
fn frame_excerpt(part: &str) -> String {
    let message_type = serde_json::from_str::<serde_json::Value>(part)
        .ok()
        .and_then(|value| value.get("type").and_then(serde_json::Value::as_i64));
    match message_type {
        Some(message_type) => format!("type={message_type} length={}", part.len()),
        None => format!("length={}", part.len()),
    }
}

use crate::dap::json_error_position as parse_error_position;

/// The hub callbacks this client knows. A log line names one of these, and
/// gives only the length of any other target the server sends.
const KNOWN_TARGETS: [&str; 6] = [
    "Break",
    "IsAlive",
    "HubConnected",
    "OnAttachedToConnection",
    "OnDetachedFromConnection",
    "OnFatalDebuggerException",
];

/// A server-sent target for a log line.
fn target_label(target: Option<&str>) -> String {
    match target {
        None => "none".to_string(),
        Some(target) => match KNOWN_TARGETS.iter().find(|known| **known == target) {
            Some(known) => (*known).to_string(),
            None => format!("an unknown target of {} bytes", target.len()),
        },
    }
}

/// A server-sent invocation id for a log line. The ids this client sends are
/// decimal numbers, so one is shown and anything else gives its length.
fn invocation_label(id: Option<&str>) -> String {
    match id {
        None => "none".to_string(),
        Some(id) if !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()) => {
            id.to_string()
        }
        Some(id) => format!("an id of {} bytes", id.len()),
    }
}

async fn route_signalr_message(
    msg: SignalRMessage,
    event_tx: &mpsc::Sender<SignalRMessage>,
    completion_tx: &mpsc::Sender<SignalRMessage>,
    break_event_tx: &mpsc::UnboundedSender<bool>,
) -> bool {
    if msg.type_ == 6 {
        return true;
    }
    debug!(
        "SignalR recv: type={} target={} id={}",
        msg.type_,
        target_label(msg.target.as_deref()),
        invocation_label(msg.invocation_id.as_deref())
    );

    if msg.type_ == 1 {
        let break_state = match msg.target.as_deref() {
            Some("Break") => Some(true),
            Some("OnDetachedFromConnection" | "OnFatalDebuggerException") => Some(false),
            _ => None,
        };
        if let Some(state) = break_state {
            if break_event_tx.send(state).is_err() {
                debug!("break-event listener has gone away");
            }
        }
    }

    if msg.type_ == 3 {
        // One reader task routes everything, so waiting here stops Break,
        // OnDetachedFromConnection and IsAlive as well. A hub that answers an
        // invocation twice, or answers one the client already timed out on,
        // fills the channel with replies nobody is waiting for, and the
        // session used to go silent with no error: the DAP client simply never
        // saw another `stopped` event. Dropping the surplus costs at worst one
        // invoke timeout.
        return match completion_tx.try_send(msg) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(msg)) => {
                warn!(
                    invocation_id = %invocation_label(msg.invocation_id.as_deref()),
                    cap = COMPLETION_CHANNEL_CAPACITY,
                    "SignalR completion channel full — dropping a reply nothing is waiting on"
                );
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        };
    }

    match event_tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!(
                cap = EVENT_CHANNEL_CAPACITY,
                "SignalR push-event channel full — dropping callback"
            );
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Native BC debug session over SignalR.
pub struct BcDebugSession {
    ws_tx: mpsc::Sender<String>,
    /// Bounded server-push queue. Overflow may discard ordinary callbacks, but
    /// completion replies and Break notifications use dedicated channels.
    event_rx: Mutex<mpsc::Receiver<SignalRMessage>>,
    /// Completion replies are back-pressured, never dropped, and consumed by
    /// exactly one serialized `invoke()` at a time.
    completion_rx: Mutex<mpsc::Receiver<SignalRMessage>>,
    next_id: AtomicI64,
    /// SignalR connection ID, used in the browser URL for the debug context.
    pub connection_id: String,
    /// `ApplicationGatewayAffinity` cookie value from negotiate, as sent.
    /// Microsoft copies it into the connection context and from there into
    /// the web client URL (HubBasedService.cs:84-91, ClientStartup.cs:104-110),
    /// so the browser session lands on the server node that holds this hub
    /// connection.
    pub affinity_cookie: Option<String>,
    /// True after BC confirms that a concrete client session has attached.
    /// `Attach` itself only registers the debugger; configurationDone must be
    /// deferred until this callback for break-on-next web-client sessions.
    is_attached: Mutex<bool>,
    is_stopped: Mutex<bool>,
    /// True when the most recent `SetBreakpointResponse` sent to BC carried a
    /// step exit reason (over/in/out) rather than plain continue (0). Read by
    /// `signalr_to_bc_event` to derive the next `Break`'s `stopped` reason
    /// ("step" vs "breakpoint") — BC's own `Break` callback carries no such
    /// distinction. Reset on every `continue_execution` call.
    expecting_step: Mutex<bool>,
    /// `StackFrame[]` of the last `Break` callback. Microsoft's client keeps
    /// the same list (`DebuggerService.SetExecutionState`, DebuggerService.cs:124-135,
    /// `Frames = stack.ToList()`) and answers `stackTrace` from it: the hub has
    /// no stack method to call.
    last_break_frames: Mutex<Vec<serde_json::Value>>,
    /// Receives `true` when a Break event arrives and `false` when the session
    /// ends (Detached or FatalError). Populated by the WebSocket reader task,
    /// which sends without holding any lock — no deadlock risk. The channel is
    /// unbounded so events are never lost even if they arrive before the
    /// receiver calls `wait_for_break_event`.
    break_event_rx: Mutex<mpsc::UnboundedReceiver<bool>>,
    /// Major part of `ServerInfo.DebuggerVersion` from `GET dev/metadata`
    /// (ServerInfo.cs:11-12). Microsoft stores it as `Version` on the service
    /// (DebugAdapterStartRequestHandler.cs:69-72) and branches on it. `None`
    /// when the metadata names no parsable version: the newest call shapes are used.
    debugger_major: Option<u32>,
}

impl BcDebugSession {
    /// `attaching` is true when the session will send `Attach`: Microsoft puts
    /// `sessionId` and `userid` on the hub URL only then (their source is
    /// `AttachOptions`, DebugAdapterStartRequestHandler.cs:58-65).
    pub async fn connect(
        config: &BcDebugConfig,
        access_token: &str,
        attaching: bool,
    ) -> Result<Self> {
        Self::connect_with_deadline(config, access_token, attaching, CONNECT_DEADLINE).await
    }

    /// [`Self::connect`] with the time allowed for the whole setup: metadata,
    /// negotiate, WebSocket upgrade and the handshake reply.
    pub(super) async fn connect_with_deadline(
        config: &BcDebugConfig,
        access_token: &str,
        attaching: bool,
        deadline: std::time::Duration,
    ) -> Result<Self> {
        let deadline_at = tokio::time::Instant::now() + deadline;
        if config.accept_invalid_certs {
            // Match the warn-on-construction parity from BcClient::new at
            // bc_client.rs:99. Without this the DAP path silently
            // disables TLS certificate validation when launch.json sets
            // accept_invalid_certs=true.
            al_bc::http_auth::warn_insecure_tls("DAP SignalR debug");
        }
        let hub_url = config.debug_hub_url();

        // Microsoft puts the query parameters on the hub URL, so negotiate and the
        // WebSocket both carry them (HubBasedDebuggerService.cs:176-200). The
        // SignalR client appends `negotiateVersion` and `id` after them.
        let query = config
            .debug_hub_query(access_token, attaching)
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let negotiate_url = format!("{hub_url}/negotiate?{query}&negotiateVersion=1");
        // The negotiate URL carries the token in its query. Redirects and the
        // Referer header would send it to any origin a 3xx names.
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(config.accept_invalid_certs)
            .connect_timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .build()
            .map_err(|e| DapError::ConnectionFailed(format!("HTTP client error: {e}")))?;

        // Microsoft reads the server info before it opens the hub and fails the
        // start when the request fails (DebugAdapterStartRequestHandler.cs:169-176,
        // ServerInfoApiClient.cs:27-29).
        let metadata = within(
            deadline_at,
            deadline,
            "metadata",
            super::rest::get_metadata(&http, config, access_token),
        )
        .await??;
        let debugger_major = debugger_major_from_metadata(&metadata);
        if debugger_major.is_none() {
            warn!("dev/metadata has no parsable debuggerVersion, using the newest hub call shapes");
        }

        // The query holds the bearer token, so only the path is logged.
        info!("SignalR negotiate: {hub_url}/negotiate");
        let negotiate_send = http
            .post(&negotiate_url)
            .header(AUTHORIZATION, format!("Bearer {access_token}"))
            .header("Content-Length", "0")
            .body("")
            .send();
        let negotiate_resp = within(deadline_at, deadline, "negotiate", negotiate_send)
            .await?
            .map_err(|e| {
                // reqwest errors print the URL, which carries the bearer token.
                DapError::ConnectionFailed(format!("SignalR negotiate failed: {}", e.without_url()))
            })?;

        let status = negotiate_resp.status();
        // Microsoft's connection keeps a CookieContainer (HubBasedService.cs:57-58),
        // so the Application Gateway affinity cookie set by negotiate reaches the
        // WebSocket. reqwest's cookie store is not enabled here, so the name=value
        // pairs are forwarded by hand.
        let cookie_header = negotiate_resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split(';').next())
            .map(str::trim)
            .filter(|pair| pair.contains('='))
            .collect::<Vec<_>>()
            .join("; ");
        let affinity_cookie = negotiate_resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|value| {
                let value = value
                    .strip_prefix("ApplicationGatewayAffinity=")?
                    .split(';')
                    .next()?;
                (!value.is_empty()).then(|| value.to_string())
            });
        info!(
            affinity_cookie = affinity_cookie.is_some(),
            "SignalR negotiate cookies"
        );
        let is_success = status.is_success();
        let read_body = async {
            if is_success {
                let bytes = al_bc::bc_client::read_body_capped(
                    negotiate_resp,
                    al_bc::bc_client::MAX_BC_JSON_RESPONSE_BYTES,
                )
                .await
                .map_err(|e| {
                    DapError::ConnectionFailed(format!("Failed to read negotiate response: {e}"))
                })?;
                Ok::<_, DapError>(String::from_utf8_lossy(&bytes).into_owned())
            } else {
                Ok(al_bc::bc_client::read_error_body_capped(negotiate_resp).await)
            }
        };
        let resp_text: String = within(deadline_at, deadline, "negotiate", read_body).await??;
        debug!(
            "Negotiate response (HTTP {}): {} bytes",
            status,
            resp_text.len()
        );

        if !is_success {
            return Err(DapError::ConnectionFailed(format!(
                "SignalR negotiate failed (HTTP {status}): {}",
                negotiate_body_excerpt(&resp_text, 200)
            )));
        }

        let negotiate: serde_json::Value = serde_json::from_str(&resp_text).map_err(|e| {
            DapError::ConnectionFailed(format!(
                "Bad negotiate JSON: {e}: {}",
                negotiate_body_excerpt(&resp_text, 200)
            ))
        })?;

        // Resolve the WebSocket connection identifier from the negotiate
        // response, validating the version the server actually negotiated.
        // We request `negotiateVersion=1`; a spec-compliant
        // server echoes the version it agreed to and, for v1, returns a
        // `connectionToken` distinct from `connectionId`. A server that
        // negotiates down to v0 returns no `connectionToken` and the
        // `connectionId` doubles as the `?id=` value.
        let resolved = resolve_negotiate_connection(&negotiate)?;
        let connection_id = resolved.connection_id;

        let ws_url = hub_url
            .replace("https://", "wss://")
            .replace("http://", "ws://");
        let ws_url = format!(
            "{ws_url}?{query}&id={}",
            percent_encode_url(&resolved.ws_id)
        );
        // Redact the connection_token from the log line — it grants access to
        // the active debug session and must not appear in plaintext logs.
        let log_url = ws_url.split('?').next().unwrap_or(&ws_url);
        info!("SignalR WebSocket: {log_url}?<redacted>");

        let mut request = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(&ws_url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .header("Host", websocket_host_header(&ws_url)?);
        if !cookie_header.is_empty() {
            request = request.header("Cookie", cookie_header);
        }
        let request = request
            .body(())
            .map_err(|e| DapError::ConnectionFailed(format!("WS request build error: {e}")))?;

        let connector = websocket_connector(config.accept_invalid_certs)?;
        let (ws_stream, _) = within(
            deadline_at,
            deadline,
            "websocket upgrade",
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, connector),
        )
        .await?
        .map_err(|e| DapError::ConnectionFailed(format!("WebSocket connect failed: {e}")))?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();

        let handshake = "{\"protocol\":\"json\",\"version\":1}\x1e";
        within(
            deadline_at,
            deadline,
            "handshake",
            ws_sink.send(tokio_tungstenite::tungstenite::Message::Text(
                handshake.into(),
            )),
        )
        .await?
        .map_err(|e| DapError::ConnectionFailed(format!("SignalR handshake failed: {e}")))?;

        // Read handshake response. A SignalR server signals a
        // protocol/version mismatch here via `{"error":...}`; validate it so a
        // rejected handshake fails loudly instead of limping on against an
        // adapter that will misbehave on every later invoke.
        let first_reply =
            within(deadline_at, deadline, "handshake reply", ws_source.next()).await?;
        let initial_frames = if let Some(msg) = first_reply {
            let msg = msg.map_err(|e| DapError::ConnectionFailed(format!("WS read error: {e}")))?;
            debug!("SignalR handshake response: {} bytes", msg.len());
            if let tokio_tungstenite::tungstenite::Message::Text(text) = &msg {
                validate_handshake_and_take_frames(text)?
            } else {
                Vec::new()
            }
        } else {
            return Err(DapError::ConnectionFailed(
                "WebSocket closed before SignalR handshake response".to_string(),
            ));
        };

        info!("SignalR connection established");

        let (ws_tx, mut ws_rx) = mpsc::channel::<String>(32);
        // Deep-but-bounded event channel. Break events take a dedicated
        // unbounded path below to preserve the "Break must never be lost"
        // invariant; everything else drops with a warn on overflow so a
        // hostile or misbehaving server can't OOM the daemon.
        let (event_tx, event_rx) = mpsc::channel::<SignalRMessage>(EVENT_CHANNEL_CAPACITY);
        let (completion_tx, completion_rx) =
            mpsc::channel::<SignalRMessage>(COMPLETION_CHANNEL_CAPACITY);
        // Dedicated channel for Break/Detached/FatalError notifications.
        // Using an unbounded channel ensures events buffered before wait_for_break_event
        // is called are never lost. Each entry is one `bool`, so even a
        // pathological 1M-deep backlog is ~1 MB — bounded in practice by
        // the number of break events the BC server emits in one session.
        let (break_event_tx, break_event_rx) = mpsc::unbounded_channel::<bool>();

        tokio::spawn(async move {
            while let Some(msg) = ws_rx.recv().await {
                let framed = format!("{msg}\x1e"); // SignalR record separator
                if let Err(e) = ws_sink
                    .send(tokio_tungstenite::tungstenite::Message::Text(framed.into()))
                    .await
                {
                    error!("BC SignalR send failed: {e} — debug stream dead");
                    break;
                }
            }
        });

        tokio::spawn(async move {
            for part in initial_frames {
                match serde_json::from_str::<SignalRMessage>(&part) {
                    Ok(msg) => {
                        if !route_signalr_message(msg, &event_tx, &completion_tx, &break_event_tx)
                            .await
                        {
                            return;
                        }
                    }
                    Err(e) => warn!(
                        "Failed to parse coalesced SignalR message: {}: {}",
                        parse_error_position(&e),
                        frame_excerpt(&part)
                    ),
                }
            }

            while let Some(msg) = ws_source.next().await {
                let msg = match msg {
                    Ok(m) => m,
                    Err(e) => {
                        error!("WS read error: {e}");
                        break;
                    }
                };

                let text = match msg {
                    tokio_tungstenite::tungstenite::Message::Text(t) => t,
                    tokio_tungstenite::tungstenite::Message::Ping(_) => continue,
                    tokio_tungstenite::tungstenite::Message::Close(_) => break,
                    _ => continue,
                };

                for part in text.split('\x1e') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<SignalRMessage>(part) {
                        Ok(msg) => {
                            if !route_signalr_message(
                                msg,
                                &event_tx,
                                &completion_tx,
                                &break_event_tx,
                            )
                            .await
                            {
                                return;
                            }
                        }
                        Err(e) => {
                            warn!(
                                "Failed to parse SignalR message: {}: {}",
                                parse_error_position(&e),
                                frame_excerpt(part)
                            );
                        }
                    }
                }
            }
        });

        Ok(Self {
            ws_tx,
            event_rx: Mutex::new(event_rx),
            completion_rx: Mutex::new(completion_rx),
            next_id: AtomicI64::new(1),
            connection_id,
            affinity_cookie,
            is_attached: Mutex::new(false),
            is_stopped: Mutex::new(false),
            expecting_step: Mutex::new(false),
            last_break_frames: Mutex::new(Vec::new()),
            break_event_rx: Mutex::new(break_event_rx),
            debugger_major,
        })
    }

    /// Invoke a SignalR method and wait for completion.
    ///
    /// Acquires `completion_rx` before sending. Concurrent calls therefore
    /// serialize on the wire as required by BC, rather than both sending and
    /// racing to consume one another's replies.
    async fn invoke(
        &self,
        target: &str,
        arguments: Vec<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        self.invoke_with_timeout(target, arguments, default_invoke_timeout(target))
            .await
    }

    async fn invoke_with_timeout(
        &self,
        target: &str,
        arguments: Vec<serde_json::Value>,
        timeout: tokio::time::Duration,
    ) -> Result<Option<serde_json::Value>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();

        let msg = serde_json::json!({
            "type": 1,
            "target": target,
            "arguments": arguments,
            "invocationId": id,
        });

        // Log only the invocation target at INFO. The argument payload
        // can include breakpoint paths, attach metadata and other
        // potentially sensitive content; keep it at DEBUG.
        info!("SignalR invoke: {target} (timeout {}s)", timeout.as_secs());
        debug!(
            target = %target,
            bytes = serde_json::to_string(&arguments).map_or(0, |text| text.len()),
            "SignalR invoke arguments"
        );
        // Compute the deadline BEFORE the lock + send so the budget
        // declared by `default_invoke_timeout` is faithful even when another
        // invoke is holding `event_rx` for its own (potentially 120s `Attach`)
        // window. Previously the deadline was anchored after the lock was
        // granted, so a queued caller's effective timeout silently extended
        // by however long it waited for the mutex.
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = tokio::time::timeout_at(deadline, self.completion_rx.lock())
            .await
            .map_err(|_| DapError::Timeout(timeout))?;
        tokio::time::timeout_at(deadline, self.ws_tx.send(msg.to_string()))
            .await
            .map_err(|_| DapError::Timeout(timeout))?
            .map_err(|_| DapError::ConnectionFailed("WebSocket channel closed".to_string()))?;

        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(msg)) => {
                    if msg.invocation_id.as_deref() == Some(&id) {
                        if let Some(ref err) = msg.error {
                            error!(
                                "SignalR error for {target}: {} bytes of text not logged",
                                err.len()
                            );
                            return Err(DapError::ServerError(err.clone()));
                        }
                        debug!(
                            "SignalR result for {target}: {} bytes",
                            msg.result
                                .as_ref()
                                .map_or(0, |value| value.to_string().len())
                        );
                        return Ok(msg.result);
                    }
                    warn!(
                        expected = %id,
                        actual = %invocation_label(msg.invocation_id.as_deref()),
                        "ignoring stale SignalR completion"
                    );
                }
                Ok(None) => {
                    return Err(DapError::ConnectionFailed(
                        "SignalR channel closed".to_string(),
                    ))
                }
                Err(_) => return Err(DapError::Timeout(timeout)),
            }
        }
    }

    /// BC sends these hub client callbacks:
    /// - `Break(ApplicationObjectIdWrapper, StackFrame[], string)` — execution stopped
    /// - `IsAlive` — ping, must respond with AcknowledgeIsAlive
    /// - `HubConnected`: a client session is bound to this connection. On a
    ///   cloud launch this is the callback BC sends when the web client opens
    ///   the debug URL. Microsoft registers it in the base class
    ///   (HubBasedService.cs:120) and treats it like `OnAttachedToConnection`
    ///   (HubBasedDebuggerService.cs:117-120 and :148-151, both call
    ///   `Connected()`, which sends `initialized`).
    /// - `OnAttachedToConnection` — connected to debug session
    /// - `OnDetachedFromConnection(bool terminateSession)` — disconnected
    /// - `OnFatalDebuggerException(string message)` — fatal error
    async fn handle_server_callback(&self, msg: &SignalRMessage) {
        if let Some(target) = &msg.target {
            match target.as_str() {
                "Break" => {
                    info!("Debug Break event received");
                    *self.is_stopped.lock().await = true;
                    // args: [ApplicationObjectIdWrapper, StackFrame[], message]
                    if let Some(args) = &msg.arguments {
                        if args.len() >= 3 {
                            let message = args[2].as_str().unwrap_or("");
                            if !message.is_empty() {
                                debug!("Break message: {} bytes", message.len());
                            }
                        }
                    }
                }
                "IsAlive" => {
                    debug!("IsAlive ping from server");
                    let ack = serde_json::json!({
                        "type": 1,
                        "target": "AcknowledgeIsAlive",
                        "arguments": [],
                    });
                    // Ping — respond with try_send to avoid blocking while event_rx is held.
                    // If the send channel is full, the ping is silently dropped; BC will
                    // retry. Using .await here would deadlock when invoke() holds event_rx.
                    let _ = self.ws_tx.try_send(ack.to_string());
                }
                "OnAttachedToConnection" | "HubConnected" => {
                    info!("Attached to debug connection ({target})");
                    *self.is_attached.lock().await = true;
                }
                "OnDetachedFromConnection" => {
                    let terminate = msg
                        .arguments
                        .as_ref()
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    info!("Detached from debug connection (terminate={terminate})");
                    *self.is_attached.lock().await = false;
                }
                "OnFatalDebuggerException" => {
                    let message = fatal_exception_message(&msg.arguments);
                    // The message reaches the client through `signalr_to_bc_event`.
                    error!("Fatal debugger exception: {} bytes", message.len());
                }
                _ => {
                    debug!(
                        "Unhandled server callback: {}",
                        target_label(Some(target))
                    );
                }
            }
        }
    }

    /// Convert one raw callback to a `BcEvent`, consulting (and, for `Break`,
    /// resetting) `expecting_step` so a Break's reason reflects the most
    /// recent client action exactly once.
    async fn convert_event(&self, msg: &SignalRMessage) -> Option<BcEvent> {
        // One guard for the read and the reset. With two, a step request that
        // set the flag in between had it cleared by this older Break, and the
        // step's own Break was then reported as a breakpoint.
        let mut expecting_step = self.expecting_step.lock().await;
        let event = signalr_to_bc_event(msg, *expecting_step);
        if let Some(BcEvent::Break { frames, .. }) = &event {
            *expecting_step = false;
            *self.last_break_frames.lock().await = frames.clone();
        }
        event
    }

    /// Process server-push events queued while an invocation or other operation
    /// was in progress.
    ///
    /// Returns processed `BcEvent` values so callers can convert them to DAP events.
    pub async fn flush_pending_events(&self) -> Vec<BcEvent> {
        let raw: Vec<SignalRMessage> = {
            let mut rx = self.event_rx.lock().await;
            let mut events = Vec::new();
            while let Ok(msg) = rx.try_recv() {
                events.push(msg);
            }
            events
        };
        let mut out = Vec::new();
        for event in &raw {
            self.handle_server_callback(event).await;
            if let Some(bc_event) = self.convert_event(event).await {
                out.push(bc_event);
            }
        }
        out
    }

    /// Try to read any immediately available server-push events from the SignalR channel
    /// without blocking. Used by the background event-forwarding task to check for BC
    /// push events (e.g. Break) that arrive while no `invoke()` is in progress.
    ///
    /// Returns processed `BcEvent` values. May return an empty Vec if another
    /// drain is in progress or no events are available.
    pub async fn try_drain_push_events(&self) -> Vec<BcEvent> {
        let mut out = Vec::new();
        // Use try_lock so this never blocks another push-event drain.
        let mut rx = match self.event_rx.try_lock() {
            Ok(r) => r,
            Err(_) => return out,
        };
        while let Ok(msg) = rx.try_recv() {
            if msg.type_ == 1 {
                self.handle_server_callback(&msg).await;
                if let Some(bc_event) = self.convert_event(&msg).await {
                    out.push(bc_event);
                }
            }
        }
        out
    }

    /// Block until a `Break`, `Detached`, or `FatalError` event arrives from BC.
    ///
    /// Returns `true` if execution stopped at a breakpoint (`Break` event) and
    /// `false` if the session ended cleanly or fatally. Uses the dedicated
    /// `break_event_rx` channel populated by the WebSocket reader task, so:
    ///
    /// - No polling loop — the caller yields until BC pushes an event.
    /// - No race: the channel is unbounded, so a `Break` that arrives before
    ///   this method is called is buffered and returned on the first `recv`.
    pub async fn wait_for_break_event(&self) -> bool {
        // Nothing else takes this receiver. The guard is how `&self` waits on it.
        let mut rx = self.break_event_rx.lock().await;
        rx.recv().await.unwrap_or(false)
    }

    /// Whether BC has bound this debugger connection to a concrete NST client
    /// session. For break-on-next attaches this becomes true asynchronously
    /// through `OnAttachedToConnection` after the debug browser is opened.
    pub async fn is_attached(&self) -> bool {
        *self.is_attached.lock().await
    }

    pub async fn attach(&self, config: &BcDebugConfig) -> Result<()> {
        if self
            .debugger_major
            .is_some_and(|major| major < ATTACH_MIN_MAJOR)
        {
            // DebugAdapterAttachRequestHandler.cs:33-36 refuses an attach below major 3.
            return Err(DapError::ConnectionFailed(format!(
                "The server's debugger version {} does not support attach requests (major 3 or later is needed)",
                self.debugger_major.unwrap_or_default()
            )));
        }
        // This is EditorServices' AttachOptions wire type (AttachOptions.cs:15-27).
        // Break flags belong to DebugOptions/configurationDone. The hub uses
        // Newtonsoft with DefaultContractResolver (AspNetCoreSignalRFactory.cs:24-27),
        // so the keys are the CLR property names and enums are integers.
        // Default matches the documented schema default
        // (`debug_adapter_schemas/al.json`'s `breakOnNext` property) —
        // WebServiceClient — so a launch config that omits `breakOnNext`
        // attaches to the session class the schema promises, not a
        // different one.
        let break_on_next_client = match config
            .break_on_next
            .as_deref()
            .unwrap_or("WebServiceClient")
            .replace([' ', '-', '_'], "")
            .to_ascii_lowercase()
            .as_str()
        {
            "webclient" => 1,
            "background" => 2,
            "clientservice" => 3,
            // `Agent` exists only in the VS Code client's own enum (Agent=4).
            // BreakOnNext.cs has four values (WebServiceClient=0 .. ClientService=3)
            // and the Microsoft client sends ClientService for Agent
            // (dist/extension.js: `"Agent"===r.breakOnNext&&(e=F.ClientService)`).
            "agent" => 3,
            _ => 0, // WebServiceClient
        };
        let session_id = config
            .session_id
            .and_then(|value| i32::try_from(value).ok())
            .unwrap_or(-1);
        let args = serde_json::json!({
            "BreakOnNextClient": break_on_next_client,
            "SessionId": session_id,
            // AttachOptions.UserId (AttachOptions.cs:27), a string or null.
            "UserId": config.user_id,
        });
        self.invoke("Attach", vec![args]).await?;
        info!("Attached to BC debug session");
        Ok(())
    }

    /// BC hub method: `DebugAdapterConfigurationDone`. Major 1 or lower takes no
    /// arguments, later versions take `DebugOptions`
    /// (HubBasedDebuggerService.cs:264-269), normalised for the version as in
    /// DebugAdapterStartRequestHandler.cs:69-119. The failure of a call is the
    /// caller's error, there is no second form to try.
    pub async fn configuration_done(&self, config: &BcDebugConfig) -> Result<()> {
        let args = if configuration_done_takes_options(self.debugger_major) {
            vec![debug_options(config, self.debugger_major)]
        } else {
            vec![]
        };
        self.invoke("DebugAdapterConfigurationDone", args).await?;
        Ok(())
    }

    /// BC hub method: `AddBreakpoint(ApplicationObjectIdWrapper, SourcePosition, string condition)`
    /// - ApplicationObjectIdWrapper: `{ObjectType: int, ObjectNumber: int}`
    /// - SourcePosition: `{Line: int, Column: int}` (SourcePosition.cs:12-15)
    /// - ObjectTypeWrapper enum: use `crate::native_dap::bc_object_type` constants
    pub async fn add_breakpoint(
        &self,
        object_type: i32,
        object_number: i32,
        line: i64,
        column: i64,
        condition: &str,
    ) -> Result<serde_json::Value> {
        // ApplicationObjectIdWrapper and SourcePosition are TypeWrappers types
        // with PascalCase CLR property names. camelCase would bind to object
        // 0/type 0 and produce an accepted but inert breakpoint.
        let object_id = serde_json::json!({
            "ObjectNumber": object_number,
            "ObjectType": object_type,
        });
        let position = serde_json::json!({
            "Line": line,
            "Column": column,
        });
        let result = self
            .invoke(
                "AddBreakpoint",
                vec![object_id, position, serde_json::json!(condition)],
            )
            .await?;
        Ok(result.unwrap_or(serde_json::Value::Null))
    }

    /// BC hub method: `RemoveBreakpoint(long breakpointId)`
    pub async fn remove_breakpoint(&self, breakpoint_id: i64) -> Result<()> {
        self.invoke("RemoveBreakpoint", vec![serde_json::json!(breakpoint_id)])
            .await?;
        Ok(())
    }

    /// BC hub method: `UpdateBreakpoint(long id, string condition)`
    pub async fn update_breakpoint(&self, breakpoint_id: i64, condition: &str) -> Result<()> {
        self.invoke(
            "UpdateBreakpoint",
            vec![
                serde_json::json!(breakpoint_id),
                serde_json::json!(condition),
            ],
        )
        .await?;
        Ok(())
    }

    /// BC hub method: `SetBreakpointResponse(breakpointResponse)`
    /// Note: BC uses "SetBreakpointResponse" for continue, not a "continue" method.
    pub async fn continue_execution(&self, breakpoint_response: serde_json::Value) -> Result<()> {
        // Exit reason 0 is plain continue; 1/2/3 (over/in/out) are steps.
        // Record which one this was *before* invoking so a Break that arrives
        // while the invoke is in flight already sees the right expectation.
        let is_step = breakpoint_response != serde_json::json!(0);
        *self.expecting_step.lock().await = is_step;
        self.invoke("SetBreakpointResponse", vec![breakpoint_response])
            .await?;
        *self.is_stopped.lock().await = false;
        Ok(())
    }

    /// Step over the current statement (BC BreakpointExitReason = 1).
    pub async fn step_over(&self) -> Result<()> {
        self.continue_execution(serde_json::json!(1)).await
    }

    /// Step into the current call (BC BreakpointExitReason = 2).
    pub async fn step_in(&self) -> Result<()> {
        self.continue_execution(serde_json::json!(2)).await
    }

    /// Step out of the current procedure (BC BreakpointExitReason = 3).
    pub async fn step_out(&self) -> Result<()> {
        self.continue_execution(serde_json::json!(3)).await
    }

    /// Detach the debugger on the server.
    ///
    /// The error is returned rather than logged: a BC session that refuses
    /// StopDebugging keeps an attached debugger, and swallowing that here left
    /// the caller reporting a clean teardown.
    pub async fn stop_debugging(&self) -> Result<()> {
        self.invoke("StopDebugging", vec![]).await?;
        Ok(())
    }

    /// The call stack of the last `Break` callback, as BC sent it: an array of
    /// `StackFrame` objects with `MethodName`, `ObjectId`, `ObjectName` and
    /// `StatementSpan` (StackFrame.cs). Empty before the first break.
    /// Microsoft answers `stackTrace` from the same stored list and has no hub
    /// method that returns a stack (HubBasedDebuggerService.cs:34-79).
    pub async fn call_stack(&self) -> serde_json::Value {
        serde_json::Value::Array(self.last_break_frames.lock().await.clone())
    }

    /// BC hub method: `GetVariables(int frameId)` → `LocalNode[]`
    pub async fn variables(&self, frame_id: i64) -> Result<serde_json::Value> {
        let result = self
            .invoke("GetVariables", vec![serde_json::json!(frame_id)])
            .await?;
        Ok(result.unwrap_or(serde_json::json!([])))
    }

    /// BC hub method: `ExpandGlobals(int frameId)` → `LocalNode[]`
    pub async fn globals(&self, frame_id: i64) -> Result<serde_json::Value> {
        let result = self
            .invoke("ExpandGlobals", vec![serde_json::json!(frame_id)])
            .await?;
        Ok(result.unwrap_or(serde_json::json!([])))
    }

    /// BC hub method: `ExpandNode(int frameId, string path)` → `LocalNode[]`
    pub async fn expand_node(&self, frame_id: i64, path: &str) -> Result<serde_json::Value> {
        let result = self
            .invoke(
                "ExpandNode",
                vec![serde_json::json!(frame_id), serde_json::json!(path)],
            )
            .await?;
        Ok(result.unwrap_or(serde_json::json!([])))
    }

    /// BC hub method: `GetWatchNode(int frameId, string expression[, WatchOption])` → `LocalNode`.
    /// The `WatchOption` argument exists from debugger major 4 (HubBasedDebuggerService.cs:349-353).
    /// Microsoft sends `AllowLargeStrings` (1) for the console context and `None` (0) otherwise
    /// (DebugAdapterEvaluateRequestHandler.cs:92). This client does not tell the contexts apart and sends 0.
    pub async fn evaluate(&self, frame_id: i64, expression: &str) -> Result<serde_json::Value> {
        let mut args = vec![serde_json::json!(frame_id), serde_json::json!(expression)];
        if get_watch_node_takes_option(self.debugger_major) {
            args.push(serde_json::json!(0));
        }
        let result = self.invoke("GetWatchNode", args).await?;
        Ok(result.unwrap_or(serde_json::Value::Null))
    }

    // Not invoked: `GetStackTrace`, `GetSource`, `TerminateSession` and a client-to-server
    // `IsAlive`. HubBasedDebuggerService.cs:34-79 lists the only hub methods Microsoft's client
    // calls. A session ends with `StopDebugging` (:256) and the liveness reply is
    // `AcknowledgeIsAlive` (:224-229). Source download is `GetSourceContent` for debugger
    // version 2 and later, `GetSource` before (:327-340), and this client reads source from disk.

    pub async fn is_stopped(&self) -> bool {
        *self.is_stopped.lock().await
    }
}

#[cfg(test)]
#[derive(Clone)]
struct TestSignalRTx {
    event_tx: mpsc::Sender<SignalRMessage>,
    completion_tx: mpsc::Sender<SignalRMessage>,
}

#[cfg(test)]
impl TestSignalRTx {
    async fn send(&self, msg: SignalRMessage) -> std::result::Result<(), ()> {
        if msg.type_ == 3 {
            self.completion_tx.send(msg).await.map_err(|_| ())
        } else {
            self.event_tx.send(msg).await.map_err(|_| ())
        }
    }

    fn try_send(&self, msg: SignalRMessage) -> std::result::Result<(), ()> {
        if msg.type_ == 3 {
            self.completion_tx.try_send(msg).map_err(|_| ())
        } else {
            self.event_tx.try_send(msg).map_err(|_| ())
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl BcDebugSession {
    /// Builds a session on fresh channels, as `connect()` would wire them, and
    /// returns the injection ends. Spawns no tasks.
    ///
    /// The returned handles are the event and completion senders for
    /// `SignalRMessage`s (type-3 is a completion, type-1 a server push), the
    /// break-event sender (`true` for Break, `false` for session end) and the
    /// receiver for outgoing JSON frames.
    ///
    /// Module-private (not `pub`) so `SignalRMessage` stays unexposed (no
    /// `private_interfaces` leak).
    fn test_wired(
        connection_id: String,
    ) -> (
        Self,
        mpsc::Sender<SignalRMessage>,
        mpsc::Sender<SignalRMessage>,
        mpsc::UnboundedSender<bool>,
        mpsc::Receiver<String>,
    ) {
        let (ws_tx, ws_rx) = mpsc::channel::<String>(32);
        let (event_tx, event_rx) = mpsc::channel::<SignalRMessage>(EVENT_CHANNEL_CAPACITY);
        let (completion_tx, completion_rx) =
            mpsc::channel::<SignalRMessage>(COMPLETION_CHANNEL_CAPACITY);
        let (break_event_tx, break_event_rx) = mpsc::unbounded_channel::<bool>();
        let session = Self {
            ws_tx,
            event_rx: Mutex::new(event_rx),
            completion_rx: Mutex::new(completion_rx),
            next_id: AtomicI64::new(1),
            connection_id,
            affinity_cookie: None,
            is_attached: Mutex::new(false),
            is_stopped: Mutex::new(false),
            expecting_step: Mutex::new(false),
            last_break_frames: Mutex::new(Vec::new()),
            break_event_rx: Mutex::new(break_event_rx),
            debugger_major: None,
        };
        (session, event_tx, completion_tx, break_event_tx, ws_rx)
    }

    /// A session whose connection is already gone. The injection handles are
    /// dropped, so the outgoing channel refuses the next `invoke` at once.
    pub(crate) fn test_disconnected_owned(connection_id: &str) -> Self {
        Self::test_wired(connection_id.to_string()).0
    }

    /// A session whose hub answers every call with the error completion
    /// `error`, for tests in other crates. Must be built inside a tokio runtime.
    pub fn test_refusing(connection_id: &str, error: &str) -> Self {
        Self::test_refusing_recorded(connection_id, error).0
    }

    /// [`Self::test_refusing`] that also records the target of every call the
    /// hub receives, in order.
    pub fn test_refusing_recorded(
        connection_id: &str,
        error: &str,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        let (session, _event_tx, completion_tx, _break_event_tx, mut ws_rx) =
            Self::test_wired(connection_id.to_string());
        let error = error.to_string();
        let targets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&targets);
        tokio::spawn(async move {
            while let Some(frame) = ws_rx.recv().await {
                let parsed = serde_json::from_str::<serde_json::Value>(&frame).ok();
                if let Some(target) = parsed
                    .as_ref()
                    .and_then(|v| v.get("target")?.as_str().map(str::to_string))
                {
                    recorded.lock().unwrap().push(target);
                }
                let id = parsed.and_then(|v| v.get("invocationId")?.as_str().map(str::to_string));
                let Some(id) = id else { continue };
                let reply = SignalRMessage {
                    type_: 3,
                    target: None,
                    arguments: None,
                    invocation_id: Some(id),
                    result: None,
                    error: Some(error.clone()),
                };
                if completion_tx.send(reply).await.is_err() {
                    break;
                }
            }
        });
        (session, targets)
    }

    /// A session whose hub reads every call and answers none, for tests of a
    /// caller's own timeout. Must be built inside a tokio runtime.
    pub fn test_silent(connection_id: &str) -> Self {
        let (session, event_tx, completion_tx, break_event_tx, mut ws_rx) =
            Self::test_wired(connection_id.to_string());
        tokio::spawn(async move {
            let _held = (event_tx, completion_tx, break_event_tx);
            while ws_rx.recv().await.is_some() {}
        });
        session
    }

    /// A session that is already attached and whose hub answers every call
    /// at once except `DebugAdapterConfigurationDone`, which it never
    /// answers. Returns the targets the hub received, in order. Must be built
    /// inside a tokio runtime.
    pub fn test_bind_stalled(connection_id: &str) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        let (mut session, event_tx, completion_tx, break_event_tx, mut ws_rx) =
            Self::test_wired(connection_id.to_string());
        *session.is_attached.get_mut() = true;
        let targets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&targets);
        tokio::spawn(async move {
            let _held = (event_tx, break_event_tx);
            while let Some(frame) = ws_rx.recv().await {
                let parsed = serde_json::from_str::<serde_json::Value>(&frame).ok();
                let target = parsed
                    .as_ref()
                    .and_then(|v| v.get("target")?.as_str().map(str::to_string))
                    .unwrap_or_default();
                recorded.lock().unwrap().push(target.clone());
                if target == "DebugAdapterConfigurationDone" {
                    continue;
                }
                let id = parsed.and_then(|v| v.get("invocationId")?.as_str().map(str::to_string));
                let Some(id) = id else { continue };
                let reply = SignalRMessage {
                    type_: 3,
                    target: None,
                    arguments: None,
                    invocation_id: Some(id),
                    result: None,
                    error: None,
                };
                if completion_tx.send(reply).await.is_err() {
                    break;
                }
            }
        });
        (session, targets)
    }
}

#[cfg(test)]
impl BcDebugSession {
    /// Test-only: `test_wired` with the two `SignalRMessage` senders wrapped in
    /// `TestSignalRTx`, so the in-file tests can inject responses.
    fn test_new(
        connection_id: String,
    ) -> (
        Self,
        TestSignalRTx,
        mpsc::UnboundedSender<bool>,
        mpsc::Receiver<String>,
    ) {
        let (session, event_tx, completion_tx, break_event_tx, ws_rx) =
            Self::test_wired(connection_id);
        (
            session,
            TestSignalRTx {
                event_tx,
                completion_tx,
            },
            break_event_tx,
            ws_rx,
        )
    }

    /// A session whose connection is already gone (see `test_disconnected_owned`).
    pub(crate) fn test_disconnected(connection_id: &str) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::test_disconnected_owned(connection_id))
    }
}

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
mod tests;

/// Time allowed for [`BcDebugSession::connect`] to reach the handshake reply.
const CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// Await `future` until `deadline_at`. A late answer is an error that names the
/// setup step, so a stalled server does not hold the launch request forever.
async fn within<T>(
    deadline_at: tokio::time::Instant,
    deadline: std::time::Duration,
    phase: &str,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    tokio::time::timeout_at(deadline_at, future)
        .await
        .map_err(|_| {
            DapError::ConnectionFailed(format!(
                "Business Central did not answer within {deadline:?} during {phase}"
            ))
        })
}

#[cfg(test)]
mod disconnected_tests {
    use super::*;

    #[tokio::test]
    async fn test_disconnected_session_fails_stop_debugging() {
        let session = BcDebugSession::test_disconnected("c1");
        let error = session
            .stop_debugging()
            .await
            .expect_err("a dropped connection cannot confirm StopDebugging");
        assert!(matches!(error, DapError::ConnectionFailed(_)), "{error}");
    }
}

#[cfg(test)]
mod frame_excerpt_tests {
    use super::frame_excerpt;

    #[test]
    fn frame_excerpt_keeps_no_variable_values() {
        // The frame has no closing brace, so it does not parse and the
        // 200-character cut applies. The value starts after character 250.
        let part = format!(
            "{{\"type\":1,\"pad\":\"{}\",\"arguments\":[{{\"Value\":\"SECRET\"}}]",
            "p".repeat(250)
        );
        let excerpt = frame_excerpt(&part);
        assert!(!excerpt.contains("SECRET"), "{excerpt}");
        assert!(excerpt.chars().count() <= 500, "{excerpt}");
    }

    #[test]
    fn parse_error_text_quotes_no_value() {
        let error = serde_json::from_str::<u32>(r#""SECRET""#).unwrap_err();
        assert!(error.to_string().contains("SECRET"));
        let text = super::parse_error_position(&error);
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("line 1"), "{text}");
    }

    #[test]
    fn a_short_broken_frame_logs_no_value() {
        let part =
            r#"{"type":1,"target":"Break","arguments":[{"value":"GB29NWBK60161331926819\q"}"#;
        assert!(serde_json::from_str::<serde_json::Value>(part).is_err());
        let excerpt = frame_excerpt(part);
        assert_eq!(excerpt, format!("length={}", part.len()));
    }

    #[test]
    fn frame_excerpt_of_a_parsed_frame_names_the_type() {
        let part = r#"{"type":1,"arguments":[{"Value":"SECRET"}]}"#;
        let excerpt = frame_excerpt(part);
        assert!(excerpt.contains("type=1"), "{excerpt}");
        assert!(!excerpt.contains("SECRET"), "{excerpt}");
    }
}

#[cfg(test)]
mod log_label_tests {
    use super::{invocation_label, target_label};

    /// A log line keeps a known target and an id this client sent, and only
    /// the length of server text it does not know.
    #[test]
    fn unknown_server_text_is_logged_as_its_length() {
        assert_eq!(target_label(Some("Break")), "Break");
        assert_eq!(
            target_label(Some("user\u{1b}[31m")),
            "an unknown target of 9 bytes"
        );
        assert_eq!(invocation_label(Some("42")), "42");
        assert_eq!(
            invocation_label(Some("someone@example.com")),
            "an id of 19 bytes"
        );
        assert_eq!(target_label(None), "none");
    }
}
