//! The `snapshot` daemon method against a wiremock Business Central server.
//! The launch configuration is OnPrem with `snapshotPort` at the mock and the
//! requests carry an `accessToken`, so no real token path runs.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use al_bc::snapshot::state::{now_secs, SessionRecord, SessionStore};
use al_protocol::jsonrpc::error_codes;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::{dispatch_snapshot, TEST_AUTOMATION_BASE, TEST_STORE};

const TOKEN: &str = "FAKE-TEST-TOKEN-0123456789";
const COOKIE: &str = "abcdefghij0123456789AB%3D%3D";
static SYNTHETIC_ZIP: std::sync::LazyLock<Vec<u8>> =
    std::sync::LazyLock::new(al_bc::snapshot::archive::test_support::synthetic_zip);

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: PathBuf,
    workspace: al_workspace::Workspace,
    server: MockServer,
}

const CDX_TENANT: &str = "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d";

async fn env_with(environment_type: &str) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(root.join(".vscode")).unwrap();
    let server = MockServer::start().await;
    let port = server.address().port();
    let mut configuration = json!({
        "name": "Local",
        "type": "al",
        "request": "launch",
        "environmentType": environment_type,
        "server": "http://127.0.0.1",
        "serverInstance": "BC",
        "authentication": "AAD",
        "tenant": if environment_type == "OnPrem" { "default" } else { CDX_TENANT },
        "snapshotPort": port,
    });
    al_bc::tenant_guard::install_test_registry();
    if environment_type != "OnPrem" {
        configuration["environmentName"] = json!("Live");
    }
    std::fs::write(
        root.join(".vscode/launch.json"),
        json!({ "configurations": [configuration] }).to_string(),
    )
    .unwrap();
    let store = dir.path().join("store");
    TEST_STORE.with(|cell| *cell.borrow_mut() = Some(store.clone()));
    TEST_AUTOMATION_BASE.with(|cell| *cell.borrow_mut() = None);
    let workspace = al_workspace::Workspace::new();
    crate::server::daemon::set_test_project_root(&workspace, &root);
    Env {
        _dir: dir,
        root,
        store,
        workspace,
        server,
    }
}

async fn env() -> Env {
    env_with("OnPrem").await
}

async fn call(env: &Env, params: Value) -> al_protocol::jsonrpc::Response {
    dispatch_snapshot(&env.workspace, 7, &params).await
}

async fn ok(env: &Env, params: Value) -> Value {
    let response = call(env, params).await;
    if let Some(error) = &response.error {
        panic!("snapshot call failed: {error:?}");
    }
    response.result.unwrap()
}

async fn err(env: &Env, params: Value) -> (i32, String) {
    let response = call(env, params).await;
    let error = response.error.expect("an error");
    (error.code, error.message)
}

async fn mock_attach(env: &Env, kind: &str) {
    Mock::given(method("POST"))
        .and(path("/BC/snapshotdebugger/attach"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "Set-Cookie",
                    format!("ApplicationGatewayAffinity={COOKIE}; Path=/"),
                )
                .set_body_string(kind),
        )
        .mount(&env.server)
        .await;
}

async fn mock_op(env: &Env, op: &str, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(format!("/BC/snapshotdebugger/{op}")))
        .respond_with(response)
        .mount(&env.server)
        .await;
}

fn start_params() -> Value {
    json!({
        "cmd": "start",
        "config": "Local",
        "snaps": ["codeunit:50100:10?Amount > 1"],
        "breakOnNext": "WebClient",
        "accessToken": TOKEN,
    })
}

async fn requests(env: &Env) -> Vec<Request> {
    env.server.received_requests().await.unwrap()
}

fn store_text(store: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(store).unwrap() {
        text.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    text
}

#[tokio::test]
async fn start_attaches_and_saves_a_record_without_the_token() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let result = ok(&env, start_params()).await;
    assert_eq!(result["attachKind"], "NextSessionOnTenant");
    let context = result["debuggingContext"].as_str().unwrap();
    assert!(al_bc::bc_client::is_guid(context));
    let point = &result["snappoints"][0];
    assert_eq!(point["objectType"], "Codeunit");
    assert_eq!(point["id"], 50100);
    assert_eq!(point["line"], 10);
    assert_eq!(point["condition"], "Amount > 1");
    assert_eq!(point["origin"], "object id");
    // The mock is OnPrem and no automation base is set, so the check is skipped with a note.
    assert!(result["warnings"][0]
        .as_str()
        .unwrap()
        .contains("not checked"));

    let sent = requests(&env).await;
    assert_eq!(sent.len(), 1);
    let body = String::from_utf8_lossy(&sent[0].body).to_string();
    assert!(body.contains("\"ObjectNumber\":50100"), "{body}");
    assert!(body.contains("\"Line\":9"), "{body}");
    assert!(body.contains("Amount > 1"), "{body}");
    assert_eq!(
        sent[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {TOKEN}")
    );

    let saved = SessionStore::at(&env.store).load(context).unwrap().unwrap();
    assert_eq!(saved.affinity_cookie.as_deref(), Some(COOKIE));
    assert_eq!(saved.configuration_name.as_deref(), Some("Local"));
    assert_eq!(saved.client_type, "WebClient");
    assert_eq!(saved.snappoints[0].line0, 9);
    assert_eq!(saved.project_root, env.root);
    assert!(!store_text(&env.store).contains(TOKEN), "token was stored");
}

#[tokio::test]
async fn start_validates_its_parameters() {
    let env = env().await;
    for (patch, needle) in [
        (json!({ "breakOnNext": null }), "breakOnNext"),
        (json!({ "breakOnNext": "Sometimes" }), "breakOnNext"),
        (json!({ "snaps": ["codeunit:22"] }), "line"),
        (json!({ "verbosity": "loud" }), "verbosity"),
        (json!({ "sessionId": -3 }), "sessionId"),
        (json!({ "config": "Nope" }), "not found"),
    ] {
        let mut params = start_params();
        for (key, value) in patch.as_object().unwrap() {
            params[key] = value.clone();
        }
        let (code, message) = err(&env, params).await;
        assert_eq!(code, error_codes::INVALID_PARAMS, "{message}");
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(requests(&env).await.is_empty());
}

#[tokio::test]
async fn production_is_refused_unless_allowed() {
    let env = env_with("Production").await;
    let (code, message) = err(&env, start_params()).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(message.contains("allow_production"), "{message}");
    assert!(requests(&env).await.is_empty());
    assert!(!env.store.exists());
}

/// A request token for another tenant is refused before any request, as a
/// token from the environment is.
#[tokio::test]
async fn start_refuses_a_request_token_for_another_tenant() {
    let env = env_with("Sandbox").await;
    let other_tenant = "99999999-8888-4777-8666-555555555555";
    let mut params = start_params();
    params["accessToken"] = json!(al_bc::http_auth::test_jwt(&json!({ "tid": other_tenant })));
    let (code, message) = err(&env, params).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains(other_tenant) && message.contains(CDX_TENANT),
        "{message}"
    );
    assert!(requests(&env).await.is_empty());
    // The record reserved before the token check is removed again.
    assert!(SessionStore::at(&env.store).list().unwrap().is_empty());
}

#[tokio::test]
async fn status_reports_seconds_since_started_and_the_eight_minute_warning() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let context = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Started"),
    )
    .await;

    let first = ok(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(first["debuggingContext"], context.as_str());
    assert_eq!(first["status"], "Started");
    assert_eq!(first["secondsSinceStarted"], 0);
    assert_eq!(first["warnings"].as_array().unwrap().len(), 0);

    let store = SessionStore::at(&env.store);
    let mut record = store.load(&context).unwrap().unwrap();
    assert_eq!(record.last_status.as_deref(), Some("Started"));
    record.started_at = Some(now_secs() - 500);
    store.save(&record).unwrap();
    let late = ok(
        &env,
        json!({ "cmd": "status", "context": context, "accessToken": TOKEN }),
    )
    .await;
    assert!(late["secondsSinceStarted"].as_u64().unwrap() >= 500);
    let warning = late["warnings"][0].as_str().unwrap();
    assert!(warning.contains("10 minutes"), "{warning}");

    let sent = requests(&env).await;
    let status_request = sent.last().unwrap();
    let query = status_request.url.query().unwrap();
    assert!(
        query.contains("applicationgatewayaffinity=abcdefghij0123456789AB%253D%253D"),
        "{query}"
    );
    assert!(!store_text(&env.store).contains(TOKEN));
}

