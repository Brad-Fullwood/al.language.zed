//! The live test runner against a mock test runner hub.

#[path = "support/mock_hub.rs"]
mod mock_hub;

use std::time::{Duration, Instant};

use al_bc::tenant_guard;
use al_dap::dap::bc_debug::BcDebugConfig;
use al_test::backends::live_bc::LiveBcMode;
use al_test::error::TestRunnerError;
use al_test::result::{TestFailureKind, TestMethodResult, TestStatus};
use al_test::selection::TestSelection;
use al_test::session::{RunOptions, TestEvent, TestId, TestSession};
use al_test::test_runner::LiveServer;
use mock_hub::{MockHub, Outcome, CODEUNIT, COMPANY};
use serde_json::json;
use tokio::sync::mpsc;

fn server(port: u16) -> LiveServer {
    let config = BcDebugConfig {
        environment_type: "OnPrem".to_string(),
        server: Some("http://127.0.0.1".to_string()),
        server_instance: Some("BC".to_string()),
        port,
        tenant: "default".to_string(),
        startup_company: Some(COMPANY.to_string()),
        ..BcDebugConfig::default()
    };
    LiveServer::new(config, "token".to_string(), false).expect("an on-premises server")
}

fn test_id(codeunit_id: i32, method: Option<&str>) -> TestId {
    TestId {
        codeunit_id,
        codeunit_name: format!("Codeunit {codeunit_id}"),
        method_name: method.map(str::to_string),
    }
}

fn selection(tests: &[TestId]) -> TestSelection {
    TestSelection::resolve(tests, &[], None).expect("selection")
}

async fn run_on(
    server: LiveServer,
    tests: &[TestId],
    timeout_ms: Option<u64>,
) -> Vec<TestMethodResult> {
    let (tx, mut rx) = mpsc::channel(64);
    let options = RunOptions {
        timeout_ms,
        ..RunOptions::default()
    };
    LiveBcMode::on(server)
        .run(selection(tests), options, tx)
        .await
        .expect("the run reports its results");
    let mut results = Vec::new();
    while let Some(event) = rx.recv().await {
        if let TestEvent::CaseResult { result, .. } = event {
            results.push(result);
        }
    }
    results
}

/// Run methods of the mock codeunit with a limit of 300 ms per test.
async fn run(hub: &MockHub, methods: &[&str]) -> Vec<TestMethodResult> {
    let tests: Vec<_> = methods
        .iter()
        .map(|method| test_id(CODEUNIT, Some(method)))
        .collect();
    run_on(server(hub.port), &tests, Some(300)).await
}

#[track_caller]
fn assert_failed(result: &TestMethodResult, kind: Option<TestFailureKind>, text: &str) {
    assert_eq!(result.status, TestStatus::Fail, "{result:?}");
    assert_eq!(result.failure_kind, kind, "{result:?}");
    let error = result.error.as_deref().unwrap_or_default();
    assert!(error.contains(text), "{error}");
}

#[tokio::test]
async fn a_passing_test_passes_and_only_it_is_run() {
    let hub = MockHub::start(&[("Adds", Outcome::Pass), ("Other", Outcome::Pass)]).await;
    let results = run(&hub, &["adds"]).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, TestStatus::Pass);
    assert_eq!(results[0].name, "adds");
    assert_eq!(results[0].duration_ms, Some(7));
    assert_eq!(
        hub.seen.calls("Initialize"),
        [vec![json!(COMPANY), json!(""), json!(0)]]
    );
    assert_eq!(
        hub.seen.calls("RunTests"),
        [vec![json!(CODEUNIT), json!(["adds"])]]
    );
}

#[tokio::test]
async fn a_failing_and_a_skipped_test_keep_the_text_of_the_server() {
    let hub = MockHub::start(&[
        (
            "Fails",
            Outcome::Fail("Expected 42, got 41.\r\nAL Callstack:"),
        ),
        ("Skips", Outcome::Skip("No permission.")),
    ])
    .await;
    let results = run(&hub, &["Fails", "Skips"]).await;
    assert_failed(&results[0], None, "Expected 42, got 41.\nAL Callstack:");
    assert_eq!(results[1].status, TestStatus::Skip);
    assert_eq!(results[1].error.as_deref(), Some("No permission."));
}

