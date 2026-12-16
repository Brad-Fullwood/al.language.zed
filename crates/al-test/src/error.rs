//! Test engine errors.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TestRunnerError {
    #[error("{0}")]
    TenantRefused(String),
    #[error("refusing to run tests on the Production environment '{0}': the tests execute code there. Pass --allow-production (or `allowProduction: true`) to run them anyway")]
    ProductionRefused(String),
    /// No connection to the hub was made.
    #[error("could not reach the test runner of Business Central: {0}")]
    TransportUnavailable(String),
    #[error("Business Central did not start a test session in {company}: {message}. Check the company name")]
    SessionRefused { company: String, message: String },
    #[error("the connection to Business Central was lost: {0}")]
    Disconnected(String),
    #[error("Business Central did not answer within {0:?}")]
    TimedOut(std::time::Duration),
    #[error("the time for the whole live run ended before this test codeunit started")]
    RunTimeEnded,
    #[error("the live test run was cancelled. Business Central may still finish the test it was running")]
    Cancelled,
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