#[tokio::test]
async fn status_refuses_when_the_configuration_now_points_elsewhere() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    let launch = env.root.join(".vscode/launch.json");
    let edited = std::fs::read_to_string(&launch)
        .unwrap()
        .replace("\"default\"", "\"other-tenant\"");
    std::fs::write(&launch, edited).unwrap();
    let (code, message) = err(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("tenant or environment changed"),
        "{message}"
    );
    assert_eq!(requests(&env).await.len(), 1, "only the attach was sent");
}

#[tokio::test]
async fn status_without_a_session_asks_for_start() {
    let env = env().await;
    let (code, message) = err(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(message.contains("snapshot start"), "{message}");
}

#[tokio::test]
async fn finish_writes_into_the_snapshots_folder_and_updates_the_record() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let context = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    let result = ok(&env, json!({ "cmd": "finish", "accessToken": TOKEN })).await;
    assert_eq!(result["empty"], false);
    assert_eq!(result["bytes"], SYNTHETIC_ZIP.len());
    assert!(result["cpuProfilePath"].is_null());
    let zip = PathBuf::from(result["zipPath"].as_str().unwrap());
    assert_eq!(
        zip,
        env.root.join(".snapshots").join(format!("{context}.zip"))
    );
    assert_eq!(std::fs::read(&zip).unwrap(), *SYNTHETIC_ZIP);
    let record = SessionStore::at(&env.store)
        .load(&context)
        .unwrap()
        .unwrap();
    assert_eq!(record.zip_path.as_deref(), Some(zip.as_path()));
    assert!(record.finished_at.is_some());

    // The saved zip reads back through show.
    let shown = ok(
        &env,
        json!({ "cmd": "show", "path": zip.to_str().unwrap() }),
    )
    .await;
    assert!(shown["text"].as_str().unwrap().contains("== Stop 1"));
}

