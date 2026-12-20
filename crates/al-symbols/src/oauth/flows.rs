//! The OAuth flows themselves: auth code with PKCE, device code, and
//! refresh, plus the polling rules the token endpoint drives.

use super::al_cache::al_refresh_token;
use super::cache::{
    cached_token_matches, load_cached_token, now_unix, save_cached_token, token_cache_path,
};
use super::encoding::percent_encode;
use super::pkce::{generate_code_verifier, generate_random_string, pkce_challenge};
use super::redirect::{open_browser, wait_for_auth_callback};
use super::settings::{check_entra_authority, oauth_http_client, AuthSettings};
use super::validation::{is_valid_tenant, is_well_formed_guid};
use super::{OAuthError, TokenResponse};
use serde::Deserialize;
use std::time::{Duration, SystemTime};
use tracing::{debug, info};

/// Upper bound on the device-code polling interval. Each `slow_down` response
/// from the token endpoint bumps the interval by 5s; without a cap a buggy or
/// hostile server could push the interval arbitrarily high (stalling sign-in
/// until the deadline). Capping at 60s respects the server's congestion signal
/// while keeping the worst-case poll cadence bounded.
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Lower bound on the device-code polling interval. A server reporting
/// `interval: 0` would otherwise spin the token endpoint as fast as the network
/// allows.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Upper bound on the device-code lifetime. Entra ID issues 15 minutes; the cap
/// keeps a bogus `expires_in` from overflowing `SystemTime + Duration` (which
/// panics) and from pinning a daemon task open indefinitely.
const MAX_DEVICE_CODE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Largest Entra error body read into memory. A larger body comes back empty.
const MAX_ENTRA_ERROR_BODY_BYTES: u64 = 64 * 1024;

/// Largest Entra success answer (a token or a device code) read into memory.
/// A real answer is a few KiB.
const MAX_ENTRA_SUCCESS_BODY_BYTES: u64 = 1024 * 1024;

/// Clamp a polling interval into `[MIN_POLL_INTERVAL, MAX_POLL_INTERVAL]`.
/// Applied to every interval the server can influence — the initial `interval`,
/// `slow_down` bumps, and `Retry-After` — so the worst-case poll cadence is
/// bounded no matter what the token endpoint returns.
pub(super) fn clamp_poll_interval(interval: Duration) -> Duration {
    interval.clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL)
}

/// Compute the next polling interval after a `slow_down` response: bump by 5s,
/// saturating, and clamp to [`MAX_POLL_INTERVAL`].
pub(super) fn next_slow_down_interval(current: Duration) -> Duration {
    clamp_poll_interval(current.saturating_add(Duration::from_secs(5)))
}

/// Acquire a BC access token for the given tenant.
///
/// 1. Check disk cache for a valid token
/// 2. If expired, try refresh token
/// 3. If no valid token, do interactive sign-in (browser → localhost redirect)
/// 4. Falls back to device code flow if browser can't be opened
///
/// `on_message` is called with status messages for the user.
pub async fn acquire_token(
    client: &reqwest::Client,
    tenant: &str,
    on_message: impl Fn(&str),
) -> Result<String, OAuthError> {
    acquire_token_with_mode(client, tenant, SignInMode::Auto, on_message).await
}

/// [`acquire_token`] with an explicit sign-in mode and the default settings.
pub async fn acquire_token_with_mode(
    client: &reqwest::Client,
    tenant: &str,
    mode: SignInMode,
    on_message: impl Fn(&str),
) -> Result<String, OAuthError> {
    acquire_token_with_settings(client, tenant, &AuthSettings::default(), mode, on_message).await
}

/// How an interactive sign-in is started when no cached token works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInMode {
    /// Browser with a localhost redirect first, device code if that fails.
    Auto,
    /// Device code only. No browser is opened, so it works on a headless host.
    /// Microsoft's AL client also defaults to device code
    /// (AccessTokenManager.cs:131).
    DeviceCode,
    /// No sign-in. The cached token and its refresh token are tried and a
    /// failure is returned. For a background process that nobody can answer.
    CachedOnly,
}

/// [`acquire_token_with_mode`] for synchronous callers such as the CLI: builds
/// its own HTTP client and a current-thread runtime.
pub fn acquire_token_blocking(
    tenant: &str,
    settings: &AuthSettings,
    mode: SignInMode,
    on_message: impl Fn(&str),
) -> Result<String, OAuthError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(acquire_token_with_settings(
        &reqwest::Client::new(),
        tenant,
        settings,
        mode,
        on_message,
    ))
}

