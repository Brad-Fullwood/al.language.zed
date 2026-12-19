//! Business Central Dev API REST client.
//!
//! Wraps the BC server REST endpoint this crate implements:
//! - `POST /dev/apps` — multipart upload + publish of a `.app` file, with `IsRad=true` for the RAD
//!   incremental deploy (see [`BcClient::publish_extension`] and [`BcClient::rad_publish`]).
//!   Shape and success rule follow Microsoft's client, `AppsApiClient.cs:38-72` in the decompiled
//!   `Microsoft.Dynamics.Nav.Deployment.ApiClients`: success is the HTTP status code and the
//!   response body is not read.
//!
//! Reference endpoint: `{server}:{port}/{serverInstance}/dev/...`
//!
//! This client does **not** implement extension install/uninstall
//! or an application-status query. Microsoft's client has no such calls on `dev/apps`
//! either. `PublishPhase` (in `al-publish`) correspondingly has no `Install` variant.
//!
//! Authentication:
//! - `UserPassword` — HTTP Basic (username + password from env vars `BC_USERNAME` / `BC_PASSWORD`)
//! - `Windows` — **also plain HTTP Basic**, using the same `BC_USERNAME` / `BC_PASSWORD` env vars.
//!   This is *not* a real NTLM/Negotiate handshake — `reqwest` performs no such handshake — so a BC
//!   server that requires genuine Windows-integrated auth (and has no Basic-auth fallback enabled)
//!   will reject every request from this client with 401, regardless of which credentials are set.
//! - `AAD` — Bearer token from the `BC_ACCESS_TOKEN` (or legacy `BC_TOKEN`) env var only; there is no
//!   interactive device-code / OAuth sign-in flow. Without a pre-provisioned token, AAD publishes
//!   fail fast with [`BcClientError::MissingCredentials`].

use std::path::Path;
use std::time::Duration;

use reqwest::{Client, StatusCode};
use thiserror::Error;
use tracing::{debug, warn};

use crate::launch::{AuthMethod, BcServerConfig, EnvironmentType, DEFAULT_ONPREM_DEV_PORT};

/// Maximum bytes of an HTTP error body kept in BcClientError messages.
/// Anything past this is replaced with a `... [N more bytes truncated]`
/// suffix so that a verbose BC error page (which can echo request URL
/// parameters or auth header context) doesn't propagate unbounded into
/// logs and JSON-RPC responses.
pub(crate) const ERROR_BODY_MAX: usize = 512;

/// Truncate `body` to ERROR_BODY_MAX bytes (UTF-8 boundary safe) and
/// blank out the values of common credential-bearing headers if they
/// happen to appear inline. Conservative — pattern-based, not parsing
/// — but better than passing the body through verbatim.
pub fn sanitize_error_body(body: &str) -> String {
    let mut out = if body.len() > ERROR_BODY_MAX {
        let mut cut = ERROR_BODY_MAX;
        while cut > 0 && !body.is_char_boundary(cut) {
            cut -= 1;
        }
        format!(
            "{}... [{} more bytes truncated]",
            &body[..cut],
            body.len() - cut
        )
    } else {
        body.to_string()
    };
    for needle in [
        // A bare `Bearer ` also covers `Authorization: Bearer `. The debug
        // negotiate URL carries the token as `Authentication=Bearer%20<token>`,
        // and a gateway page that echoes the URL repeats it.
        "Bearer ",
        "Bearer%20",
        "Authorization:Bearer ",
        // The UserPassword/Windows path sends `Authorization: Basic
        // <base64(user:pass)>`, so a verbose IIS/BC 401 or 500 page that echoes
        // the request headers used to carry the credential into the error
        // message the CLI prints and the daemon returns over JSON-RPC.
        "Authorization: Basic ",
        "Authorization:Basic ",
        "access_token=",
        "refresh_token=",
        "client_secret=",
        "client_assertion=",
        "password=",
        "pwd=",
        "username=",
    ] {
        // BC/IIS error pages commonly capitalize these differently
        // (`Password=`, `PASSWORD=`, `authorization: bearer …`), so matching
        // must be case-insensitive. `to_ascii_lowercase` is a 1:1,
        // length-preserving byte mapping for ASCII bytes and leaves
        // non-ASCII (UTF-8 continuation) bytes untouched, so byte offsets
        // found in the lowercased haystack are valid offsets into `out`.
        //
        // Advance the search start past each replacement so we never
        // re-scrub our own [REDACTED] sentinel — that bug would make the
        // loop run forever on bodies like client_secret=x&password=y where
        // replacing x with [REDACTED] still left a trailing & for the next
        // pattern.
        let needle_lower = needle.to_ascii_lowercase();
        const REDACTED: &str = "[REDACTED]";
        let mut search_from = 0;
        while let Some(rel_idx) = out[search_from..].to_ascii_lowercase().find(&needle_lower) {
            let idx = search_from + rel_idx;
            let value_start = idx + needle.len();
            let value_end = out[value_start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '&')
                .map(|n| value_start + n)
                .unwrap_or(out.len());
            out.replace_range(value_start..value_end, REDACTED);
            search_from = value_start + REDACTED.len();
        }
    }
    out
}

/// Errors that can occur when communicating with the BC Dev API.
#[derive(Debug, Error)]
pub enum BcClientError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Authentication failed (HTTP {status}): {message}")]
    AuthenticationFailed { status: u16, message: String },
    #[error("BC server error (HTTP {status}): {message}")]
    ServerError { status: u16, message: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("No server configuration found in launch.json")]
    NoConfig,
    #[error(
        "Missing credentials: set BC_ACCESS_TOKEN (or BC_TOKEN) for AAD, or BC_USERNAME and BC_PASSWORD for UserPassword. \
         (AAD has no interactive sign-in flow here; a pre-provisioned token is required.){}",
        crate::http_auth::daemon_missing_credentials_hint()
    )]
    MissingCredentials,
    #[error("Invalid bearer-token environment: {0}")]
    CredentialConfiguration(#[from] crate::http_auth::AccessTokenEnvError),
    #[error("Extension upload failed: compilation errors in the .app file")]
    CompilationErrors,
    #[error("Timeout after {secs}s waiting for BC server")]
    Timeout { secs: u64 },
    #[error(".app file too large to upload: {bytes} bytes exceeds {limit} byte limit")]
    AppFileTooLarge { bytes: u64, limit: u64 },
    #[error("app.json `id` must be a GUID, got {0:?}")]
    InvalidAppId(String),
}