#[tokio::test]
async fn finish_to_a_folder_inside_the_project_and_refusing_one_outside() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    let outside = env.root.parent().unwrap().join("elsewhere");
    let (code, message) = err(
        &env,
        json!({ "cmd": "finish", "outputDir": outside.to_str().unwrap(), "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(code, error_codes::PATH_NOT_AUTHORIZED);
    assert!(message.contains("outside the project"), "{message}");
    assert!(!outside.exists());
    assert_eq!(requests(&env).await.len(), 1, "no finish request was sent");

    let inside = env.root.join("captures");
    let result = ok(
        &env,
        json!({ "cmd": "finish", "outputDir": inside.to_str().unwrap(), "accessToken": TOKEN }),
    )
    .await;
    assert!(result["zipPath"]
        .as_str()
        .unwrap()
        .starts_with(inside.to_str().unwrap()));
}

#[tokio::test]
async fn finish_takes_a_relative_output_folder_from_the_project_root() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    let (code, message) = err(
        &env,
        json!({ "cmd": "finish", "outputDir": "../elsewhere", "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(code, error_codes::PATH_NOT_AUTHORIZED);
    assert!(message.contains("outside the project"), "{message}");
    let result = ok(
        &env,
        json!({ "cmd": "finish", "outputDir": "relative-captures", "accessToken": TOKEN }),
    )
    .await;
    let inside = env.root.join("relative-captures");
    assert!(result["zipPath"]
        .as_str()
        .unwrap()
        .starts_with(inside.to_str().unwrap()));
}

#[tokio::test]
async fn an_empty_finish_says_nothing_was_recorded() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(&env, "finish", ResponseTemplate::new(200)).await;
    let result = ok(&env, json!({ "cmd": "finish", "accessToken": TOKEN })).await;
    assert_eq!(result["empty"], true);
    assert!(result["zipPath"].is_null());
    let message = result["message"].as_str().unwrap();
    assert!(message.contains("nothing hit a snappoint"), "{message}");
    assert!(!env.root.join(".snapshots").exists());
}

#[tokio::test]
async fn a_404_on_finish_gives_the_not_found_message_with_the_correlation_id() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(&env, "finish", ResponseTemplate::new(404)).await;
    let (_, message) = err(&env, json!({ "cmd": "finish", "accessToken": TOKEN })).await;
    assert!(
        message.contains("no longer knows this debugging context"),
        "{message}"
    );
    assert!(message.contains("(request "), "{message}");
}

#[tokio::test]
async fn list_answers_the_records_without_cookies() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    let result = ok(&env, json!({ "cmd": "list" })).await;
    let sessions = result["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["debuggingContext"], first.as_str());
    assert!(sessions[0].get("affinityCookie").is_none());
    assert!(!result.to_string().contains(COOKIE));
    let empty_env = Env {
        store: env.store.join("none"),
        ..env
    };
    TEST_STORE.with(|cell| *cell.borrow_mut() = Some(empty_env.store.clone()));
    let none = ok(&empty_env, json!({ "cmd": "list" })).await;
    assert_eq!(none["sessions"].as_array().unwrap().len(), 0);
}

fn project_zip(env: &Env) -> PathBuf {
    let path = env.root.join("sample.zip");
    std::fs::write(&path, SYNTHETIC_ZIP.as_slice()).unwrap();
    path
}

#[tokio::test]
async fn show_renders_text_filters_and_json() {
    let env = env().await;
    let zip = project_zip(&env);
    let path = zip.to_str().unwrap();

    let all = ok(&env, json!({ "cmd": "show", "path": path })).await;
    let text = all["text"].as_str().unwrap();
    assert!(
        text.contains("== Stop 1: Page 42 \"Sales Order\" line 2569"),
        "{text}"
    );
    assert!(text.contains("Error capture 2"), "{text}");

    let one = ok(
        &env,
        json!({ "cmd": "show", "path": path, "stop": 1, "vars": "Rec", "fields": ["Name", "Amount"] }),
    )
    .await;
    let text = one["text"].as_str().unwrap();
    assert!(
        !text.contains("Error capture") && !text.contains("Locals:"),
        "{text}"
    );
    assert!(text.contains("Name = 'Stark'"), "{text}");

    let as_json = ok(
        &env,
        json!({ "cmd": "show", "path": path, "json": true, "stop": 2 }),
    )
    .await;
    let stops = as_json["stops"].as_array().unwrap();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["kind"], "error");

    let (code, _) = err(&env, json!({ "cmd": "show" })).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    let junk = env.root.join("junk.zip");
    std::fs::write(&junk, b"not a zip").unwrap();
    let (code, message) = err(
        &env,
        json!({ "cmd": "show", "path": junk.to_str().unwrap() }),
    )
    .await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(message.contains("cannot read"), "{message}");
}

#[tokio::test]
async fn unknown_and_missing_commands_are_invalid_params() {
    let env = env().await;
    let (code, message) = err(&env, json!({ "cmd": "download" })).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(message.contains("download"), "{message}");
    let (code, _) = err(&env, json!({})).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
}

async fn mock_automation(env: &Env, base_app: Value) -> String {
    let company = "11111111-aaaa-bbbb-cccc-000000000001";
    let get = |p: String| Mock::given(method("GET")).and(path(p));
    get("/companies".to_string())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "value": [{ "id": company }] })),
        )
        .mount(&env.server)
        .await;
    get(format!("/companies({company})/users"))
        .and(query_param("$filter", "userName eq 'ALICE'"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({ "value": [{ "userSecurityId": "aaaaaaaa-0000-0000-0000-00000000000a" }] }),
        ))
        .mount(&env.server)
        .await;
    get(format!("/companies({company})/extensions"))
        .respond_with(base_app_response(base_app))
        .mount(&env.server)
        .await;
    env.server.uri()
}

fn base_app_response(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

fn write_base_app(dir: &Path, version: &str) {
    let manifest = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Package><App Id="id-base" Name="Base Application" Publisher="Microsoft" Version="{version}" /></Package>"#
    );
    let mut data = b"NAVX".to_vec();
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(&[0u8; 32]);
    let mut buffer = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buffer));
        zip.start_file("NavxManifest.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    data.extend_from_slice(&buffer);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("Microsoft_Base Application.app"), data).unwrap();
}

#[tokio::test]
async fn a_user_name_is_resolved_and_a_base_app_mismatch_warns() {
    let env = env().await;
    mock_attach(&env, "NextSessionForUserOnTenant").await;
    let base = mock_automation(
        &env,
        json!({ "value": [{ "versionMajor": 29, "versionMinor": 0, "versionBuild": 111, "versionRevision": 2 }] }),
    )
    .await;
    TEST_AUTOMATION_BASE.with(|cell| *cell.borrow_mut() = Some(base));
    write_base_app(&env.root.join(".alpackages"), "28.0.0.0");

    let mut params = start_params();
    params["userId"] = json!("ALICE");
    let result = ok(&env, params).await;
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(warning.contains("BaseApp 29.0.111.2"), "{warning}");
    assert!(
        warning.contains(".alpackages BaseApp is 28.0.0.0"),
        "{warning}"
    );

    let attach = requests(&env)
        .await
        .into_iter()
        .find(|r| r.url.path().ends_with("/attach"))
        .unwrap();
    let query = attach.url.query().unwrap();
    assert!(
        query.contains("userid=aaaaaaaa-0000-0000-0000-00000000000a"),
        "{query}"
    );
    let body = String::from_utf8_lossy(&attach.body).to_string();
    assert!(
        body.contains("\"UserId\":\"aaaaaaaa-0000-0000-0000-00000000000a\""),
        "{body}"
    );
    let record = SessionStore::at(&env.store)
        .load(result["debuggingContext"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        record.user_id.as_deref(),
        Some("aaaaaaaa-0000-0000-0000-00000000000a")
    );
}

#[tokio::test]
async fn the_version_lookup_runs_before_the_attach() {
    // Live finding process-01: the lookup is a service tier request of the same
    // user. After a WebServiceClient attach it was the next session on the
    // tenant, so the server ended the session and status answered 404.
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let base = mock_automation(
        &env,
        json!({ "value": [{ "versionMajor": 29, "versionMinor": 0, "versionBuild": 111, "versionRevision": 2 }] }),
    )
    .await;
    TEST_AUTOMATION_BASE.with(|cell| *cell.borrow_mut() = Some(base));
    ok(&env, start_params()).await;
    let paths: Vec<String> = requests(&env)
        .await
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    let lookup = paths.iter().position(|p| p.ends_with("/extensions"));
    let attach = paths.iter().position(|p| p.ends_with("/attach"));
    assert!(lookup.is_some() && attach.is_some(), "{paths:?}");
    assert!(lookup < attach, "{paths:?}");
    // Nothing follows the attach.
    assert_eq!(attach, Some(paths.len() - 1), "{paths:?}");
}

#[tokio::test]
async fn a_failed_version_lookup_is_a_warning_and_an_unknown_user_is_an_error() {
    let env = env().await;
    mock_attach(&env, "NextSessionForUserOnTenant").await;
    let base = mock_automation(&env, json!({ "value": [] })).await;
    TEST_AUTOMATION_BASE.with(|cell| *cell.borrow_mut() = Some(base));

    let result = ok(&env, start_params()).await;
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("Base Application version not checked"),
        "{warning}"
    );

    let mut params = start_params();
    params["userId"] = json!("BOB");
    let (code, message) = err(&env, params).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(message.contains("BOB"), "{message}");
}

