//! `live: true` through the daemon, against a mock test runner hub.

use super::*;
use crate::server::scratch_config::ScratchConfig;
use al_protocol::jsonrpc::error_codes;
use mock_hub::{MockHub, Outcome, CODEUNIT, COMPANY};
use serde_json::json;

#[path = "../../../../../../al-test/tests/support/mock_hub.rs"]
mod mock_hub;

/// A project with one local test and the live tests of the mock hub, and the
/// launch configuration `launch`.
async fn project(dir: &tempfile::TempDir, launch: serde_json::Value) -> std::sync::Arc<Workspace> {
    let ws = std::sync::Arc::new(Workspace::new());
    crate::server::daemon::set_test_project_root(&ws, dir.path());
    let live = |name: &str| {
        format!(
            "    [Test]\n    procedure {name}()\n    var\n        Client: HttpClient;\n    begin\n    end;\n"
        )
    };
    for (file, source) in [
        (
            "Live.Codeunit.al",
            format!(
                "codeunit {CODEUNIT} \"Live Tests\"\n{{\n    Subtype = Test;\n\n{}\n{}\n{}}}\n",
                live("Adds"),
                live("Fails"),
                live("Hangs")
            ),
        ),
        (
            "Local.Codeunit.al",
            "codeunit 50101 \"Local Tests\"\n{\n    Subtype = Test;\n\n    [Test]\n    procedure Local()\n    begin\n    end;\n}\n"
                .to_string(),
        ),
    ] {
        let path = dir.path().join(file);
        std::fs::write(&path, &source).unwrap();
        ws.file_index.add_file(path, source);
    }
    let vscode = dir.path().join(".vscode");
    std::fs::create_dir_all(&vscode).unwrap();
    let launch = json!({"version": "0.2.0", "configurations": [launch]});
    std::fs::write(vscode.join("launch.json"), launch.to_string()).unwrap();
    ws
}

fn on_premises(port: u16) -> serde_json::Value {
    json!({
        "name": "Mock", "type": "al", "request": "launch",
        "environmentType": "OnPrem", "server": "http://127.0.0.1", "serverInstance": "BC",
        "port": port, "authentication": "AAD", "startupCompany": COMPANY,
    })
}

fn cloud(tenant: &str, environment: &str) -> serde_json::Value {
    json!({
        "name": "Cloud", "type": "al", "request": "launch",
        "environmentType": environment, "environmentName": environment, "tenant": tenant,
    })
}

fn params(methods: &[&str], extra: serde_json::Value) -> serde_json::Value {
    let mut params = json!({
        "codeunitIds": vec![CODEUNIT; methods.len()],
        "methodNames": methods,
        "timeoutMs": 300,
    });
    for (key, value) in extra.as_object().unwrap() {
        params[key] = value.clone();
    }
    params
}

/// `work` as a request that carries an access token.
async fn signed_in<F: std::future::Future>(work: F) -> F::Output {
    let credentials = al_bc::http_auth::Credentials {
        access_token: Some("token".to_string()),
        basic: None,
    };
    al_bc::http_auth::scope(credentials, work).await
}

async fn run(ws: &std::sync::Arc<Workspace>, params: &serde_json::Value) -> Response {
    signed_in(dispatch_tests_run_batch(ws, 1, params)).await
}

#[track_caller]
fn answer(response: Response) -> serde_json::Value {
    if let Some(error) = response.error {
        panic!("{}", error.message);
    }
    response
        .result
        .expect("a response has a result or an error")
}

#[track_caller]
fn refusal(response: Response, text: &str) {
    let error = response.error.expect("the run is refused");
    assert_eq!(error.code, error_codes::INVALID_PARAMS, "{}", error.message);
    assert!(error.message.contains(text), "{}", error.message);
}

