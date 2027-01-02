//! Strict, environment-gated Business Central integration contract.
//!
//! Live tests are ignored by default. Use scripts/live-bc-contracts.sh
//! for the full or read-only profile. Missing inputs are not a pass: the Make target
//! exits 2 before Cargo starts, and a direct ignored run reports UNAVAILABLE.

#[path = "support/dap_client.rs"]
mod dap_client;
#[path = "support/read_only_contract.rs"]
mod read_only_contract;

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use al_bc::launch::{find_launch_config, AuthMethod, BcServerConfig};
use al_test_harness::{al_explorer_binary, al_lsp_binary};
use serde_json::{json, Value};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::time::{timeout_at, Instant};

use dap_client::{AdapterProcess, AnyResult, DapClient, Stop};

fn failure(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn required_env(name: &str) -> AnyResult<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        _ => Err(failure(format!(
            "UNAVAILABLE: required live-BC input {name} is missing or blank"
        ))
        .into()),
    }
}

fn timeout_duration() -> AnyResult<Duration> {
    let seconds = std::env::var("AL_LIVE_BC_TIMEOUT_SECS")
        .unwrap_or_else(|_| "300".to_string())
        .parse::<u64>()
        .map_err(|error| failure(format!("AL_LIVE_BC_TIMEOUT_SECS is invalid: {error}")))?;
    if seconds == 0 || seconds > 3600 {
        return Err(failure("AL_LIVE_BC_TIMEOUT_SECS must be from 1 through 3600").into());
    }
    Ok(Duration::from_secs(seconds))
}

// A future fixture GET has no session ID yet. Native attach forwards both
// selectors from launch.json, whereas the capture commands use the caller.
// Only the adapter's defaults can describe the same next-request contract.
fn fixture_attach_scope(user: Option<&str>, session: Option<i64>) -> io::Result<()> {
    if user != Some("") || session != Some(-1) {
        return Err(failure(
            "UNAVAILABLE: remove userId and sessionId overrides from the fixture configuration",
        ));
    }
    Ok(())
}

#[test]
fn fixture_attach_refuses_other_users_and_existing_sessions() {
    fixture_attach_scope(Some(""), Some(-1)).unwrap();
    for (user, session) in [
        (Some("other-principal"), Some(-1)),
        (Some(" "), Some(-1)),
        (Some(""), Some(0)),
        (Some(""), Some(12345)),
        (Some(""), Some(-2)),
        (None, Some(-1)),
        (Some(""), None),
    ] {
        let error = fixture_attach_scope(user, session).unwrap_err().to_string();
        assert!(error.starts_with("UNAVAILABLE:"));
        assert!(!error.contains("other-principal") && !error.contains("12345"));
    }
}

fn selected_server_config(project: &Path, name: &str) -> AnyResult<BcServerConfig> {
    let launch = find_launch_config(project)
        .map_err(|_| failure("invalid launch configuration"))?
        .ok_or_else(|| failure("UNAVAILABLE: project has no AL debug configuration"))?;
    // pick_config returns the first matching name, including duplicates.
    let mut matches = launch.configs.iter().filter(|config| config.name == name);
    let selected = matches
        .next()
        .ok_or_else(|| failure("UNAVAILABLE: missing launch configuration"))?;
    if matches.next().is_some() {
        return Err(failure("UNAVAILABLE: ambiguous launch configuration").into());
    }
    // download-symbols has no --config and uses the default launch target.
    let default = &launch.configs[0];
    if selected.environment_type != al_bc::launch::EnvironmentType::Sandbox
        || default.environment_type != selected.environment_type
        || default.environment_name != selected.environment_name
        || default.tenant != selected.tenant
    {
        return Err(failure(
            "UNAVAILABLE: require the same Sandbox target for symbols and publish",
        )
        .into());
    }
    // Missing fields take the native defaults. An explicit null or wrong
    // type must fail before the first request, just like an override.
    let args = &selected.debug_args;
    fixture_attach_scope(
        args.get("userId").map_or(Some(""), Value::as_str),
        args.get("sessionId").map_or(Some(-1), Value::as_i64),
    )?;
    Ok(selected.clone())
}

fn check_breakpoint_file(project: &Path, configured: &str) -> AnyResult<()> {
    let path = Path::new(configured);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        project.join(path)
    };
    let canonical = path.canonicalize().map_err(|error| {
        failure(format!(
            "UNAVAILABLE: breakpoint file {} cannot be resolved: {error}",
            path.display()
        ))
    })?;
    if !canonical.starts_with(project) || !canonical.is_file() {
        return Err(failure(format!(
            "UNAVAILABLE: breakpoint file {} must be a regular file inside the project",
            canonical.display()
        ))
        .into());
    }
    Ok(())
}

fn runs_company_test(args: &[&str]) -> bool {
    (args.first() == Some(&"test-run") && args.contains(&"--live"))
        || matches!(args, ["test-snapshot", "capture" | "replay", ..])
}

#[test]
fn only_live_test_commands_take_the_company() {
    assert!(runs_company_test(&["test-run", "1", "--live"]));
    assert!(runs_company_test(&["test-snapshot", "capture"]));
    assert!(runs_company_test(&["test-snapshot", "replay"]));
    assert!(!runs_company_test(&["test-snapshot", "validate"]));
    assert!(!runs_company_test(&["test-run", "1"]));
    assert!(!runs_company_test(&["download-symbols"]));
}

/// `al-explorer --json <args> --tenant <tenant>` in the project. Every call
/// types the tenant GUID, as the CLI requires for any command that may connect.
fn cli_command(contract: &LiveContract, args: &[&str]) -> AnyResult<Command> {
    let mut command = Command::new(al_explorer_binary());
    command
        .arg("--json")
        .args(args)
        .args([
            "--tenant",
            contract.tenant()?.as_str(),
            "--timeout-ms",
            contract.timeout_ms.to_string().as_str(),
        ])
        .current_dir(&contract.project);
    if runs_company_test(args) {
        command.arg(format!("--company={}", contract.api.name));
    }
    Ok(command)
}

/// Run a command that has to succeed and read its JSON.
fn cli_json(contract: &LiveContract, args: &[&str]) -> AnyResult<Value> {
    cli_json_with_exit(contract, args, 0)
}

/// Run a command that has to end with the exit code `expected`.
fn cli_json_with_exit(contract: &LiveContract, args: &[&str], expected: i32) -> AnyResult<Value> {
    let output = cli_command(contract, args)?
        .output()
        .map_err(|error| failure(format!("run al-explorer {}: {error}", args.join(" "))))?;
    read_cli_json(&output, &args.join(" "), expected)
}