#[tokio::test]
async fn start_defaults_to_snappoint_verbosity_and_needs_no_snappoints() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let mut params = start_params();
    params.as_object_mut().unwrap().remove("snaps");
    let result = ok(&env, params).await;
    assert_eq!(result["snappoints"], json!([]));
    let sent = requests(&env).await;
    let body = String::from_utf8_lossy(&sent[0].body).to_string();
    // SnapPoint is 0, so the field is omitted. No recording covers an empty
    // list, so it is sent as [].
    assert!(!body.contains("SnapshotVerbosity"), "{body}");
    assert!(body.contains("\"SourceBreakpointLocations\":[]"), "{body}");
    let context = result["debuggingContext"].as_str().unwrap();
    let saved = SessionStore::at(&env.store).load(context).unwrap().unwrap();
    assert_eq!(saved.verbosity, "SnapPoint");
}

#[tokio::test]
async fn full_verbosity_is_sent_when_asked_for() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let mut params = start_params();
    params["verbosity"] = json!("full");
    ok(&env, params).await;
    let body = String::from_utf8_lossy(&requests(&env).await[0].body).to_string();
    assert!(body.contains("\"SnapshotVerbosity\":1"), "{body}");
}

#[tokio::test]
async fn finish_writes_a_gitignore_into_the_default_dir_it_creates() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    ok(&env, json!({ "cmd": "finish", "accessToken": TOKEN })).await;
    let ignore = env.root.join(".snapshots/.gitignore");
    assert_eq!(std::fs::read_to_string(ignore).unwrap(), "*\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_default_snapshots_dir_that_links_out_of_the_project_is_refused() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    let outside = env.root.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, env.root.join(".snapshots")).unwrap();
    let (_, message) = err(&env, json!({ "cmd": "finish", "accessToken": TOKEN })).await;
    assert!(message.contains("outside the project"), "{message}");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(requests(&env).await.len(), 1, "no finish request was sent");
}

// Profiling over the snapshot debugger. The attach body and the sampling zip
// below are built from the decompiled types (SnapshotDebuggerAttachPayloadWrapper,
// CpuProfileGenerator, CpuProfile). No real profiling capture exists yet:
// replace these fixtures with a CDX capture when one is recorded.

use crate::server::daemon::build_dispatch::dispatch_profiling;

const MEASURED_PROFILE: &[u8] =
    include_bytes!("../../../../al-types/src/testdata/cdx-sampling.alcpuprofile");

fn profile_zip(ctx: &str, entry: Option<&str>) -> Vec<u8> {
    profile_zip_with(ctx, entry, MEASURED_PROFILE)
}

fn profile_zip_with(ctx: &str, entry: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let name = entry.map_or_else(|| "other.txt".to_string(), |e| format!("{ctx}{e}"));
    writer
        .start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(body).unwrap();
    writer.finish().unwrap().into_inner()
}

async fn profiling_ok(env: &Env, params: Value) -> Value {
    let response = dispatch_profiling(&env.workspace, 9, &params).await;
    if let Some(error) = &response.error {
        panic!("profiling call failed: {error:?}");
    }
    response.result.unwrap()
}

async fn profiling_err(env: &Env, params: Value) -> (i32, String) {
    let error = dispatch_profiling(&env.workspace, 9, &params)
        .await
        .error
        .expect("an error");
    (error.code, error.message)
}

async fn mock_metadata(env: &Env, version: &str) {
    Mock::given(method("GET"))
        .and(path("/BC/snapshotdebugger/snapshotendpointmetadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "webApiVersion": version })))
        .mount(&env.server)
        .await;
}

async fn attach_body(env: &Env) -> Value {
    let sent = requests(env).await;
    let attach = sent
        .iter()
        .find(|r| r.url.path().ends_with("/attach"))
        .expect("an attach request");
    serde_json::from_slice(&attach.body).unwrap()
}

fn profile_start_params(extra: Value) -> Value {
    let mut params = json!({ "cmd": "start", "config": "Local", "accessToken": TOKEN });
    for (key, value) in extra.as_object().unwrap() {
        params[key] = value.clone();
    }
    params
}

#[tokio::test]
async fn profile_start_attaches_with_execution_context_2_and_sampling_kind() {
    let env = env().await;
    mock_metadata(&env, "3.0").await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let result = profiling_ok(&env, profile_start_params(json!({}))).await;
    let context = result["debuggingContext"].as_str().unwrap().to_string();
    assert_eq!(result["status"], "profiling");
    assert_eq!(result["profile"], "Sampling");
    assert_eq!(result["samplingIntervalMs"], 100);
    let body = attach_body(&env).await;
    assert_eq!(
        body,
        json!({
            "DebuggingContext": context,
            "ClientType": 1,
            "SourceBreakpointLocations": [],
            "SessionId": -1,
            "ExecutionContext": 2,
            "Kind": 1,
            "SamplingInterval": 100,
        })
    );
    let saved = SessionStore::at(&env.store)
        .load(&context)
        .unwrap()
        .unwrap();
    assert_eq!(saved.profile.as_deref(), Some("Sampling"));
    assert!(!store_text(&env.store).contains(TOKEN), "token was stored");
}

#[tokio::test]
async fn profile_start_instrumentation_sends_kind_0_without_an_interval() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    profiling_ok(
        &env,
        profile_start_params(json!({ "kind": "instrumentation" })),
    )
    .await;
    let body = attach_body(&env).await;
    assert_eq!(body["ExecutionContext"], 2);
    assert_eq!(body["Kind"], 0);
    assert!(body.get("SamplingInterval").is_none(), "{body}");
    // Instrumentation does not need the sampling version, so no metadata call.
    assert!(requests(&env)
        .await
        .iter()
        .all(|r| !r.url.path().ends_with("snapshotendpointmetadata")));
    let (code, _) = profiling_err(
        &env,
        profile_start_params(json!({ "kind": "instrumentation", "interval": 50 })),
    )
    .await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
}

#[tokio::test]
async fn profile_start_sampling_is_refused_below_api_version_3() {
    let env = env().await;
    mock_metadata(&env, "2.1").await;
    mock_attach(&env, "UserSession").await;
    let (code, message) = profiling_err(&env, profile_start_params(json!({}))).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(message.contains("3.0"), "{message}");
    assert!(requests(&env)
        .await
        .iter()
        .all(|r| !r.url.path().ends_with("/attach")));
}

#[tokio::test]
async fn profile_status_and_stop_extract_the_alcpuprofile_from_the_zip() {
    let env = env().await;
    mock_metadata(&env, "3.0").await;
    mock_attach(&env, "UserSession").await;
    let context = profiling_ok(&env, profile_start_params(json!({ "interval": 50 }))).await
        ["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(attach_body(&env).await["SamplingInterval"], 50);

    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Initialized"),
    )
    .await;
    let status = profiling_ok(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(status["debuggingContext"], context);
    assert_eq!(status["status"], "Initialized");

    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200)
            .insert_header("ETag", "\"Sampling\"")
            .set_body_bytes(profile_zip(&context, Some(".alcpuprofile"))),
    )
    .await;
    let stop = profiling_ok(&env, json!({ "cmd": "stop", "accessToken": TOKEN })).await;
    assert_eq!(stop["empty"], false);
    assert_eq!(stop["state"], "measured");
    let profile = PathBuf::from(stop["profilePath"].as_str().unwrap());
    assert_eq!(
        profile,
        env.root
            .join(".snapshots")
            .join(format!("{context}.alcpuprofile"))
    );
    assert!(std::fs::read_to_string(&profile)
        .unwrap()
        .contains("timeDeltas"));
    assert!(PathBuf::from(stop["zipPath"].as_str().unwrap()).exists());
}