#[tokio::test]
async fn a_test_over_its_limit_is_stopped_and_the_completed_ones_keep_their_result() {
    let hub = MockHub::start(&[
        ("Adds", Outcome::Pass),
        ("Hangs", Outcome::Hang),
        ("Waits", Outcome::Pass),
    ])
    .await;
    let started = Instant::now();
    let results = run(&hub, &["Adds", "Hangs", "Waits"]).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(results[0].status, TestStatus::Pass);
    let timeout = Some(TestFailureKind::Timeout);
    assert_failed(&results[1], timeout, "did not finish within 300ms");
    assert_failed(&results[2], timeout, "did not start");
    hub.seen.wait_for("StopTestExecution").await;
    hub.seen.wait_for("closed").await;
}

#[tokio::test]
async fn the_limit_of_the_whole_run_covers_every_codeunit() {
    let hub = MockHub::start(&[("Hangs", Outcome::Hang)]).await;
    let tests = [
        test_id(CODEUNIT, Some("Hangs")),
        test_id(50200, Some("Later")),
    ];
    let server = server(hub.port).run_timeout(Duration::from_millis(300));
    let results = run_on(server, &tests, None).await;
    let timeout = Some(TestFailureKind::Timeout);
    assert_failed(&results[0], timeout, "ended while the test ran");
    assert_failed(&results[1], timeout, "before this test codeunit started");
    assert_eq!(hub.seen.calls("RunTests").len(), 1);
}

#[tokio::test]
async fn a_lost_connection_is_not_a_failed_assertion() {
    let hub = MockHub::start(&[
        ("Adds", Outcome::Pass),
        ("Drops", Outcome::Drop),
        ("Waits", Outcome::Pass),
    ])
    .await;
    let results = run(&hub, &["Adds", "Drops", "Waits"]).await;
    assert_eq!(results[0].status, TestStatus::Pass);
    let lost = Some(TestFailureKind::Disconnected);
    assert_failed(&results[1], lost, "lost while the test ran");
    assert_failed(&results[2], lost, "lost before the test started");
    assert_eq!(hub.seen.calls("RunTests").len(), 1, "no test runs again");
}

#[tokio::test]
async fn a_cancelled_run_stops_the_server_run_and_closes() {
    let hub = MockHub::start(&[("Hangs", Outcome::Hang)]).await;
    let (tx, rx) = mpsc::channel(64);
    let mode = LiveBcMode::on(server(hub.port));
    let run = tokio::spawn(async move {
        let tests = selection(&[test_id(CODEUNIT, Some("Hangs")), test_id(50200, None)]);
        mode.run(tests, RunOptions::default(), tx).await
    });
    hub.seen.wait_for("RunTests").await;
    drop(rx);
    let outcome = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("cancelling is bounded")
        .unwrap();
    assert!(matches!(outcome, Err(TestRunnerError::Cancelled)));
    hub.seen.wait_for("StopTestExecution").await;
    hub.seen.wait_for("closed").await;
    assert_eq!(hub.seen.calls("RunTests").len(), 1);
}

#[tokio::test]
async fn a_method_the_published_app_does_not_have_fails() {
    let hub = MockHub::start(&[("Adds", Outcome::Pass)]).await;
    let results = run(&hub, &["Adds", "New Test"]).await;
    assert_eq!(results[0].status, TestStatus::Pass);
    let kind = Some(TestFailureKind::NotReported);
    assert_failed(&results[1], kind, "Publish the current version");
}

#[tokio::test]
async fn fewer_results_than_requested_fail_the_missing_tests() {
    let hub = MockHub::start(&[
        ("A", Outcome::Pass),
        ("B", Outcome::Unreported),
        ("C", Outcome::Pass),
    ])
    .await;
    let results = run(&hub, &["A", "B", "C"]).await;
    let names: Vec<_> = results.iter().map(|result| result.name.as_str()).collect();
    assert_eq!(names, ["A", "B", "C"]);
    assert_eq!(results[0].status, TestStatus::Pass);
    assert_failed(
        &results[1],
        Some(TestFailureKind::NotReported),
        "sent no result for this test",
    );
    assert_eq!(results[2].status, TestStatus::Pass);
}

#[tokio::test]
async fn a_result_for_a_test_that_was_not_requested_is_refused() {
    let hub = MockHub::start(&[("A", Outcome::Renamed("Z"))]).await;
    let results = run(&hub, &["A"]).await;
    let kind = Some(TestFailureKind::Infrastructure);
    assert_failed(&results[0], kind, "'Z', which was not requested");
}

