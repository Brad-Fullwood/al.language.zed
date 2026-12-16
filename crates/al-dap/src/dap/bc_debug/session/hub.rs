//! Opening a SignalR hub of the development endpoint: negotiate, the WebSocket
//! upgrade and the protocol handshake. The debugger session and the test
//! runner share it.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use reqwest::header::COOKIE;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::super::snapshot_debugger::AFFINITY_COOKIE;
use super::*;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Why a hub could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    /// The server answered negotiate with an HTTP error.
    #[error("{message}")]
    Refused { status: u16, message: String },
    #[error(transparent)]
    Failed(#[from] DapError),
}

impl From<HubError> for DapError {
    fn from(error: HubError) -> Self {
        match error {
            HubError::Refused { message, .. } => DapError::ConnectionFailed(message),
            HubError::Failed(error) => error,
        }
    }
}

/// A hub connection after its handshake.
pub(super) struct OpenHub {
    pub(super) sink: SplitSink<Socket, Message>,
    pub(super) source: SplitStream<Socket>,
    /// Messages that arrived in the same frame as the handshake reply.
    pub(super) initial_frames: Vec<String>,
    pub(super) connection_id: String,
    pub(super) affinity_cookie: Option<String>,
}

/// The text that names a debugger hub connection to another hub client: the
/// connection id, and after an `@` the load balancer cookie of the connection.
/// The connection is known only to the server instance that holds it, and the
/// cookie leads the other client there.
fn debug_context(connection_id: &str, affinity_cookie: Option<&str>) -> String {
    match affinity_cookie {
        Some(cookie) => format!("{connection_id}@{cookie}"),
        None => connection_id.to_string(),
    }
}

/// The connection id and the load balancer cookie of a debug context.
pub fn split_debug_context(context: &str) -> (&str, Option<&str>) {
    match context.split_once('@') {
        Some((id, cookie)) => (id, Some(cookie).filter(|cookie| !cookie.is_empty())),
        None => (context, None),
    }
}

impl BcDebugSession {
    /// The debug context that puts a test run under this debugger, see
    /// [`split_debug_context`].
    pub fn debug_context(&self) -> String {
        debug_context(&self.connection_id, self.affinity_cookie.as_deref())
    }
}

/// The query both hub requests carry, see [`BcDebugConfig::debug_hub_query`].
pub(super) fn hub_query(config: &BcDebugConfig, access_token: &str, attaching: bool) -> String {
    config
        .debug_hub_query(access_token, attaching)
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// The negotiate URL carries the token in its query. Redirects and the Referer
/// header would send it to any origin a 3xx names.
pub(super) fn hub_http_client(accept_invalid_certs: bool) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(accept_invalid_certs)
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .build()
        .map_err(|e| DapError::ConnectionFailed(format!("HTTP client error: {e}")))
}

/// Open the hub at `hub_url`. Microsoft puts the query parameters on the hub
/// URL, so negotiate and the WebSocket both carry them
/// (HubBasedDebuggerService.cs:176-200). The SignalR client appends
/// `negotiateVersion` and `id` after them. `affinity` is the load balancer
/// cookie of the server instance to reach. The last argument is the instant to
/// stop at and the time that was allowed, which the error names.
pub(super) async fn open_hub(
    http: &reqwest::Client,
    hub_url: &str,
    query: &str,
    access_token: &str,
    accept_invalid_certs: bool,
    affinity: Option<&str>,
    (deadline_at, deadline): (tokio::time::Instant, Duration),
) -> std::result::Result<OpenHub, HubError> {
    let negotiate_url = format!("{hub_url}/negotiate?{query}&negotiateVersion=1");
    // The query holds the bearer token, so only the path is logged.
    info!("SignalR negotiate: {hub_url}/negotiate");
    let mut negotiate_request = http
        .post(&negotiate_url)
        .header(AUTHORIZATION, format!("Bearer {access_token}"))
        .header("Content-Length", "0")
        .body("");
    let affinity = affinity.map(|value| format!("{AFFINITY_COOKIE}={value}"));
    if let Some(cookie) = &affinity {
        negotiate_request = negotiate_request.header(COOKIE, cookie);
    }
    let negotiate_resp = within(deadline_at, deadline, "negotiate", negotiate_request.send())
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
    let mut cookie_header = negotiate_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::trim)
        .filter(|pair| pair.contains('='))
        .collect::<Vec<_>>()
        .join("; ");
    if cookie_header.is_empty() {
        cookie_header = affinity.unwrap_or_default();
    }
    let affinity_cookie = negotiate_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            let value = value
                .strip_prefix(AFFINITY_COOKIE)?
                .strip_prefix('=')?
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
        return Err(HubError::Refused {
            status: status.as_u16(),
            message: format!(
                "SignalR negotiate failed (HTTP {status}): {}",
                negotiate_body_excerpt(&resp_text, 200)
            ),
        });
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

    let connector = websocket_connector(accept_invalid_certs)?;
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
    let first_reply = within(deadline_at, deadline, "handshake reply", ws_source.next()).await?;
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
        )
        .into());
    };

    Ok(OpenHub {
        sink: ws_sink,
        source: ws_source,
        initial_frames,
        connection_id,
        affinity_cookie,
    })
}