/// The CDX Sandbox sends no ETag on finish (recorded 2026-10-27), so a sampling
/// profile is recognised from the session record.
#[tokio::test]
async fn profile_stop_extracts_the_alcpuprofile_when_the_server_sends_no_etag() {
    let env = env().await;
    mock_metadata(&env, "3.0").await;
    mock_attach(&env, "UserSession").await;
    let context = profiling_ok(&env, profile_start_params(json!({}))).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(profile_zip(&context, Some(".alcpuprofile"))),
    )
    .await;
    let stop = profiling_ok(&env, json!({ "cmd": "stop", "accessToken": TOKEN })).await;
    assert!(stop["profilePath"].is_string(), "{stop}");
}

#[tokio::test]
async fn profile_stop_keeps_a_zip_without_the_profile_entry_and_reports_an_empty_body() {
    let env = env().await;
    mock_metadata(&env, "3.0").await;
    mock_attach(&env, "UserSession").await;
    let context = profiling_ok(&env, profile_start_params(json!({}))).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200)
            .insert_header("ETag", "\"Sampling\"")
            .set_body_bytes(profile_zip(&context, None)),
    )
    .await;
    let stop = profiling_ok(&env, json!({ "cmd": "stop", "accessToken": TOKEN })).await;
    assert!(stop["profilePath"].is_null());
    assert!(stop["message"]
        .as_str()
        .unwrap()
        .contains("no .alcpuprofile"));
    assert!(PathBuf::from(stop["zipPath"].as_str().unwrap()).exists());

    let env = env_with("OnPrem").await;
    mock_metadata(&env, "3.0").await;
    mock_attach(&env, "UserSession").await;
    profiling_ok(&env, profile_start_params(json!({}))).await;
    mock_op(&env, "finish", ResponseTemplate::new(200)).await;
    let stop = profiling_ok(&env, json!({ "cmd": "stop", "accessToken": TOKEN })).await;
    assert_eq!(stop["empty"], true);
}

#[tokio::test]
async fn profile_stop_for_instrumentation_says_conversion_is_not_implemented() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    profiling_ok(
        &env,
        profile_start_params(json!({ "kind": "instrumentation" })),
    )
    .await;
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    let stop = profiling_ok(&env, json!({ "cmd": "stop", "accessToken": TOKEN })).await;
    assert!(stop["profilePath"].is_null());
    assert_eq!(stop["state"], "notConverted");
    let message = stop["message"].as_str().unwrap();
    assert!(message.contains("not implemented"), "{message}");
    // The reader the message names opens the zip.
    let zip = stop["zipPath"].as_str().unwrap();
    assert!(
        message.contains(&format!("snapshot show {zip}")),
        "{message}"
    );
    let shown = ok(&env, json!({ "cmd": "show", "path": zip })).await;
    assert!(!shown["text"].as_str().unwrap().is_empty(), "{shown}");
}