#[tokio::test]
async fn a_codeunit_the_server_does_not_have_fails() {
    let hub = MockHub::start(&[]).await;
    let results = run_on(server(hub.port), &[test_id(50200, Some("A"))], None).await;
    let kind = Some(TestFailureKind::NotReported);
    assert_failed(&results[0], kind, "codeunit with ID 50200 not found");
}

#[tokio::test]
async fn a_codeunit_without_known_methods_reports_the_tests_of_the_server() {
    let hub = MockHub::start(&[("A", Outcome::Pass), ("B", Outcome::Fail("no"))]).await;
    let results = run_on(server(hub.port), &[test_id(CODEUNIT, None)], None).await;
    let names: Vec<_> = results.iter().map(|result| result.name.as_str()).collect();
    assert_eq!(names, ["A", "B"]);
    assert_eq!(hub.seen.calls("RunTests")[0][1], json!([]));
}

#[tokio::test]
async fn every_codeunit_gets_its_own_session() {
    let hub = MockHub::start(&[("A", Outcome::Pass)]).await;
    let tests = [test_id(CODEUNIT, Some("A")), test_id(50200, Some("B"))];
    run_on(server(hub.port), &tests, None).await;
    assert_eq!(hub.seen.calls("Initialize").len(), 2);
}

#[tokio::test]
async fn a_wrong_company_runs_nothing_and_is_tried_once() {
    let hub = MockHub::start(&[("A", Outcome::Pass)]).await;
    let server = server(hub.port).company(Some("Nowhere".to_string()));
    let tests = [test_id(CODEUNIT, Some("A")), test_id(50200, Some("B"))];
    let results = run_on(server, &tests, None).await;
    for result in &results {
        assert_failed(
            result,
            Some(TestFailureKind::Infrastructure),
            "company 'Nowhere'",
        );
    }
    assert_eq!(results.len(), 2);
    assert_eq!(hub.seen.calls("Initialize").len(), 1);
    assert!(hub.seen.calls("RunTests").is_empty());
}

#[tokio::test]
async fn a_debug_context_leads_to_the_server_instance_of_the_debugger() {
    let hub = MockHub::start(&[("Adds", Outcome::Pass)]).await;
    let tests = [test_id(CODEUNIT, Some("Adds"))];
    let cookie = [vec![json!("ApplicationGatewayAffinity=a1b2c3")]];
    let server = server(hub.port).debug_context(Some("debugger-1@a1b2c3".to_string()));
    let results = run_on(server, &tests, None).await;
    assert_eq!(results[0].status, TestStatus::Pass);
    assert_eq!(hub.seen.calls("negotiate"), cookie);
    assert_eq!(hub.seen.calls("upgrade"), cookie);
    assert_eq!(hub.seen.calls("Initialize")[0][1], json!("debugger-1"));
}

#[tokio::test]
async fn a_server_that_is_down_is_missing_transport() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let results = run_on(server(port), &[test_id(CODEUNIT, Some("A"))], None).await;
    let kind = Some(TestFailureKind::Infrastructure);
    assert_failed(&results[0], kind, "could not reach the test runner");
}

fn cloud(tenant: &str, environment: &str) -> BcDebugConfig {
    BcDebugConfig {
        environment_type: "Sandbox".to_string(),
        environment_name: Some(environment.to_string()),
        tenant: tenant.to_string(),
        ..BcDebugConfig::default()
    }
}

#[tokio::test]
async fn production_and_an_undeclared_tenant_are_refused_before_a_server_exists() {
    let demo = tenant_guard::install_test_registry();
    let live = |config, allow| LiveServer::new(config, String::new(), allow).err();
    let declaration = tenant_guard::Declaration {
        tenant: Some(demo.to_string()),
        ..tenant_guard::Declaration::default()
    };
    tenant_guard::scope_declaration(declaration, async {
        let refusal = live(cloud(demo, "Production"), false);
        let refusal = refusal.expect("production is refused").to_string();
        assert!(refusal.contains("--allow-production"), "{refusal}");
        assert!(live(cloud(demo, "Production"), true).is_none());
        assert!(live(cloud(demo, "Sandbox"), false).is_none());
    })
    .await;
    tenant_guard::scope_declaration(tenant_guard::Declaration::default(), async {
        let refusal = live(cloud(demo, "Sandbox"), false);
        assert!(matches!(refusal, Some(TestRunnerError::TenantRefused(_))));
    })
    .await;
}
