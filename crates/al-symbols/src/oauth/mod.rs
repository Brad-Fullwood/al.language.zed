//! OAuth 2.0 authentication for Microsoft Entra ID (Azure AD).
//!
//! Primary flow: Authorization Code + PKCE with local redirect server.
//! Browser opens → user signs in → redirect to localhost → token acquired.
//!
//! Fallback: Device code flow for headless environments.
//!
//! Tokens are cached to disk with refresh token support.

mod al_cache;
mod cache;
mod encoding;
mod flows;
mod pkce;
mod redirect;
mod settings;
mod validation;

pub use cache::{cached_token_expiry_for, invalidate_cached_token, token_cache_path};
pub use flows::{
    acquire_token, acquire_token_blocking, acquire_token_with_mode, acquire_token_with_settings,
    SignInMode,
};
pub use settings::{AuthSettings, AL_CLIENT_ID};

use serde::{Deserialize, Serialize};
use std::io::Write;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Write one sign-in message (a device code prompt, mostly) to `out`.
pub fn announce_to(out: &mut impl Write, message: &str) {
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

/// Put a sign-in message on stderr so a user on a headless host sees the
/// device code while the flow waits. Servers speaking JSON-RPC on stdout keep
/// stdout clean. Callers that also have a client channel (LSP showMessage)
/// send the message there too.
pub fn announce(message: &str) {
    announce_to(&mut std::io::stderr().lock(), message);
}

#[derive(Debug, Error)]
pub enum OAuthError {
    /// The URL in the error has no user information, query or fragment.
    #[error("HTTP error: {0}")]
    Http(reqwest::Error),
    #[error("Sign-in timed out — user did not complete authentication")]
    Expired,
    #[error("Authorization denied by user")]
    Denied,
    #[error("OAuth error: {error} — {description}")]
    Protocol { error: String, description: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Caller-supplied input failed validation before any network I/O.
    #[error("{0}")]
    Other(String),
    /// [`SignInMode::CachedOnly`] found no cached sign-in to use.
    #[error("no cached Business Central sign-in and interactive sign-in is not allowed here")]
    SignInRequired,
    /// The browser sign-in could not open a web browser on this machine.
    #[error("no web browser could be opened on this machine ({0})")]
    NoBrowser(al_types::OpenUrlError),
}

impl From<reqwest::Error> for OAuthError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(al_bc::launch::reqwest_error_for_log(error))
    }
}

/// Note in the log that a sign-in message went to the user, without its
/// text. The message can hold a device code, a sign-in URL or the reason a
/// browser sign-in failed, and belongs on the interactive channel only.
pub fn log_sign_in_message(message: &str) {
    tracing::info!(
        bytes = message.len(),
        "a sign-in message was sent to the user"
    );
}

impl OAuthError {
    /// The error for a log line. `Protocol` gives only a known OAuth error
    /// code, and the length of any other, as its description can name the
    /// user and the server chooses the code. `Json` gives the parse error's
    /// kind and position, as serde's text can quote a token. `Http` has no
    /// user information or query in its URL from the start.
    pub fn log_text(&self) -> String {
        match self {
            Self::Protocol { error, .. } => match known_oauth_code(error) {
                Some(code) => format!("OAuth error: {code}"),
                None => format!("OAuth error: an unknown code of {} bytes", error.len()),
            },
            Self::Json(error) => json_error_position(error),
            Self::Other(_) | Self::Io(_) => reason_for_log(&self.to_string()),
            other => other.to_string(),
        }
    }
}

/// Most bytes of a free text reason in a log line.
const LOG_TEXT_MAX: usize = 600;