/// [`acquire_token`] with explicit sign-in settings (launch.json
/// `entraIdAuthentication`) and mode. `BC_CLIENT_ID` still wins over the
/// settings' client id. The token exchange uses its own client with certificate
/// checks on and redirects kept to the same origin. The `client` argument is
/// not used for it.
pub async fn acquire_token_with_settings(
    _client: &reqwest::Client,
    tenant: &str,
    settings: &AuthSettings,
    mode: SignInMode,
    on_message: impl Fn(&str),
) -> Result<String, OAuthError> {
    // Reject obviously-malformed tenants before interpolating into the OAuth
    // URLs. A typical tenant is a GUID, an `*.onmicrosoft.com` domain, or one
    // of the well-known reserved names. Anything else — slashes, query
    // strings, embedded URLs — could redirect/poison the request even though
    // the host is checked against the Entra allowlist.
    if !is_valid_tenant(tenant) {
        return Err(OAuthError::Other(format!(
            "Invalid tenant '{tenant}': expected a GUID, domain, or one of \
             'common'/'organizations'/'consumers'"
        )));
    }
    check_entra_authority(&settings.endpoint)?;
    let oauth_client = oauth_http_client()?;
    let client = &oauth_client;
    let mut auth = settings.clone();
    auth.client_id = configured_client_id(&settings.client_id)?;
    let cache_path = token_cache_path(tenant);
    // In CachedOnly mode a cached sign-in whose refresh fails is reported with
    // the refresh error, so the caller sees why the sign-in stopped working.
    let mut refresh_error = None;

    // A token issued for another client id, scope or endpoint is a miss, and
    // its refresh token is not sent with the current client id.
    if let Some(cached) =
        load_cached_token(&cache_path, tenant).filter(|cached| cached_token_matches(cached, &auth))
    {
        let now = now_unix();
        if cached.expires_at > now + 60 {
            debug!(tenant, "Using cached BC access token");
            // Clone so `cached` drops intact and its secret fields are
            // zeroized; a partial move would forfeit the `Drop` scrub.
            return Ok(cached.access_token.clone());
        }

        if let Some(ref refresh) = cached.refresh_token {
            debug!(tenant, "Access token expired, refreshing");
            match refresh_token_flow(client, tenant, &auth, refresh).await {
                Ok(tok) => {
                    save_cached_token(&cache_path, tenant, &tok, &auth);
                    info!(tenant, "Refreshed BC access token");
                    // Clone so `tok` drops intact (Drop scrubs the secrets).
                    return Ok(tok.access_token.clone());
                }
                Err(e) => {
                    debug!(error = %e.log_text(), "Refresh failed, doing interactive sign-in");
                    refresh_error = Some(e);
                }
            }
        }
    }

    // The AL extension's own cache, when this process uses the same client id.
    // Read only. A failed exchange falls through to interactive sign-in.
    if let Some(al_refresh) = al_refresh_token(tenant, &auth.client_id) {
        match refresh_token_flow(client, tenant, &auth, &al_refresh).await {
            Ok(tok) => {
                save_cached_token(&cache_path, tenant, &tok, &auth);
                info!(
                    tenant,
                    "Signed in with the AL extension's cached refresh token"
                );
                return Ok(tok.access_token.clone());
            }
            Err(e) => {
                debug!(error = %e.log_text(), "AL cache refresh token not accepted");
                refresh_error.get_or_insert(e);
            }
        }
    }

    if let (SignInMode::CachedOnly, Some(e)) = (mode, refresh_error) {
        return Err(e);
    }

    let tok = interactive_sign_in(client, tenant, &auth, mode, &on_message).await?;
    save_cached_token(&cache_path, tenant, &tok, &auth);
    info!(tenant, "Acquired BC access token");
    // Clone so `tok` drops intact (Drop scrubs the secrets).
    Ok(tok.access_token.clone())
}