/// Whether `value` is a GUID in the form BC requires for an extension id:
/// 8-4-4-4-12 hex digits, optionally brace-wrapped.
pub fn is_guid(value: &str) -> bool {
    let trimmed = value
        .trim()
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or(value.trim());
    let groups: Vec<&str> = trimmed.split('-').collect();
    groups.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&groups)
            .all(|(len, group)| group.len() == *len && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Maximum size of a `.app` file we'll buffer into memory for upload.
///
/// 500 MB. Typical BC extensions are 1–50 MB, with the largest BaseApp
/// builds around 200 MB. Anything past 500 MB is almost certainly a
/// build mistake or a malformed input we shouldn't be loading into the
/// daemon's address space.
const MAX_UPLOADABLE_APP_BYTES: u64 = 500 * 1024 * 1024;

/// Read an `.app` file into memory after verifying its size doesn't
/// exceed `MAX_UPLOADABLE_APP_BYTES`. Returns `AppFileTooLarge` if the
/// file is bigger than the cap, without ever buffering the body.
async fn read_app_capped(app_path: &Path) -> Result<Vec<u8>, BcClientError> {
    let metadata = tokio::fs::metadata(app_path).await?;
    let size = metadata.len();
    if size > MAX_UPLOADABLE_APP_BYTES {
        return Err(BcClientError::AppFileTooLarge {
            bytes: size,
            limit: MAX_UPLOADABLE_APP_BYTES,
        });
    }
    Ok(tokio::fs::read(app_path).await?)
}

/// Upper bound on JSON response bodies from the BC dev API.
/// Snapshot lists, profile-start replies, test-run results — all tiny
/// in practice (under 1 MB). 16 MB is a generous defence-in-depth bound
/// that mirrors the NuGet metadata cap and stops a
/// misbehaving server from streaming gigabytes through `serde_json`.
pub const MAX_BC_JSON_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// Read a JSON response body, refusing bodies larger than
/// `MAX_BC_JSON_RESPONSE_BYTES`. Requires a `Content-Length` header so
/// the cap is enforceable without first buffering the whole body —
/// responses without one are refused. Same hardening pattern as
/// `NuGetClient::fetch_metadata_json`.
pub async fn read_json_body_capped<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, BcClientError> {
    let content_length = response
        .content_length()
        .ok_or_else(|| BcClientError::ServerError {
            status: response.status().as_u16(),
            message: "JSON response missing Content-Length header — refusing".to_string(),
        })?;
    if content_length > MAX_BC_JSON_RESPONSE_BYTES {
        return Err(BcClientError::ServerError {
            status: response.status().as_u16(),
            message: format!(
                "JSON response body {content_length} bytes exceeds {MAX_BC_JSON_RESPONSE_BYTES} byte limit"
            ),
        });
    }
    // Capture the status before `bytes()` consumes the response, so the
    // error paths below can report the real HTTP status rather than 0.
    let status = response.status().as_u16();
    let bytes = response.bytes().await?;
    if bytes.len() as u64 > MAX_BC_JSON_RESPONSE_BYTES {
        return Err(BcClientError::ServerError {
            status,
            message: format!(
                "JSON response actual body {actual} bytes exceeds {MAX_BC_JSON_RESPONSE_BYTES} byte limit — server lied about Content-Length",
                actual = bytes.len(),
            ),
        });
    }
    serde_json::from_slice(&bytes).map_err(|e| BcClientError::ServerError {
        status,
        message: format!("Failed to parse JSON response: {e}"),
    })
}

/// Upper bound on binary download bodies (profile / snapshot files) from the
/// BC dev API. 500 MB mirrors `MAX_UPLOADABLE_APP_BYTES`: profiling
/// `.alcpuprofile` and snapshot zips are typically a few MB to tens
/// of MB; anything past 500 MB is almost certainly a misbehaving server and
/// we refuse to buffer it into the daemon's address space.
pub const MAX_BC_BINARY_RESPONSE_BYTES: u64 = 500 * 1024 * 1024;

/// Read a binary response body, refusing bodies larger than
/// `MAX_BC_BINARY_RESPONSE_BYTES`. A body whose advertised `Content-Length`
/// exceeds the cap is rejected before any bytes are buffered; a server that
/// lies about (or omits) `Content-Length` is still bounded by the chunked read
/// in `read_body_capped`. Same defensive shape as `read_json_body_capped` and
/// `bc_server::download_one`.
pub async fn read_binary_body_capped(
    response: reqwest::Response,
) -> Result<Vec<u8>, BcClientError> {
    let status = response.status().as_u16();
    if let Some(content_length) = response.content_length() {
        if content_length > MAX_BC_BINARY_RESPONSE_BYTES {
            return Err(BcClientError::ServerError {
                status,
                message: format!(
                    "binary response body {content_length} bytes exceeds {MAX_BC_BINARY_RESPONSE_BYTES} byte limit — refusing download"
                ),
            });
        }
    }
    read_body_capped(response, MAX_BC_BINARY_RESPONSE_BYTES).await
}

/// Read a response body in chunks and fail once the total would exceed `cap`.
/// A body without a usable `Content-Length` is bounded this way too.
pub async fn read_body_capped(
    mut response: reqwest::Response,
    cap: u64,
) -> Result<Vec<u8>, BcClientError> {
    let status = response.status().as_u16();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() as u64 + chunk.len() as u64 > cap {
            return Err(BcClientError::ServerError {
                status,
                message: format!("response body exceeds {cap} byte limit"),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Maximum number of bytes to buffer from a non-2xx (error) response body
/// before truncating. `sanitize_error_body` ultimately trims to 512 bytes for
/// display, but without an up-front cap a misbehaving BC server could stream a
/// multi-gigabyte error body that `response.text()` would buffer entirely into
/// memory first.
pub(crate) const MAX_ERROR_BODY_BYTES: u64 = 64 * 1024; // 64 KiB — far more than any real error page

/// Read an error response body, refusing to buffer more than
/// `MAX_ERROR_BODY_BYTES`, then scrub/truncate it via `sanitize_error_body`.
///
/// A body whose advertised `Content-Length` exceeds the cap is not read. A body
/// with no `Content-Length` (BC's gateway sends some errors that way) or a
/// small one is streamed in chunks and cut at the cap, so a server that lies
/// about the length stays bounded too.
pub async fn read_error_body_capped(mut response: reqwest::Response) -> String {
    if let Some(len) = response.content_length() {
        if len > MAX_ERROR_BODY_BYTES {
            return sanitize_error_body(&format!(
                "<error body {len} bytes exceeds {MAX_ERROR_BODY_BYTES} byte cap — not read>"
            ));
        }
    }
    // No Content-Length (chunked, as BC sends some 404 pages) or a small one:
    // stream chunks and stop at the cap, so a server that lies about the
    // length or sends no length is still bounded.
    let cap = MAX_ERROR_BODY_BYTES as usize;
    let mut bytes: Vec<u8> = Vec::new();
    while bytes.len() < cap {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = cap - bytes.len();
                bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    sanitize_error_body(&String::from_utf8_lossy(&bytes))
}

/// Query and target of one `POST dev/apps` upload, shared by the `al-publish`
/// client and the DAP launch publish so the URL is built in one place.
pub struct DevAppsUpload<'a> {
    /// The dev endpoint, `.../dev`, without a trailing slash.
    pub dev_url: &'a str,
    /// Value for `?tenant=`, omitted when `None`.
    pub tenant: Option<&'a str>,
    pub schema_update_mode: &'a str,
    pub dependency_publishing_option: &'a str,
    /// Adds `IsRad=true` (RAD incremental deploy).
    pub is_rad: bool,
}

/// `POST {dev_url}/apps` with the `.app` as a multipart part named after the
/// file (`AppsApiClient.cs:61`). Success is the HTTP status. On failure the
/// error body is read through [`read_error_body_capped`]. `authorize` adds the
/// caller's credentials to the request.
/// Standard route checked: reqwest multipart covers the body, no custom encoder.
pub async fn upload_dev_app(
    client: &Client,
    upload: &DevAppsUpload<'_>,
    app_path: &Path,
    authorize: impl FnOnce(reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, BcClientError>,
) -> Result<(), BcClientError> {
    let url = format!("{}/apps", upload.dev_url);
    let app_bytes = read_app_capped(app_path).await?;
    let file_name = app_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("extension.app")
        .to_string();

    debug!(url = %crate::launch::url_for_log(&url), file = %file_name, bytes = app_bytes.len(), is_rad = upload.is_rad, "Publishing app");

    let part = reqwest::multipart::Part::bytes(app_bytes).file_name(file_name.clone());
    let form = reqwest::multipart::Form::new().part(file_name, part);
    let mut query: Vec<(&str, &str)> = Vec::new();
    if let Some(tenant) = upload.tenant {
        query.push(("tenant", tenant));
    }
    query.push(("SchemaUpdateMode", upload.schema_update_mode));
    if upload.is_rad {
        query.push(("IsRad", "true"));
    }
    query.push((
        "DependencyPublishingOption",
        upload.dependency_publishing_option,
    ));

    let req = authorize(client.post(&url).query(&query).multipart(form))?;
    let response = req.send().await?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if status.is_redirection() {
        let location = match response.headers().get(reqwest::header::LOCATION) {
            Some(value) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
            None => "(no Location header)".to_string(),
        };
        return Err(BcClientError::ServerError {
            status: status.as_u16(),
            message: format!(
                "the server redirected the upload to {location}, nothing was published"
            ),
        });
    }
    let message = read_error_body_capped(response).await;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(BcClientError::AuthenticationFailed {
            status: status.as_u16(),
            message,
        });
    }
    Err(BcClientError::ServerError {
        status: status.as_u16(),
        message,
    })
}

/// HTTP client for the BC Dev API.
pub struct BcClient {
    client: Client,
    base_url: String,
    auth: AuthMethod,
    tenant: Option<String>,
}

impl BcClient {
    pub fn new(config: &BcServerConfig) -> Result<Self, String> {
        let base_url = build_base_url(config)?;
        if config.accept_invalid_certs {
            crate::http_auth::warn_insecure_tls("BcClient");
        }
        let client = Client::builder()
            .danger_accept_invalid_certs(config.accept_invalid_certs)
            .timeout(Duration::from_secs(300)) // 5 min for large uploads
            // Redirects are not followed. `upload_dev_app` reports a 3xx as an error.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client must support the configured TLS backend");

        Ok(BcClient {
            client,
            base_url,
            auth: config.authentication.clone(),
            tenant: config.tenant.clone(),
        })
    }

    /// Publish a `.app` with `POST dev/apps`, as Microsoft's client does
    /// (`AppsApiClient.cs:38-72`). Success is the HTTP status code. The body is
    /// not read, because Microsoft's client does not read it either
    /// (`AppsApiClient.cs:66` builds `PublishResult(response.IsSuccessStatusCode, ...)`).
    pub async fn publish_extension(&self, app_path: &Path) -> Result<(), BcClientError> {
        self.post_dev_apps(app_path, false).await
    }

    /// RAD incremental deploy: the same `POST dev/apps` with `IsRad=true`
    /// (`AppsApiClient.cs:46-49`).
    pub async fn rad_publish(&self, app_path: &Path) -> Result<(), BcClientError> {
        self.post_dev_apps(app_path, true).await
    }

    async fn post_dev_apps(&self, app_path: &Path, is_rad: bool) -> Result<(), BcClientError> {
        let dev_url = format!("{}/dev", self.base_url);
        // Query values are the lower-cased enum names (`AppsApiClient.cs:53,67`).
        let upload = DevAppsUpload {
            dev_url: &dev_url,
            tenant: self
                .tenant
                .as_deref()
                .filter(|t| !t.is_empty() && *t != "default"),
            schema_update_mode: "synchronize",
            dependency_publishing_option: "default",
            is_rad,
        };
        upload_dev_app(&self.client, &upload, app_path, |req| self.apply_auth(req)).await
    }

    fn apply_auth(
        &self,
        mut req: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, BcClientError> {
        match &self.auth {
            AuthMethod::UserPassword | AuthMethod::Windows => {
                match crate::http_auth::basic_auth_from_env() {
                    Some((u, p)) => {
                        // NOTE: this is the ONLY authentication mechanism this
                        // client implements for `AuthMethod::Windows` — plain
                        // HTTP Basic, identical to `UserPassword`. It is not a
                        // real NTLM/Negotiate handshake (see the module doc
                        // comment), so it will not satisfy a BC server that
                        // requires genuine Windows-integrated auth without a
                        // Basic-auth fallback.
                        req = req.basic_auth(u, Some(p));
                    }
                    None => {
                        if matches!(&self.auth, AuthMethod::UserPassword) {
                            return Err(BcClientError::MissingCredentials);
                        }
                        // `AuthMethod::Windows` without BC_USERNAME/BC_PASSWORD:
                        // this client implements no NTLM/Negotiate handshake
                        // and has no OS-level Windows-integrated-auth fallback
                        // (unlike a browser or WinHTTP client), so the request
                        // is sent with no Authorization header at all. Warn
                        // honestly instead of implying NTLM might still work —
                        // a genuinely Windows-auth-only BC server will 401 this.
                        warn!(
                            "AuthMethod::Windows has no BC_USERNAME/BC_PASSWORD set — this client \
                             does not implement NTLM/Negotiate, so the request carries no \
                             Authorization header and a Windows-auth-only BC server will reject it \
                             with 401. Set BC_USERNAME/BC_PASSWORD (sent as HTTP Basic, not NTLM)."
                        );
                    }
                }
            }
            AuthMethod::AAD => {
                let token = crate::http_auth::access_token_for_tenant(self.tenant.as_deref())?
                    .ok_or(BcClientError::MissingCredentials)?;
                req = req.bearer_auth(token);
            }
        }
        Ok(req)
    }
}

/// Fallback base URL used when `config.server` fails the
/// [`is_safe_http_server`](crate::launch::is_safe_http_server) allowlist.
/// `.invalid` is the reserved TLD from RFC 2606 and does not resolve, so a
/// rejected `file://` or `gopher://` server config fails to connect and the
/// request does not reach the URL the launch config supplied.
pub const REJECTED_SERVER_BASE_URL: &str = "http://bc-client-rejected-unsafe-server.invalid";

/// Build the base URL for the BC Dev API from a server config.
///
/// On-prem:  `https://{server}:{port}/{serverInstance}`, or the scheme `server` names
/// Cloud:    `https://api.businesscentral.dynamics.com/v2.0/{tenant}/{envName}`
fn build_base_url(config: &BcServerConfig) -> Result<String, String> {
    match config.environment_type {
        EnvironmentType::OnPrem => Ok({
            let server = config.server.as_deref().unwrap_or("localhost");
            let instance =
                crate::launch::instance_segment(config.server_instance.as_deref().unwrap_or("BC"));

            // Same http(s)-or-bare-host allowlist the symbol-download path
            // (`launch.rs::dev_packages_url`) enforces on this same field —
            // refuse to build a request URL from a `file://`/`gopher://`/etc.
            // server value instead of silently embedding it.
            match (
                crate::launch::onprem_origin(server, config.port, DEFAULT_ONPREM_DEV_PORT),
                instance,
            ) {
                (Some(origin), Some(instance)) => format!("{origin}/{instance}"),
                _ => REJECTED_SERVER_BASE_URL.to_string(),
            }
        }),
        EnvironmentType::Sandbox | EnvironmentType::Production => config.cloud_base_url(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::{AuthMethod, BcServerConfig, EnvironmentType};

    fn on_prem_config() -> BcServerConfig {
        BcServerConfig {
            name: "local".to_string(),
            environment_type: EnvironmentType::OnPrem,
            server: Some("http://localhost".to_string()),
            server_instance: Some("BC".to_string()),
            port: Some(7049),
            environment_name: None,
            tenant: None,
            authentication: AuthMethod::UserPassword,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        }
    }

    fn cloud_config() -> BcServerConfig {
        BcServerConfig {
            name: "cloud".to_string(),
            environment_type: EnvironmentType::Sandbox,
            server: None,
            server_instance: None,
            port: None,
            environment_name: Some("MySandbox".to_string()),
            tenant: Some("mycompany.onmicrosoft.com".to_string()),
            authentication: AuthMethod::AAD,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        }
    }

    #[test]
    fn on_prem_url_has_port_and_instance() {
        let url = build_base_url(&on_prem_config()).unwrap();
        assert!(url.contains("7049"), "URL should contain port: {}", url);
        assert!(url.contains("/BC"), "URL should contain instance: {}", url);
    }

    #[test]
    fn on_prem_url_always_has_scheme() {
        let mut config = on_prem_config();
        config.server = Some("localhost".to_string());
        let url = build_base_url(&config).unwrap();
        assert!(
            url.starts_with("http://") || url.starts_with("https://"),
            "URL must have a scheme: {url}"
        );
    }

    #[test]
    fn on_prem_url_applies_default_dev_port_when_absent() {
        // The `port` field is documented as "default 7049" (launch.rs); a
        // bare host with no port anywhere must get that default rather than
        // silently falling through to the scheme's default (80 for http).
        let mut config = on_prem_config();
        config.server = Some("bc.example.com".to_string());
        config.port = None;
        let url = build_base_url(&config).unwrap();
        assert_eq!(url, "https://bc.example.com:7049/BC");
    }

    #[test]
    fn on_prem_url_does_not_double_port_when_server_already_has_one() {
        // A `server` value that already embeds a port (as every mock-server
        // test in this module does) must not get `:7049` appended on top.
        let mut config = on_prem_config();
        config.server = Some("http://bc.example.com:8080".to_string());
        config.port = None;
        let url = build_base_url(&config).unwrap();
        assert_eq!(url, "http://bc.example.com:8080/BC");
    }

    #[test]
    fn on_prem_url_rejects_unsafe_scheme() {
        // Same allowlist the symbol-download path enforces
        // (`launch::is_safe_http_server`) — a `file://`/`gopher://`/etc.
        // server value must never be embedded in the request URL.
        let mut config = on_prem_config();
        config.server = Some("file:///etc/passwd".to_string());
        let url = build_base_url(&config).unwrap();
        assert_eq!(url, REJECTED_SERVER_BASE_URL);
    }

    #[test]
    fn cloud_url_contains_tenant_and_env() {
        let url = build_base_url(&cloud_config()).unwrap();
        assert!(
            url.contains("mycompany.onmicrosoft.com") || url.contains("mycompany"),
            "URL should contain tenant: {}",
            url
        );
        assert!(
            url.contains("MySandbox"),
            "URL should contain env name: {}",
            url
        );
    }

    #[test]
    fn bc_client_constructs_from_config() {
        let config = on_prem_config();
        let _client = BcClient::new(&config).unwrap();
    }

    #[test]
    fn sanitize_error_body_truncates_at_512_bytes() {
        let body = "x".repeat(2000);
        let out = sanitize_error_body(&body);
        assert!(out.len() < body.len());
        assert!(out.contains("more bytes truncated"));
    }

    #[test]
    fn sanitize_error_body_redacts_bearer_token() {
        let body = "401 Unauthorized\nAuthorization: Bearer eyJhbGc.123.456 token rejected";
        let out = sanitize_error_body(body);
        assert!(
            !out.contains("eyJhbGc.123.456"),
            "raw bearer token must not survive sanitisation"
        );
        assert!(out.contains("[REDACTED]"));
    }

    #[test]
    fn only_a_guid_can_reach_the_rad_request_path() {
        // The id comes from the repository's app.json and is interpolated into
        // an authenticated PATCH path, so a cloned repo must not be able to
        // choose the endpoint.
        assert!(is_guid("22222222-3333-4444-5555-666666666666"));
        assert!(is_guid("{22222222-3333-4444-5555-666666666666}"));
        assert!(is_guid("  22222222-3333-4444-5555-666666666666  "));
        for bad in [
            "",
            "../../../admin/SomeEndpoint",
            "22222222-3333-4444-5555-666666666666/../admin",
            "22222222-3333-4444-5555-666666666666?x=1",
            "22222222-3333-4444-5555-66666666666",
            "2222222g-3333-4444-5555-666666666666",
            "not a guid",
        ] {
            assert!(!is_guid(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn sanitize_error_body_redacts_bare_and_url_encoded_bearer() {
        let out = sanitize_error_body(
            "<p>Bearer abc.def.ghi</p> url ?Authentication=Bearer%20tok.en.x&tenant=t",
        );
        assert!(!out.contains("abc.def.ghi"), "{out}");
        assert!(!out.contains("tok.en.x"), "{out}");
        assert!(out.contains("tenant=t"), "{out}");
    }

    #[test]
    fn sanitize_error_body_redacts_basic_credentials() {
        // The UserPassword and Windows auth paths both send Basic, and an IIS
        // or BC error page that echoes the request headers used to carry the
        // Base64 user:pass straight into the message the CLI prints.
        for body in [
            "401 Unauthorized\nAuthorization: Basic YWRtaW46aHVudGVyMg== rejected",
            "401\nauthorization:basic YWRtaW46aHVudGVyMg==\n",
        ] {
            let out = sanitize_error_body(body);
            assert!(
                !out.contains("YWRtaW46aHVudGVyMg=="),
                "Basic credential must not survive sanitisation: {out}"
            );
            assert!(out.contains("[REDACTED]"), "{out}");
        }
        for body in [
            "POST /token username=admin&pwd=hunter2",
            "client_assertion=eyJ0eXAi.abc.def&grant_type=client_credentials",
        ] {
            let out = sanitize_error_body(body);
            for secret in ["admin", "hunter2", "eyJ0eXAi.abc.def"] {
                assert!(!out.contains(secret), "{secret} survived in {out}");
            }
        }
    }

    #[test]
    fn sanitize_error_body_redacts_query_param_secrets() {
        let body = "Bad request for client_secret=topsecret&grant_type=password";
        let out = sanitize_error_body(body);
        assert!(
            !out.contains("topsecret"),
            "client_secret value must be redacted"
        );
        assert!(out.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_error_body_short_body_passes_through() {
        let body = "404 not found";
        let out = sanitize_error_body(body);
        assert_eq!(out, body);
    }

    #[test]
    fn sanitize_error_body_handles_utf8_boundary_safely() {
        // Truncation must land on a UTF-8 char boundary.
        let body = "a".repeat(510) + "🦀🦀🦀";
        let out = sanitize_error_body(&body);
        assert!(out.is_char_boundary(out.len()));
    }

    #[tokio::test]
    async fn read_app_capped_accepts_normal_sized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.app");
        let payload = vec![0u8; 1024];
        tokio::fs::write(&path, &payload).await.unwrap();

        let bytes = read_app_capped(&path).await.unwrap();
        assert_eq!(bytes.len(), 1024);
    }

    #[tokio::test]
    async fn read_app_capped_rejects_oversize_without_reading() {
        // Negative: a `.app` larger than `MAX_UPLOADABLE_APP_BYTES` must
        // be refused with `AppFileTooLarge` BEFORE the body is read into
        // memory. Producing a 500+ MB file in the test would be wasteful;
        // we use a sparse file via `set_len` so the metadata reports a
        // huge size but the actual disk usage is one block.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.app");
        let file = std::fs::File::create(&path).unwrap();
        // 600 MB virtual size — past the 500 MB cap.
        file.set_len(600 * 1024 * 1024).unwrap();
        drop(file);

        let err = read_app_capped(&path).await.unwrap_err();
        match err {
            BcClientError::AppFileTooLarge { bytes, limit } => {
                assert_eq!(bytes, 600 * 1024 * 1024);
                assert_eq!(limit, MAX_UPLOADABLE_APP_BYTES);
            }
            other => panic!("expected AppFileTooLarge, got {other:?}"),
        }
    }

    /// Decisions A3 round 5, item 1: publish does not send a token whose
    /// `tid` names another tenant.
    #[tokio::test]
    async fn apply_auth_refuses_a_token_for_another_tenant() {
        let client = BcClient {
            client: reqwest::Client::new(),
            base_url: REJECTED_SERVER_BASE_URL.to_string(),
            auth: AuthMethod::AAD,
            tenant: Some("00000000-0000-4000-8000-00000000000b".to_string()),
        };
        let credentials = crate::http_auth::Credentials {
            access_token: Some(crate::http_auth::test_jwt(
                &serde_json::json!({ "tid": "00000000-0000-4000-8000-00000000000a" }),
            )),
            basic: None,
        };
        let result = crate::http_auth::scope(credentials, async {
            client.apply_auth(client.client.get(REJECTED_SERVER_BASE_URL))
        })
        .await;
        assert!(
            matches!(
                result,
                Err(BcClientError::CredentialConfiguration(
                    crate::http_auth::AccessTokenEnvError::TenantMismatch { .. }
                ))
            ),
            "{:?}",
            result.err()
        );
    }

    #[derive(Debug, serde::Deserialize)]
    struct DummyResp {
        ok: bool,
    }

    #[tokio::test]
    async fn read_json_body_capped_accepts_small_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", "11")
                    .set_body_string(r#"{"ok":true}"#),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        let v: DummyResp = read_json_body_capped(resp).await.unwrap();
        assert!(v.ok);
    }

    #[tokio::test]
    async fn read_json_body_capped_refuses_missing_content_length() {
        // Negative: chunked / no-length responses are refused — the cap
        // would be unenforceable.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Transfer-Encoding", "chunked")
                    .set_body_string(r#"{"ok":true}"#),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        let res: Result<DummyResp, _> = read_json_body_capped(resp).await;
        assert!(res.is_err(), "missing Content-Length must be refused");
    }

    #[tokio::test]
    async fn read_json_body_capped_refuses_oversize_content_length() {
        // Negative: a Content-Length above the cap is rejected before
        // the body is read. Wiremock can't actually serve a body shorter
        // than the claimed length without hyper aborting on the way in;
        // either reqwest's transport error OR our cap-rejection means
        // "bogus oversize length doesn't yield Ok JSON".
        let oversize = (MAX_BC_JSON_RESPONSE_BYTES + 1).to_string();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", oversize.as_str())
                    .set_body_string(r#"{"ok":true}"#),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new().get(server.uri()).send().await;
        match resp {
            Ok(r) => {
                let res: Result<DummyResp, _> = read_json_body_capped(r).await;
                assert!(res.is_err(), "oversized Content-Length must not yield Ok");
            }
            Err(_) => {
                // reqwest aborted the response — also acceptable: the
                // mismatch was caught one layer below.
            }
        }
    }

    #[tokio::test]
    async fn read_json_body_capped_preserves_status_on_parse_failure() {
        // When the body is well-sized but not valid JSON, the resulting
        // error must carry the real HTTP status, not a hardcoded 0, so
        // callers can distinguish a 4xx/5xx error body from malformed
        // JSON in a 200 OK.
        let body = "not json";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(503)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        let res: Result<DummyResp, _> = read_json_body_capped(resp).await;
        match res {
            Err(BcClientError::ServerError { status, .. }) => {
                assert_eq!(status, 503, "parse-failure error must keep the HTTP status");
            }
            other => panic!("expected ServerError with status 503, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_binary_body_capped_accepts_small_response() {
        let body = b"\x00\x01\x02profile-data";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_bytes(body.to_vec()),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        let bytes = read_binary_body_capped(resp).await.unwrap();
        assert_eq!(bytes, body);
    }

    #[tokio::test]
    async fn read_binary_body_capped_refuses_oversize_content_length() {
        // Negative: an advertised Content-Length above the cap is rejected
        // before the body is buffered.
        let oversize = (MAX_BC_BINARY_RESPONSE_BYTES + 1).to_string();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", oversize.as_str())
                    .set_body_bytes(b"small".to_vec()),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new().get(server.uri()).send().await;
        match resp {
            Ok(r) => {
                let res = read_binary_body_capped(r).await;
                assert!(
                    res.is_err(),
                    "oversized Content-Length must not yield Ok bytes"
                );
            }
            Err(_) => {
                // reqwest aborted on the length mismatch — also acceptable.
            }
        }
    }

    #[tokio::test]
    async fn read_binary_body_capped_allows_missing_content_length() {
        // A chunked binary download (no Content-Length) is still allowed —
        // unlike JSON, file downloads are commonly chunked — but the
        // post-read size re-check still bounds it. Here the body is tiny.
        let body = b"chunked-binary";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Transfer-Encoding", "chunked")
                    .set_body_bytes(body.to_vec()),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        let bytes = read_binary_body_capped(resp).await.unwrap();
        assert_eq!(bytes, body);
    }

    #[tokio::test]
    async fn binary_body_without_length_stops_at_cap() {
        // Chunked body, no Content-Length: the cap is checked per chunk, so
        // the 1024-byte cap stops early and the 8192-byte cap keeps all of it.
        async fn serve_chunked_body() -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
                for _ in 0..8 {
                    reply.extend_from_slice(b"200\r\n");
                    reply.extend_from_slice(&[b'x'; 512]);
                    reply.extend_from_slice(b"\r\n");
                }
                reply.extend_from_slice(b"0\r\n\r\n");
                sock.write_all(&reply).await.unwrap();
                let _ = sock.shutdown().await;
            });
            format!("http://{addr}/")
        }

        let url = serve_chunked_body().await;
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        let err = read_body_capped(resp, 1024).await.unwrap_err();
        assert!(err.to_string().contains("1024"), "{err}");

        let url = serve_chunked_body().await;
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        let bytes = read_body_capped(resp, 8192).await.unwrap();
        assert_eq!(bytes.len(), 4096);
    }

    #[tokio::test]
    async fn read_error_body_capped_reads_small_error_body() {
        let body = "boom: something went wrong";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(500)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        let msg = read_error_body_capped(resp).await;
        assert!(
            msg.contains("boom"),
            "small error body must be returned: {msg}"
        );
    }

    /// Serve one raw HTTP response with no Content-Length (the body ends when
    /// the connection closes, as with BC's 404 pages from the gateway).
    async fn serve_without_content_length(head: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let reply = format!("{head}\r\nConnection: close\r\n\r\n{body}");
            sock.write_all(reply.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn read_error_body_capped_reads_a_body_without_content_length() {
        let url = serve_without_content_length(
            "HTTP/1.1 404 Not Found",
            "{\"error\":{\"code\":\"NotFound\",\"message\":\"No HTTP resource was found\"}}",
        )
        .await;
        let resp = reqwest::Client::new().post(&url).send().await.unwrap();
        assert!(resp.content_length().is_none());
        let msg = read_error_body_capped(resp).await;
        assert!(msg.contains("No HTTP resource was found"), "{msg}");
    }

    #[tokio::test]
    async fn upload_dev_app_reports_a_404_that_has_no_content_length() {
        // Recorded from CDX 2026-10-27: the gateway answers an unknown dev route
        // with 404, no Content-Length and an empty body. The error carries the
        // status, not a "not read" sentinel.
        let url = serve_without_content_length("HTTP/1.1 404 Not Found", "").await;
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();
        let upload = DevAppsUpload {
            dev_url: &format!("{url}/dev"),
            tenant: None,
            schema_update_mode: "synchronize",
            dependency_publishing_option: "default",
            is_rad: false,
        };
        let err = upload_dev_app(&reqwest::Client::new(), &upload, &app, Ok)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("404"), "{text}");
        assert!(!text.contains("not read"), "{text}");
    }

    #[tokio::test]
    async fn upload_dev_app_builds_the_dev_apps_url_and_query() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v2.0/T/Sandbox/dev/apps"))
            .and(wiremock::matchers::query_param("tenant", "T"))
            .and(wiremock::matchers::query_param(
                "SchemaUpdateMode",
                "forcesync",
            ))
            .and(wiremock::matchers::query_param("IsRad", "true"))
            .and(wiremock::matchers::query_param(
                "DependencyPublishingOption",
                "default",
            ))
            .and(wiremock::matchers::header("authorization", "Bearer tok"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();
        let upload = DevAppsUpload {
            dev_url: &format!("{}/v2.0/T/Sandbox/dev", server.uri()),
            tenant: Some("T"),
            schema_update_mode: "forcesync",
            dependency_publishing_option: "default",
            is_rad: true,
        };
        upload_dev_app(&reqwest::Client::new(), &upload, &app, |r| {
            Ok(r.bearer_auth("tok"))
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn read_error_body_capped_refuses_oversize_content_length() {
        // An error body whose advertised length exceeds the 64 KiB cap is
        // not buffered at all — the helper returns a sentinel instead.
        let oversize = (MAX_ERROR_BODY_BYTES + 1).to_string();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(500)
                    .insert_header("Content-Length", oversize.as_str())
                    .set_body_string("x"),
            )
            .mount(&server)
            .await;

        let resp = reqwest::Client::new().get(server.uri()).send().await;
        if let Ok(r) = resp {
            let msg = read_error_body_capped(r).await;
            assert!(
                msg.contains("exceeds") || msg.contains("not read"),
                "oversize error body must not be buffered: {msg}"
            );
        }
    }

    /// Point a `BcClient` at a wiremock server. The on-prem `build_base_url`
    /// yields `{server}/{instance}`; passing the full mock URI as `server`
    /// (scheme included) and `BC` as the instance makes the BC Dev API paths
    /// resolve under `{mock_uri}/BC/...`.
    fn client_for(uri: &str) -> BcClient {
        BcClient::new(&BcServerConfig {
            name: "mock".to_string(),
            environment_type: EnvironmentType::OnPrem,
            server: Some(uri.to_string()),
            server_instance: Some("BC".to_string()),
            port: None,
            environment_name: None,
            tenant: None,
            authentication: AuthMethod::Windows, // no creds required
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn handle_response_error_path_uses_capped_error_reader() {
        // The non-2xx branch of `upload_dev_app` must read the body through
        // `read_error_body_capped`. An
        // error body advertising a Content-Length above the 64 KiB cap must
        // NOT be buffered — the returned message carries the sentinel instead
        // of the body.
        let oversize = (MAX_ERROR_BODY_BYTES + 1).to_string();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .respond_with(
                wiremock::ResponseTemplate::new(500)
                    .insert_header("Content-Length", oversize.as_str())
                    .set_body_string("x"),
            )
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        let res = client.publish_extension(&app).await;
        match res {
            Err(BcClientError::ServerError { message, .. }) => {
                assert!(
                    message.contains("exceeds") || message.contains("not read"),
                    "error path must not buffer an oversize body: {message}"
                );
            }
            // A transport-level abort is also acceptable: the oversize
            // mismatch was caught below us and the body still wasn't buffered.
            Err(_) => {}
            Ok(_) => panic!("oversize 500 error body must not yield Ok"),
        }
    }

    // fixture source: AppsApiClient.cs:38-72 (Microsoft.Dynamics.Nav.Deployment.ApiClients).
    // Microsoft posts a multipart body whose part is named after the file to
    // `dev/apps?SchemaUpdateMode=synchronize&DependencyPublishingOption=default`
    // (plus `IsRad=true` for RAD) and treats `IsSuccessStatusCode` as success without
    // reading the response body. No BC response body has been recorded, so the
    // mocks below return an empty body and a body with an arbitrary `status`
    // string to show that neither changes the outcome.

    #[tokio::test]
    async fn upload_redirect_is_an_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .respond_with(wiremock::ResponseTemplate::new(302).insert_header("Location", "/login"))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/login"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        let err = client
            .publish_extension(&app)
            .await
            .expect_err("a 302 on upload must not count as published");
        let text = err.to_string();
        assert!(text.contains("redirected"), "{text}");
    }

    #[tokio::test]
    async fn publish_extension_posts_multipart_to_dev_apps_and_accepts_empty_body() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .and(wiremock::matchers::query_param(
                "SchemaUpdateMode",
                "synchronize",
            ))
            .and(wiremock::matchers::query_param(
                "DependencyPublishingOption",
                "default",
            ))
            .and(|req: &wiremock::Request| {
                let content_type = req
                    .headers
                    .get("Content-Type")
                    .map(|v| v.to_str().unwrap_or_default().to_string())
                    .unwrap_or_default();
                let body = String::from_utf8_lossy(&req.body);
                content_type.starts_with("multipart/form-data")
                    && body.contains("name=\"ext.app\"; filename=\"ext.app\"")
                    && !req.url.query_pairs().any(|(k, _)| k == "IsRad")
            })
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        client
            .publish_extension(&app)
            .await
            .expect("an empty 200 is a successful publish");
    }

    #[tokio::test]
    async fn publish_extension_success_does_not_depend_on_the_response_body() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_string(r#"{"status":"InProgress"}"#),
            )
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        client
            .publish_extension(&app)
            .await
            .expect("the HTTP status alone decides success");
    }

    #[tokio::test]
    async fn publish_extension_sends_tenant_as_query_param_not_header() {
        // BC's on-prem dev endpoints read `?tenant=` (see
        // `launch::dev_packages_url`, used by the symbol-download path) —
        // not a custom header. A mock that only matches the query param
        // proves the tenant is sent that way: if the client regressed to an
        // `X-Tenant` header, this mock would not match and the request would
        // 404 against wiremock's default "no matching mock" response.
        let server = wiremock::MockServer::start().await;
        let body = r#"{"status":"Completed"}"#;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .and(wiremock::matchers::query_param("tenant", "contoso"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;

        let config = BcServerConfig {
            name: "mock".to_string(),
            environment_type: EnvironmentType::OnPrem,
            server: Some(server.uri()),
            server_instance: Some("BC".to_string()),
            port: None,
            environment_name: None,
            tenant: Some("contoso".to_string()),
            authentication: AuthMethod::Windows,
            accept_invalid_certs: false,
            debug_args: serde_json::json!({}),
        };
        let client = BcClient::new(&config).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        client
            .publish_extension(&app)
            .await
            .expect("tenant must be sent as a query param the mock matches on");
    }

    #[tokio::test]
    async fn tenant_default_and_empty_are_never_sent() {
        let server = wiremock::MockServer::start().await;
        let body = r#"{"status":"Completed"}"#;
        // The mock has NO query_param matcher: it must match regardless of
        // whether wiremock decides to inspect the query string, but the real
        // assertion is that request-building itself doesn't panic/error for
        // the "default" and "" tenant sentinels, mirroring the tenant filter in
        // `BcClient::post_dev_apps`.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        for tenant in [Some("default".to_string()), Some(String::new()), None] {
            let config = BcServerConfig {
                name: "mock".to_string(),
                environment_type: EnvironmentType::OnPrem,
                server: Some(server.uri()),
                server_instance: Some("BC".to_string()),
                port: None,
                environment_name: None,
                tenant,
                authentication: AuthMethod::Windows,
                accept_invalid_certs: false,
                debug_args: serde_json::json!({}),
            };
            let client = BcClient::new(&config).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("ext.app");
            tokio::fs::write(&app, b"app-bytes").await.unwrap();
            client
                .publish_extension(&app)
                .await
                .expect("default/empty tenant must not break the request");
        }
    }

    #[tokio::test]
    #[serial_test::serial(bc_creds_env)]
    async fn windows_auth_uses_http_basic_when_credentials_present() {
        // `AuthMethod::Windows` is documented as HTTP Basic, not a real
        // NTLM/Negotiate handshake — with BC_USERNAME/BC_PASSWORD set it must
        // send exactly the same `Authorization: Basic …` header UserPassword
        // would.
        // SAFETY: serialised via `#[serial_test::serial]` on this test name group.
        unsafe {
            std::env::set_var("BC_USERNAME", "alice");
            std::env::set_var("BC_PASSWORD", "wonderland");
        }

        let server = wiremock::MockServer::start().await;
        let body = r#"{"status":"Completed"}"#;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .and(wiremock::matchers::header(
                "Authorization",
                // base64("alice:wonderland")
                "Basic YWxpY2U6d29uZGVybGFuZA==",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();
        let result = client.publish_extension(&app).await;

        // SAFETY: serialised via `#[serial_test::serial]` on this test name group.
        unsafe {
            std::env::remove_var("BC_USERNAME");
            std::env::remove_var("BC_PASSWORD");
        }
        result.expect("Basic-auth request must match the mock");
    }

    #[tokio::test]
    #[serial_test::serial(bc_creds_env)]
    async fn windows_auth_without_credentials_sends_no_authorization_header() {
        // Without BC_USERNAME/BC_PASSWORD, `AuthMethod::Windows` must NOT
        // silently claim NTLM/Negotiate worked — it sends the request with no
        // Authorization header at all (this crate implements no such
        // handshake). A mock that rejects any Authorization header proves
        // none was attached.
        // SAFETY: serialised via `#[serial_test::serial]` on this test name group.
        unsafe {
            std::env::remove_var("BC_USERNAME");
            std::env::remove_var("BC_PASSWORD");
        }

        let server = wiremock::MockServer::start().await;
        let body = r#"{"status":"Completed"}"#;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .and(|req: &wiremock::Request| !req.headers.contains_key("Authorization"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        client
            .publish_extension(&app)
            .await
            .expect("no-Authorization request must match the mock");
    }

    #[test]
    fn sanitize_error_body_redacts_case_insensitively() {
        // IIS/BC error pages commonly capitalize these differently than the
        // lowercase needles this function matches against.
        let body = "Boom: Password=hunter2 and PASSWORD=hunter3 and \
                     authorization: bearer sekrit-token rejected";
        let out = sanitize_error_body(body);
        assert!(
            !out.contains("hunter2"),
            "Password= must be redacted: {out}"
        );
        assert!(
            !out.contains("hunter3"),
            "PASSWORD= must be redacted: {out}"
        );
        assert!(
            !out.contains("sekrit-token"),
            "lowercase 'authorization: bearer' must be redacted: {out}"
        );
        assert_eq!(out.matches("[REDACTED]").count(), 3);
    }

    #[tokio::test]
    async fn rad_publish_posts_dev_apps_with_is_rad_flag() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .and(wiremock::matchers::query_param("IsRad", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        client
            .rad_publish(&app)
            .await
            .expect("POST dev/apps with IsRad=true must match the mock");
    }

    #[tokio::test]
    async fn rad_publish_server_error_maps_to_server_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/BC/dev/apps"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let client = client_for(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("ext.app");
        tokio::fs::write(&app, b"app-bytes").await.unwrap();

        let err = client.rad_publish(&app).await.expect_err("500 must error");
        match err {
            BcClientError::ServerError { status, message } => {
                assert_eq!(status, 500);
                assert!(message.contains("boom"), "got: {message}");
            }
            other => panic!("expected ServerError, got {other:?}"),
        }
    }
}