/// A free text reason for a log line. Each URL keeps only its scheme, host
/// and port, through `url_for_log`, and `sanitize_error_body` cuts the text
/// to its byte limit and blanks inline credentials. An `Other` reason can
/// quote a launch file endpoint or a tenant of any length, and an `Io` error
/// can carry a path or URL.
fn reason_for_log(text: &str) -> String {
    let stripped: Vec<String> = text
        .split(' ')
        .map(|word| match word.find("://") {
            Some(at) => {
                // The scheme starts after the last character that cannot be
                // part of one. That character can be more than one byte long.
                let start = word[..at]
                    .char_indices()
                    .rev()
                    .find(|&(_, c)| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
                    .map_or(0, |(i, c)| i + c.len_utf8());
                format!(
                    "{}{}",
                    &word[..start],
                    al_bc::launch::url_for_log(&word[start..])
                )
            }
            // A URL without a scheme, or a bare `?code=...`, can still carry
            // a signature or a code in its query or fragment.
            None => match word.find(['?', '#']) {
                Some(at) => word[..at].to_string(),
                None => word.to_string(),
            },
        })
        .collect();
    // Redaction writes a marker longer than a short value, so the text is
    // cut again after it.
    let mut out = al_bc::bc_client::sanitize_error_body(&stripped.join(" "));
    if out.len() > LOG_TEXT_MAX {
        let mut cut = LOG_TEXT_MAX;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    out
}

/// The error codes of RFC 6749, RFC 8628 and OpenID Connect, and `unknown`,
/// which this crate sets for an error body that does not parse.
fn known_oauth_code(code: &str) -> Option<&'static str> {
    [
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
        "access_denied",
        "unsupported_response_type",
        "server_error",
        "temporarily_unavailable",
        "authorization_pending",
        "slow_down",
        "expired_token",
        "bad_verification_code",
        "interaction_required",
        "login_required",
        "consent_required",
        "unknown",
    ]
    .into_iter()
    .find(|known| *known == code)
}

/// The kind and position of a JSON parse error, with no text of the input.
pub fn json_error_position(error: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
}

#[cfg(test)]
mod log_text_tests {
    use super::OAuthError;

    #[test]
    fn log_text_keeps_the_code_and_drops_the_description() {
        let error = OAuthError::Protocol {
            error: "invalid_grant".to_string(),
            description: "AADSTS50020: User account 'someone@example.com' is not in the tenant"
                .to_string(),
        };
        assert_eq!(error.log_text(), "OAuth error: invalid_grant");
        let unknown = OAuthError::Protocol {
            error: "user someone@example.com".to_string(),
            description: String::new(),
        };
        assert_eq!(
            unknown.log_text(),
            "OAuth error: an unknown code of 24 bytes"
        );
        let parse = serde_json::from_str::<u32>(r#""eyJ0eXAiOiJKV1QiSECRET""#).unwrap_err();
        let text = OAuthError::Json(parse).log_text();
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("line 1"), "{text}");
    }

    #[test]
    fn log_text_cuts_and_strips_a_long_or_url_bearing_reason() {
        let url = OAuthError::Other(
            "entraIdAuthentication.endpoint 'https://user:pw@login.example.com/tenant/path?sig=SECRET' is not allowed"
                .to_string(),
        );
        let text = url.log_text();
        for leak in ["SECRET", "pw@", "/tenant/path"] {
            assert!(!text.contains(leak), "{leak} reached the log: {text}");
        }
        assert!(text.contains("login.example.com"), "{text}");
        assert!(text.contains("is not allowed"), "{text}");

        let long = OAuthError::Other(format!("Invalid tenant '{}'", "t".repeat(5000)));
        let text = long.log_text();
        assert!(text.len() < 600, "{} bytes reached the log", text.len());
        assert!(text.starts_with("Invalid tenant"), "{text}");

        let io = OAuthError::Io(std::io::Error::other(format!(
            "open https://cache.example.com/x?sig=SECRET {}",
            "y".repeat(5000)
        )));
        let text = io.log_text();
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("cache.example.com"), "{text}");
        assert!(text.len() < 600, "{} bytes reached the log", text.len());
    }

    #[test]
    fn log_text_takes_a_non_ascii_character_before_the_scheme() {
        for reason in [
            "endpoint \u{201c}https://user:pw@login.example.com/x?sig=SECRET\u{201d}",
            "caf\u{e9}://host/path?code=SECRET",
        ] {
            let text = OAuthError::Other(reason.to_string()).log_text();
            assert!(!text.contains("SECRET"), "{text}");
            assert!(!text.contains("pw@"), "{text}");
        }
    }

    #[test]
    fn log_text_drops_the_query_of_a_url_without_a_scheme() {
        for reason in [
            "login.example.com/t?sig=SECRET failed",
            "redirect ?code=SECRET&state=x was refused",
        ] {
            let text = OAuthError::Other(reason.to_string()).log_text();
            assert!(!text.contains("SECRET"), "{text}");
        }
        // Each empty value grows to the redaction marker.
        let text = OAuthError::Other("pwd= ".repeat(120)).log_text();
        assert!(text.len() <= super::LOG_TEXT_MAX, "{} bytes", text.len());
    }

    const MARK: &str = "Qz7MARK";

    fn url_with_marks() -> impl proptest::strategy::Strategy<Value = String> {
        use proptest::prelude::*;
        (
            "[a-z][a-z0-9+.-]{0,6}",
            proptest::option::of("[a-z]{0,4}"),
            "[a-z0-9]{1,8}(\\.[a-z0-9]{1,8}){0,2}",
            "(/[a-zA-Z0-9._-]{0,6}){0,3}",
            "[a-z]{1,5}",
        )
            .prop_map(|(scheme, user, host, path, key)| {
                let userinfo = user.map_or(String::new(), |user| format!("{user}{MARK}:{MARK}@"));
                format!("{scheme}://{userinfo}{host}{path}?{key}={MARK}&x={MARK}#{MARK}")
            })
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

        #[test]
        fn log_text_of_any_text_is_capped_and_holds_no_url_secret(
            before in "\\PC{0,40}",
            url in url_with_marks(),
            after in "( \\PC{0,40})?",
            long in proptest::prelude::any::<String>(),
        ) {
            proptest::prop_assume!(!before.contains(MARK) && !after.contains(MARK));
            let text = OAuthError::Other(format!("{before}{url}{after}")).log_text();
            proptest::prop_assert!(!text.contains(MARK), "{}", text);
            proptest::prop_assert!(text.len() <= super::LOG_TEXT_MAX, "{} bytes", text.len());
            let io = OAuthError::Io(std::io::Error::other(long.repeat(8))).log_text();
            proptest::prop_assert!(io.len() <= super::LOG_TEXT_MAX, "{} bytes", io.len());
        }
    }
}

