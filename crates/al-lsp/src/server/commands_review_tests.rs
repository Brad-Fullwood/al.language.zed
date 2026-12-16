//! Tests for the area A2 review fixes in the editor commands.

use super::*;

/// A language server with a project of one file in `root`. The project has no
/// launch configuration.
async fn lens_service(
    root: &std::path::Path,
    source: &str,
) -> tower_lsp::LspService<crate::server::AlLsp> {
    // The client socket is dropped, so a request to the editor fails at once.
    // A socket that is read and never answered leaves a request that is awaited
    // waiting, for example the symbol download prompt of `initialize_workspace`.
    let (service, _) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    let server = service.inner();
    std::fs::write(
        root.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Lens","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    std::fs::write(root.join("LensTests.al"), source).unwrap();
    crate::server::workspace::initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(Url::from_directory_path(root).unwrap()),
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    )
    .await
    .expect("workspace initializes");
    service
}

/// The Run Test lens runs a local test and stores its result,
/// with no launch configuration in the project.
#[tokio::test]
async fn run_test_runs_a_local_test_without_a_launch_configuration() {
    let root = tempfile::tempdir().unwrap();
    let source = "codeunit 50100 \"Lens Tests\"\n{\n    Subtype = Test;\n\n    [Test]\n    procedure AddsUp()\n    var\n        Total: Integer;\n    begin\n        Total := 1 + 1;\n        if Total <> 2 then\n            Error('wrong total');\n    end;\n}\n";
    let service = lens_service(root.path(), source).await;
    let server = service.inner();

    let result = run_test(
        server,
        &[serde_json::json!({"codeunitId": 50100, "methodName": "AddsUp"})],
    )
    .await;

    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["totals"]["passed"], 1, "{result}");
    let store = server
        .workspace
        .test_results
        .read()
        .unwrap()
        .clone()
        .expect("the run opens the results store");
    let last = store.last_for(50100, "AddsUp").await.unwrap();
    assert!(last.is_some_and(|record| record.status == al_test::TestStatus::Pass));
}

#[test]
fn a_lens_run_says_why_a_test_has_no_verdict() {
    let one = |status: &str, kind: Option<&str>| {
        serde_json::json!({
            "totals": {
                "total": 1, "passed": 0,
                "failed": u8::from(status == "fail"), "skipped": u8::from(status == "skip"),
            },
            "summaries": [{"methods": [
                {"name": "Posts", "status": status, "error": "the reason", "failureKind": kind},
            ]}],
        })
    };
    for (result, level, text) in [
        (
            one("skip", None),
            MessageType::WARNING,
            "Test 'Posts': the reason",
        ),
        (one("fail", None), MessageType::ERROR, "Test 'Posts' failed"),
        (
            one("fail", Some("timeout")),
            MessageType::ERROR,
            "Test 'Posts' timed out: the reason",
        ),
        (
            one("fail", Some("disconnected")),
            MessageType::ERROR,
            "Test 'Posts' lost its connection to Business Central: the reason",
        ),
        (
            one("fail", Some("infrastructure")),
            MessageType::ERROR,
            "Test 'Posts' did not reach Business Central: the reason",
        ),
        (
            one("fail", Some("notReported")),
            MessageType::ERROR,
            "Test 'Posts' has no result: the reason",
        ),
    ] {
        assert_eq!(
            run_test_message("Posts", &result),
            (level, text.to_string())
        );
    }
}

/// `al.runLiveTests` is what sends a live test of the lens to a server. This
/// project has no launch configuration, so the run stops there.
#[tokio::test]
async fn the_setting_decides_whether_the_lens_runs_live_tests() {
    let root = tempfile::tempdir().unwrap();
    let source = "codeunit 50100 \"Live Tests\"\n{\n    Subtype = Test;\n\n    [Test]\n    procedure CallsHttp()\n    var\n        Client: HttpClient;\n    begin\n    end;\n}\n";
    let service = lens_service(root.path(), source).await;
    let server = service.inner();
    let target = serde_json::json!({"codeunitId": 50100, "methodName": "CallsHttp"});
    let result = run_test(server, std::slice::from_ref(&target)).await;
    assert_eq!(result["totals"]["skipped"], 1, "{result}");

    server.workspace.config.write().await.run_live_tests = true;
    let result = run_test(server, &[target]).await;
    assert_eq!(result["status"], "failed", "{result}");
    let error = result["error"].as_str().unwrap_or_default();
    assert!(error.contains("No debug configuration found"), "{error}");
}

/// A report that runs past its timeout is killed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_timed_out_report_process_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let child = report_command(
        std::path::Path::new("sleep"),
        &["30".to_string()],
        dir.path(),
    )
    .spawn()
    .expect("sleep starts");
    let pid = child.id().expect("pid");
    let waited = wait_for_report(child, std::time::Duration::from_millis(100), "sleep 30").await;
    let error = waited.expect_err("sleep 30 outlives the timeout");
    assert!(error.contains("did not finish"), "{error}");

    let mut gone = false;
    for _ in 0..50 {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(')').next().map(|rest| rest.trim().to_string()));
        if state.as_deref().is_none_or(|rest| rest.starts_with('Z')) {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(gone, "the report process was not killed");
}
