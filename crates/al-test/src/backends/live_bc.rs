//! Live BC backend: runs tests through the test runner hub of Business Central.
//!
//! A run that did not ask for live tests has no server here. `LiveBcMode` then
//! reports every test routed to it as skipped with [`LIVE_BC_SKIP_MESSAGE`], so
//! the local tests of the same request still run and nothing connects.
//!
//! With a server the codeunits run one after the other whatever
//! [`RunOptions::parallel`] says. Every codeunit run holds a server session,
//! and tests of two codeunits can change the same company data.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::error::TestRunnerError;
use crate::result::{TestCodeunitResult, TestMethodResult, TestStatus};
use crate::selection::{undeclared_method, SelectedCodeunit, TestSelection};
use crate::session::{RunOptions, TestEvent, TestId, TestSession};
use crate::test_runner::{
    unreached, CodeunitRun, LiveServer, TestRunnerClient, DEFAULT_LIVE_TEST_TIMEOUT,
    LIVE_BC_SKIP_MESSAGE,
};

#[derive(Default)]
pub struct LiveBcMode {
    server: Option<LiveServer>,
}

impl LiveBcMode {
    /// Skip every test.
    pub fn new() -> Self {
        Self::default()
    }

    /// Run the tests on `server`.
    pub fn on(server: LiveServer) -> Self {
        Self {
            server: Some(server),
        }
    }
}

/// The connection of one request. The first failure to get a session stands
/// for the codeunits after it, so a server that is down is asked once.
struct LiveRun<'a> {
    server: &'a LiveServer,
    test_timeout: Option<Duration>,
    deadline: Instant,
    unreachable: Option<TestRunnerError>,
}

impl LiveRun<'_> {
    /// The results of `methods`, or of the whole codeunit for `None`. An error
    /// means the receiver of the events is gone.
    async fn run(
        &mut self,
        codeunit: &SelectedCodeunit,
        methods: Option<&[String]>,
        tx: &mpsc::Sender<TestEvent>,
    ) -> Result<Vec<TestMethodResult>, TestRunnerError> {
        let run = CodeunitRun {
            codeunit_id: codeunit.codeunit_id,
            codeunit_name: &codeunit.codeunit_name,
            methods,
            test_timeout: self.test_timeout,
            deadline: self.deadline,
        };
        if let Some(error) = &self.unreachable {
            return Ok(unreached(&run, error).methods);
        }
        let connected = tokio::select! {
            () = tx.closed() => return Err(TestRunnerError::Cancelled),
            connected = TestRunnerClient::connect(self.server, self.deadline) => connected,
        };
        let client = match connected {
            Ok(client) => client,
            Err(error) => {
                let results = unreached(&run, &error).methods;
                self.unreachable = Some(error);
                return Ok(results);
            }
        };
        match client.run_codeunit(run, tx.closed()).await {
            Ok(result) => Ok(result.methods),
            Err(TestRunnerError::Cancelled) => Err(TestRunnerError::Cancelled),
            Err(error) => Ok(unreached(&run, &error).methods),
        }
    }
}

async fn send_event(tx: &mpsc::Sender<TestEvent>, event: TestEvent) -> Result<(), TestRunnerError> {
    tx.send(event).await.map_err(|_| {
        tracing::warn!("test event channel closed; receiver dropped, aborting run");
        TestRunnerError::ChannelClosed
    })
}

/// A test of a package says so, because the reader cannot find it in the
/// workspace.
fn skipped_result(name: String, codeunit: &SelectedCodeunit) -> TestMethodResult {
    let error = match &codeunit.packaged {
        Some(packaged) => format!(
            "{LIVE_BC_SKIP_MESSAGE}. Codeunit {} '{}' is in package '{}', which has no source to \
             run locally",
            codeunit.codeunit_id, packaged.name, packaged.package
        ),
        None => LIVE_BC_SKIP_MESSAGE.to_string(),
    };
    TestMethodResult {
        name,
        status: TestStatus::Skip,
        error: Some(error),
        duration_ms: None,
        failure_kind: None,
    }
}

fn undeclared_result(method: &str, codeunit: &SelectedCodeunit) -> TestMethodResult {
    TestMethodResult {
        name: method.to_string(),
        status: TestStatus::Fail,
        error: Some(undeclared_method(method, &codeunit.codeunit_name)),
        duration_ms: None,
        failure_kind: None,
    }
}

