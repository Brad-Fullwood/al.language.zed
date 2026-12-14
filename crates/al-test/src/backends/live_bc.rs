//! Live BC backend: classified, reported as skipped, not run.
//!
//! BC runs tests through the SignalR hub `{base}/dev/TestRunnerHub`, and this
//! crate has no client for it yet (see [`crate::test_runner`]). `LiveBcMode` keeps the
//! `liveBc` routing path alive and reports every test routed to it as skipped
//! with [`LIVE_BC_SKIP_MESSAGE`], so a run that mixes local and live tests still
//! runs the local ones and does not fail on the live ones. It makes no network
//! call and needs no launch config.

use tokio::sync::mpsc;

use crate::error::TestRunnerError;
use crate::result::{TestCodeunitResult, TestMethodResult, TestStatus};
use crate::selection::{undeclared_method, TestSelection};
use crate::session::{RunOptions, TestEvent, TestSession};
use crate::test_runner::LIVE_BC_SKIP_MESSAGE;

#[derive(Default)]
pub struct LiveBcMode;

impl LiveBcMode {
    pub fn new() -> Self {
        Self
    }
}

async fn send_event(tx: &mpsc::Sender<TestEvent>, event: TestEvent) -> Result<(), TestRunnerError> {
    tx.send(event).await.map_err(|_| {
        tracing::warn!("test event channel closed; receiver dropped, aborting run");
        TestRunnerError::ChannelClosed
    })
}

fn skipped_result(name: String) -> TestMethodResult {
    TestMethodResult {
        name,
        status: TestStatus::Skip,
        error: Some(LIVE_BC_SKIP_MESSAGE.to_string()),
        duration_ms: None,
        failure_kind: None,
    }
}

impl TestSession for LiveBcMode {
    async fn run(
        &self,
        tests: TestSelection,
        _opts: RunOptions,
        tx: mpsc::Sender<TestEvent>,
    ) -> Result<(), TestRunnerError> {
        let (mut total, mut failed, mut skipped) = (0, 0, 0);
        for codeunit in tests.codeunits() {
            let mut results = Vec::new();
            // The whole of a codeunit that only a package declares has no
            // method list here (BC would supply it), so it is one entry named
            // after the codeunit.
            for id in codeunit.targets() {
                let result = match id.method_name.as_deref() {
                    Some(method) if codeunit.lacks_method(method) => TestMethodResult {
                        name: method.to_string(),
                        status: TestStatus::Fail,
                        error: Some(undeclared_method(method, &codeunit.codeunit_name)),
                        duration_ms: None,
                        failure_kind: None,
                    },
                    method => skipped_result(method.unwrap_or(&codeunit.codeunit_name).to_string()),
                };
                send_event(&tx, TestEvent::CaseStarted { id: id.clone() }).await?;
                send_event(
                    &tx,
                    TestEvent::CaseResult {
                        id,
                        result: result.clone(),
                    },
                )
                .await?;
                results.push(result);
            }
            let summary = TestCodeunitResult::from_methods(
                codeunit.codeunit_name.clone(),
                codeunit.codeunit_id,
                results,
            );
            total += summary.total;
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
                passed: 0,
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
