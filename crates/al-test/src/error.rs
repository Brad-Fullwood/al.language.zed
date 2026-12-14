//! Test engine errors.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TestRunnerError {
    #[error("running tests on live BC needs a client for the TestRunnerHub SignalR hub, which is not implemented yet (see Docs/features/native-test-runtime.md)")]
    LiveBcNotImplemented,
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Authentication failed (HTTP {status}): {message}")]
    AuthenticationFailed { status: u16, message: String },
    #[error("BC server error (HTTP {status}): {message}")]
    ServerError { status: u16, message: String },
    #[error("invalid BC test-runner response: {0}")]
    InvalidResponse(String),
    #[error(
        "Missing credentials: set BC_ACCESS_TOKEN (or BC_TOKEN) for AAD, or BC_USERNAME and BC_PASSWORD for UserPassword{}",
        al_bc::http_auth::daemon_missing_credentials_hint()
    )]
    MissingCredentials,
    #[error("Invalid bearer-token environment: {0}")]
    CredentialConfiguration(#[from] al_bc::http_auth::AccessTokenEnvError),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Config(String),
    #[error("test event channel closed: receiver dropped")]
    ChannelClosed,
    #[error("test worker failed: {0}")]
    WorkerFailed(String),
    #[error("test discovery failed: {0}")]
    TestDiscovery(#[from] al_analysis::queries::tests::TestQueryError),
    #[error("filter '{pattern}' matched none of the {requested} requested test target(s)")]
    FilterMatchedNothing { pattern: String, requested: usize },
    #[error("no codeunit with ID {0} in the workspace or its loaded symbol packages")]
    CodeunitNotFound(i32),
    #[error("codeunit {id} '{name}' is not a test codeunit: it has neither 'Subtype = Test' nor a [Test] procedure ({place})")]
    NotATestCodeunit {
        id: i32,
        name: String,
        place: String,
    },
}
