//! Running tests on Business Central.
//!
//! Business Central runs tests through the SignalR hub
//! `{base}/dev/TestRunnerHub`. One connection starts a session with
//! `Initialize(company, debuggingContext, coverageMode)` and runs tests of one
//! codeunit with `RunTests(codeunitId, methodNames)`. The server answers with
//! the callbacks `TestStarted`, `TestCompleted` and `TestRunCompleted`.
//!
//! Behaviour the client is built around, measured on BC 29.1:
//! - A second run of the same method on one connection fails with "Test case
//!   name is not unique", so every codeunit run opens its own connection.
//! - A method name the codeunit does not have is left out without an error.
//! - A missing codeunit is answered with status 2, the status of a skipped
//!   test, and no `TestStarted`.
//! - `StopTestExecution` is answered after the run has ended, so a run that is
//!   given up is closed from this side and the server may still finish it.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use al_dap::dap::bc_debug::{
    split_debug_context, BcDebugConfig, HubConnection, HubError, HubMessage,
};
use al_syntax::IdentifierText;
use serde_json::{json, Value};
use tokio::time::{sleep_until, timeout, Instant};

use crate::error::TestRunnerError;
use crate::result::{TestCodeunitResult, TestFailureKind, TestMethodResult, TestStatus};
use crate::selection::al_name_key;

/// The text reported for a test that routes to Business Central in a run that
/// did not ask for live tests.
pub const LIVE_BC_SKIP_MESSAGE: &str = "Skipped: runs on live Business Central only. To run it on the server of the launch configuration, pass --live (or `live: true`), or set al.runLiveTests for the Run Test lens";

/// How long one live test may run unless the request says otherwise. Longer
/// than the local default, because the first test after a publish waits for the
/// server to compile the app.
pub const DEFAULT_LIVE_TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long all live tests of one request may take unless it says otherwise.
pub const DEFAULT_LIVE_RUN_TIMEOUT: Duration = Duration::from_secs(1800);

/// Time allowed for negotiate, the WebSocket upgrade and the handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Time allowed for `Initialize`. The server itself waits 10 seconds for a
/// debugger that does not answer.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);

/// Time allowed for each of the two steps that end a run early: sending
/// `StopTestExecution` and closing the socket.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Refuse a Production environment without `allow_production`, and a cloud
/// tenant the tenant guard does not accept for this request.
///
/// A caller runs this before it signs in. [`LiveServer::new`] runs it again.
pub fn check_live_target(
    config: &BcDebugConfig,
    allow_production: bool,
) -> Result<(), TestRunnerError> {
    if config.is_production() && !allow_production {
        let name = config.environment_name.as_deref().unwrap_or("Production");
        return Err(TestRunnerError::ProductionRefused(name.to_string()));
    }
    if !config.environment_type.eq_ignore_ascii_case("OnPrem") {
        al_bc::tenant_guard::guard_cloud_connection(
            Some(&config.tenant),
            config.tenant_purpose.as_deref(),
        )
        .map_err(|refusal| TestRunnerError::TenantRefused(refusal.0))?;
    }
    Ok(())
}

/// The server a live run executes tests on.
#[derive(Clone)]
pub struct LiveServer {
    config: BcDebugConfig,
    access_token: String,
    /// The company the tests run in. Empty is the default company of the user.
    company: String,
    debug_context: Option<String>,
    run_timeout: Duration,
}

impl LiveServer {
    pub fn new(
        config: BcDebugConfig,
        access_token: String,
        allow_production: bool,
    ) -> Result<Self, TestRunnerError> {
        check_live_target(&config, allow_production)?;
        Ok(Self {
            company: config.startup_company.clone().unwrap_or_default(),
            config,
            access_token,
            debug_context: None,
            run_timeout: DEFAULT_LIVE_RUN_TIMEOUT,
        })
    }

    #[must_use]
    pub fn company(mut self, company: Option<String>) -> Self {
        if let Some(company) = company {
            self.company = company;
        }
        self
    }

    /// Run the tests under the debugger that gave this debug context.
    #[must_use]
    pub fn debug_context(mut self, context: Option<String>) -> Self {
        self.debug_context = context;
        self
    }

    /// The time all live tests of the request may take.
    #[must_use]
    pub fn run_timeout(mut self, limit: Duration) -> Self {
        self.run_timeout = limit;
        self
    }

    pub(crate) fn run_limit(&self) -> Duration {
        self.run_timeout
    }

    pub(crate) fn has_debugger(&self) -> bool {
        self.debug_context.is_some()
    }
}