/// What a hub sent.
#[derive(Debug, Clone, PartialEq)]
pub enum HubMessage {
    /// A call of a client method.
    Callback {
        target: String,
        arguments: Vec<Value>,
    },
    /// The end of the invocation `id`.
    Completion { id: String, error: Option<String> },
}

/// A hub connection that its owner reads directly. Nothing is queued between
/// the socket and the reader, so no callback is dropped.
pub struct HubConnection {
    sink: SplitSink<Socket, Message>,
    source: SplitStream<Socket>,
    frames: VecDeque<String>,
    last_id: u64,
}

impl HubConnection {
    /// Open `hub_url` with the query and token handling of the debugger hub.
    /// `affinity` is the cookie part of a debug context.
    /// `deadline` covers negotiate, the WebSocket upgrade and the handshake.
    pub async fn open(
        config: &BcDebugConfig,
        hub_url: &str,
        access_token: &str,
        affinity: Option<&str>,
        deadline: Duration,
    ) -> std::result::Result<Self, HubError> {
        if config.accept_invalid_certs {
            al_bc::http_auth::warn_insecure_tls("SignalR hub");
        }
        let http = hub_http_client(config.accept_invalid_certs)?;
        let open = open_hub(
            &http,
            hub_url,
            &hub_query(config, access_token, false),
            access_token,
            config.accept_invalid_certs,
            affinity,
            (tokio::time::Instant::now() + deadline, deadline),
        )
        .await?;
        Ok(Self {
            sink: open.sink,
            source: open.source,
            frames: open.initial_frames.into(),
            last_id: 0,
        })
    }

    /// Call a hub method and return the invocation id its completion carries.
    pub async fn invoke(&mut self, target: &str, arguments: Vec<Value>) -> Result<String> {
        self.last_id += 1;
        let id = self.last_id.to_string();
        let call = serde_json::json!({
            "type": 1,
            "target": target,
            "arguments": arguments,
            "invocationId": id,
        });
        info!("SignalR invoke: {target}");
        self.sink
            .send(Message::Text(format!("{call}\x1e").into()))
            .await
            .map_err(|e| DapError::ConnectionFailed(format!("SignalR send failed: {e}")))?;
        Ok(id)
    }

    /// The next callback or completion. A closed connection is an error. The
    /// future can be dropped and the call repeated without losing a message.
    pub async fn next(&mut self) -> Result<HubMessage> {
        loop {
            while let Some(frame) = self.frames.pop_front() {
                if let Some(message) = read_frame(&frame)? {
                    return Ok(message);
                }
            }
            match self.source.next().await {
                Some(Ok(Message::Text(text))) => self.frames.extend(
                    text.split('\x1e')
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .map(str::to_string),
                ),
                Some(Ok(Message::Close(_))) | None => {
                    return Err(DapError::ConnectionFailed(
                        "the server closed the connection".to_string(),
                    ))
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    return Err(DapError::ConnectionFailed(format!("WS read error: {e}")))
                }
            }
        }
    }

    /// Close the WebSocket, waiting at most `bound` for the close to go out.
    pub async fn close(mut self, bound: Duration) {
        if tokio::time::timeout(bound, self.sink.close())
            .await
            .is_err()
        {
            debug!("the hub did not take the close frame in {bound:?}");
        }
    }
}

/// `None` for a ping. A frame this client cannot read is an error, because it
/// may have been a result.
fn read_frame(frame: &str) -> Result<Option<HubMessage>> {
    let message: SignalRMessage = serde_json::from_str(frame).map_err(|e| {
        DapError::ConnectionFailed(format!(
            "unreadable SignalR message: {}: {}",
            parse_error_position(&e),
            frame_excerpt(frame)
        ))
    })?;
    Ok(match message.type_ {
        1 => Some(HubMessage::Callback {
            target: message.target.unwrap_or_default(),
            arguments: message.arguments.unwrap_or_default(),
        }),
        3 => Some(HubMessage::Completion {
            id: message.invocation_id.unwrap_or_default(),
            error: message.error,
        }),
        7 => {
            return Err(DapError::ConnectionFailed(match message.error {
                Some(error) => format!("the server closed the connection: {error}"),
                None => "the server closed the connection".to_string(),
            }))
        }
        _ => None,
    })
}
