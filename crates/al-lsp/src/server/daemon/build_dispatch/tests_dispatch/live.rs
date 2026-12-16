//! The options of a test run on Business Central, and the server it runs on.
//!
//! A request that does not say `live: true` runs nothing on a server. The
//! checks of the target come before the sign-in: environment, then tenant and
//! purpose, then project trust.

use std::future::Future;
use std::time::Duration;

use al_protocol::jsonrpc::error_codes;
use al_test::test_runner::{check_live_target, LiveServer};
use al_workspace::Workspace;
use tokio::sync::watch;

use super::super::super::debug_dispatch::{acquire_bc_token, resolve_debug_config};
use super::super::super::{optional_bool_param, optional_bounded_usize_param};
use super::{optional_non_empty_string, MAX_TIMEOUT_MS};

/// The parameters that mean nothing without `live: true`.
const LIVE_ONLY_PARAMS: [&str; 4] = [
    "allowProduction",
    "company",
    "debugContext",
    "liveTimeoutMs",
];

/// Copy the live options of `from` into the parameters `to` of the request
/// that answers it.
pub(super) fn forward_params(from: &serde_json::Value, to: &mut serde_json::Value) {
    for key in ["live"].iter().chain(&LIVE_ONLY_PARAMS) {
        if let Some(value) = from.get(*key) {
            to[*key] = value.clone();
        }
    }
}

tokio::task_local! {
    static CLIENT_GONE: watch::Receiver<bool>;
}

/// Run `work` for a client whose connection `gone` watches.
pub(in crate::server::daemon) async fn for_client<F: Future>(
    gone: watch::Receiver<bool>,
    work: F,
) -> F::Output {
    CLIENT_GONE.scope(gone, work).await
}

pub(in crate::server::daemon) fn client_has_left() -> bool {
    CLIENT_GONE.try_with(|gone| *gone.borrow()).unwrap_or(false)
}

/// Returns when the client that sent this request has closed its connection.
/// Waits forever for a caller without one, such as a code lens.
pub(in crate::server::daemon) async fn client_gone() {
    let Ok(mut gone) = CLIENT_GONE.try_with(watch::Receiver::clone) else {
        return std::future::pending().await;
    };
    if gone.wait_for(|gone| *gone).await.is_err() {
        std::future::pending().await
    }
}

/// What a request says about running on Business Central.
#[derive(Debug)]
pub(super) struct LiveOptions {
    allow_production: bool,
    company: Option<String>,
    /// The hub connection of the debugger that stops in the tests.
    pub(super) debugger: Option<String>,
    run_timeout: Option<Duration>,
}

impl LiveOptions {
    /// `None` when the request does not ask for live tests.
    pub(super) fn parse(params: &serde_json::Value) -> Result<Option<Self>, String> {
        if !optional_bool_param(params, "live", false)? {
            return match LIVE_ONLY_PARAMS
                .iter()
                .find(|key| params.get(**key).is_some())
            {
                Some(key) => Err(format!("'{key}' needs 'live': true")),
                None => Ok(None),
            };
        }
        let text =
            |key| optional_non_empty_string(params, key).map(|value| value.map(str::to_string));
        let run_timeout = match params.get("liveTimeoutMs") {
            None => None,
            Some(_) => Some(Duration::from_millis(optional_bounded_usize_param(
                params,
                "liveTimeoutMs",
                0,
                MAX_TIMEOUT_MS as usize,
            )? as u64)),
        };
        Ok(Some(Self {
            allow_production: optional_bool_param(params, "allowProduction", false)?,
            company: text("company")?,
            debugger: text("debugContext")?,
            run_timeout,
        }))
    }

    /// The server of the launch configuration `params.config` names, signed in.
    /// An error carries the JSON-RPC code to answer with.
    pub(super) async fn server(
        self,
        workspace: &Workspace,
        params: &serde_json::Value,
    ) -> Result<LiveServer, (i32, String)> {
        let invalid = |message: String| (error_codes::INVALID_PARAMS, message);
        let config = resolve_debug_config(workspace, params).map_err(invalid)?;
        config.validate_native().map_err(|reason| {
            invalid(format!(
                "Live tests cannot use this launch configuration. {reason}"
            ))
        })?;
        check_live_target(&config, self.allow_production)
            .map_err(|error| invalid(error.to_string()))?;
        // The launch configuration ships in the repository, so a token in the
        // cache goes to its server only when the project is trusted.
        let token = acquire_bc_token(
            workspace,
            &config,
            "",
            al_project::trust::TargetSource::Repository,
        )
        .await?;
        let server = LiveServer::new(config, token, self.allow_production)
            .map_err(|error| invalid(error.to_string()))?
            .company(self.company)
            .debug_context(self.debugger);
        Ok(match self.run_timeout {
            Some(limit) => server.run_timeout(limit),
            None => server,
        })
    }
}