/// The tests of one codeunit, and how long they may take.
#[derive(Debug, Clone, Copy)]
pub struct CodeunitRun<'a> {
    pub codeunit_id: i32,
    pub codeunit_name: &'a str,
    /// The methods to run, each once. `None` runs every test the server has.
    pub methods: Option<&'a [String]>,
    /// The longest one test may take. `None` leaves only `deadline`, for a run
    /// that stops at breakpoints.
    pub test_timeout: Option<Duration>,
    pub deadline: Instant,
}

/// One session on the test runner hub. It runs one codeunit.
pub struct TestRunnerClient {
    hub: HubConnection,
}

impl TestRunnerClient {
    /// Connect and start a session in the company of `server`.
    pub async fn connect(server: &LiveServer, deadline: Instant) -> Result<Self, TestRunnerError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TestRunnerError::RunTimeEnded);
        }
        let limit = CONNECT_TIMEOUT.min(remaining);
        let (debugger, affinity) =
            split_debug_context(server.debug_context.as_deref().unwrap_or_default());
        let mut hub = HubConnection::open(
            &server.config,
            &server.config.test_runner_hub_url(),
            &server.access_token,
            affinity,
            limit,
        )
        .await
        .map_err(|error| match error {
            HubError::Refused {
                status: status @ (401 | 403),
                message,
            } => TestRunnerError::AuthenticationFailed { status, message },
            error => TestRunnerError::TransportUnavailable(error.to_string()),
        })?;

        let limit = INITIALIZE_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
        timeout(limit, initialize(&mut hub, server, debugger))
            .await
            .map_err(|_| TestRunnerError::TimedOut(limit))??;
        Ok(Self { hub })
    }

    /// Run the tests of `run` and report each of them.
    ///
    /// A requested test always has a result. When the run ends early, the tests
    /// the server completed keep their result and the others say why they have
    /// none. `stop` ends the run with [`TestRunnerError::Cancelled`].
    pub async fn run_codeunit(
        mut self,
        run: CodeunitRun<'_>,
        stop: impl Future<Output = ()>,
    ) -> Result<TestCodeunitResult, TestRunnerError> {
        let remaining = || STOP_TIMEOUT.min(run.deadline.saturating_duration_since(Instant::now()));
        let mut progress = Progress::default();
        let end = match self.follow(&run, &mut progress, stop).await {
            Ok(end) => end,
            Err(error) => {
                self.hub.close(remaining()).await;
                return Err(error);
            }
        };
        if matches!(end, End::Cancelled | End::TestTimeout(_) | End::RunTimeout) {
            let stopped = self.hub.invoke("StopTestExecution", Vec::new());
            match timeout(remaining(), stopped).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::debug!("StopTestExecution: {}", error.log_text()),
                Err(_) => tracing::debug!("StopTestExecution exceeded the remaining time"),
            }
        }
        self.hub.close(remaining()).await;
        if matches!(end, End::Cancelled) {
            return Err(TestRunnerError::Cancelled);
        }
        Ok(progress.into_result(&run, &end))
    }

    async fn follow(
        &mut self,
        run: &CodeunitRun<'_>,
        progress: &mut Progress,
        stop: impl Future<Output = ()>,
    ) -> Result<End, TestRunnerError> {
        let methods: Vec<_> = run
            .methods
            .unwrap_or_default()
            .iter()
            .map(|name| name.unquote_identifier())
            .collect();
        tokio::pin!(stop);
        let invocation = tokio::select! {
            biased;
            () = &mut stop => return Ok(End::Cancelled),
            () = sleep_until(run.deadline) => return Ok(End::RunTimeout),
            result = self.hub.invoke("RunTests", vec![json!(run.codeunit_id), json!(methods)]) => match result {
                Ok(invocation) => invocation,
                Err(error) => return Ok(End::Lost(error.to_string())),
            },
        };
        let mut test_started = Instant::now();
        loop {
            let test_deadline = run.test_timeout.map(|limit| test_started + limit);
            let message = tokio::select! {
                biased;
                () = &mut stop => return Ok(End::Cancelled),
                () = sleep_until(run.deadline) => return Ok(End::RunTimeout),
                () = sleep_until(test_deadline.unwrap_or(run.deadline)), if test_deadline.is_some() => {
                    return Ok(End::TestTimeout(run.test_timeout.unwrap_or_default()));
                }
                message = self.hub.next() => match message {
                    Ok(message) => message,
                    Err(error) => return Ok(End::Lost(error.to_string())),
                },
            };
            match message {
                HubMessage::Callback { target, arguments } => {
                    if matches!(target.as_str(), "TestStarted" | "TestCompleted") {
                        test_started = Instant::now();
                    }
                    progress.callback(run, &target, &arguments)?;
                }
                HubMessage::Completion { id, error } if id == invocation => {
                    return Ok(match error {
                        Some(error) => End::Refused(error),
                        None if progress.run_completed => End::Completed,
                        None => End::Refused(progress.server_message.take().unwrap_or_else(|| {
                            "the server ended the run without running it".to_string()
                        })),
                    });
                }
                HubMessage::Completion { .. } => {}
            }
        }
    }
}