/// Successful token response from the token endpoint.
///
/// The `access_token`/`refresh_token` byte buffers are wiped from memory when
/// this value drops: al-lsp runs as a long-lived daemon (30-min
/// idle window), so without an explicit scrub the bearer/refresh secrets would
/// linger in freed heap allocations for the life of the process and could be
/// recovered from a core dump or `/proc/<pid>/mem` read.
#[derive(Debug, Deserialize, Serialize, Zeroize, ZeroizeOnDrop)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    #[zeroize(skip)]
    expires_in: u64,
}

/// Secret fields are zeroized on drop for the same reason as [`TokenResponse`]
/// `expires_at` and `tenant` are non-secret and skipped.
#[derive(Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct CachedToken {
    access_token: String,
    refresh_token: Option<String>,
    #[zeroize(skip)]
    expires_at: u64,
    #[zeroize(skip)]
    tenant: String,
    /// The settings the token was issued for. A cache written before these
    /// fields existed has `None`, which counts as the default value.
    #[serde(default)]
    #[zeroize(skip)]
    client_id: Option<String>,
    #[serde(default)]
    #[zeroize(skip)]
    scope: Option<String>,
    #[serde(default)]
    #[zeroize(skip)]
    endpoint: Option<String>,
}

#[cfg(test)]
mod zeroize_tests {
    //! OAuth secrets must be scrubbed from memory, not left in
    //! freed heap allocations for the life of the (long-lived) daemon.
    use super::*;

    #[test]
    fn zeroize_wipes_token_response_secrets() {
        let mut tok = TokenResponse {
            access_token: "super-secret-bearer".to_string(),
            refresh_token: Some("super-secret-refresh".to_string()),
            expires_in: 3600,
        };
        tok.zeroize();
        assert!(
            tok.access_token.is_empty(),
            "access_token must be wiped by zeroize()"
        );
        assert!(
            tok.refresh_token.is_none() || tok.refresh_token.as_deref() == Some(""),
            "refresh_token must be wiped by zeroize()"
        );
        assert_eq!(tok.expires_in, 3600, "expires_in is #[zeroize(skip)]");
    }

    #[test]
    fn zeroize_wipes_cached_token_secrets_and_keeps_metadata() {
        let mut cached = CachedToken {
            access_token: "secret-access".to_string(),
            refresh_token: Some("secret-refresh".to_string()),
            expires_at: 1_700_000_000,
            tenant: "contoso.onmicrosoft.com".to_string(),
            client_id: None,
            scope: None,
            endpoint: None,
        };
        cached.zeroize();
        assert!(cached.access_token.is_empty(), "access_token must be wiped");
        assert!(
            cached.refresh_token.is_none() || cached.refresh_token.as_deref() == Some(""),
            "refresh_token must be wiped"
        );
        // #[zeroize(skip)] fields: tenant/expires_at are non-secret and kept.
        assert_eq!(cached.expires_at, 1_700_000_000);
        assert_eq!(cached.tenant, "contoso.onmicrosoft.com");
    }

    #[test]
    fn token_response_with_no_refresh_token_zeroizes_cleanly() {
        // Device-code / client-credential responses may omit refresh_token;
        // zeroize must not panic on the None variant.
        let mut tok = TokenResponse {
            access_token: "only-access".to_string(),
            refresh_token: None,
            expires_in: 60,
        };
        tok.zeroize();
        assert!(tok.access_token.is_empty());
        assert!(tok.refresh_token.is_none());
    }
}