impl TestSession for LiveBcMode {
    async fn run(
        &self,
        tests: TestSelection,
        opts: RunOptions,
        tx: mpsc::Sender<TestEvent>,
    ) -> Result<(), TestRunnerError> {
        let mut live = self.server.as_ref().map(|server| LiveRun {
            server,
            // A test that waits at a breakpoint is not late.
            test_timeout: (!server.has_debugger()).then(|| {
                opts.timeout_ms
                    .map_or(DEFAULT_LIVE_TEST_TIMEOUT, Duration::from_millis)
            }),
            deadline: Instant::now() + server.run_limit(),
            unreachable: None,
        });
        let (mut total, mut passed, mut failed, mut skipped) = (0, 0, 0, 0);
        for codeunit in tests.codeunits() {
            let (missing, wanted): (Vec<_>, Vec<_>) = codeunit
                .targets()
                .into_iter()
                .filter_map(|target| target.method_name)
                .partition(|method| codeunit.lacks_method(method));
            let mut results = match &mut live {
                // The whole of a codeunit whose methods are not known. The
                // server names them.
                Some(live) if codeunit.methods.is_none() => live.run(codeunit, None, &tx).await?,
                Some(_) if wanted.is_empty() => Vec::new(),
                Some(live) => live.run(codeunit, Some(&wanted), &tx).await?,
                None if codeunit.methods.is_none() => {
                    vec![skipped_result(codeunit.codeunit_name.clone(), codeunit)]
                }
                None => wanted
                    .into_iter()
                    .map(|method| skipped_result(method, codeunit))
                    .collect(),
            };
            results.extend(
                missing
                    .iter()
                    .map(|method| undeclared_result(method, codeunit)),
            );
            for result in &results {
                let id = TestId {
                    codeunit_id: codeunit.codeunit_id,
                    codeunit_name: codeunit.codeunit_name.clone(),
                    method_name: (codeunit.methods.is_some()
                        || result.name != codeunit.codeunit_name)
                        .then(|| result.name.clone()),
                };
                send_event(&tx, TestEvent::CaseStarted { id: id.clone() }).await?;
                let result = result.clone();
                send_event(&tx, TestEvent::CaseResult { id, result }).await?;
            }
            let summary = TestCodeunitResult::from_methods(
                codeunit.codeunit_name.clone(),
                codeunit.codeunit_id,
                results,
            );
            total += summary.total;
            passed += summary.passed;
            failed += summary.failed;
            skipped += summary.skipped;
            send_event(
                &tx,
                TestEvent::SuiteComplete {
                    codeunit_id: codeunit.codeunit_id,
                    summary,
                },
            )
            .await?;
        }

        send_event(
            &tx,
            TestEvent::SessionComplete {
                total,
                passed,
                failed,
                skipped,
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::TestId;

    fn id(codeunit_id: i32, method: Option<&str>) -> TestId {
        TestId {
            codeunit_id,
            codeunit_name: format!("Codeunit {codeunit_id}"),
            method_name: method.map(str::to_string),
        }
    }

    async fn run(tests: Vec<TestId>) -> (Result<(), TestRunnerError>, Vec<TestEvent>) {
        let (tx, mut rx) = mpsc::channel(64);
        let selection = TestSelection::resolve(&tests, &[], None).expect("selection");
        let outcome = LiveBcMode::new()
            .run(selection, RunOptions::default(), tx)
            .await;
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (outcome, events)
    }

    #[tokio::test]
    async fn every_test_is_skipped_with_the_message_and_none_fails() {
        let (outcome, events) = run(vec![
            id(50100, Some("A")),
            id(50100, Some("B")),
            id(50200, Some("C")),
        ])
        .await;
        outcome.expect("run succeeds");
        let skipped: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(skipped.len(), 3);
        for result in skipped {
            assert_eq!(result.status, TestStatus::Skip);
            assert_eq!(result.error.as_deref(), Some(LIVE_BC_SKIP_MESSAGE));
        }
        assert!(matches!(
            events.last(),
            Some(TestEvent::SessionComplete {
                total: 3,
                passed: 0,
                failed: 0,
                skipped: 3
            })
        ));
        assert!(!events.iter().any(|e| matches!(e, TestEvent::Error { .. })));
    }

    #[tokio::test]
    async fn duplicates_and_codeunit_plus_method_count_once() {
        let (outcome, events) = run(vec![
            id(50100, Some("A")),
            id(50100, Some("A")),
            id(50100, None),
        ])
        .await;
        outcome.expect("run succeeds");
        assert!(matches!(
            events.last(),
            Some(TestEvent::SessionComplete {
                total: 1,
                skipped: 1,
                ..
            })
        ));
    }
}