async fn initialize(
    hub: &mut HubConnection,
    server: &LiveServer,
    debugger: &str,
) -> Result<(), TestRunnerError> {
    let lost = |error: al_dap::dap::DapError| TestRunnerError::Disconnected(error.to_string());
    let no_coverage = 0;
    let arguments = vec![json!(server.company), json!(debugger), json!(no_coverage)];
    let invocation = hub.invoke("Initialize", arguments).await.map_err(lost)?;
    loop {
        if let HubMessage::Completion { id, error } = hub.next().await.map_err(lost)? {
            if id != invocation {
                continue;
            }
            return match error {
                Some(message) => Err(TestRunnerError::SessionRefused {
                    company: if server.company.is_empty() {
                        "the default company".to_string()
                    } else {
                        format!("company '{}'", server.company)
                    },
                    message,
                }),
                None => Ok(()),
            };
        }
    }
}

/// The results of a run that did not get a session, because of `error`.
pub(crate) fn unreached(run: &CodeunitRun<'_>, error: &TestRunnerError) -> TestCodeunitResult {
    let kind = match error {
        TestRunnerError::Disconnected(_) => TestFailureKind::Disconnected,
        TestRunnerError::TimedOut(_) | TestRunnerError::RunTimeEnded => TestFailureKind::Timeout,
        _ => TestFailureKind::Infrastructure,
    };
    let methods = run
        .methods
        .unwrap_or(&[run.codeunit_name.to_string()])
        .iter()
        .map(|name| failure(name, kind, error.to_string()))
        .collect();
    TestCodeunitResult::from_methods(run.codeunit_name.to_string(), run.codeunit_id, methods)
}

/// How a run ended.
enum End {
    Completed,
    /// The server did not run the codeunit. The text is the server's.
    Refused(String),
    Lost(String),
    TestTimeout(Duration),
    RunTimeout,
    Cancelled,
}

#[derive(Default)]
struct Progress {
    /// Results by [`al_name_key`], and the keys in the order of the server.
    results: HashMap<String, TestMethodResult>,
    order: Vec<String>,
    /// The test that started and has not completed.
    running: Option<String>,
    run_completed: bool,
    server_message: Option<String>,
}