#[tokio::test]
#[serial_test::serial]
async fn a_live_run_reports_the_outcomes_of_the_server() {
    let _config = ScratchConfig::new();
    let hub = MockHub::start(&[
        ("Adds", Outcome::Pass),
        ("Fails", Outcome::Fail("Expected 42, got 41.")),
        ("Hangs", Outcome::Hang),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(hub.port)).await;
    al_project::trust::grant(dir.path()).unwrap();

    let skipped = run(&ws, &params(&["Adds", "Fails"], json!({}))).await;
    let totals = answer(skipped)["totals"].clone();
    assert_eq!(totals["skipped"], 2, "{totals}");
    assert!(hub.seen.calls("negotiate").is_empty(), "nothing connects");

    let request = params(&["Adds", "Fails", "Hangs"], json!({"live": true}));
    let response = run(&ws, &request).await;
    let result = answer(response);
    let methods = result["summaries"][0]["methods"].as_array().unwrap();
    let outcome = |name: &str| {
        let method = methods.iter().find(|method| method["name"] == name);
        let method = method.unwrap_or_else(|| panic!("no {name} in {result}"));
        (method["status"].clone(), method["failureKind"].clone())
    };
    assert_eq!(outcome("Adds"), (json!("pass"), json!(null)));
    assert_eq!(outcome("Fails"), (json!("fail"), json!(null)));
    assert_eq!(outcome("Hangs"), (json!("fail"), json!("timeout")));
    assert_eq!(result["totals"]["failureKinds"], json!({"timeout": 1}));
}

#[tokio::test]
#[serial_test::serial]
async fn tests_run_passes_the_live_options_on() {
    let _config = ScratchConfig::new();
    let hub = MockHub::start(&[("Adds", Outcome::Pass)]).await;
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(hub.port)).await;
    al_project::trust::grant(dir.path()).unwrap();
    let params = json!({
        "codeunit": CODEUNIT, "method": "Adds", "config": "Mock", "live": true,
        "debugContext": "debugger-1",
    });
    let response = signed_in(dispatch_tests_run(&ws, 1, &params)).await;
    let result = answer(response);
    assert_eq!(result["result"]["passed"], 1, "{result}");
    assert_eq!(
        hub.seen.calls("Initialize"),
        [vec![json!(COMPANY), json!("debugger-1"), json!(0)]]
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_server_that_cannot_be_reached_is_not_a_failed_assertion() {
    let _config = ScratchConfig::new();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(port)).await;
    al_project::trust::grant(dir.path()).unwrap();
    let request = params(&["Adds"], json!({"live": true}));
    let response = run(&ws, &request).await;
    let result = answer(response);
    assert_eq!(
        result["totals"]["failureKinds"],
        json!({"infrastructure": 1})
    );
}

#[tokio::test]
#[serial_test::serial]
async fn live_options_without_live_are_refused() {
    let _config = ScratchConfig::new();
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(1)).await;
    for option in [
        json!({"allowProduction": true}),
        json!({"company": "CRONUS"}),
        json!({"debugContext": "x"}),
        json!({"liveTimeoutMs": 1000, "live": false}),
    ] {
        let response = run(&ws, &params(&["Adds"], option)).await;
        refusal(response, "needs 'live': true");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_debugger_without_a_live_test_is_refused() {
    let _config = ScratchConfig::new();
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(1)).await;
    let request = json!({"codeunitIds": [50101], "live": true, "debugContext": "x"});
    refusal(run(&ws, &request).await, "every selected test runs locally");
    let request = json!({"codeunitIds": [50101], "live": true});
    let result = answer(run(&ws, &request).await);
    assert_eq!(result["totals"]["passed"], 1);
}

/// The refusal comes before the sign-in: the project is not trusted and no
/// token is cached, and neither of those is what the answer names. The local
/// test of the same request does not run.
#[tokio::test]
#[serial_test::serial]
async fn a_refused_target_runs_nothing() {
    let _config = ScratchConfig::new();
    use al_bc::tenant_guard::{install_test_registry, REFUSAL_PREFIX};
    let demo = install_test_registry();
    for (tenant, environment, text) in [
        (demo, "Production", "allowProduction"),
        (
            "00000000-0000-4000-8000-000000000001",
            "Sandbox",
            REFUSAL_PREFIX,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ws = project(&dir, cloud(tenant, environment)).await;
        let request = json!({"codeunitIds": [CODEUNIT, 50101], "live": true});
        refusal(run(&ws, &request).await, text);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_client_that_leaves_ends_the_run() {
    let _config = ScratchConfig::new();
    let hub = MockHub::start(&[("Hangs", Outcome::Hang)]).await;
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(hub.port)).await;
    al_project::trust::grant(dir.path()).unwrap();
    let (left, gone) = tokio::sync::watch::channel(false);
    let mut request = params(&["Hangs"], json!({"live": true}));
    request["timeoutMs"] = json!(60_000);
    let (response, ()) = tokio::join!(for_client(gone, run(&ws, &request)), async {
        hub.seen.wait_for("RunTests").await;
        left.send_replace(true);
    });
    let error = response.error.expect("a cancelled run is an error");
    assert_eq!(error.code, error_codes::REQUEST_CANCELLED);
    hub.seen.wait_for("closed").await;
}

/// The launch configuration comes with the repository, so a project nobody
/// trusted does not get a token sent to the server it names.
#[tokio::test]
#[serial_test::serial]
async fn an_untrusted_project_gets_no_connection() {
    let _config = ScratchConfig::new();
    let hub = MockHub::start(&[("Adds", Outcome::Pass)]).await;
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(hub.port)).await;
    let request = params(&["Adds"], json!({"live": true}));
    refusal(run(&ws, &request).await, "trust");
    assert!(hub.seen.calls("negotiate").is_empty());
}

/// The tests a live run sends to the server are the ones the router
/// classifies as live BC, the same classification `test-classify` prints.
/// The local test of the project is not sent, and every live method is.
#[tokio::test]
#[serial_test::serial]
async fn the_tests_sent_to_the_server_are_the_ones_classified_live() {
    let _config = ScratchConfig::new();
    let hub = MockHub::start(&[
        ("Adds", Outcome::Pass),
        ("Fails", Outcome::Fail("Expected 42, got 41.")),
        ("Hangs", Outcome::Hang),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ws = project(&dir, on_premises(hub.port)).await;
    al_project::trust::grant(dir.path()).unwrap();

    let mut classified_live = std::collections::BTreeSet::new();
    let mut classified_local = std::collections::BTreeSet::new();
    for result in al_test::router::classify_all(&ws).unwrap() {
        let key = (result.codeunit_id, result.method_name.to_lowercase());
        if result.decision == al_test::router::RoutingDecision::LiveBc {
            classified_live.insert(key);
        } else {
            classified_local.insert(key);
        }
    }
    assert_eq!(classified_live.len(), 3, "{classified_live:?}");
    assert_eq!(classified_local.len(), 1, "{classified_local:?}");

    let request = json!({
        "codeunitIds": [CODEUNIT, CODEUNIT, CODEUNIT, 50101],
        "methodNames": ["Adds", "Fails", "Hangs", "Local"],
        "timeoutMs": 300,
        "live": true,
    });
    let result = answer(run(&ws, &request).await);

    let mut sent = std::collections::BTreeSet::new();
    for call in hub.seen.calls("RunTests") {
        let codeunit = i32::try_from(call[0].as_i64().unwrap()).unwrap();
        for method in call[1].as_array().unwrap() {
            sent.insert((codeunit, method.as_str().unwrap().to_lowercase()));
        }
    }
    assert_eq!(sent, classified_live, "{result}");
    let reported_live: std::collections::BTreeSet<_> = result["routing"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|route| route["runsLocally"] == false)
        .map(|route| {
            let codeunit = i32::try_from(route["codeunitId"].as_i64().unwrap()).unwrap();
            (
                codeunit,
                route["methodName"].as_str().unwrap().to_lowercase(),
            )
        })
        .collect();
    assert_eq!(reported_live, classified_live, "{result}");
    let local = result["summaries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|summary| summary["id"] == 50101)
        .unwrap_or_else(|| panic!("no local summary in {result}"));
    assert_eq!(local["methods"][0]["status"], "pass", "{result}");
}