pub(super) fn configured_client_id(default: &str) -> Result<String, OAuthError> {
    match std::env::var("BC_CLIENT_ID") {
        Ok(v) if !v.trim().is_empty() => {
            let trimmed = v.trim();
            // Reject malformed IDs before building an authorization URL so a
            // configuration error does not become an opaque redirect failure.
            if !is_well_formed_guid(trimmed) {
                Err(OAuthError::Other(
                    "BC_CLIENT_ID must be a well-formed GUID".to_string(),
                ))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Ok(_) => Err(OAuthError::Other("BC_CLIENT_ID is blank".to_string())),
        Err(std::env::VarError::NotPresent) => Ok(default.into()),
        Err(std::env::VarError::NotUnicode(_)) => Err(OAuthError::Other(
            "BC_CLIENT_ID contains non-UTF-8 bytes".to_string(),
        )),
    }
}

pub(super) async fn interactive_sign_in(
    client: &reqwest::Client,
    tenant: &str,
    auth: &AuthSettings,
    mode: SignInMode,
    on_message: &impl Fn(&str),
) -> Result<TokenResponse, OAuthError> {
    if mode == SignInMode::CachedOnly {
        return Err(OAuthError::SignInRequired);
    }
    if mode == SignInMode::DeviceCode {
        return device_code_flow(client, tenant, auth, false, on_message).await;
    }
    match browser_auth_flow(client, tenant, auth, on_message).await {
        Ok(tok) => return Ok(tok),
        Err(e) => {
            debug!(error = %e.log_text(), "Browser auth flow failed, trying device code");
            on_message(&browser_fallback_message(&e));
        }
    }

    device_code_flow(client, tenant, auth, true, on_message).await
}

/// What the user reads when the browser sign-in fails and the device code
/// sign-in follows.
fn browser_fallback_message(error: &OAuthError) -> String {
    match error {
        OAuthError::NoBrowser(_) => format!(
            "Browser sign-in is not possible: {}. Sign in with a device code instead: open the address below on any device and enter the code.",
            error.log_text()
        ),
        other => format!(
            "Browser sign-in failed ({}), falling back to device code...",
            other.log_text()
        ),
    }
}

pub(super) async fn browser_auth_flow(
    client: &reqwest::Client,
    tenant: &str,
    auth: &AuthSettings,
    on_message: &impl Fn(&str),
) -> Result<TokenResponse, OAuthError> {
    let verifier = generate_code_verifier()?;
    let challenge = pkce_challenge(&verifier);
    let state = generate_random_string(16)?;
    let scope = auth.scope_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://localhost:{port}");

    let auth_url = format!(
        "{}?client_id={}&response_type=code&redirect_uri={}&scope={}&\
         code_challenge={}&code_challenge_method=S256&state={}&prompt=select_account",
        auth.url(tenant, "authorize"),
        auth.client_id,
        percent_encode(&redirect_uri),
        percent_encode(&scope),
        challenge,
        state,
    );

    on_message("Opening browser for BC sign-in...");
    if let Err(error) = open_browser(&auth_url) {
        return Err(OAuthError::NoBrowser(error));
    }

    let code = tokio::time::timeout(
        Duration::from_secs(300),
        wait_for_auth_callback(&listener, &state),
    )
    .await
    .map_err(|_| OAuthError::Expired)??;

    let token_url = auth.url(tenant, "token");

    let resp = client
        .post(&token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", auth.client_id.as_str()),
            ("code", &code),
            ("redirect_uri", &redirect_uri),
            ("code_verifier", &verifier),
            ("scope", scope.as_str()),
        ])
        .send()
        .await?;

    handle_token_response(resp).await
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    #[serde(default)]
    user_code: String,
    #[serde(default)]
    verification_uri: String,
    /// URL with code embedded — user just clicks Continue instead of typing.
    #[serde(default)]
    verification_uri_complete: Option<String>,
    #[serde(default = "default_device_code_lifetime_secs")]
    expires_in: u64,
    #[serde(default = "default_device_code_poll_secs")]
    interval: u64,
}

fn default_device_code_lifetime_secs() -> u64 {
    900
}

fn default_device_code_poll_secs() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct TokenErrorResponse {
    error: String,
    #[serde(default)]
    error_description: String,
}

/// The text shown to the user for a device code. With `open_window` false the
/// text never claims a browser was opened.
fn device_code_prompt(dc: &DeviceCodeResponse, open_window: bool) -> String {
    match (&dc.verification_uri_complete, open_window) {
        (Some(_), true) => format!(
            "Browser opened for sign-in. Code {} is pre-filled, just click Continue and sign in.",
            dc.user_code
        ),
        (Some(uri), false) => format!(
            "Open {uri} and sign in. The code {} is pre-filled.",
            dc.user_code
        ),
        (None, _) => format!(
            "Open {} and enter code: {}",
            dc.verification_uri, dc.user_code
        ),
    }
}

pub(super) async fn device_code_flow(
    client: &reqwest::Client,
    tenant: &str,
    auth: &AuthSettings,
    open_window: bool,
    on_message: &impl Fn(&str),
) -> Result<TokenResponse, OAuthError> {
    let device_url = auth.url(tenant, "devicecode");
    let token_url = auth.url(tenant, "token");
    let scope = auth.scope_string();

    let resp = client
        .post(&device_url)
        .form(&[
            ("client_id", auth.client_id.as_str()),
            ("scope", scope.as_str()),
        ])
        .send()
        .await?;
    let dc = read_device_code_response(resp).await?;

    // The prompt claims an opened window only when the opener started.
    let opened = open_window && {
        let uri = dc
            .verification_uri_complete
            .as_deref()
            .unwrap_or(&dc.verification_uri);
        open_browser(uri).is_ok()
    };
    on_message(&device_code_prompt(&dc, opened));

    // `expires_in` / `interval` are server-controlled. Clamp both before they
    // reach `SystemTime::add` / `tokio::time::sleep`: `SystemTime + Duration`
    // panics on overflow, and an unclamped interval would park the sign-in for
    // as long as the server asks (up to ~584 billion years for `u64::MAX`).
    let lifetime = Duration::from_secs(dc.expires_in.min(MAX_DEVICE_CODE_LIFETIME.as_secs()));
    // If even the clamped lifetime cannot be represented, fall back to an
    // already-elapsed deadline. `SystemTime::now() + anything` would be a second
    // unchecked add that can panic on exactly the boundary we are guarding.
    let deadline = SystemTime::now()
        .checked_add(lifetime)
        .unwrap_or_else(SystemTime::now);
    let mut interval = clamp_poll_interval(Duration::from_secs(dc.interval));

    loop {
        tokio::time::sleep(interval).await;

        if SystemTime::now() >= deadline {
            return Err(OAuthError::Expired);
        }

        let resp = client
            .post(&token_url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", auth.client_id.as_str()),
                ("device_code", &dc.device_code),
            ])
            .send()
            .await?;

        if resp.status().is_success() {
            return read_entra_json(resp).await;
        }

        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .map(Duration::from_secs)
                // `interval * 2` panics on overflow; saturate instead. Both
                // branches go through the same clamp as `slow_down`, so a
                // hostile `Retry-After` can't stall sign-in past the cap.
                .unwrap_or_else(|| interval.saturating_mul(2));
            interval = clamp_poll_interval(retry_after);
            continue;
        }

        let body = read_entra_error_body(resp).await;
        let err: TokenErrorResponse = match serde_json::from_str(&body) {
            Ok(e) => e,
            Err(_) => return parse_token_error(&body),
        };

        match err.error.as_str() {
            "authorization_pending" => continue,
            "slow_down" => {
                interval = next_slow_down_interval(interval);
                continue;
            }
            "authorization_declined" => return Err(OAuthError::Denied),
            "expired_token" => return Err(OAuthError::Expired),
            _ => {
                return Err(OAuthError::Protocol {
                    error: err.error,
                    description: err.error_description,
                })
            }
        }
    }
}