impl Progress {
    fn callback(
        &mut self,
        run: &CodeunitRun<'_>,
        target: &str,
        arguments: &[Value],
    ) -> Result<(), TestRunnerError> {
        match target {
            "TestStarted" => self.running = Some(al_name_key(test_name(run, target, arguments)?)),
            "TestCompleted" => self.completed(run, arguments)?,
            "TestRunCompleted" => self.run_completed = true,
            "LogServerMessage" => {
                self.server_message = arguments
                    .first()
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            _ => {}
        }
        Ok(())
    }

    fn completed(
        &mut self,
        run: &CodeunitRun<'_>,
        arguments: &[Value],
    ) -> Result<(), TestRunnerError> {
        let invalid = |what: &str| {
            TestRunnerError::InvalidResponse(format!(
                "TestCompleted for codeunit {} has {what}",
                run.codeunit_id
            ))
        };
        let name = test_name(run, "TestCompleted", arguments)?;
        let key = al_name_key(name);
        let status = arguments
            .get(2)
            .and_then(Value::as_i64)
            .ok_or_else(|| invalid("no status"))?;
        let output = arguments
            .get(3)
            .and_then(Value::as_str)
            .map(|text| text.trim().replace("\r\n", "\n"))
            .filter(|text| !text.is_empty());
        let started = self.running.as_deref() == Some(key.as_str());
        let (status, error, failure_kind) = match status {
            0 => (TestStatus::Pass, None, None),
            1 => (
                TestStatus::Fail,
                Some(output.unwrap_or_else(|| "the test failed without a message".to_string())),
                None,
            ),
            2 if started => (
                TestStatus::Skip,
                Some(output.unwrap_or_else(|| {
                    "Business Central skipped the test without a message".to_string()
                })),
                None,
            ),
            2 => (
                TestStatus::Fail,
                Some(format!(
                    "Business Central did not run the test: {} Publish the current version of the app",
                    output.unwrap_or_else(|| "no reason given.".to_string())
                )),
                Some(TestFailureKind::NotReported),
            ),
            _ => return Err(invalid("an unknown status")),
        };
        let name = if name.is_empty() {
            run.codeunit_name
        } else {
            name
        };
        let result = TestMethodResult {
            name: name.to_string(),
            status,
            error,
            duration_ms: arguments.get(4).and_then(Value::as_u64),
            failure_kind,
        };
        if self.results.insert(key.clone(), result).is_some() {
            return Err(invalid("a second result for the same test"));
        }
        if started {
            self.running = None;
        }
        self.order.push(key);
        Ok(())
    }

    fn into_result(mut self, run: &CodeunitRun<'_>, end: &End) -> TestCodeunitResult {
        let methods = match run.methods {
            Some(methods) => methods
                .iter()
                .map(|name| {
                    let key = al_name_key(name);
                    match self.results.remove(&key) {
                        // The name as the workspace declares it, which the
                        // history and the reports use.
                        Some(result) => TestMethodResult {
                            name: name.clone(),
                            ..result
                        },
                        None => no_result(
                            name,
                            self.running.as_deref() == Some(key.as_str()),
                            end,
                            run,
                        ),
                    }
                })
                .collect(),
            None => {
                let mut methods: Vec<_> = self
                    .order
                    .iter()
                    .filter_map(|key| self.results.remove(key))
                    .collect();
                if methods.is_empty() || !matches!(end, End::Completed) {
                    let running = self.running.take();
                    let name = running.as_deref().unwrap_or(run.codeunit_name);
                    methods.push(no_result(name, running.is_some(), end, run));
                }
                methods
            }
        };
        TestCodeunitResult::from_methods(run.codeunit_name.to_string(), run.codeunit_id, methods)
    }
}

/// The test a callback names. A callback about a test that was not asked for
/// is an error, because its result cannot be matched to the request.
fn test_name<'a>(
    run: &CodeunitRun<'_>,
    target: &str,
    arguments: &'a [Value],
) -> Result<&'a str, TestRunnerError> {
    let codeunit = arguments.first().and_then(Value::as_i64);
    let name = arguments.get(1).and_then(Value::as_str);
    match name {
        Some(name) if codeunit == Some(i64::from(run.codeunit_id)) => {
            let key = al_name_key(name);
            let requested = run
                .methods
                .is_none_or(|methods| methods.iter().any(|method| al_name_key(method) == key));
            if requested {
                Ok(name)
            } else {
                Err(TestRunnerError::InvalidResponse(format!(
                    "{target} names '{name}', which was not requested"
                )))
            }
        }
        _ => Err(TestRunnerError::InvalidResponse(format!(
            "{target} does not name a test of codeunit {}",
            run.codeunit_id
        ))),
    }
}

/// The result of a test the server sent none for.
fn no_result(name: &str, started: bool, end: &End, run: &CodeunitRun<'_>) -> TestMethodResult {
    let may_finish = "Business Central may still finish it";
    let (kind, error) = match end {
        End::Completed => (
            TestFailureKind::NotReported,
            format!(
                "Business Central ran codeunit {} and sent no result for this test. Publish the \
                 current version of the app",
                run.codeunit_id
            ),
        ),
        End::Refused(message) => (
            TestFailureKind::Infrastructure,
            format!("Business Central did not run the test: {message}"),
        ),
        End::Lost(message) if started => (
            TestFailureKind::Disconnected,
            format!("the connection was lost while the test ran: {message}. {may_finish}"),
        ),
        End::Lost(message) => (
            TestFailureKind::Disconnected,
            format!("the connection was lost before the test started: {message}"),
        ),
        End::TestTimeout(limit) if started => (
            TestFailureKind::Timeout,
            format!("the test did not finish within {limit:?}. {may_finish}"),
        ),
        End::TestTimeout(limit) => (
            TestFailureKind::Timeout,
            format!(
                "the test did not start, because the run was ended after {limit:?} without progress"
            ),
        ),
        End::RunTimeout if started => (
            TestFailureKind::Timeout,
            format!("the time for the whole live run ended while the test ran. {may_finish}"),
        ),
        End::RunTimeout | End::Cancelled => (
            TestFailureKind::Timeout,
            "the time for the whole live run ended before the test started".to_string(),
        ),
    };
    failure(name, kind, error)
}

fn failure(name: &str, kind: TestFailureKind, error: String) -> TestMethodResult {
    TestMethodResult {
        name: name.to_string(),
        status: TestStatus::Fail,
        error: Some(error),
        duration_ms: None,
        failure_kind: Some(kind),
    }
}