fn read_cli_json(output: &std::process::Output, shown: &str, expected: i32) -> AnyResult<Value> {
    let streams = || {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    if output.status.code() != Some(expected) {
        return Err(failure(format!(
            "al-explorer {shown} ended with {:?}, expected {expected}\n{}",
            output.status.code(),
            streams()
        ))
        .into());
    }
    serde_json::from_slice(&output.stdout).map_err(|error| {
        failure(format!(
            "al-explorer {shown} returned invalid JSON: {error}\n{}",
            streams()
        ))
        .into()
    })
}

struct LiveContract {
    project: PathBuf,
    config_name: String,
    codeunit_id: i32,
    codeunit_name: String,
    method: String,
    breakpoint_file: String,
    breakpoint_line: u32,
    bc_version: String,
    operation_timeout: Duration,
    timeout_ms: u64,
    server: BcServerConfig,
    api: ApiClient,
}

#[derive(Clone, Copy, PartialEq)]
enum ContractMode {
    Full,
    ReadOnly,
}

fn contract_server(
    mode: ContractMode,
    project: &Path,
    name: &str,
    tenant: &str,
) -> AnyResult<BcServerConfig> {
    if mode == ContractMode::Full {
        return selected_server_config(project, name);
    }
    let cdx = al_bc::tenant_guard::TEST_DEMO_TENANT;
    if tenant != cdx {
        return Err(failure("read-only requires CDX").into());
    }
    // find_launch_config needs a generated file. Pin the repository fixture
    // in memory instead, without ever creating a publishable project.
    if project == repository_live_fixture().canonicalize()? {
        if name != "Live BC Contract" {
            return Err(failure("unexpected repository configuration").into());
        }
        return Ok(BcServerConfig {
            name: name.into(),
            environment_type: al_bc::launch::EnvironmentType::Sandbox,
            environment_name: Some("Sandbox".into()),
            tenant: Some(cdx.into()),
            authentication: AuthMethod::AAD,
            server: None,
            server_instance: None,
            port: None,
            accept_invalid_certs: false,
            debug_args: json!({}),
        });
    }
    let server = selected_server_config(project, name)?;
    if server.environment_name.as_deref() != Some("Sandbox") {
        return Err(failure("read-only requires Sandbox").into());
    }
    Ok(server)
}

#[test]
fn read_only_pins_the_repository_target_without_generating_a_project() -> AnyResult<()> {
    let project = repository_live_fixture().canonicalize()?;
    let select = |name, tenant| contract_server(ContractMode::ReadOnly, &project, name, tenant);
    let cdx = al_bc::tenant_guard::TEST_DEMO_TENANT;
    let server = select("Live BC Contract", cdx)?;
    assert_eq!(server.tenant.as_deref(), Some(cdx));
    assert_eq!(server.environment_name.as_deref(), Some("Sandbox"));
    assert_eq!(server.authentication, AuthMethod::AAD);
    assert!(select("other", cdx).is_err());
    assert!(select("Live BC Contract", "other").is_err());
    Ok(())
}

#[test]
fn read_only_refuses_redirected_custom_launch_settings() -> AnyResult<()> {
    let project = tempfile::tempdir()?;
    let dir = project.path().join(".vscode");
    std::fs::create_dir(&dir)?;
    let cdx = al_bc::tenant_guard::TEST_DEMO_TENANT;
    let original = json!({
        "type": "al", "name": "test", "request": "launch",
        "environmentType": "Sandbox", "environmentName": "Sandbox",
        "tenant": cdx, "authentication": "MicrosoftEntraID"
    });
    let select = |configs: Value| -> AnyResult<BcServerConfig> {
        std::fs::write(
            dir.join("launch.json"),
            json!({"configurations": configs}).to_string(),
        )?;
        contract_server(ContractMode::ReadOnly, project.path(), "test", cdx)
    };
    select(json!([original]))?;
    assert!(select(json!([original, original])).is_err());
    for (key, value) in [
        ("environmentName", json!("Other")),
        ("environmentType", json!("Production")),
        ("userId", json!("other")),
        ("sessionId", json!(42)),
        ("sessionId", Value::Null),
    ] {
        let mut changed = original.clone();
        changed[key] = value;
        assert!(select(json!([changed])).is_err(), "{key}");
    }
    Ok(())
}

impl LiveContract {
    /// The tenant GUID the launch configuration names.
    fn tenant(&self) -> AnyResult<String> {
        self.server
            .tenant
            .clone()
            .filter(|tenant| !tenant.trim().is_empty())
            .ok_or_else(|| failure("UNAVAILABLE: the launch configuration has no tenant").into())
    }

    async fn from_env(mode: ContractMode) -> AnyResult<Self> {
        let project = PathBuf::from(required_env("AL_LIVE_BC_PROJECT")?).canonicalize()?;
        if !project.join("app.json").is_file() {
            return Err(failure("UNAVAILABLE: AL_LIVE_BC_PROJECT has no app.json").into());
        }
        let config_name = required_env("AL_LIVE_BC_CONFIG")?;
        let codeunit_id = required_env("AL_LIVE_BC_TEST_CODEUNIT_ID")?
            .parse::<i32>()
            .map_err(|error| failure(format!("AL_LIVE_BC_TEST_CODEUNIT_ID is invalid: {error}")))?;
        let codeunit_name = required_env("AL_LIVE_BC_TEST_CODEUNIT_NAME")?;
        let method = required_env("AL_LIVE_BC_TEST_METHOD")?;
        let breakpoint_file = required_env("AL_LIVE_BC_BREAKPOINT_FILE")?;
        let breakpoint_line = required_env("AL_LIVE_BC_BREAKPOINT_LINE")?
            .parse::<u32>()
            .map_err(|error| failure(format!("AL_LIVE_BC_BREAKPOINT_LINE is invalid: {error}")))?;
        if breakpoint_line == 0 {
            return Err(failure("AL_LIVE_BC_BREAKPOINT_LINE must be 1-based").into());
        }
        let bc_version = required_env("AL_LIVE_BC_VERSION")?;
        let operation_timeout = timeout_duration()?;
        let timeout_ms = u64::try_from(operation_timeout.as_millis())
            .map_err(|_| failure("live BC timeout does not fit milliseconds"))?;
        check_breakpoint_file(&project, &breakpoint_file)?;
        let tenant = required_env("AL_LIVE_BC_TENANT")?;
        let mut server = contract_server(mode, &project, &config_name, &tenant)?;
        let registry = al_bc::tenant_guard::load_registry(&al_bc::tenant_guard::registry_path())?;
        al_bc::tenant_guard::require(Some(&tenant), None, server.tenant.as_deref(), &registry)
            .map_err(|_| failure("UNAVAILABLE: tenant guard refused the live target"))?;
        if server.authentication != AuthMethod::AAD {
            return Err(failure(format!(
                "UNAVAILABLE: native live profile requires AAD/MicrosoftEntraID; config uses {:?}",
                server.authentication
            ))
            .into());
        }
        let api = ApiClient::resolve(&server, operation_timeout).await?;
        server.debug_args["startupCompany"] = json!(api.name);

        Ok(Self {
            project,
            config_name,
            codeunit_id,
            codeunit_name,
            method,
            breakpoint_file,
            breakpoint_line,
            bc_version,
            operation_timeout,
            timeout_ms,
            server,
            api,
        })
    }
}

struct DaemonGuard {
    project: PathBuf,
}

impl DaemonGuard {
    fn reset(project: &Path) -> Self {
        let _ = Command::new(al_explorer_binary())
            .args(["--json", "daemon-shutdown"])
            .current_dir(project)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        Self {
            project: project.to_path_buf(),
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(al_explorer_binary())
            .args(["--json", "daemon-shutdown"])
            .current_dir(&self.project)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

async fn publish_succeeds_on_http_status(project: &Path, config_name: &str) -> AnyResult<()> {
    let workspace = al_workspace::Workspace::new();
    *workspace.config.write().await = al_project::config::AlConfig::load_effective(project)?;
    al_workspace::initialize_core_workspace(&workspace, project).await?;
    let mut config = al_publish::PublishConfig::new(project);
    config.config_name = Some(config_name.to_string());
    let result = al_publish::publish(&workspace, &config).await?;
    if !result.success {
        return Err(failure(format!(
            "publish did not get an HTTP success status from dev/apps: {}",
            serde_json::to_string_pretty(&result)?
        ))
        .into());
    }
    if !result
        .steps
        .iter()
        .any(|step| step.phase == al_publish::PublishPhase::Upload && step.success)
    {
        return Err(failure("publish result omitted a successful upload/install step").into());
    }
    Ok(())
}

/// What the trigger of the fixture's API page holds on the snappoint line: the
/// sum of `Counter mod 7` for 1 to 200000.
const TOTAL_AT_BREAKPOINT: i64 = 599_997;

/// Time kept from the DAP budget to disconnect after a failure.
const DAP_CLEANUP: Duration = Duration::from_secs(30);

/// Attach to the next web service session, stop in the fixture's API page,
/// read its variables, step and let the request finish. The whole exchange
/// and its cleanup share `operation_timeout`.
///
/// Attach is the request that binds to another client's session. Launch binds
/// to the browser session whose URL it opens.
async fn exercise_native_dap(contract: &LiveContract) -> AnyResult<()> {
    let mut attempt = 1;
    loop {
        match attach_once(contract).await {
            // After a publish, Business Central binds the first request that
            // runs the new app on the debugger's server instance and ends it
            // without a Break. The adapter says so and the next attach stops.
            // On the CDX Sandbox the second attach also ended this way in 2 of
            // 10 runs, so the test attaches up to three times.
            Err(error) if attempt < ATTACH_ATTEMPTS && error.to_string().contains(NO_STOP_NOTE) => {
                eprintln!("attached session {attempt} ended without a stop, attaching again");
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// Attaches per run when each ends with the adapter's no-stop note.
const ATTACH_ATTEMPTS: usize = 3;

/// Part of the note the adapter prints when the debugged session ended
/// before Business Central stopped at a breakpoint.
const NO_STOP_NOTE: &str = "the session ended before Business Central stopped at a breakpoint";

async fn attach_once(contract: &LiveContract) -> AnyResult<()> {
    let end = Instant::now() + contract.operation_timeout;
    // Warm up before the debugger waits for the next web service request.
    let api = ApiClient::connect(contract).await?;
    let page = api.fixture_url();

    let mut session = AdapterProcess::spawn(
        &al_lsp_binary(),
        &contract.project,
        contract.operation_timeout,
    )?;
    session
        .client
        .set_deadline(end - DAP_CLEANUP.min(contract.operation_timeout / 2));
    let outcome = debug_one_request(contract, &mut session.client, api, page).await;
    let printed = session.client.output_text();
    session.client.set_deadline(end);
    let cleanup = session.disconnect().await;
    outcome.map_err(|error| failure(format!("{error}. The adapter printed: {printed}")))?;
    cleanup
}

async fn debug_one_request(
    contract: &LiveContract,
    dap: &mut DapClient<ChildStdout, ChildStdin>,
    api: ApiClient,
    page: String,
) -> AnyResult<()> {
    // Adapter sequencing: attach right after the initialize response.
    dap.initialize("live-bc-contract").await?;
    let mut arguments = contract.server.debug_args.clone();
    let fields = arguments
        .as_object_mut()
        .ok_or_else(|| failure("selected launch configuration is not a JSON object"))?;
    fields.insert("request".to_string(), json!("attach"));
    fields.insert("breakOnNext".to_string(), json!("WebServiceClient"));
    dap.request("attach", arguments).await?;

    // Client attachment. Business Central reports the attachment when a
    // session binds. When it has not done so on its own, a request below is
    // the session that binds. The load balancer can give a request to another
    // server instance than the debugger's. That one ends without the debugger
    // and the next is sent. A bound request waits for the debugger.
    let mut request: Option<AbortOnDrop<_>> = None;
    while !dap
        .event_within("initialized", Duration::from_secs(5))
        .await?
    {
        if request.as_ref().is_none_or(|sent| sent.0.is_finished()) {
            request = Some(spawn_get(&api, &page));
        }
        if Instant::now() >= dap.deadline() {
            // Returns the error that lists what the adapter sent.
            dap.event("initialized").await?;
        }
    }

    let line = marker_line(&contract.project, SNAPPOINT_FILE, "LIVE_BC_SNAPPOINT")?;
    let source = contract.project.join(SNAPPOINT_FILE);
    let source = source
        .to_str()
        .ok_or_else(|| failure("the project path is not UTF-8"))?;
    let breakpoints = dap.set_breakpoints(source, &[u32::try_from(line)?]).await?;
    dap.request("configurationDone", json!({})).await?;
    dap.wait_until_verified(&breakpoints).await?;

    // Trigger the code under test.
    let request = request.unwrap_or_else(|| spawn_get(&api, &page));

    let stop = dap.stopped().await?;
    expect_stop(&stop, SNAPPOINT_FILE, line)?;
    let locals = dap.scope(stop.frame, "Locals").await?;
    for name in ["Counter", "Total"] {
        if !locals
            .iter()
            .any(|(local, _)| local.eq_ignore_ascii_case(name))
        {
            return Err(failure(format!("the locals omit {name}: {locals:?}")).into());
        }
    }
    expect_total(
        &dap.evaluate(stop.frame, "Total").await?,
        TOTAL_AT_BREAKPOINT,
    )?;

    dap.request("next", json!({"threadId": stop.thread}))
        .await?;
    let stop = dap.stopped().await?;
    expect_stop(&stop, SNAPPOINT_FILE, line + 1)?;
    expect_total(
        &dap.evaluate(stop.frame, "Total").await?,
        TOTAL_AT_BREAKPOINT + 1,
    )?;

    // The trigger runs once per record, so clear the breakpoint first.
    dap.set_breakpoints(source, &[]).await?;
    dap.request("continue", json!({"threadId": stop.thread}))
        .await?;
    let status = timeout_at(dap.deadline(), request)
        .await
        .map_err(|_| failure("the API request did not finish after continue"))???;
    if !status.is_success() {
        return Err(failure(format!("the debugged API request answered {status}")).into());
    }
    Ok(())
}

fn expect_stop(stop: &Stop, source: &str, line: usize) -> AnyResult<()> {
    let file = Path::new(&stop.source)
        .file_name()
        .and_then(|name| name.to_str());
    if usize::try_from(stop.line).ok() != Some(line) || file != source.rsplit('/').next() {
        return Err(failure(format!("expected a stop at {source}:{line}, got {stop:?}")).into());
    }
    Ok(())
}

/// Compare an integer the server formatted, which may group the digits.
fn expect_total(shown: &str, expected: i64) -> AnyResult<()> {
    let digits: String = shown
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    if digits.parse() != Ok(expected) {
        return Err(failure(format!("expected Total = {expected}, got {shown:?}")).into());
    }
    Ok(())
}

/// A GET in the background, aborted when the handle is dropped.
fn spawn_get(api: &ApiClient, url: &str) -> AbortOnDrop<reqwest::Result<reqwest::StatusCode>> {
    let request = api.get(url);
    AbortOnDrop(tokio::spawn(async move {
        trace_time("GET sent");
        let response = request.send().await?;
        let status = response.status();
        // Read the body so the server finishes the request.
        response.bytes().await?;
        trace_time(&format!("GET answered {status}"));
        Ok(status)
    }))
}

/// With `AL_TEST_DAP_LOG` set, print `label` with the UTC time in
/// milliseconds, to line up with the adapter log.
fn trace_time(label: &str) {
    if std::env::var_os("AL_TEST_DAP_LOG").is_some() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let ms = now.as_millis() % 86_400_000;
        println!(
            "trace {:02}:{:02}:{:02}.{:03}Z {label}",
            ms / 3_600_000,
            ms / 60_000 % 60,
            ms / 1000 % 60,
            ms % 1000
        );
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> std::future::Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(context)
    }
}

/// The counts and the single method of a `test-run` result.
fn expect_one_method(run: &Value, id: i32, name: &str, status: &str) -> AnyResult<()> {
    let result = &run["result"];
    let methods = result["methods"].as_array().map_or(&[][..], Vec::as_slice);
    let counted = match status {
        "pass" => "passed", // gitleaks:allow
        "fail" => "failed",
        _ => "skipped",
    };
    if result["id"] != id
        || methods.len() != 1
        || methods[0]["name"] != name
        || methods[0]["status"] != status
        || result["total"] != 1
        || result[counted] != 1
    {
        return Err(failure(format!(
            "expected only {id}::{name} with the status {status}: {run}"
        ))
        .into());
    }
    Ok(())
}

#[test]
fn a_method_of_another_codeunit_does_not_satisfy_the_selection() {
    let response = json!({"result": {"id": 98100, "total": 1, "passed": 1,
        "methods": [{"name": "Passes", "status": "pass"}]}});
    assert!(expect_one_method(&response, OUTCOME_TESTS_ID, "Passes", "pass").is_err());
}

/// Without `--live` the test is skipped and the message names the option. With
/// it the configured test passes and the failing test of the fixture fails.
fn exercise_live_test_run(contract: &LiveContract) -> AnyResult<()> {
    let _daemon = DaemonGuard::reset(&contract.project);
    let run = |codeunit: i32, method: &str, live: bool, exit: i32| {
        let codeunit = codeunit.to_string();
        let mut args = vec!["test-run", &codeunit, "--method", method];
        // The CLI accepts --config only together with --live.
        if live {
            args.extend(["--config", &contract.config_name, "--live"]);
        }
        cli_json_with_exit(contract, &args, exit)
    };
    let skipped = run(contract.codeunit_id, &contract.method, false, 4)?;
    expect_one_method(&skipped, contract.codeunit_id, &contract.method, "skip")?;
    if !skipped.to_string().contains("--live") {
        return Err(failure(format!("the skip does not name --live: {skipped}")).into());
    }
    let passed = run(contract.codeunit_id, &contract.method, true, 0)?;
    expect_one_method(&passed, contract.codeunit_id, &contract.method, "pass")?;
    let failed = run(OUTCOME_TESTS_ID, "FailsOnPurpose", true, 1)?;
    expect_one_method(&failed, OUTCOME_TESTS_ID, "FailsOnPurpose", "fail")?;
    let error = failed["result"]["methods"][0]["error"].as_str();
    if !error.is_some_and(|error| error.starts_with("Expected 42, got 41.")) {
        return Err(failure(format!("the failure has another message: {failed}")).into());
    }
    let slow = cli_json_with_exit(
        contract,
        &[
            "test-run",
            &OUTCOME_TESTS_ID.to_string(),
            "--method",
            "TakesAMinute",
            "--config",
            &contract.config_name,
            "--live",
            "--live-timeout-ms",
            "6000",
        ],
        5,
    )?;
    expect_one_method(&slow, OUTCOME_TESTS_ID, "TakesAMinute", "fail")?;
    let method = &slow["result"]["methods"][0];
    if method["failureKind"] != "timeout"
        || !method["error"]
            .as_str()
            .is_some_and(|s| s.contains("while the test ran"))
    {
        return Err(failure(format!(
            "the slow method did not time out in flight: {slow}"
        ))
        .into());
    }
    Ok(())
}

/// Capture the configured test and replay it with a match, then capture a test
/// that reads a new value in each run and replay it with one divergence.
fn exercise_test_snapshots(contract: &LiveContract) -> AnyResult<()> {
    let _daemon = DaemonGuard::reset(&contract.project);
    let directory = tempfile::Builder::new()
        .prefix(".al-live-contract-")
        .tempdir_in(&contract.project)?;
    let capture =
        |codeunit: i32, name: &str, method: &str, breakpoint: &str| -> AnyResult<String> {
            let snapshot = directory.path().join(format!("{method}.snap.json"));
            let path = snapshot.to_string_lossy().into_owned();
            let captured = cli_json(
                contract,
                &[
                    "test-snapshot",
                    "capture",
                    &codeunit.to_string(),
                    name,
                    method,
                    "--bc-version",
                    &contract.bc_version,
                    "--breakpoint",
                    breakpoint,
                    "--output",
                    &path,
                    "--config",
                    &contract.config_name,
                ],
            )?;
            if captured["sampleCount"] != 1 || !snapshot.is_file() {
                return Err(failure(format!(
                    "{method} did not give one saved sample: {captured}"
                ))
                .into());
            }
            Ok(path)
        };
    let replay = |path: &str, exit: i32| {
        cli_json_with_exit(
            contract,
            &[
                "test-snapshot",
                "replay",
                path,
                "--bc-version",
                &contract.bc_version,
                "--config",
                &contract.config_name,
            ],
            exit,
        )
    };

    let stable = capture(
        contract.codeunit_id,
        &contract.codeunit_name,
        &contract.method,
        &format!("{}:{}", contract.breakpoint_file, contract.breakpoint_line),
    )?;
    let validated = cli_json(contract, &["test-snapshot", "validate", &stable])?;
    if validated["sampleCount"] != 1 {
        return Err(failure(format!("the snapshot does not validate: {validated}")).into());
    }
    let matching = replay(&stable, 0)?;
    if matching["matched"] != true || matching["divergences"] != json!([]) {
        return Err(failure(format!("the replay does not match: {matching}")).into());
    }
    let line = marker_line(
        &contract.project,
        OUTCOME_TESTS_FILE,
        "LIVE_BC_CHANGING_STATE",
    )?;
    let changing = capture(
        OUTCOME_TESTS_ID,
        OUTCOME_TESTS_NAME,
        "ReadsANewValue",
        &format!("{OUTCOME_TESTS_FILE}:{line}"),
    )?;
    let divergent = replay(&changing, 1)?;
    let divergences = divergent["divergences"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if divergent["matched"] != false
        || divergences.len() != 1
        || divergences[0]["old_value"] == divergences[0]["new_value"]
    {
        return Err(failure(format!("expected one divergence, got {divergent}")).into());
    }
    Ok(())
}

/// Launch the debugger without a browser, run a test with the debugger's
/// connection ID and stop in it.
async fn debug_a_live_test(contract: &LiveContract, drop_client: bool) -> AnyResult<()> {
    let _daemon = DaemonGuard::reset(&contract.project);
    let end = Instant::now() + contract.operation_timeout;
    let mut session = AdapterProcess::spawn(
        &al_lsp_binary(),
        &contract.project,
        contract.operation_timeout,
    )?;
    session
        .client
        .set_deadline(end - DAP_CLEANUP.min(contract.operation_timeout / 2));
    let outcome = stop_in_a_live_test(contract, &mut session.client, drop_client).await;
    session.client.set_deadline(end);
    let cleanup = session.disconnect().await;
    outcome?;
    cleanup
}

async fn stop_in_a_live_test(
    contract: &LiveContract,
    dap: &mut DapClient<ChildStdout, ChildStdin>,
    drop_client: bool,
) -> AnyResult<()> {
    dap.initialize("live-bc-contract").await?;
    let mut arguments = contract.server.debug_args.clone();
    let fields = arguments
        .as_object_mut()
        .ok_or_else(|| failure("selected launch configuration is not a JSON object"))?;
    fields.insert("request".to_string(), json!("launch"));
    fields.insert("launchBrowser".to_string(), json!(false));
    dap.request("launch", arguments).await?;
    let output = dap.output_text();
    let context = output
        .split_once("--debug-context ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .ok_or_else(|| failure(format!("the launch printed no debug context: {output}")))?
        .to_string();

    // The test session is the one that binds, so the run starts before the
    // `initialized` event.
    let test = [
        "test-run",
        &OUTCOME_TESTS_ID.to_string(),
        "--method",
        "Passes",
        "--live",
        "--debug-context",
        &context,
        "--config",
        &contract.config_name,
    ];
    let mut command = tokio::process::Command::from(cli_command(contract, &test)?);
    command.kill_on_drop(true);
    let mut run = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    tokio::select! {
        initialized = dap.event("initialized") => { initialized?; }
        status = run.wait() => {
            return Err(failure(format!("test-run exited before the debugger initialized: {}", status?)).into());
        }
    }
    let line = marker_line(
        &contract.project,
        OUTCOME_TESTS_FILE,
        "LIVE_BC_STABLE_STATE",
    )?;
    let source = contract.project.join(OUTCOME_TESTS_FILE);
    let source = source
        .to_str()
        .ok_or_else(|| failure("the project path is not UTF-8"))?;
    let breakpoints = dap.set_breakpoints(source, &[u32::try_from(line)?]).await?;
    dap.request("configurationDone", json!({})).await?;
    dap.wait_until_verified(&breakpoints).await?;

    let stop = dap.stopped().await?;
    expect_stop(&stop, OUTCOME_TESTS_FILE, line)?;
    expect_total(&dap.evaluate(stop.frame, "Total").await?, 42)?;
    if drop_client {
        // The verified stop proves the request is in flight when its client goes away.
        if run.try_wait()?.is_some() {
            return Err(failure("the client already left before the breakpoint").into());
        }
        timeout_at(dap.deadline(), run.kill()).await??;
        return Ok(());
    }
    dap.request("continue", json!({"threadId": stop.thread}))
        .await?;
    let output = timeout_at(dap.deadline(), run.wait_with_output())
        .await
        .map_err(|_| failure("the live test did not finish after continue"))??;
    let result = read_cli_json(&output, "test-run --debug-context", 0)?;
    expect_one_method(&result, OUTCOME_TESTS_ID, "Passes", "pass")
}

fn repository_live_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/live_bc_contract_project")
}

fn copy_fixture_tree(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_fixture_tree(&source_path, &destination_path)?;
        } else {
            std::fs::copy(source_path, destination_path)?;
        }
    }
    Ok(())
}

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("al-test-harness must be inside <repository>/crates")
        .to_path_buf()
}

fn generated_fixture_preflight_with_bash_env(
    tenant: &str,
    bash_env: Option<&Path>,
) -> io::Result<std::process::Output> {
    let mut command = Command::new("bash");
    command
        .arg(repository_root().join("scripts/live-bc-contracts.sh"))
        .arg("--preflight-only")
        .current_dir(repository_root());
    for name in [
        "AL_LIVE_BC_PROJECT",
        "AL_LIVE_BC_CONFIG",
        "AL_LIVE_BC_TEST_CODEUNIT_ID",
        "AL_LIVE_BC_TEST_CODEUNIT_NAME",
        "AL_LIVE_BC_TEST_METHOD",
        "AL_LIVE_BC_BREAKPOINT_FILE",
        "AL_LIVE_BC_BREAKPOINT_LINE",
        "AL_LIVE_BC_TENANT",
        "AL_LIVE_BC_ENVIRONMENT",
        "AL_LIVE_BC_COMPANY",
        "AL_LIVE_BC_VERSION",
        "BC_ACCESS_TOKEN",
        "BC_TOKEN",
        "BASH_ENV",
    ] {
        command.env_remove(name);
    }
    if let Some(path) = bash_env {
        command.env("BASH_ENV", path);
    }
    command
        .env("AL_LIVE_BC_TENANT", tenant)
        .env("AL_LIVE_BC_ENVIRONMENT", "CDX Sandbox")
        .env("AL_LIVE_BC_VERSION", "26.5.0.0")
        .env("BC_ACCESS_TOKEN", "fixture-preflight-token")
        .output()
}

fn generated_fixture_preflight(tenant: &str) -> io::Result<std::process::Output> {
    generated_fixture_preflight_with_bash_env(tenant, None)
}

#[test]
fn repository_live_fixture_builds_and_routes_the_exact_test_to_live_bc() -> AnyResult<()> {
    let fixture = repository_live_fixture();
    let temp = tempfile::tempdir()?;
    copy_fixture_tree(&fixture, temp.path())?;
    let launch_template = std::fs::read_to_string(temp.path().join(".vscode/launch.json.in"))?;
    std::fs::write(
        temp.path().join(".vscode/launch.json"),
        launch_template
            .replace("@TENANT@", "demo.onmicrosoft.com")
            .replace("@ENVIRONMENT@", "CDX Sandbox"),
    )?;
    let server = selected_server_config(temp.path(), "Live BC Contract")?;
    if server.authentication != AuthMethod::AAD
        || server.tenant.as_deref() != Some("demo.onmicrosoft.com")
        || server.environment_name.as_deref() != Some("CDX Sandbox")
    {
        return Err(failure(format!(
            "repository fixture launch template parsed incorrectly: {server:?}"
        ))
        .into());
    }

    // The API pages have SourceTable Customer and Integer, which need the
    // symbols that the live run downloads first. This offline build checks the
    // rest.
    let api_page = temp.path().join(SNAPPOINT_FILE);
    if !std::fs::read_to_string(&api_page)?.contains("LIVE_BC_SNAPPOINT") {
        return Err(failure("repository live fixture API page has no snappoint marker").into());
    }
    std::fs::remove_file(&api_page)?;
    std::fs::remove_file(temp.path().join("src/LiveWorkApi.Page.al"))?;
    let build = al_compile::native_compile(temp.path());
    if !build.success {
        return Err(failure(format!(
            "repository live fixture did not build:\n{}\n{:#?}",
            build.output, build.diagnostics
        ))
        .into());
    }
    let app_path = build
        .app_path
        .ok_or_else(|| failure("repository live fixture build produced no .app"))?;
    if !app_path.is_file() {
        return Err(failure(format!(
            "repository live fixture artifact is missing: {}",
            app_path.display()
        ))
        .into());
    }

    let source_path = temp.path().join("src/LiveContractTests.Codeunit.al");
    let source = std::fs::read_to_string(&source_path)?;
    if source.matches("LIVE_BC_BREAKPOINT").count() != 1 {
        return Err(failure("repository live fixture must have one breakpoint marker").into());
    }
    let workspace = al_workspace::Workspace::new();
    workspace.file_index.add_file(source_path, source);
    let outcomes_path = temp.path().join("src/LiveOutcomeTests.Codeunit.al");
    let outcomes_source = std::fs::read_to_string(&outcomes_path)?;
    workspace
        .file_index
        .add_file(outcomes_path, outcomes_source);
    let classified = al_test::router::classify_all(&workspace)?;
    let exact = classified
        .iter()
        .find(|entry| {
            entry.codeunit_id == 98100
                && entry.codeunit_name == "Live Contract Tests"
                && entry.method_name == "PublishDebugAndSnapshot"
        })
        .ok_or_else(|| failure("repository live fixture exact test was not discovered"))?;
    if exact.decision != al_test::router::RoutingDecision::LiveBc {
        return Err(failure(format!(
            "repository live fixture routed as {:?}: {:?}",
            exact.decision, exact.reasons
        ))
        .into());
    }
    let outcomes: Vec<_> = classified
        .iter()
        .filter(|entry| entry.codeunit_id == 98103)
        .map(|entry| (entry.method_name.as_str(), &entry.decision))
        .collect();
    let live = &al_test::router::RoutingDecision::LiveBc;
    if outcomes
        != [
            ("Passes", live),
            ("FailsOnPurpose", live),
            ("ReadsANewValue", live),
            ("TakesAMinute", live),
        ]
    {
        return Err(failure(format!("live outcome tests routed as {outcomes:?}")).into());
    }
    Ok(())
}

#[test]
fn company_override_preflight_rejects_blank_and_keeps_names_private() -> AnyResult<()> {
    let temp = tempfile::tempdir()?;
    let env = temp.path().join("company.sh");
    for (value, expected) in [("Private fixture", 0), ("   ", 2), ("Private\nfixture", 2)] {
        std::fs::write(&env, format!("export AL_LIVE_BC_COMPANY='{value}'\n"))?;
        let output = generated_fixture_preflight_with_bash_env("demo.onmicrosoft.com", Some(&env))?;
        assert_eq!(output.status.code(), Some(expected));
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains("Private"));
        }
    }
    Ok(())
}

#[test]
fn repository_live_fixture_preflight_needs_no_external_project() -> AnyResult<()> {
    let output = generated_fixture_preflight("demo.onmicrosoft.com")?;
    if !output.status.success() {
        return Err(failure(format!(
            "generated fixture preflight failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains("Live BC contract preflight passed") {
        return Err(failure(format!("unexpected preflight output: {stdout}")).into());
    }
    if stdout.contains("fixture-preflight-token")
        || String::from_utf8_lossy(&output.stderr).contains("fixture-preflight-token")
    {
        return Err(failure("live preflight printed its bearer token").into());
    }
    Ok(())
}

#[test]
fn repository_live_fixture_preflight_does_not_require_gnu_sed_in_place() -> AnyResult<()> {
    let temp = tempfile::tempdir()?;
    let bash_env = temp.path().join("reject-sed-in-place.sh");
    std::fs::write(
        &bash_env,
        r#"sed() {
    case "${1:-}" in
        -i|-i*) echo "GNU-only sed -i rejected by contract test" >&2; return 97 ;;
    esac
    command sed "$@"
}
"#,
    )?;

    let output =
        generated_fixture_preflight_with_bash_env("demo.onmicrosoft.com", Some(&bash_env))?;
    if !output.status.success() {
        return Err(failure(format!(
            "generated fixture preflight requires GNU sed behavior:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(())
}

#[test]
fn repository_live_fixture_rejects_an_unsafe_tenant_before_network() -> AnyResult<()> {
    let output = generated_fixture_preflight("https://example.com/other")?;
    if output.status.code() != Some(2) {
        return Err(failure(format!(
            "unsafe tenant preflight returned {:?}, expected 2",
            output.status.code()
        ))
        .into());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.contains("AL_LIVE_BC_TENANT must be a tenant GUID or domain") {
        return Err(failure(format!("unsafe tenant diagnostic was unclear: {stderr}")).into());
    }
    Ok(())
}

struct StepReport {
    name: &'static str,
    api: &'static str,
    result: Option<Result<String, ()>>,
}

impl StepReport {
    fn status(&self) -> &'static str {
        match self.result {
            Some(Ok(_)) => "PASS",
            Some(Err(())) => "FAIL",
            None => "SKIP",
        }
    }

    fn detail(&self) -> &str {
        match &self.result {
            Some(Ok(detail)) => detail,
            Some(Err(())) => "operation failed",
            None => "earlier step failed",
        }
    }
}

fn pass(detail: impl Into<String>) -> AnyResult<String> {
    Ok(detail.into())
}

/// The text on one line, at most 1600 characters.
fn first_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(1600).collect()
}

/// Where the fixture app's API page sets its snappoint.
const SNAPPOINT_FILE: &str = "src/LiveContractApi.Page.al";

/// The fixture's tests with a known outcome each.
const OUTCOME_TESTS_ID: i32 = 98103;
const OUTCOME_TESTS_NAME: &str = "Live Outcome Tests";
const OUTCOME_TESTS_FILE: &str = "src/LiveOutcomeTests.Codeunit.al";

fn api_base(server: &BcServerConfig) -> AnyResult<String> {
    let environment = server
        .environment_name
        .as_deref()
        .ok_or_else(|| failure("missing environmentName"))?;
    if let Some(expected) = std::env::var_os("AL_LIVE_BC_ENVIRONMENT") {
        if expected.to_str() != Some(environment) {
            return Err(failure("live environment mismatch").into());
        }
    }
    let (tenant, environment) = al_bc::launch::cloud_segments(
        server
            .tenant
            .as_deref()
            .ok_or_else(|| failure("missing tenant"))?,
        environment,
    )
    .map_err(|_| failure("invalid Sandbox target"))?;
    Ok(format!(
        "https://api.businesscentral.dynamics.com/v2.0/{}/{}/api",
        tenant, environment
    ))
}

// The Automation helpers take the first company. This contract needs a unique
// name and its canonical ID from the same complete response.
fn select_company<'a>(
    requested: Option<&str>,
    rows: impl IntoIterator<Item = Option<(&'a str, &'a str)>>,
) -> io::Result<(&'a str, &'a str)> {
    let target = requested.unwrap_or("CRONUS UK Ltd.").trim();
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(failure("invalid test company setting"));
    }
    let mut selected = None;
    let mut ids = std::collections::HashSet::new();
    for row in rows {
        let (name, id) = row.ok_or_else(|| failure("invalid company entry"))?;
        if name.trim().is_empty()
            || name.chars().any(char::is_control)
            || !ids.insert(id.to_ascii_lowercase())
            || !al_bc::tenant_guard::is_guid(id)
            || id == "00000000-0000-0000-0000-000000000000"
        {
            return Err(failure("invalid company entry"));
        }
        if name.eq_ignore_ascii_case(target) && selected.replace((name, id)).is_some() {
            return Err(failure("ambiguous test company"));
        }
    }
    selected.ok_or_else(|| failure("test company not found"))
}

#[test]
fn company_selection_requires_one_canonical_match() {
    let id = "11111111-1111-1111-1111-111111111111";
    let other = "22222222-2222-2222-2222-222222222222";
    let rows = [Some(("Example", id)), Some(("CRONUS UK Ltd.", other))];
    assert_eq!(
        select_company(Some(" example "), rows).unwrap(),
        ("Example", id)
    );
    assert_eq!(
        select_company(None, rows).unwrap(),
        ("CRONUS UK Ltd.", other)
    );
    assert!(select_company(None, [rows[0]]).is_err());
    assert!(select_company(None, []).is_err());
    for target in ["missing", " ", "EXAM"] {
        let error = select_company(Some(target), rows).unwrap_err();
        assert!(!error.to_string().contains("Example"));
        assert!(!error.to_string().contains(id));
    }
    for bad in [
        Some(("EXAMPLE", other)),
        Some(("Unrelated", id)),
        Some(("Example", "../")),
        None,
    ] {
        assert!(select_company(Some("Example"), [rows[0], bad]).is_err());
    }
}

#[derive(Clone)]
struct ApiClient {
    http: reqwest::Client,
    token: String,
    base: String,
    company: String,
    name: String,
}

impl ApiClient {
    async fn resolve(server: &BcServerConfig, timeout: Duration) -> AnyResult<Self> {
        let configured = match std::env::var("AL_LIVE_BC_COMPANY") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => return Err(failure("invalid AL_LIVE_BC_COMPANY").into()),
        };
        let startup = server
            .debug_args
            .get("startupCompany")
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().ok_or_else(|| failure("invalid startupCompany")))
            .transpose()?
            .filter(|name| !name.trim().is_empty());
        let requested = configured.as_deref().or(startup);
        if requested.is_some_and(|s| s.trim().is_empty() || s.chars().any(char::is_control)) {
            return Err(failure("invalid test company setting").into());
        }
        let base = api_base(server)?;
        let token = al_bc::http_auth::access_token_for_tenant(server.tenant.as_deref())?
            .ok_or_else(|| failure("UNAVAILABLE: BC_ACCESS_TOKEN or BC_TOKEN is required"))?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()?;
        let response = http
            .get(format!("{base}/v2.0/companies?$select=id,name"))
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|_| failure("company lookup failed"))?;
        if !response.status().is_success() {
            return Err(failure("company lookup refused").into());
        }
        let body: Value = response
            .json()
            .await
            .map_err(|_| failure("invalid company response"))?;
        if body.get("@odata.nextLink").is_some() {
            return Err(failure("incomplete company list").into());
        }
        let rows = body["value"]
            .as_array()
            .ok_or_else(|| failure("missing company list"))?;
        let (name, id) = select_company(
            requested,
            rows.iter()
                .map(|row| Some((row["name"].as_str()?, row["id"].as_str()?))),
        )?;
        Ok(Self {
            http,
            token,
            base,
            company: id.into(),
            name: name.into(),
        })
    }

    async fn connect(contract: &LiveContract) -> AnyResult<Self> {
        contract.api.warm_up().await?;
        Ok(contract.api.clone())
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .get(url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
    }

    /// The fixture's API page, whose AL code a debugger, a snappoint and a
    /// sampling profile can see.
    fn fixture_url(&self) -> String {
        read_only_contract::customer_url(&self.base, &self.company)
    }

    /// `rows` rows of the fixture's work page. Each row runs a loop of about
    /// 2 ms, so this sets how long one request takes.
    fn work_url(&self, rows: u32) -> String {
        read_only_contract::work_url(&self.base, &self.company, rows)
    }

    /// GET each fixture page until it answers. After a publish, the API can
    /// answer 404 for a while, and the first request to it binds the debugger
    /// and detaches it again without running the page under it (both seen on
    /// BC 29.1). So this is done before arming.
    async fn warm_up(&self) -> AnyResult<()> {
        let start = Instant::now();
        for url in [self.fixture_url(), self.work_url(1)] {
            loop {
                let response = self.get(&url).send().await?;
                let status = response.status();
                if status.is_success() {
                    let body: Value = response.json().await?;
                    if read_only_contract::fixture_rows(&body).is_none() {
                        return Err(failure("fixture API baseline requires a row").into());
                    }
                    break;
                }
                let waited = start.elapsed();
                if status != reqwest::StatusCode::NOT_FOUND || waited > API_READY {
                    return Err(failure(format!(
                        "fixture API answered {status} after {} s",
                        waited.as_secs()
                    ))
                    .into());
                }
                println!("fixture API answered 404 after {} s", waited.as_secs());
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
        Ok(())
    }
}

/// The longest wait for a published API page to answer.
const API_READY: Duration = Duration::from_secs(120);

/// Run an `al-explorer` command that waits for the session, and repeat the GET
/// from `REQUEST_DELAY` after it starts until it ends. Returns the command's
/// result and how long each request took. One request binds. The others show
/// in the report when Business Central did not bind the first one.
async fn cli_during_gets(
    contract: &LiveContract,
    args: &[&str],
    api: &ApiClient,
    url: &str,
) -> AnyResult<(Value, String)> {
    let done = Arc::new(AtomicBool::new(false));
    let request = api.get(url);
    let requests = tokio::spawn({
        let done = done.clone();
        async move {
            let mut seen: Vec<(reqwest::StatusCode, f64)> = Vec::new();
            tokio::time::sleep(REQUEST_DELAY).await;
            while !done.load(Ordering::SeqCst) {
                let start = Instant::now();
                let copy = request.try_clone().expect("a GET without a body");
                let response = copy.send().await?;
                let status = response.status();
                // Read the body so the server finishes the request.
                response.bytes().await?;
                seen.push((status, start.elapsed().as_secs_f64()));
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            reqwest::Result::Ok(seen)
        }
    });
    let result = tokio::task::block_in_place(|| cli_json(contract, args));
    done.store(true, Ordering::SeqCst);
    let seen = requests.await??;
    let text = seen
        .iter()
        .map(|(status, seconds)| format!("{} in {seconds:.1} s", status.as_u16()))
        .collect::<Vec<_>>()
        .join(", ");
    let result = result.map_err(|error| failure(format!("{error}. Requests: {text}")))?;
    if seen.is_empty() || seen.iter().any(|(status, _)| !status.is_success()) {
        return Err(failure(format!(
            "a request failed. Requests: {text}. Result: {result}"
        ))
        .into());
    }
    Ok((result, text))
}

/// Long enough for the command to read the status before the request binds.
const REQUEST_DELAY: Duration = Duration::from_secs(2);

/// publish (POST dev/apps)
async fn step_publish(contract: &LiveContract) -> AnyResult<String> {
    publish_succeeds_on_http_status(&contract.project, &contract.config_name).await?;
    pass("uploaded and installed through dev/apps")
}

/// DAP attach, breakpoint, stepping and evaluate (Debugger hub, dev/debug).
/// A GET on the fixture's API page is the session that binds and stops.
async fn step_dap(contract: &LiveContract) -> AnyResult<String> {
    exercise_native_dap(contract).await?;
    pass("breakpoint verified and hit, locals, evaluate, step and disconnect answered")
}

/// live test run (TestRunnerHub): one test skipped without `--live`, one that
/// passes and one that fails.
fn step_test_run(contract: &LiveContract) -> AnyResult<String> {
    exercise_live_test_run(contract)?;
    pass("skipped without --live (exit 4), passed (exit 0), failed on purpose (exit 1), timed out during execution (exit 5)")
}

/// DAP launch whose breakpoint a live test hits.
async fn step_debug_test(contract: &LiveContract) -> AnyResult<String> {
    debug_a_live_test(contract, true).await?;
    debug_a_live_test(contract, false).await?;
    pass("client disconnected at a verified stop, a fresh run stopped with Total = 42 and passed")
}

/// live test snapshots: capture and replay (debugger hub and TestRunnerHub).
fn step_test_snapshots(contract: &LiveContract) -> AnyResult<String> {
    exercise_test_snapshots(contract)?;
    pass("two captures, one matching replay (exit 0), one divergent replay (exit 1)")
}

/// The 1-based line of `marker` in a project file.
fn marker_line(project: &Path, file: &str, marker: &str) -> AnyResult<usize> {
    let text = std::fs::read_to_string(project.join(file))
        .map_err(|error| failure(format!("read {file}: {error}")))?;
    text.lines()
        .position(|line| line.contains(marker))
        .map(|index| index + 1)
        .ok_or_else(|| failure(format!("{file} has no {marker} marker")).into())
}

/// snapshot debugging (snapshotdebugger attach, status, finish, then show).
/// The server drops the context when the captured request ends, so the finish
/// is sent while it runs.
///
/// The capture is armed for the next web service session on the tenant. Any
/// such request that does not reach the snappoint binds it and Business
/// Central ends the capture with that request, so the CLI reports a session
/// that was not seen as Started. On the CDX Sandbox that happened in 3 runs
/// in a row on 21 December with the fixture's own GETs and in 1 of 15 runs of
/// the step alone, and a GET of the companies list right after arming does it
/// every time. The step arms again up to `SNAPSHOT_ATTEMPTS` times in that
/// case. With `AL_LIVE_BC_SNAPSHOT_INTERFERE=1` the first capture is bound by
/// such a GET, to show that the step meets the case and recovers.
async fn step_snapshot(contract: &LiveContract) -> AnyResult<String> {
    let _daemon = DaemonGuard::reset(&contract.project);
    let api = ApiClient::connect(contract).await?;
    let interfere = std::env::var("AL_LIVE_BC_SNAPSHOT_INTERFERE").is_ok_and(|value| value == "1");
    let mut dropped = Vec::new();
    for attempt in 1..=SNAPSHOT_ATTEMPTS {
        match capture_snapshot(contract, &api, interfere && attempt == 1).await {
            Err(error) if attempt < SNAPSHOT_ATTEMPTS && bound_without_a_stop(&error.to_string()) => {
                eprintln!("snapshot capture {attempt} ended without a stop, arming again");
                dropped.push(attempt);
            }
            Err(error) => return Err(error),
            Ok(detail) if dropped.is_empty() => return pass(detail),
            Ok(detail) => {
                return pass(format!(
                    "{detail}. Captures {dropped:?} were bound by a request that did not reach the snappoint"
                ))
            }
        }
    }
    unreachable!("the last attempt returns")
}

/// Captures per run when each ends with the CLI's not started note.
const SNAPSHOT_ATTEMPTS: usize = 3;

/// Parts of the CLI error for a context the server dropped, before or after a
/// status call saw it Started.
const DROPPED_NOTES: [&str; 2] = [
    "The session was not seen as Started",
    "The session was seen as Started, so the captured request ended first",
];

/// A request held at the snappoint takes about two seconds per row.
const STOPPED_REQUEST_SECONDS: f64 = 1.0;

/// Whether a failed capture is the case the step arms again for: the CLI says
/// the server dropped the context, and none of the fixture's GETs was held at
/// the snappoint. A GET that was held means the capture bound the fixture and
/// the finish came too late, which is a failure of the CLI.
fn bound_without_a_stop(error: &str) -> bool {
    // The status call before the finish sends no request, and a finish can
    // fail before the first GET: no list or an empty one means none was held.
    let requests = error
        .rsplit_once("Requests: ")
        .map_or("", |(_, requests)| requests.trim());
    let seconds: Option<Vec<f64>> = requests
        .split(", ")
        .filter(|request| !request.is_empty())
        .map(|request| {
            request
                .split_once(" in ")
                .and_then(|(_, time)| time.trim().strip_suffix(" s"))
                .and_then(|time| time.parse().ok())
        })
        .collect();
    DROPPED_NOTES.iter().any(|note| error.contains(note))
        && seconds.is_some_and(|seconds| {
            seconds
                .iter()
                .all(|&seconds| seconds < STOPPED_REQUEST_SECONDS)
        })
}

#[test]
fn a_capture_is_armed_again_only_when_no_request_stopped() {
    let gone = "the server no longer knows this debugging context";
    let cases = [
        (
            "not started, fast GETs",
            format!("{gone}. The session was not seen as Started. Requests: 200 in 0.1 s, 200 in 0.4 s"),
            true,
        ),
        (
            "started and ended, fast GETs",
            format!("{gone}. The session was seen as Started, so the captured request ended first. Requests: 200 in 0.1 s"),
            true,
        ),
        (
            "not started, no GET yet",
            format!("{gone}. The session was not seen as Started. Requests: "),
            true,
        ),
        (
            "gone at the status call before the finish",
            format!("{gone}. The session was not seen as Started. Start a new capture."),
            true,
        ),
        (
            "a GET was held at the snappoint",
            format!("{gone}. The session was seen as Started, so the captured request ended first. Requests: 200 in 5.4 s, 200 in 0.1 s"),
            false,
        ),
        (
            "another error",
            "the deadline passed. Requests: 200 in 0.1 s".to_string(),
            false,
        ),
    ];
    for (label, error, expected) in cases {
        assert_eq!(bound_without_a_stop(&error), expected, "{label}: {error}");
    }
}

/// One arm, finish and show. `interfere` sends a GET that does not run the
/// fixture right after arming.
async fn capture_snapshot(
    contract: &LiveContract,
    api: &ApiClient,
    interfere: bool,
) -> AnyResult<String> {
    let line = marker_line(&contract.project, SNAPPOINT_FILE, "LIVE_BC_SNAPPOINT")?;
    let snap = format!("{SNAPPOINT_FILE}:{line}");
    let started = cli_json(
        contract,
        &[
            "snapshot",
            "start",
            "--break-on-next",
            "WebServiceClient",
            "--snap",
            &snap,
            "--config",
            &contract.config_name,
        ],
    )?;
    let context = started["debuggingContext"]
        .as_str()
        .ok_or_else(|| {
            failure(format!(
                "snapshot start returned no debuggingContext: {started}"
            ))
        })?
        .to_string();
    let before = cli_json(contract, &["snapshot", "status", "--context", &context])?;
    if before["status"] != "Initialized" {
        return Err(failure(format!("the armed capture has the status {before}")).into());
    }
    if interfere {
        let response = api
            .get(&format!("{}/v2.0/companies", api.base))
            .send()
            .await?;
        response.bytes().await?;
    }
    // A row of the page is one stop of about two seconds, so five seconds
    // record some of them and leave the request running.
    let (finished, requests) = cli_during_gets(
        contract,
        &[
            "snapshot",
            "finish",
            "--context",
            &context,
            "--wait-started",
            "60",
            "--after",
            "5",
        ],
        api,
        &api.fixture_url(),
    )
    .await?;
    match finished["zipPath"].as_str() {
        Some(zip) if Path::new(zip).is_file() => {
            let shown = cli_json(contract, &["snapshot", "show", zip])?;
            let stops = shown["stops"].as_array().map_or(0, Vec::len);
            if stops == 0 {
                return Err(failure(format!("snapshot zip has no stops: {shown}")).into());
            }
            Ok(format!(
                "WebServiceClient, context {}: {} when armed, {} before the finish, {stops} stops. Requests: {requests}",
                context.get(..8).unwrap_or_default(),
                before["status"].as_str().unwrap_or("?"),
                finished["statusBeforeFinish"].as_str().unwrap_or("?")
            ))
        }
        _ => Err(failure(format!(
            "finish returned no snapshot for a snappoint at {snap}: {}",
            first_line(finished["message"].as_str().unwrap_or("no message"))
        ))
        .into()),
    }
}

/// The trigger of the fixture's work page that runs a loop for every row.
const SAMPLED_METHOD: &str = "OnAfterGetRecord";
/// The id of that page. A hotspot names its object by a URL such as
/// `al-preview://allang/Codeunit/7774/Codeunit_7774.dal`.
const SAMPLED_OBJECT: &str = "98102";

/// Proof that the capture measured the fixture's loop: measured times, the
/// trigger among the hotspots with time of its own, and totals that fit in the
/// recording.
fn profile_evidence(analysis: &Value) -> Result<String, String> {
    if analysis["state"] != "measured" {
        return Err(format!(
            "the profile is {}, not measured: {}",
            analysis["state"], analysis["message"]
        ));
    }
    let duration = analysis["durationMs"].as_f64().unwrap_or(0.0);
    if duration <= 0.0 {
        return Err(format!("the profile lasts {duration} ms"));
    }
    // The sample intervals add up to the recording only approximately.
    let limit = duration * 1.05;
    let spots = analysis["hotspots"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let time = |spot: &Value, field: &str| spot[field].as_f64().unwrap_or(f64::NAN);
    for spot in spots {
        let (own, total) = (time(spot, "selfTimeMs"), time(spot, "totalTimeMs"));
        // The last term covers rounding in the sums.
        if !(own >= 0.0 && total <= limit && own <= total + 0.001) {
            return Err(format!(
                "{spot} does not fit in a recording of {duration} ms"
            ));
        }
    }
    let self_sum: f64 = spots.iter().map(|spot| time(spot, "selfTimeMs")).sum();
    if self_sum > limit {
        return Err(format!(
            "the self times add up to {self_sum} ms in a recording of {duration} ms"
        ));
    }
    let method = spots
        .iter()
        .filter(|spot| {
            spot["procedure"]
                .as_str()
                .is_some_and(|name| name.contains(SAMPLED_METHOD))
                && spot["object"]
                    .as_str()
                    .is_some_and(|object| object.contains(SAMPLED_OBJECT))
        })
        .map(|spot| time(spot, "selfTimeMs"))
        .sum::<f64>();
    if method <= 0.0 {
        let names: Vec<String> = spots
            .iter()
            .take(10)
            .map(|spot| format!("{} in {}", spot["procedure"], spot["object"]))
            .collect();
        return Err(format!(
            "no time was measured in {SAMPLED_METHOD} of object {SAMPLED_OBJECT}. Hotspots: {}",
            names.join(", ")
        ));
    }
    Ok(format!(
        "{SAMPLED_METHOD} of object {SAMPLED_OBJECT} took {method:.1} ms of a {duration:.1} ms recording"
    ))
}

#[test]
fn profile_evidence_needs_measured_time_in_the_sampled_method() {
    let spot = |procedure: &str, object: &str, own: f64, total: f64| {
        json!({"procedure": procedure, "object": object, "selfTimeMs": own,
            "totalTimeMs": total, "hitCount": 1})
    };
    let page = "al-preview://allang/Page/98102/Page_98102.dal";
    let ours = |own, total| spot(SAMPLED_METHOD, page, own, total);
    let analysis = |state: &str, hotspots: Vec<Value>| json!({"state": state, "message": "m", "durationMs": 1000.0, "hotspots": hotspots});
    profile_evidence(&analysis("measured", vec![ours(400.0, 400.0)])).unwrap();
    for (rejected, reason) in [
        (analysis("estimated", vec![ours(400.0, 400.0)]), "estimated"),
        (analysis("empty", vec![]), "empty"),
        (
            analysis("measured", vec![spot("IdleTime", "", 900.0, 900.0)]),
            "no time was measured",
        ),
        (
            analysis("measured", vec![ours(0.0, 10.0)]),
            "no time was measured",
        ),
        (analysis("measured", vec![ours(2000.0, 2000.0)]), "fit"),
        (
            analysis("measured", vec![ours(600.0, 600.0), ours(600.0, 600.0)]),
            "add up",
        ),
    ] {
        let error = profile_evidence(&rejected).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

/// The rows of the profiled request. They take several seconds. A profile
/// covers one request, and one shorter than a few sampling intervals of 50 ms
/// comes back empty.
const PROFILED_ROWS: u32 = 4000;
/// The most requests sent until one binds the profile.
const PROFILE_REQUESTS: u32 = 5;

/// profiling (snapshotdebugger attach with ExecutionContext Profiling, sampling)
async fn step_profile(contract: &LiveContract) -> AnyResult<String> {
    let _daemon = DaemonGuard::reset(&contract.project);
    let api = ApiClient::connect(contract).await?;
    let started = cli_json(
        contract,
        &[
            "profile",
            "start",
            "--break-on-next",
            "WebServiceClient",
            "--config",
            &contract.config_name,
        ],
    )?;
    let context = started["debuggingContext"]
        .as_str()
        .ok_or_else(|| {
            failure(format!(
                "profile start returned no debuggingContext: {started}"
            ))
        })?
        .to_string();
    // The profile covers the request that binds, so a request is repeated only
    // while the status says that none has.
    let mut requests = 0;
    loop {
        let response = api.get(&api.work_url(PROFILED_ROWS)).send().await?;
        let status = response.status();
        response.bytes().await?;
        requests += 1;
        if !status.is_success() {
            return Err(failure(format!("the profiled request answered {status}")).into());
        }
        let now = cli_json(contract, &["profile", "status", "--context", &context])?;
        if now["status"] != "Initialized" || requests == PROFILE_REQUESTS {
            break;
        }
    }
    let stopped = cli_json(contract, &["profile", "stop", "--context", &context])?;
    let load = format!("{requests} request(s) for {PROFILED_ROWS} rows each");
    // A failed check may describe another request. Leave files under the
    // normal project cleanup policy, never copy them to a persistent tempdir.
    let path = stopped["profilePath"]
        .as_str()
        .filter(|path| Path::new(path).is_file())
        .ok_or_else(|| failure(format!("no profile came back after {load}")))?;
    let analysis = cli_json(contract, &["profile", "analyze", path, "--top", "1000"])?;
    let evidence =
        profile_evidence(&analysis).map_err(|reason| failure(format!("{reason} after {load}")))?;
    pass(format!("{evidence}, after {load}"))
}

/// symbol download (server route, dev/packages)
fn step_symbols(contract: &LiveContract) -> AnyResult<String> {
    let result = cli_json(contract, &["download-symbols", "--source", "server"])?;
    let downloaded = result["downloaded"].as_u64().unwrap_or(0);
    let failed = result["failed"].as_u64().unwrap_or(0);
    if downloaded == 0 || failed > 0 {
        return Err(failure(format!(
            "download-symbols --source server: {downloaded} downloaded, {failed} failed: {result}"
        ))
        .into());
    }
    let packages = std::fs::read_dir(contract.project.join(".alpackages"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "app"))
        .count();
    if packages == 0 {
        return Err(failure("download-symbols left no .app in .alpackages").into());
    }
    pass(format!("{downloaded} packages downloaded"))
}

fn print_summary(reports: &[StepReport]) {
    println!("\n=== Live BC contract summary ===");
    println!("{:<20} {:<6} {:<46} detail", "step", "result", "BC API");
    for report in reports {
        println!(
            "{:<20} {:<6} {:<46} {}",
            report.name,
            report.status(),
            report.api,
            first_line(report.detail())
        );
    }
}

#[tokio::test]
#[ignore = "requires explicit live inputs and an installed fixture; use --read-only"]
async fn live_bc_read_only_contract() -> AnyResult<()> {
    let api = LiveContract::from_env(ContractMode::ReadOnly)
        .await
        .map_err(|_| failure("UNAVAILABLE: live target or company resolution failed"))?
        .api;
    read_only_contract::check(&api.base, &api.company, &api.name, |url| {
        let request = api.get(&url);
        async move {
            let response = request.send().await.ok()?;
            if response.status() != reqwest::StatusCode::OK {
                return None;
            }
            response.json().await.ok()
        }
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires explicit live Business Central inputs; run via make live-bc-contracts"]
async fn live_bc_publish_dap_test_and_snapshot_contract() -> AnyResult<()> {
    let contract = LiveContract::from_env(ContractMode::Full).await?;
    // Keep all eight evidence rows, but never run through a failed prerequisite.
    let mut blocked = false;
    let mut reports = Vec::new();
    macro_rules! step {
        ($name:expr, $api:expr, $run:expr) => {{
            let result = if blocked {
                None
            } else {
                println!("--- step {} ---", $name);
                Some($run.await.map_err(|_| ()))
            };
            blocked = !matches!(result, Some(Ok(_)));
            reports.push(StepReport {
                name: $name,
                api: $api,
                result,
            });
        }};
    }
    // The publish compiles the fixture against .alpackages, so the symbol
    // download runs first. Its row is moved to the end of the table.
    step!(
        "symbol download",
        "GET /dev/packages (server route)",
        async { step_symbols(&contract) }
    );
    let symbols = reports.remove(0);
    step!("publish", "POST /dev/apps", step_publish(&contract));
    step!(
        "dap attach",
        "debugger hub, dev/debug breakpoints",
        step_dap(&contract)
    );
    step!("live test run", "dev/TestRunnerHub", async {
        step_test_run(&contract)
    });
    step!(
        "dap from live test",
        "debugger hub, dev/TestRunnerHub",
        step_debug_test(&contract)
    );
    step!(
        "live test snapshots",
        "debugger hub, dev/TestRunnerHub",
        async { step_test_snapshots(&contract) }
    );
    step!(
        "snapshot debugging",
        "v2.0/{env}/snapshotdebugger/attach|status|finish",
        step_snapshot(&contract)
    );
    step!(
        "profiling",
        "snapshotdebugger attach, ExecutionContext Profiling",
        step_profile(&contract)
    );
    reports.push(symbols);
    print_summary(&reports);
    let failed: Vec<&str> = reports
        .iter()
        .filter(|report| report.status() == "FAIL")
        .map(|report| report.name)
        .collect();
    if blocked {
        return Err(failure(format!("live contract steps failed: {}", failed.join(", "))).into());
    }
    Ok(())
}

/// The web service attach of the contract, repeated `AL_LIVE_BC_DAP_RUNS`
/// times (10 when unset). Each run prints its result and duration.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires explicit live Business Central inputs"]
async fn live_bc_dap_attach_repeats() -> AnyResult<()> {
    let contract = LiveContract::from_env(ContractMode::Full).await?;
    let runs: usize = std::env::var("AL_LIVE_BC_DAP_RUNS")
        .ok()
        .map(|runs| runs.parse())
        .transpose()?
        .unwrap_or(10);
    // `symbols`, `publish` or both, comma separated: steps of the contract to
    // run before each attach, as the full contract does.
    let before = std::env::var("AL_LIVE_BC_DAP_BEFORE").unwrap_or_default();
    if before
        .split(',')
        .any(|step| !matches!(step, "" | "symbols" | "publish"))
    {
        return Err(failure("unknown attach prerequisite").into());
    }
    let mut failed = 0;
    for run in 1..=runs {
        for step in before.split(',').filter(|step| !step.is_empty()) {
            let result = match step {
                "symbols" => step_symbols(&contract),
                "publish" => step_publish(&contract).await,
                _ => unreachable!("validated before beginning the run"),
            };
            result.map_err(|_| failure("attach prerequisite failed"))?;
            println!("run {run} {step}: PASS");
        }
        trace_time("attach step");
        let start = Instant::now();
        let result = exercise_native_dap(&contract).await;
        let seconds = start.elapsed().as_secs_f64();
        match result {
            Ok(()) => println!("dap attach run {run}: PASS in {seconds:.1} s"),
            Err(_) => {
                failed += 1;
                println!("dap attach run {run}: FAIL in {seconds:.1} s");
            }
        }
    }
    println!("dap attach: {} of {runs} passed", runs - failed);
    if failed > 0 {
        return Err(failure(format!("{failed} of {runs} attach runs failed")).into());
    }
    Ok(())
}