/// The files stay on disk, so an empty or broken capture can be looked at.
#[tokio::test]
async fn profile_stop_says_when_the_saved_profile_holds_nothing_usable() {
    for (body, state) in [
        (&br#"{"kind":1}"#[..], "empty"),
        (&br#"{"nodes":42}"#[..], "invalid"),
        (&br#"{"nodes":["#[..], "invalid"),
    ] {
        let env = env().await;
        mock_metadata(&env, "3.0").await;
        mock_attach(&env, "UserSession").await;
        let started = profiling_ok(&env, profile_start_params(json!({}))).await;
        let context = started["debuggingContext"].as_str().unwrap();
        mock_op(
            &env,
            "finish",
            ResponseTemplate::new(200).set_body_bytes(profile_zip_with(
                context,
                Some(".alcpuprofile"),
                body,
            )),
        )
        .await;
        let stop = profiling_ok(&env, json!({ "cmd": "stop", "accessToken": TOKEN })).await;
        assert_eq!(stop["state"], state, "{stop}");
        assert_eq!(stop["empty"], state == "empty", "{stop}");
        assert_eq!(
            std::fs::read(stop["profilePath"].as_str().unwrap()).unwrap(),
            body
        );
        assert!(PathBuf::from(stop["zipPath"].as_str().unwrap()).exists());
    }
}

#[tokio::test]
async fn snapshot_and_profile_commands_pick_their_own_kind_of_session() {
    let env = env().await;
    mock_metadata(&env, "3.0").await;
    mock_attach(&env, "UserSession").await;
    let snapshot = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    let profile = profiling_ok(&env, profile_start_params(json!({}))).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Initialized"),
    )
    .await;
    let status = profiling_ok(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(status["debuggingContext"], profile);
    let status = ok(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(status["debuggingContext"], snapshot);
    let (code, _) = err(
        &env,
        json!({ "cmd": "status", "context": profile, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
}

const SECOND_CONTEXT: &str = "00389080-795c-4c2e-9d6e-6f1b0f6a2b11";
const THIRD_CONTEXT: &str = "ed75bfc5-a198-4fe6-ad81-54b95d34965a";

/// Rewrite the project's launch.json with one OnPrem configuration per
/// `(name, serverInstance)` pair, all at the mock's snapshot port.
fn write_configs(env: &Env, configs: &[(&str, &str)]) {
    let port = env.server.address().port();
    let entries: Vec<Value> = configs
        .iter()
        .map(|(name, instance)| {
            json!({
                "name": name,
                "type": "al",
                "request": "launch",
                "environmentType": "OnPrem",
                "server": "http://127.0.0.1",
                "serverInstance": instance,
                "authentication": "AAD",
                "tenant": "default",
                "snapshotPort": port,
            })
        })
        .collect();
    std::fs::write(
        env.root.join(".vscode/launch.json"),
        json!({ "configurations": entries }).to_string(),
    )
    .unwrap();
}

/// A copy of a started record with no configuration name, under another
/// context and server instance. A Zed capture saves its record this way.
fn nameless_copy(record: &SessionRecord, context: &str, server_instance: &str) -> SessionRecord {
    let mut copy = record.clone();
    copy.debugging_context = context.to_string();
    copy.configuration_name = None;
    copy.server_instance = Some(server_instance.to_string());
    copy.created_at = now_secs();
    copy
}

#[tokio::test]
async fn nameless_record_resolves_by_target() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    write_configs(&env, &[("Local", "BC"), ("Second", "BC2")]);
    let store = SessionStore::at(&env.store);
    let record = store.load(&first).unwrap().unwrap();
    store
        .save(&nameless_copy(&record, SECOND_CONTEXT, "BC2"))
        .unwrap();
    Mock::given(method("POST"))
        .and(path("/BC2/snapshotdebugger/status"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Started"))
        .mount(&env.server)
        .await;

    let status = ok(
        &env,
        json!({ "cmd": "status", "context": SECOND_CONTEXT, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(status["debuggingContext"], SECOND_CONTEXT);
    assert_eq!(status["status"], "Started");
    let sent = requests(&env).await;
    assert_eq!(
        sent.last().unwrap().url.path(),
        "/BC2/snapshotdebugger/status"
    );
}

#[tokio::test]
async fn nameless_record_with_two_matching_configs_is_refused() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    write_configs(&env, &[("Local", "BC"), ("Copy", "BC")]);
    let store = SessionStore::at(&env.store);
    let record = store.load(&first).unwrap().unwrap();
    store
        .save(&nameless_copy(&record, SECOND_CONTEXT, "BC"))
        .unwrap();

    let (code, message) = err(
        &env,
        json!({ "cmd": "status", "context": SECOND_CONTEXT, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("several debug configurations"),
        "{message}"
    );
    assert!(message.contains("Local, Copy"), "{message}");
    assert_eq!(requests(&env).await.len(), 1, "only the attach was sent");
}

#[tokio::test]
async fn default_record_is_from_this_project_and_unfinished() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    let store = SessionStore::at(&env.store);
    let mut open = store.load(&first).unwrap().unwrap();
    open.created_at = now_secs() - 100;
    store.save(&open).unwrap();

    // Newer than `open` but finished, so it is skipped.
    let mut finished = open.clone();
    finished.debugging_context = SECOND_CONTEXT.to_string();
    finished.created_at = now_secs() - 10;
    finished.finished_at = Some(now_secs() - 10);
    store.save(&finished).unwrap();

    // Newest and unfinished, but started in another project, so it is skipped.
    let mut elsewhere = open.clone();
    elsewhere.debugging_context = THIRD_CONTEXT.to_string();
    elsewhere.created_at = now_secs() - 5;
    elsewhere.project_root = PathBuf::from("/work/elsewhere");
    store.save(&elsewhere).unwrap();

    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Started"),
    )
    .await;
    let status = ok(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(status["debuggingContext"], first.as_str());
}

/// Start a capture and date it `age` seconds back. Returns its context.
async fn started_context(env: &Env, age: u64) -> String {
    let context = ok(env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    let store = SessionStore::at(&env.store);
    let mut record = store.load(&context).unwrap().unwrap();
    record.created_at = now_secs() - age;
    store.save(&record).unwrap();
    context
}

#[tokio::test]
async fn a_finish_on_a_gone_context_gives_way_to_the_older_session() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let older = started_context(&env, 50).await;
    let newer = started_context(&env, 5).await;
    let finish = json!({ "cmd": "finish", "accessToken": TOKEN });

    // A server error does not retire the session, so a retry selects it again.
    Mock::given(path("/BC/snapshotdebugger/finish"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&env.server)
        .await;
    mock_op(&env, "finish", ResponseTemplate::new(404)).await;
    let (_, message) = err(&env, finish.clone()).await;
    assert!(message.contains("503"), "{message}");
    let (_, message) = err(&env, finish.clone()).await;
    assert!(message.contains("retired"), "{message}");
    let finished = |context: &str| {
        let store = SessionStore::at(&env.store);
        store.load(context).unwrap().unwrap().finished_at.is_some()
    };
    assert!(finished(&newer));
    assert!(!finished(&older));

    err(&env, finish.clone()).await;
    assert!(finished(&older));
    let (code, message) = err(&env, finish).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("no remembered snapshot session"),
        "{message}"
    );

    // The retired session stays in the list, and its context still works.
    let list = ok(&env, json!({ "cmd": "list" })).await;
    assert_eq!(list["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(list["sessions"][0]["lastStatus"], "Gone");
    let (_, message) = err(
        &env,
        json!({ "cmd": "status", "context": newer, "accessToken": TOKEN }),
    )
    .await;
    assert!(!message.contains("no remembered"), "{message}");
}

#[tokio::test]
async fn a_status_on_a_gone_context_retires_it() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let context = started_context(&env, 5).await;
    Mock::given(path("/BC/snapshotdebugger/status"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Started"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&env.server)
        .await;
    mock_op(&env, "status", ResponseTemplate::new(404)).await;
    let status = json!({ "cmd": "status", "accessToken": TOKEN });
    assert_eq!(ok(&env, status.clone()).await["status"], "Started");
    let (_, message) = err(&env, status.clone()).await;
    assert!(message.contains("request ended first"), "{message}");
    let record = SessionStore::at(&env.store).load(&context).unwrap();
    assert!(record.unwrap().finished_at.is_some());
    let (_, message) = err(&env, status).await;
    assert!(message.contains("no remembered"), "{message}");
}

#[tokio::test]
async fn a_gone_context_without_a_record_gets_none() {
    let env = env().await;
    mock_op(&env, "finish", ResponseTemplate::new(404)).await;
    let (_, message) = err(
        &env,
        json!({ "cmd": "finish", "context": SECOND_CONTEXT, "accessToken": TOKEN }),
    )
    .await;
    assert!(message.contains("no session for the context"), "{message}");
    let list = ok(&env, json!({ "cmd": "list" })).await;
    assert_eq!(list["sessions"], json!([]));
}

#[tokio::test]
async fn finish_waits_for_the_session_to_start() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    ok(&env, start_params()).await;
    Mock::given(path("/BC/snapshotdebugger/status"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Initialized"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&env.server)
        .await;
    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Started"),
    )
    .await;
    mock_op(&env, "finish", ResponseTemplate::new(200)).await;
    let params = |wait: Value, after: Value| json!({ "cmd": "finish", "waitStartedSeconds": wait, "finishAfterSeconds": after, "accessToken": TOKEN });
    for (wait, after) in [
        (json!(0), json!(null)),
        (json!(1801), json!(null)),
        (json!("60"), json!(null)),
        (json!(60), json!(541)),
        (json!(null), json!(1)),
    ] {
        let (code, _) = err(&env, params(wait, after)).await;
        assert_eq!(code, error_codes::INVALID_PARAMS);
    }
    let finished = ok(&env, params(json!(60), json!(0))).await;
    assert_eq!(finished["empty"], true);
    assert_eq!(finished["statusBeforeFinish"], "Started");
    let sent = requests(&env).await;
    let operations: Vec<&str> = sent
        .iter()
        .filter_map(|request| request.url.path().rsplit('/').next())
        .collect();
    assert_eq!(operations, ["attach", "status", "status", "finish"]);
}

#[tokio::test]
async fn changed_snapshot_port_is_refused() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    let port = env.server.address().port();
    let launch = env.root.join(".vscode/launch.json");
    let edited = std::fs::read_to_string(&launch)
        .unwrap()
        .replace(&format!("\"snapshotPort\":{port}"), "\"snapshotPort\":1");
    std::fs::write(&launch, edited).unwrap();

    let (code, message) = err(&env, json!({ "cmd": "status", "accessToken": TOKEN })).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("tenant or environment changed"),
        "{message}"
    );
    assert_eq!(requests(&env).await.len(), 1, "only the attach was sent");
}

#[tokio::test]
async fn start_accepts_session_id_minus_one() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let mut params = start_params();
    params["sessionId"] = json!(-1);
    let context = ok(&env, params).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    let saved = SessionStore::at(&env.store)
        .load(&context)
        .unwrap()
        .unwrap();
    assert_eq!(saved.session_id, -1);
}

#[tokio::test]
async fn start_refuses_session_id_minus_two() {
    let env = env().await;
    let mut params = start_params();
    params["sessionId"] = json!(-2);
    let (code, message) = err(&env, params).await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("must be -1 or a non negative integer"),
        "{message}"
    );
    assert!(requests(&env).await.is_empty());
}

#[tokio::test]
async fn empty_finish_reports_warnings_field() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    ok(&env, start_params()).await;
    mock_op(&env, "finish", ResponseTemplate::new(200)).await;
    let result = ok(&env, json!({ "cmd": "finish", "accessToken": TOKEN })).await;
    assert_eq!(result["empty"], true);
    assert_eq!(result["warnings"], json!([]));
}

#[tokio::test]
async fn nameless_record_resolves_by_snapshot_port() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    // Two configurations for the same server that differ only in snapshotPort.
    let port = env.server.address().port();
    let entries: Vec<Value> = [("Local", port), ("Other port", 1)]
        .iter()
        .map(|(name, snapshot_port)| {
            json!({
                "name": name,
                "type": "al",
                "request": "launch",
                "environmentType": "OnPrem",
                "server": "http://127.0.0.1",
                "serverInstance": "BC",
                "authentication": "AAD",
                "tenant": "default",
                "snapshotPort": snapshot_port,
            })
        })
        .collect();
    std::fs::write(
        env.root.join(".vscode/launch.json"),
        json!({ "configurations": entries }).to_string(),
    )
    .unwrap();
    let store = SessionStore::at(&env.store);
    let record = store.load(&first).unwrap().unwrap();
    store
        .save(&nameless_copy(&record, SECOND_CONTEXT, "BC"))
        .unwrap();
    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Started"),
    )
    .await;

    let status = ok(
        &env,
        json!({ "cmd": "status", "context": SECOND_CONTEXT, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(status["status"], "Started");
}

#[tokio::test]
async fn renamed_label_resolves_by_target() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    // The record names "Local", which the file no longer has. The one
    // configuration left has the same target.
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    write_configs(&env, &[("Renamed", "BC")]);
    mock_op(
        &env,
        "status",
        ResponseTemplate::new(200).set_body_string("Started"),
    )
    .await;

    let status = ok(
        &env,
        json!({ "cmd": "status", "context": first, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(status["status"], "Started");
}

#[tokio::test]
async fn renamed_label_with_two_matches_is_refused() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    write_configs(&env, &[("Renamed", "BC"), ("Copy", "BC")]);

    let (code, message) = err(
        &env,
        json!({ "cmd": "status", "context": first, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("configuration `Local` is not in the configuration file"),
        "{message}"
    );
    assert!(
        message.contains("several debug configurations"),
        "{message}"
    );
    assert!(message.contains("Renamed, Copy"), "{message}");
    assert_eq!(requests(&env).await.len(), 1, "only the attach was sent");
}

#[tokio::test]
async fn renamed_label_with_no_match_is_refused() {
    let env = env().await;
    mock_attach(&env, "UserSession").await;
    let first = ok(&env, start_params()).await["debuggingContext"]
        .as_str()
        .unwrap()
        .to_string();
    write_configs(&env, &[("Renamed", "OTHER")]);

    let (code, message) = err(
        &env,
        json!({ "cmd": "status", "context": first, "accessToken": TOKEN }),
    )
    .await;
    assert_eq!(code, error_codes::INVALID_PARAMS);
    assert!(
        message.contains("configuration `Local` is not in the configuration file"),
        "{message}"
    );
    assert!(
        message.contains("no debug configuration matches"),
        "{message}"
    );
    assert_eq!(requests(&env).await.len(), 1, "only the attach was sent");
}

#[tokio::test]
async fn json_show_applies_the_vars_filter() {
    let env = env().await;
    let zip = project_zip(&env);
    let path = zip.to_str().unwrap();
    let all = ok(
        &env,
        json!({ "cmd": "show", "path": path, "json": true, "stop": 1 }),
    )
    .await;
    let names = |stop: &Value| -> Vec<String> {
        ["locals", "globals"]
            .iter()
            .flat_map(|scope| stop[scope].as_array().unwrap().clone())
            .map(|v| v["name"].as_str().unwrap().to_string())
            .collect()
    };
    let before = names(&all["stops"][0]);
    assert!(before.iter().any(|n| n == "Rec"), "{before:?}");
    assert!(before.iter().any(|n| n != "Rec"), "{before:?}");

    let filtered = ok(
        &env,
        json!({ "cmd": "show", "path": path, "json": true, "stop": 1, "vars": ["rec"] }),
    )
    .await;
    let after = names(&filtered["stops"][0]);
    assert!(!after.is_empty());
    assert!(after.iter().all(|n| n == "Rec"), "{after:?}");
}

#[tokio::test]
async fn snapshot_http_client_does_not_follow_redirects() {
    let server = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&target)
        .await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{}/login", target.uri())),
        )
        .mount(&server)
        .await;
    let client = super::http_client(&al_dap::dap::bc_debug::BcDebugConfig::default()).unwrap();
    let response = client.get(server.uri()).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 302);
    target.verify().await;
}

#[tokio::test]
async fn start_with_a_store_that_cannot_be_written_sends_nothing() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    // A regular file where the store folder belongs.
    std::fs::write(&env.store, b"not a folder").unwrap();
    let response = call(&env, start_params()).await;
    let sent = requests(&env).await;
    assert!(
        sent.is_empty(),
        "{} request(s) sent, answer {:?}",
        sent.len(),
        response.result
    );
    let message = response.error.expect("an error").message;
    assert!(message.contains("session store"), "{message}");
}

#[tokio::test]
async fn start_past_the_client_budget_sends_no_attach() {
    let env = env().await;
    mock_attach(&env, "NextSessionOnTenant").await;
    let mut params = start_params();
    // Less than the time kept back for the reply, so no time is left.
    params["budgetMs"] = json!(1000);
    let response = call(&env, params).await;
    let attached = requests(&env)
        .await
        .iter()
        .any(|r| r.url.path().ends_with("/attach"));
    assert!(!attached, "attach sent, answer {:?}", response.result);
    let message = response.error.expect("an error").message;
    assert!(message.contains("was not armed"), "{message}");
}

/// Answers like `template` and moves the test clock forward by `step`, as a
/// lookup that took that long would.
struct SlowAnswer {
    template: ResponseTemplate,
    clock: std::sync::Arc<std::sync::atomic::AtomicU64>,
    step: std::time::Duration,
}

impl wiremock::Respond for SlowAnswer {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.clock.fetch_add(
            self.step.as_millis() as u64,
            std::sync::atomic::Ordering::SeqCst,
        );
        self.template.clone()
    }
}

/// The user lookup answers, but takes longer than the request's budget. No
/// attach may follow, and the error says the server was not armed.
#[tokio::test]
async fn a_lookup_chain_past_the_budget_sends_no_attach() {
    let env = env().await;
    mock_attach(&env, "NextSessionForUserOnTenant").await;
    let clock = super::use_test_clock();
    let company = "11111111-aaaa-bbbb-cccc-000000000001";
    Mock::given(method("GET"))
        .and(path("/companies"))
        .respond_with(SlowAnswer {
            template: ResponseTemplate::new(200)
                .set_body_json(json!({ "value": [{ "id": company }] })),
            clock: clock.clone(),
            step: std::time::Duration::from_secs(30),
        })
        .mount(&env.server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/companies({company})/users")))
        .respond_with(SlowAnswer {
            template: ResponseTemplate::new(200).set_body_json(
                json!({ "value": [{ "userSecurityId": "aaaaaaaa-0000-0000-0000-00000000000a" }] }),
            ),
            clock: clock.clone(),
            step: std::time::Duration::from_secs(30),
        })
        .mount(&env.server)
        .await;
    TEST_AUTOMATION_BASE.with(|cell| *cell.borrow_mut() = Some(env.server.uri()));
    let mut params = start_params();
    params["userId"] = json!("ALICE");
    // 60 s budget: 45 s after the reply margin, the two lookups take 60 s.
    params["budgetMs"] = json!(60_000);
    let response = call(&env, params).await;
    let attached = requests(&env)
        .await
        .iter()
        .any(|r| r.url.path().ends_with("/attach"));
    assert!(!attached, "attach sent, answer {:?}", response.result);
    let message = response.error.expect("an error").message;
    assert!(message.contains("was not armed"), "{message}");
}

/// A context the store does not hold (armed by a start whose record could
/// not be written) is finished from the project's configuration.
#[tokio::test]
async fn finish_takes_an_explicit_context_that_has_no_record() {
    let env = env().await;
    mock_op(
        &env,
        "finish",
        ResponseTemplate::new(200).set_body_bytes(SYNTHETIC_ZIP.to_vec()),
    )
    .await;
    let context = "6f8c96da-be0d-49d3-bb86-d43729d6dce7";
    let result = ok(
        &env,
        json!({ "cmd": "finish", "context": context, "accessToken": TOKEN }),
    )
    .await;
    let zip = PathBuf::from(result["zipPath"].as_str().unwrap());
    assert_eq!(
        zip,
        env.root.join(".snapshots").join(format!("{context}.zip"))
    );
    let finish = requests(&env).await.pop().unwrap();
    assert!(
        finish.url.query().unwrap_or_default().contains(context),
        "{:?}",
        finish.url
    );
    let record = SessionStore::at(&env.store).load(context).unwrap().unwrap();
    assert!(record.finished_at.is_some());
}