pub(super) async fn refresh_token_flow(
    client: &reqwest::Client,
    tenant: &str,
    auth: &AuthSettings,
    refresh: &str,
) -> Result<TokenResponse, OAuthError> {
    let token_url = auth.url(tenant, "token");
    let scope = auth.scope_string();

    let resp = client
        .post(&token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", auth.client_id.as_str()),
            ("refresh_token", refresh),
            ("scope", scope.as_str()),
        ])
        .send()
        .await?;

    handle_token_response(resp).await
}

/// Reads an Entra error body through `MAX_ENTRA_ERROR_BODY_BYTES`. A body over
/// the cap, or one that fails to read, comes back empty. `read_error_body_capped`
/// was not used: it cuts the text to 512 bytes, which breaks the JSON of a long
/// AADSTS description.
async fn read_entra_error_body(resp: reqwest::Response) -> String {
    match al_bc::bc_client::read_body_capped(resp, MAX_ENTRA_ERROR_BODY_BYTES).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

/// Reads an Entra success answer through `MAX_ENTRA_SUCCESS_BODY_BYTES` and
/// decodes it. A larger body is an error and is not read past the cap.
async fn read_entra_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T, OAuthError> {
    let bytes = al_bc::bc_client::read_body_capped(resp, MAX_ENTRA_SUCCESS_BODY_BYTES)
        .await
        .map_err(|_| {
            OAuthError::Other(format!(
                "the sign-in answer from Entra ID is larger than {MAX_ENTRA_SUCCESS_BODY_BYTES} bytes or could not be read"
            ))
        })?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Parse a token endpoint response: deserialize the body as a `TokenResponse`
/// on success, otherwise surface the OAuth error from the body.
pub(super) async fn handle_token_response(
    resp: reqwest::Response,
) -> Result<TokenResponse, OAuthError> {
    if resp.status().is_success() {
        read_entra_json(resp).await
    } else {
        let body = read_entra_error_body(resp).await;
        parse_token_error(&body)
    }
}

pub(super) fn parse_token_error<T>(body: &str) -> Result<T, OAuthError> {
    let err: TokenErrorResponse = serde_json::from_str(body).unwrap_or(TokenErrorResponse {
        error: "unknown".into(),
        error_description: body.to_string(),
    });
    Err(OAuthError::Protocol {
        error: err.error,
        description: err.error_description,
    })
}

/// The devicecode answer, or the Entra error it carries. A 400 holds the
/// AADSTS code in `error_description`.
async fn read_device_code_response(
    resp: reqwest::Response,
) -> Result<DeviceCodeResponse, OAuthError> {
    if resp.status().is_success() {
        return read_entra_json(resp).await;
    }
    let status = resp.status();
    let body = read_entra_error_body(resp).await;
    match serde_json::from_str::<TokenErrorResponse>(&body) {
        Ok(e) => Err(OAuthError::Protocol {
            error: e.error,
            description: e.error_description,
        }),
        // error_for_status() drops the body, and parse_token_error() labels a
        // non-JSON body "unknown", so the status and a capped body are kept here.
        Err(_) => {
            let first_200: String = body.chars().take(200).collect();
            Err(OAuthError::Protocol {
                error: format!("HTTP {}", status.as_u16()),
                description: al_bc::bc_client::sanitize_error_body(&first_200),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_browser_names_the_cause_and_the_device_code_step() {
        let message =
            browser_fallback_message(&OAuthError::NoBrowser(al_types::OpenUrlError::NoDisplay));
        assert!(!message.contains("unknown code"), "{message}");
        assert!(
            message.contains("no web browser could be opened"),
            "{message}"
        );
        assert!(
            message.contains("DISPLAY and WAYLAND_DISPLAY are both unset"),
            "{message}"
        );
        assert!(message.contains("device code"), "{message}");
        let other = browser_fallback_message(&OAuthError::Expired);
        assert!(other.starts_with("Browser sign-in failed ("), "{other}");
    }

    /// Collects everything a `tracing_subscriber::fmt` subscriber writes.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl CapturedLog {
        /// Every event at every level on this thread, until the guard drops.
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(self.clone())
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .finish();
            let guard = tracing::subscriber::set_default(subscriber);
            tracing::callsite::rebuild_interest_cache();
            guard
        }

        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// A mock sign-in: the device code reaches the prompt callback, which is
    /// the interactive channel. The log line a caller writes for the failure
    /// keeps the OAuth code and none of the sign-in text.
    #[tokio::test]
    async fn the_device_code_reaches_the_prompt_and_no_log_line() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/devicecode$"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"device_code":"DEVICEMARK","user_code":"USERMARK",
                    "verification_uri":"https://microsoft.com/devicelogin",
                    "expires_in":900,"interval":1}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex("/token$"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":"invalid_grant","error_description":"DESCMARK for someone@example.invalid"}"#,
            ))
            .mount(&server)
            .await;
        let auth = AuthSettings {
            endpoint: server.uri(),
            ..Default::default()
        };
        let prompts = std::sync::Mutex::new(Vec::<String>::new());

        let log = CapturedLog::default();
        let guard = log.install();
        let error = device_code_flow(
            &reqwest::Client::new(),
            "00000000-0000-4000-8000-0000000000aa",
            &auth,
            false,
            &|message: &str| prompts.lock().unwrap().push(message.to_string()),
        )
        .await
        .unwrap_err();
        tracing::warn!(error = %error.log_text(), "sign-in failed");
        drop(guard);
        let text = log.text();

        let prompts = prompts.into_inner().unwrap();
        assert!(
            prompts.iter().any(|prompt| prompt.contains("USERMARK")),
            "{prompts:?}"
        );
        assert!(text.contains("invalid_grant"), "{text}");
        for marker in ["USERMARK", "DEVICEMARK", "DESCMARK", "someone@"] {
            assert!(!text.contains(marker), "{marker} in the log: {text}");
        }
    }

    /// A transport failure names the host and port. User information, the
    /// path (which names the tenant) and the query stay out of the log text.
    #[tokio::test]
    async fn the_log_text_of_a_transport_failure_holds_no_url_secret() {
        let mut url = url::Url::parse("http://127.0.0.1:9/TENANTMARK/oauth2/v2.0/token").unwrap();
        url.set_username("someone").unwrap();
        url.set_password(Some("PASSMARK")).unwrap();
        url.set_query(Some("code=QUERYMARK"));
        url.set_fragment(Some("FRAGMARK"));
        let error: OAuthError = reqwest::Client::new()
            .post(url)
            .send()
            .await
            .unwrap_err()
            .into();
        let text = error.log_text();
        assert!(text.contains("127.0.0.1:9"), "{text}");
        for marker in ["PASSMARK", "QUERYMARK", "FRAGMARK", "someone", "TENANTMARK"] {
            assert!(!text.contains(marker), "{marker} in {text}");
        }
    }

    /// A success answer past the cap is refused without being decoded.
    #[tokio::test]
    async fn a_success_answer_past_the_cap_is_refused() {
        use wiremock::matchers::any;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let big = format!(
            "{{\"access_token\":\"{}\"}}",
            "a".repeat(MAX_ENTRA_SUCCESS_BODY_BYTES as usize)
        );
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string(big))
            .mount(&server)
            .await;
        let resp = reqwest::get(server.uri()).await.unwrap();
        let error = handle_token_response(resp).await.unwrap_err();
        assert!(error.to_string().contains("larger than"), "{error}");

        let small = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"access_token":"t","expires_in":60}"#),
            )
            .mount(&small)
            .await;
        let resp = reqwest::get(small.uri()).await.unwrap();
        let token = handle_token_response(resp).await.unwrap();
        assert_eq!(token.expires_in, 60);
    }

    fn device_code(complete: Option<&str>) -> DeviceCodeResponse {
        DeviceCodeResponse {
            device_code: "opaque".into(),
            user_code: "ABCD1234".into(),
            verification_uri: "https://login.microsoft.com/device".into(),
            verification_uri_complete: complete.map(str::to_string),
            expires_in: 900,
            interval: 5,
        }
    }

    #[test]
    fn device_prompt_names_the_url_and_code_when_no_window_is_opened() {
        let text = device_code_prompt(&device_code(None), false);
        assert!(
            text.contains("https://login.microsoft.com/device"),
            "{text}"
        );
        assert!(text.contains("ABCD1234"), "{text}");
        assert!(!text.contains("Browser opened"), "{text}");
    }

    #[test]
    fn device_prompt_with_complete_uri_does_not_claim_a_browser_on_a_headless_host() {
        let text = device_code_prompt(&device_code(Some("https://x/d?otc=1")), false);
        assert!(text.contains("https://x/d?otc=1"), "{text}");
        assert!(!text.contains("Browser opened"), "{text}");
    }

    #[test]
    fn announce_writes_the_device_code_line_to_the_writer() {
        let mut out = Vec::new();
        let text = device_code_prompt(&device_code(None), false);
        crate::oauth::announce_to(&mut out, &text);
        let written = String::from_utf8(out).unwrap();
        assert!(
            written.contains("ABCD1234") && written.ends_with('\n'),
            "{written}"
        );
    }

    #[test]
    fn slow_down_interval_bumps_by_five_seconds() {
        let next = next_slow_down_interval(Duration::from_secs(5));
        assert_eq!(next, Duration::from_secs(10));
    }

    #[test]
    fn slow_down_interval_is_capped_at_max() {
        // Once at the cap, further slow_down responses must not exceed it.
        let at_cap = next_slow_down_interval(MAX_POLL_INTERVAL);
        assert_eq!(at_cap, MAX_POLL_INTERVAL);

        // Approaching the cap from just below clamps to exactly MAX_POLL_INTERVAL.
        let near_cap = next_slow_down_interval(MAX_POLL_INTERVAL - Duration::from_secs(1));
        assert_eq!(near_cap, MAX_POLL_INTERVAL);

        // A pathologically large current value saturates and clamps, never panicking.
        let huge = next_slow_down_interval(Duration::from_secs(u64::MAX));
        assert_eq!(huge, MAX_POLL_INTERVAL);
    }

    #[test]
    fn repeated_slow_down_converges_to_cap() {
        // Simulate many consecutive slow_down responses; the interval must
        // monotonically grow but never exceed the cap.
        let mut interval = Duration::from_secs(5);
        for _ in 0..200 {
            interval = next_slow_down_interval(interval);
            assert!(interval <= MAX_POLL_INTERVAL);
        }
        assert_eq!(interval, MAX_POLL_INTERVAL);
    }

    #[test]
    fn poll_interval_is_clamped_from_every_server_controlled_path() {
        // Initial `interval`, `slow_down` bumps and `Retry-After` all funnel
        // through the same clamp, so no server value can stall or spin sign-in.
        assert_eq!(clamp_poll_interval(Duration::ZERO), MIN_POLL_INTERVAL);
        assert_eq!(clamp_poll_interval(Duration::MAX), MAX_POLL_INTERVAL);
        assert_eq!(
            clamp_poll_interval(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        // saturating_mul is what keeps the Retry-After fallback from panicking.
        assert_eq!(
            clamp_poll_interval(Duration::MAX.saturating_mul(2)),
            MAX_POLL_INTERVAL
        );
        assert_eq!(next_slow_down_interval(Duration::MAX), MAX_POLL_INTERVAL);
        assert_eq!(
            next_slow_down_interval(Duration::from_secs(5)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn device_code_lifetime_cannot_overflow_systemtime() {
        // `SystemTime + Duration` panics on overflow; the lifetime clamp is what
        // stops a bogus `expires_in` from taking the process down. Mirror the
        // clamp `device_code_flow` applies, for each shape a server can send.
        for expires_in in [u64::MAX, u64::MAX / 2, 900, 0] {
            let lifetime = Duration::from_secs(expires_in.min(MAX_DEVICE_CODE_LIFETIME.as_secs()));
            assert!(lifetime <= MAX_DEVICE_CODE_LIFETIME);
            assert!(
                SystemTime::now().checked_add(lifetime).is_some(),
                "expires_in={expires_in} must not overflow SystemTime"
            );
        }
    }

    #[test]
    fn parse_token_error_extracts_oauth_fields() {
        let body = r#"{"error":"invalid_grant","error_description":"AADSTS70008: expired"}"#;
        let err: OAuthError = parse_token_error::<TokenResponse>(body).unwrap_err();
        match err {
            OAuthError::Protocol { error, description } => {
                assert_eq!(error, "invalid_grant");
                assert!(description.contains("AADSTS70008"));
            }
            other => panic!("expected Protocol, got {other:?}"),
        }
    }

    #[test]
    fn parse_token_error_falls_back_for_non_json_body() {
        // Boundary: an HTML/plain-text error page (not JSON) must still yield a
        // Protocol error carrying the raw body as the description.
        let body = "<html>503 upstream down</html>";
        let err: OAuthError = parse_token_error::<TokenResponse>(body).unwrap_err();
        match err {
            OAuthError::Protocol { error, description } => {
                assert_eq!(error, "unknown");
                assert_eq!(description, body);
            }
            other => panic!("expected Protocol, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_token_response_parses_success_body() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"access_token":"TOK","refresh_token":"REF","expires_in":3599}"#,
            ))
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .unwrap();
        let tok = handle_token_response(resp).await.expect("success body");
        assert_eq!(tok.access_token, "TOK");
        assert_eq!(tok.refresh_token.as_deref(), Some("REF"));
        assert_eq!(tok.expires_in, 3599);
    }

    #[tokio::test]
    async fn handle_token_response_surfaces_error_body() {
        // A non-2xx status must be turned into an OAuthError::Protocol carrying
        // the parsed error fields — NOT silently swallowed as success.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(400).set_body_string(
                    r#"{"error":"invalid_request","error_description":"bad code"}"#,
                ),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .unwrap();
        match handle_token_response(resp).await {
            Err(OAuthError::Protocol { error, description }) => {
                assert_eq!(error, "invalid_request");
                assert_eq!(description, "bad code");
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn device_code_error_keeps_the_entra_description() {
        // Entra answers a bad app id with HTTP 400 and an OAuth error body. The
        // AADSTS text reaches the caller.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":"unauthorized_client","error_description":"AADSTS700016: Application with identifier 'x' was not found in the directory"}"#,
            ))
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .unwrap();
        match read_device_code_response(resp).await {
            Err(OAuthError::Protocol { error, description }) => {
                assert_eq!(error, "unauthorized_client");
                assert!(description.contains("AADSTS700016"), "{description}");
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn entra_error_body_over_the_cap_is_not_buffered() {
        // A 400 body past MAX_ENTRA_ERROR_BODY_BYTES is not read, so its 70 KiB
        // description does not reach the error. Read whole, it would.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string(format!(
                r#"{{"error":"invalid_request","error_description":"{}"}}"#,
                "a".repeat(70 * 1024)
            )))
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .unwrap();
        match read_device_code_response(resp).await {
            Err(OAuthError::Protocol { description, .. }) => {
                assert!(description.chars().count() <= 200, "{description}");
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn device_code_error_without_json_names_the_status() {
        // A non-JSON error page keeps the status code and a capped body prefix.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = format!("<html>{}", "x".repeat(300));
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string(body))
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .unwrap();
        match read_device_code_response(resp).await {
            Err(OAuthError::Protocol { error, description }) => {
                assert_eq!(error, "HTTP 500");
                assert!(description.starts_with("<html>"), "{description}");
                assert!(description.chars().count() <= 200, "{description}");
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn device_code_success_still_decodes() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"device_code":"d","user_code":"U","verification_uri":"https://login.microsoft.com/device","expires_in":900,"interval":5}"#,
            ))
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .unwrap();
        let dc = read_device_code_response(resp).await.expect("success body");
        assert_eq!(dc.user_code, "U");
    }

    #[tokio::test]
    async fn acquire_token_rejects_malformed_tenant_before_network() {
        // A tenant containing URL punctuation must be rejected up-front with
        // OAuthError::Other and never touch the network. The wiremock client
        // is unreachable host, so any network attempt would surface a different
        // error; getting Other proves the guard short-circuits first.
        let client = reqwest::Client::new();
        let err = acquire_token(&client, "evil.com/redirect?to=phish", |_| {})
            .await
            .unwrap_err();
        match err {
            OAuthError::Other(msg) => assert!(msg.contains("Invalid tenant"), "got {msg}"),
            other => panic!("expected Other(Invalid tenant), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn acquire_token_refuses_unlisted_endpoint_before_network() {
        // The endpoint check runs before the cache is read, so a refresh token
        // is never sent to a host outside the Entra allowlist.
        let settings = AuthSettings {
            endpoint: "https://evil.example".into(),
            ..Default::default()
        };
        let err = acquire_token_with_settings(
            &reqwest::Client::new(),
            "0d1f5c7e-3b2a-4c6d-9e8f-1a2b3c4d5e6f",
            &settings,
            SignInMode::CachedOnly,
            |_| {},
        )
        .await
        .unwrap_err();
        match err {
            OAuthError::Other(msg) => {
                assert!(msg.contains("login.microsoftonline.com"), "got {msg}");
            }
            other => panic!("expected Other(allowed hosts), got {other:?}"),
        }
    }

    /// Unsets `BC_CLIENT_ID` for one test and restores the old value on drop.
    /// Tests that use it are `#[serial]`, like the other tests that touch env.
    struct ClientIdUnset(Option<std::ffi::OsString>);

    impl ClientIdUnset {
        fn new() -> Self {
            let previous = std::env::var_os("BC_CLIENT_ID");
            std::env::remove_var("BC_CLIENT_ID");
            Self(previous)
        }
    }

    impl Drop for ClientIdUnset {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("BC_CLIENT_ID", value),
                None => std::env::remove_var("BC_CLIENT_ID"),
            }
        }
    }

    /// Deletes the tenant's token cache file on drop, also when the test panics.
    struct CacheFile(&'static str);

    impl Drop for CacheFile {
        fn drop(&mut self) {
            crate::oauth::invalidate_cached_token(self.0);
        }
    }

    fn save_token_for(tenant: &str, settings: &AuthSettings, access_token: &str) {
        let tok = TokenResponse {
            access_token: access_token.into(),
            refresh_token: None,
            expires_in: 3600,
        };
        let path = token_cache_path(tenant);
        save_cached_token(&path, tenant, &tok, settings);
        assert!(
            path.is_file(),
            "the token cache file {} was not written",
            path.display()
        );
    }

    fn acquire_cached_only(tenant: &str, settings: &AuthSettings) -> Result<String, OAuthError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(acquire_token_with_settings(
                &reqwest::Client::new(),
                tenant,
                settings,
                SignInMode::CachedOnly,
                |_| {},
            ))
    }

    #[test]
    #[serial_test::serial]
    fn cached_token_for_another_client_is_not_used() {
        let _client_id = ClientIdUnset::new();
        let tenant = "3a3e0001-0000-4000-8000-000000000001";
        let _cache = CacheFile(tenant);
        let other_client = AuthSettings {
            client_id: "3a3e0003-0000-4000-8000-000000000003".into(),
            ..Default::default()
        };
        save_token_for(tenant, &other_client, "token-issued-to-another-client");

        match acquire_cached_only(tenant, &AuthSettings::default()) {
            Err(OAuthError::SignInRequired) => {}
            Err(other) => panic!("expected SignInRequired, got {other:?}"),
            Ok(_) => panic!("a token issued to another client id was returned"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn cached_token_for_the_current_client_is_used() {
        let _client_id = ClientIdUnset::new();
        let tenant = "3a3e0002-0000-4000-8000-000000000002";
        let _cache = CacheFile(tenant);
        save_token_for(
            tenant,
            &AuthSettings::default(),
            "token-for-the-current-client",
        );

        let token = acquire_cached_only(tenant, &AuthSettings::default())
            .expect("the cached token for the current client should be returned");
        assert_eq!(token, "token-for-the-current-client");
    }
}
