//! Snapshot debugging of a Business Central environment: the daemon method
//! `snapshot` with the commands `start`, `status`, `finish`, `list` and `show`.
//!
//! Routes checked before writing this: the AL host's LSP route needs the AL
//! extension, and Microsoft's snapshot MCP proxy needs a server side MCP
//! configuration and is a Microsoft dependency this toolchain avoids, so the
//! commands call the snapshot debugger REST endpoints natively through
//! `al_dap::dap::bc_debug::snapshot_debugger`, which reuses the debugger's
//! `BcDebugConfig` and token path. Configuration lookup, authorisation and
//! token acquisition are the ones `debug start` uses (`debug_dispatch`), and the
//! user name and BaseApp lookups are the Automation API calls in
//! `bc_debug::automation`. Nothing here sends a request of its own.
//!
//! A session is remembered between commands in `al_bc::snapshot::state`. The
//! access token is never stored: every command gets one again.

use std::path::{Path, PathBuf};
use std::time::Duration;

use al_bc::snapshot::archive::{render_stops, RenderOptions, SnapshotArchive};
use al_bc::snapshot::state::{SessionRecord, SessionStore, SnappointRecord};
use al_dap::dap::bc_debug::snapshot_capture::{
    self, environment_version_warnings, not_armed_error, parse_client_type, parse_verbosity,
    CaptureError, Deadline, FinishResult, Reserved, StartRequest, StartWait, VersionInfo,
};
use al_dap::dap::bc_debug::snapshot_debugger::{
    guard_production, SnapshotDebuggerError, SnapshotProfile, SnapshotProfileKind,
    SnapshotSamplingInterval,
};
use al_dap::dap::bc_debug::BcDebugConfig;
use al_protocol::jsonrpc::{error_codes, Response};
use al_workspace::Workspace;
use serde_json::{json, Value};

use super::containment::{resolve_param_within_project, resolve_write_param_within_project};
use super::debug_dispatch::{acquire_bc_token, debug_config_from_server_config, pick_named_config};
use crate::server::dap_mode::snappoints::{
    alpackages_app_version, parse_snap_spec, resolve_snappoint, ResolvedSnappoint, SnapSource,
};

type Failure = (i32, String);

fn invalid(message: impl Into<String>) -> Failure {
    (error_codes::INVALID_PARAMS, message.into())
}

fn internal(message: impl Into<String>) -> Failure {
    (error_codes::INTERNAL_ERROR, message.into())
}

pub(in crate::server::daemon) fn answer(id: u64, outcome: Result<Value, Failure>) -> Response {
    match outcome {
        Ok(value) => Response::ok(id, value),
        Err((code, message)) => Response::error(id, code, message),
    }
}

fn snapshot_failure(error: SnapshotDebuggerError) -> Failure {
    match error {
        SnapshotDebuggerError::Production => invalid(error.to_string()),
        other => internal(other.to_string()),
    }
}

fn capture_failure(error: CaptureError) -> Failure {
    match error {
        CaptureError::Invalid(message) => invalid(message),
        CaptureError::Internal(message) | CaptureError::Gone(message) => internal(message),
        CaptureError::Snapshot(error) => snapshot_failure(error),
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_STORE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    pub(super) static TEST_AUTOMATION_BASE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static TEST_CLOCK: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicU64>>> = const { std::cell::RefCell::new(None) };
}

/// Milliseconds a test adds to the clock the start deadline reads. The
/// returned counter is shared with mock answers that move it forward.
#[cfg(test)]
pub(super) fn use_test_clock() -> std::sync::Arc<std::sync::atomic::AtomicU64> {
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    TEST_CLOCK.with(|cell| *cell.borrow_mut() = Some(clock.clone()));
    clock
}

/// Point the session store of the current test thread at `dir`.
#[cfg(test)]
pub(crate) fn use_test_store(dir: PathBuf) {
    TEST_STORE.with(|cell| *cell.borrow_mut() = Some(dir));
}

fn session_store() -> Result<SessionStore, Failure> {
    #[cfg(test)]
    if let Some(dir) = TEST_STORE.with(|cell| cell.borrow().clone()) {
        return Ok(SessionStore::at(dir));
    }
    SessionStore::default_location()
        .ok_or_else(|| internal("no local data directory for the snapshot session store"))
}

/// An explicit Automation API base for tests. Production code always derives
/// the base from the configuration.
fn automation_base_override() -> Option<String> {
    #[cfg(test)]
    {
        TEST_AUTOMATION_BASE.with(|cell| cell.borrow().clone())
    }
    #[cfg(not(test))]
    {
        None
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, Failure> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => {
            Err(invalid(format!("'{key}' must not be empty when supplied")))
        }
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(invalid(format!("'{key}' must be a string when supplied"))),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<bool, Failure> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(format!("'{key}' must be a boolean when supplied"))),
    }
}

/// A string list given as an array or as one comma separated string.
fn opt_list(params: &Value, key: &str) -> Result<Option<Vec<String>>, Failure> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(
            text.split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect(),
        )),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(|text| text.trim().to_string())
                    .ok_or_else(|| invalid(format!("'{key}' must hold strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid(format!(
            "'{key}' must be a list of strings or one comma separated string"
        ))),
    }
}

fn object_type_name(number: i32) -> String {
    al_bc::snapshot::archive::ObjectType::from_i8(number as i8).display_name()
}

fn project_root(workspace: &Workspace) -> Result<PathBuf, Failure> {
    super::project_root_with_wait(workspace)
        .map_err(internal)?
        .ok_or_else(|| invalid("No active project"))
}

fn launch_file(root: &Path) -> Result<al_bc::launch::DebugConfigFile, Failure> {
    al_bc::launch::find_launch_config(root)
        .map_err(|error| invalid(error.to_string()))?
        .ok_or_else(|| {
            invalid(
                "No debug configuration found in project (.zed/debug.json or .vscode/launch.json)",
            )
        })
}

/// The debug configuration `name` (the first one when absent) of the project,
/// with the name it resolved to.
fn load_config(root: &Path, name: Option<&str>) -> Result<(BcDebugConfig, String), Failure> {
    let file = launch_file(root)?;
    let picked = pick_named_config(&file.configs, name).map_err(invalid)?;
    let config = debug_config_from_server_config(picked);
    config.validate_native().map_err(invalid)?;
    Ok((config, picked.name.clone()))
}

/// Kept back from the client's wait so the answer reaches the client before
/// it stops waiting.
const REPLY_MARGIN: Duration = Duration::from_secs(15);
/// The client wait assumed when a start carries no `budgetMs`: the CLI's
/// default for a snapshot start.
const DEFAULT_BUDGET: Duration = Duration::from_secs(600);

/// A monotonic clock for the start deadline. Tests move it forward with
/// `use_test_clock`.
fn daemon_clock() -> Duration {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let real = ORIGIN.get_or_init(std::time::Instant::now).elapsed();
    #[cfg(test)]
    let real = real
        + Duration::from_millis(TEST_CLOCK.with(|cell| {
            cell.borrow()
                .as_ref()
                .map_or(0, |clock| clock.load(std::sync::atomic::Ordering::SeqCst))
        }));
    real
}

/// The deadline of a start: `budgetMs` (the client's wait) less the reply
/// margin.
fn start_deadline(params: &Value) -> Result<Deadline, Failure> {
    let budget = match params.get("budgetMs") {
        None | Some(Value::Null) => DEFAULT_BUDGET,
        Some(value) => Duration::from_millis(
            value
                .as_u64()
                .filter(|ms| *ms > 0)
                .ok_or_else(|| invalid("'budgetMs' must be a positive integer"))?,
        ),
    };
    Ok(Deadline::after(
        budget.saturating_sub(REPLY_MARGIN),
        daemon_clock,
    ))
}

/// Run a lookup of a start inside the deadline.
async fn within<T>(
    deadline: &Deadline,
    step: impl std::future::Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    deadline
        .run(step)
        .await
        .unwrap_or_else(|| Err(capture_failure(not_armed_error())))
}

/// Run `prepare` for a reserved start. When it fails, the reserved record is
/// removed while its lock is still held, since nothing was armed.
async fn prepared_or_released<T>(
    store: &SessionStore,
    reserved: Reserved,
    prepare: impl std::future::Future<Output = Result<T, Failure>>,
) -> Result<(T, Reserved), Failure> {
    match prepare.await {
        Ok(value) => Ok((value, reserved)),
        Err(error) => {
            let _ = store.remove(reserved.context());
            drop(reserved);
            Err(error)
        }
    }
}

fn http_client(config: &BcDebugConfig) -> Result<reqwest::Client, Failure> {
    if config.accept_invalid_certs {
        al_bc::http_auth::warn_insecure_tls("snapshot debugger");
    }
    reqwest::Client::builder()
        .danger_accept_invalid_certs(config.accept_invalid_certs)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(300))
        // A sign-in redirect answering 200 would otherwise pass as a result.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| internal(format!("Cannot create the HTTP client: {error}")))
}

async fn token_for(
    workspace: &Workspace,
    config: &BcDebugConfig,
    params: &Value,
) -> Result<String, Failure> {
    let supplied = opt_str(params, "accessToken")?.unwrap_or_default();
    acquire_bc_token(
        workspace,
        config,
        supplied,
        al_project::trust::TargetSource::Repository,
    )
    .await
}

fn origin_text(source: &SnapSource) -> String {
    match source {
        SnapSource::WorkspaceFile(path) => format!("workspace file {}", path.display()),
        SnapSource::PackageSource {
            package,
            publisher,
            version,
            ..
        } => {
            let mut text = format!("package source {package}");
            if let Some(publisher) = publisher {
                text.push_str(&format!(" by {publisher}"));
            }
            if let Some(version) = version {
                text.push_str(&format!(" {version}"));
            }
            text
        }
        SnapSource::ObjectId => "object id".to_string(),
    }
}

fn snappoints_json(points: &[ResolvedSnappoint]) -> Value {
    Value::Array(
        points
            .iter()
            .map(|point| {
                json!({
                    "objectType": object_type_name(point.object_type),
                    "id": point.object_id,
                    "line": point.line1,
                    "condition": point.condition,
                    "origin": origin_text(&point.source),
                })
            })
            .collect(),
    )
}

async fn start(workspace: &Workspace, params: &Value) -> Result<Value, Failure> {
    let root = project_root(workspace)?;
    let allow_production = opt_bool(params, "allowProduction")?;
    let client_text = opt_str(params, "breakOnNext")?.ok_or_else(|| {
        invalid("Missing 'breakOnNext' (WebClient, WebServiceClient, Background or ClientService)")
    })?;
    let (_, client_name) = parse_client_type(client_text).map_err(invalid)?;
    // SnapPoint is the default, as in Microsoft's snapshot debugging.
    let verbosity_name = match opt_str(params, "verbosity")? {
        None => "SnapPoint",
        Some(text) => parse_verbosity(text).map_err(invalid)?.1,
    };
    let session_id = match params.get("sessionId") {
        None | Some(Value::Null) => -1,
        Some(value) => value
            .as_i64()
            .filter(|n| *n >= -1)
            .ok_or_else(|| invalid("'sessionId' must be -1 or a non negative integer"))?,
    };
    // Snappoints are optional: SnapPoint verbosity also records a method
    // context that holds an exception.
    let specs = match params.get("snaps") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .ok_or_else(|| invalid("'snaps' must hold strings"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(invalid("'snaps' must be a list of strings")),
    };
    let user = opt_str(params, "userId")?;

    let (config, config_name) = load_config(&root, opt_str(params, "config")?)?;
    guard_production(&config, allow_production).map_err(snapshot_failure)?;

    let mut points = Vec::new();
    for text in specs {
        let spec =
            parse_snap_spec(text).map_err(|error| invalid(format!("snap `{text}`: {error}")))?;
        points.push(
            resolve_snappoint(&workspace.file_index, &workspace.symbols, &root, &spec)
                .map_err(|error| invalid(format!("snap `{text}`: {error}")))?,
        );
    }
    let snappoints = points
        .iter()
        .map(|point| SnappointRecord {
            object_type: point.object_type,
            object_id: point.object_id,
            line0: point.line0,
            condition: point.condition.clone(),
        })
        .collect::<Vec<_>>();

    let deadline = start_deadline(params)?;
    let store = session_store()?;
    let reserved =
        snapshot_capture::reserve(&store, &config, &root, Some(config_name.clone()), None)
            .await
            .map_err(capture_failure)?;
    let ((token, http, user_id, warnings), reserved) =
        prepared_or_released(&store, reserved, async {
            let token = token_for(workspace, &config, params).await?;
            let http = http_client(&config)?;
            let user_id = match user {
                Some(user) => Some(
                    within(&deadline, async {
                        snapshot_capture::resolve_user(
                            &http,
                            &config,
                            &token,
                            automation_base_override().as_deref(),
                            user,
                        )
                        .await
                        .map_err(capture_failure)
                    })
                    .await?,
                ),
                None => None,
            };
            // The version lookup is a service tier request by the same user.
            // Made after the attach it would be the next session on the tenant
            // that a WebServiceClient attach waits for, and the server would
            // end the session before the caller's first status. It runs first.
            let mut warnings = Vec::new();
            if !points.is_empty() {
                let info = VersionInfo {
                    package_version: points.iter().find_map(|point| match &point.source {
                        SnapSource::PackageSource { version, .. } => version.clone(),
                        _ => None,
                    }),
                    alpackages_base_app: alpackages_app_version(
                        &root,
                        "Microsoft",
                        "Base Application",
                    ),
                };
                warnings.extend(
                    within(&deadline, async {
                        Ok(environment_version_warnings(
                            &http,
                            &config,
                            &token,
                            automation_base_override().as_deref(),
                            &info,
                        )
                        .await)
                    })
                    .await?,
                );
            }
            Ok((token, http, user_id, warnings))
        })
        .await?;

    let started = snapshot_capture::start(
        &http,
        &token,
        &store,
        StartRequest {
            config: &config,
            configuration_name: Some(config_name),
            project_root: &root,
            client_type: client_name,
            verbosity: verbosity_name,
            session_id,
            user_id,
            snappoints,
            allow_production,
            profile: None,
            reserved: Some(reserved),
            deadline: Some(deadline),
        },
    )
    .await
    .map_err(capture_failure)?;

    Ok(json!({
        "cmd": "start",
        "debuggingContext": started.record.debugging_context,
        "attachKind": started.attach_kind,
        "snappoints": snappoints_json(&points),
        "warnings": warnings,
    }))
}

/// Which kind of remembered session a command works on. A snapshot command
/// refuses a profiling session and the other way round, and "the latest one"
/// means the latest of the same kind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Snapshot,
    Profile,
}

impl SessionKind {
    fn noun(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Profile => "profiling",
        }
    }

    fn matches(self, record: &SessionRecord) -> bool {
        record.profile.is_some() == (self == Self::Profile)
    }
}

/// Whether two project roots name the same directory. Paths that cannot be
/// canonicalised are compared as they are.
fn same_project(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Whether a configuration points at the tenant, environment and server that a
/// record was started against.
fn same_target(config: &BcDebugConfig, record: &SessionRecord) -> bool {
    config.tenant.eq_ignore_ascii_case(&record.tenant)
        && config.environment_name == record.environment_name
        && config
            .environment_type
            .eq_ignore_ascii_case(&record.environment_type)
        && config.server == record.server
        && config.server_instance == record.server_instance
}

/// The record named by `context`, or else the newest unfinished one of this
/// kind that was started in the active project `root`. With no project, no
/// record matches.
fn pick_record(
    params: &Value,
    kind: SessionKind,
    root: Option<&Path>,
) -> Result<SessionRecord, Failure> {
    let store = session_store()?;
    let noun = kind.noun();
    match opt_str(params, "context")? {
        Some(context) => {
            let stored = store
                .load(context)
                .map_err(|error| invalid(format!("context `{context}`: {error}")))?;
            let Some(record) = stored else {
                // A context the store does not hold, for example one a start
                // armed before its record could be written.
                let root = root.ok_or_else(|| {
                    invalid(format!(
                        "no remembered {noun} session for context `{context}`, and no active project to take the configuration from"
                    ))
                })?;
                return unremembered_record(params, kind, root, context);
            };
            if kind.matches(&record) {
                Ok(record)
            } else {
                Err(invalid(format!(
                    "context `{context}` is not a {noun} session"
                )))
            }
        }
        None => store
            .list()
            .map_err(|error| internal(format!("cannot read the snapshot session store: {error}")))?
            .into_iter()
            .find(|record| {
                kind.matches(record)
                    && record.finished_at.is_none()
                    && root.is_some_and(|root| same_project(root, &record.project_root))
            })
            .ok_or_else(|| {
                invalid(format!(
                    "no remembered {noun} session: run `{} start` first",
                    match kind {
                        SessionKind::Snapshot => "snapshot",
                        SessionKind::Profile => "profile",
                    }
                ))
            }),
    }
}

/// A record for a context the store does not hold, built from the project's
/// configuration `config` (the first one when absent). It has no affinity
/// cookie.
fn unremembered_record(
    params: &Value,
    kind: SessionKind,
    root: &Path,
    context: &str,
) -> Result<SessionRecord, Failure> {
    let (config, name) = load_config(root, opt_str(params, "config")?)?;
    Ok(SessionRecord {
        debugging_context: context.to_ascii_lowercase(),
        affinity_cookie: None,
        attach_kind: String::new(),
        created_at: al_bc::snapshot::state::now_secs(),
        project_root: root.to_path_buf(),
        configuration_name: Some(name),
        tenant: config.tenant.clone(),
        environment_type: config.environment_type.clone(),
        environment_name: config.environment_name.clone(),
        server: config.server.clone(),
        server_instance: config.server_instance.clone(),
        snapshot_port: config.snapshot_port,
        client_type: String::new(),
        user_id: None,
        session_id: -1,
        verbosity: String::new(),
        snappoints: Vec::new(),
        last_status: None,
        last_status_at: None,
        started_at: None,
        zip_path: None,
        finished_at: None,
        profile: (kind == SessionKind::Profile).then(|| "Unknown".to_string()),
    })
}

/// `stop` for the JSON output, with `locals` and `globals` cut to the names in
/// `vars` (case insensitive, as the text output does). Children are kept.
/// `fields` has no JSON meaning, because JSON carries the whole record.
fn json_stop(
    stop: &al_bc::snapshot::archive::Stop,
    vars: Option<&[String]>,
) -> al_bc::snapshot::archive::Stop {
    let mut stop = stop.clone();
    if let Some(vars) = vars {
        let wanted: Vec<String> = vars.iter().map(|v| v.trim().to_lowercase()).collect();
        let keep = |v: &al_bc::snapshot::archive::Variable| wanted.contains(&v.name.to_lowercase());
        stop.locals.retain(keep);
        stop.globals.retain(keep);
    }
    stop
}

/// The configuration of a record that has no configuration name (a Zed
/// capture). It is the one whose target matches the record. Also used for a
/// named record whose name is no longer in the configuration file.
fn nameless_config(root: &Path, record: &SessionRecord) -> Result<BcDebugConfig, Failure> {
    let file = launch_file(root)?;
    let matching: Vec<_> = file
        .configs
        .iter()
        .filter(|server| {
            let config = debug_config_from_server_config(server);
            same_target(&config, record) && config.snapshot_port == record.snapshot_port
        })
        .collect();
    match matching.as_slice() {
        [] => Err(invalid(
            "no debug configuration matches the tenant, environment and server of this session, so it is not used for this session",
        )),
        [only] => {
            let config = debug_config_from_server_config(only);
            config.validate_native().map_err(invalid)?;
            Ok(config)
        }
        many => {
            let names: Vec<&str> = many.iter().map(|server| server.name.as_str()).collect();
            Err(invalid(format!(
                "several debug configurations match the tenant, environment and server of this session ({}), so none is used",
                names.join(", ")
            )))
        }
    }
}

/// Re-read the project's configuration the session was started with and
/// refuse when it now points somewhere else.
fn config_for_record(
    workspace: &Workspace,
    record: &SessionRecord,
) -> Result<(PathBuf, BcDebugConfig), Failure> {
    let root = project_root(workspace)?;
    if !same_project(&root, &record.project_root) {
        return Err(invalid(format!(
            "this session was started in project {}, run the command from there",
            record.project_root.display()
        )));
    }
    let config = match record.configuration_name.as_deref() {
        Some(name) => {
            // The same exact name test that `pick_named_config` applies.
            let in_file = launch_file(&root)?.configs.iter().any(|c| c.name == name);
            if in_file {
                load_config(&root, Some(name))?.0
            } else {
                nameless_config(&root, record).map_err(|(_, message)| {
                    invalid(format!(
                        "configuration `{name}` is not in the configuration file, and {message}"
                    ))
                })?
            }
        }
        None => nameless_config(&root, record)?,
    };
    let differs = !same_target(&config, record) || config.snapshot_port != record.snapshot_port;
    if differs {
        return Err(invalid(
            "the debug configuration's tenant or environment changed since the session started, so it is not used for this session",
        ));
    }
    Ok((root, config))
}

async fn status_session(
    workspace: &Workspace,
    params: &Value,
    kind: SessionKind,
) -> Result<(SessionRecord, snapshot_capture::StatusOutcome), Failure> {
    let allow_production = opt_bool(params, "allowProduction")?;
    let root = project_root(workspace).ok();
    let mut record = pick_record(params, kind, root.as_deref())?;
    let (_, config) = config_for_record(workspace, &record)?;
    guard_production(&config, allow_production).map_err(snapshot_failure)?;
    let store = session_store()?;
    let token = token_for(workspace, &config, params).await?;
    let http = http_client(&config)?;
    let outcome = snapshot_capture::status(
        &http,
        &token,
        &store,
        &config,
        allow_production,
        &mut record,
    )
    .await
    .map_err(capture_failure)?;
    Ok((record, outcome))
}

async fn status(workspace: &Workspace, params: &Value) -> Result<Value, Failure> {
    let (record, outcome) = status_session(workspace, params, SessionKind::Snapshot).await?;
    let mut warnings = Vec::new();
    warnings.extend(outcome.save_error);
    warnings.extend(outcome.warning);
    Ok(json!({
        "cmd": "status",
        "debuggingContext": record.debugging_context,
        "status": outcome.status,
        "secondsSinceStarted": outcome.seconds_since_started,
        "warnings": warnings,
    }))
}

/// An explicit `outputDir` resolved inside the project. A relative path is
/// taken from the project root. `None` means the default `<project>/.snapshots`,
/// which the shared finish contains the same way.
fn output_dir(workspace: &Workspace, params: &Value) -> Result<Option<PathBuf>, Failure> {
    match opt_str(params, "outputDir")? {
        Some(dir) => resolve_write_param_within_project(workspace, "outputDir", Path::new(dir))
            .map(Some)
            .map_err(|rejection| (rejection.code, rejection.message)),
        None => Ok(None),
    }
}

/// The longest `waitStartedSeconds`: the server drops a capture that no
/// session joined after 30 minutes.
const MAX_WAIT_STARTED: u64 = 1800;
/// The longest `finishAfterSeconds`, under the 10 minutes a started session
/// is kept.
const MAX_FINISH_AFTER: u64 = 540;
/// `finishAfterSeconds` when it is not given. A stop takes the server about
/// two seconds, so this records about two.
const DEFAULT_FINISH_AFTER: u64 = 5;

fn opt_seconds(
    params: &Value,
    key: &str,
    range: std::ops::RangeInclusive<u64>,
) -> Result<Option<u64>, Failure> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|seconds| range.contains(seconds))
            .map(Some)
            .ok_or_else(|| {
                invalid(format!(
                    "'{key}' must be a whole number of seconds from {} to {}",
                    range.start(),
                    range.end()
                ))
            }),
    }
}

/// The wait of a `finish` that has `waitStartedSeconds`.
fn start_wait(params: &Value) -> Result<Option<StartWait>, Failure> {
    let limit = opt_seconds(params, "waitStartedSeconds", 1..=MAX_WAIT_STARTED)?;
    let after = opt_seconds(params, "finishAfterSeconds", 0..=MAX_FINISH_AFTER)?;
    match (limit, after) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(invalid(
            "'finishAfterSeconds' needs 'waitStartedSeconds', which says how long to wait for the session",
        )),
        (Some(limit), after) => Ok(Some(StartWait {
            limit: Duration::from_secs(limit),
            after: Duration::from_secs(after.unwrap_or(DEFAULT_FINISH_AFTER)),
            poll: StartWait::POLL,
        })),
    }
}

async fn finish_session(
    workspace: &Workspace,
    params: &Value,
    kind: SessionKind,
    wait: Option<StartWait>,
) -> Result<
    (
        SessionRecord,
        snapshot_capture::FinishOutcome,
        Option<String>,
    ),
    Failure,
> {
    let allow_production = opt_bool(params, "allowProduction")?;
    let dir = output_dir(workspace, params)?;
    let root = project_root(workspace).ok();
    let mut record = pick_record(params, kind, root.as_deref())?;
    let (_, config) = config_for_record(workspace, &record)?;
    guard_production(&config, allow_production).map_err(snapshot_failure)?;
    let store = session_store()?;
    let mut token = token_for(workspace, &config, params).await?;
    let http = http_client(&config)?;
    let mut waited = None;
    if let Some(wait) = wait {
        let status = snapshot_capture::wait_until_started(
            &http,
            &token,
            &store,
            &config,
            allow_production,
            &mut record,
            wait,
        )
        .await
        .map_err(capture_failure)?;
        waited = Some(status);
        // The wait can outlast the token.
        token = token_for(workspace, &config, params).await?;
    }
    let outcome = snapshot_capture::finish(
        &http,
        &token,
        &store,
        &config,
        allow_production,
        &mut record,
        dir.as_deref(),
    )
    .await
    .map_err(capture_failure)?;
    Ok((record, outcome, waited))
}

async fn finish(workspace: &Workspace, params: &Value) -> Result<Value, Failure> {
    let wait = start_wait(params)?;
    let (record, outcome, waited) =
        finish_session(workspace, params, SessionKind::Snapshot, wait).await?;
    let mut warnings = Vec::new();
    warnings.extend(outcome.save_error);
    let mut value = match outcome.result {
        FinishResult::Empty => json!({
            "cmd": "finish",
            "debuggingContext": record.debugging_context,
            "zipPath": null,
            "bytes": 0,
            "cpuProfilePath": null,
            "empty": true,
            "message": "The server returned no snapshot: nothing hit a snappoint, or no matching session ran.",
            "warnings": warnings,
        }),
        FinishResult::Saved {
            zip,
            bytes,
            cpu_profile,
        } => json!({
            "cmd": "finish",
            "debuggingContext": record.debugging_context,
            "zipPath": zip.display().to_string(),
            "bytes": bytes,
            "cpuProfilePath": cpu_profile.map(|p| p.display().to_string()),
            "empty": false,
            "warnings": warnings,
        }),
    };
    // Only a finish that waited has read the status.
    if let Some(status) = waited {
        value["statusBeforeFinish"] = json!(status);
    }
    Ok(value)
}

fn list() -> Result<Value, Failure> {
    let records = session_store()?
        .list()
        .map_err(|error| internal(format!("cannot read the snapshot session store: {error}")))?;
    let sessions = records
        .iter()
        .map(|record| {
            let mut value = serde_json::to_value(record).unwrap_or(Value::Null);
            if let Some(object) = value.as_object_mut() {
                object.remove("affinityCookie");
            }
            value
        })
        .collect::<Vec<_>>();
    Ok(json!({ "cmd": "list", "sessions": sessions }))
}

async fn show(workspace: &Workspace, params: &Value) -> Result<Value, Failure> {
    let path =
        opt_str(params, "path")?.ok_or_else(|| invalid("Missing 'path' of the snapshot zip"))?;
    let path = resolve_param_within_project(workspace, "path", Path::new(path))
        .map_err(|rejection| (rejection.code, rejection.message))?;
    let only_stop = match params.get("stop") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|n| *n >= 1)
                .ok_or_else(|| invalid("'stop' must be a positive integer"))? as usize,
        ),
    };
    let options = RenderOptions {
        vars: opt_list(params, "vars")?,
        fields: opt_list(params, "fields")?.unwrap_or_default(),
        only_stop,
    };
    let as_json = opt_bool(params, "json")?;
    tokio::task::spawn_blocking(move || {
        let archive = SnapshotArchive::open(&path)
            .map_err(|error| invalid(format!("cannot read {}: {error}", path.display())))?;
        let stops = archive.stops();
        if as_json {
            let shown: Vec<_> = stops
                .iter()
                .enumerate()
                .filter(|(i, _)| options.only_stop.is_none_or(|n| n == i + 1))
                .map(|(_, stop)| json_stop(stop, options.vars.as_deref()))
                .collect();
            Ok(json!({ "cmd": "show", "stops": shown }))
        } else {
            Ok(json!({ "cmd": "show", "text": render_stops(&stops, &options) }))
        }
    })
    .await
    .map_err(|error| internal(format!("snapshot reader stopped: {error}")))?
}

/// Profiling start: the daemon method `profiling` with `cmd` `start`. It is
/// the snapshot attach with ExecutionContext 2 (Profiling), `Kind` and, for
/// sampling, `SamplingInterval`, the payload Microsoft's AL host sends
/// (SnapshotDebuggerAttachInitializeRequestHandler.cs:77-91). Nothing else
/// differs from `snapshot start`, so the session is remembered in the same
/// store with `profile` set.
pub(in crate::server::daemon) async fn profile_start(
    workspace: &Workspace,
    params: &Value,
) -> Result<Value, Failure> {
    let root = project_root(workspace)?;
    let allow_production = opt_bool(params, "allowProduction")?;
    let client_text = opt_str(params, "breakOnNext")?.unwrap_or("WebClient");
    let (_, client_name) = parse_client_type(client_text).map_err(invalid)?;
    let kind = match opt_str(params, "kind")?.unwrap_or("sampling") {
        text if text.eq_ignore_ascii_case("sampling") => SnapshotProfileKind::Sampling,
        text if text.eq_ignore_ascii_case("instrumentation") => {
            SnapshotProfileKind::Instrumentation
        }
        other => {
            return Err(invalid(format!(
                "'kind' must be sampling or instrumentation, got `{other}`"
            )))
        }
    };
    let sampling_interval = match (kind, params.get("interval")) {
        (SnapshotProfileKind::Sampling, None | Some(Value::Null)) => {
            Some(SnapshotSamplingInterval::Every100ms)
        }
        (SnapshotProfileKind::Sampling, Some(value)) => Some(
            value
                .as_u64()
                .and_then(SnapshotSamplingInterval::from_millis)
                .ok_or_else(|| invalid("'interval' must be 50, 100 or 150 (milliseconds)"))?,
        ),
        (SnapshotProfileKind::Instrumentation, None | Some(Value::Null)) => None,
        (SnapshotProfileKind::Instrumentation, Some(_)) => {
            return Err(invalid("'interval' only applies to sampling profiles"))
        }
    };
    let session_id = match params.get("sessionId") {
        None | Some(Value::Null) => -1,
        Some(value) => value
            .as_i64()
            .filter(|n| *n >= -1)
            .ok_or_else(|| invalid("'sessionId' must be -1 or a non negative integer"))?,
    };
    let user = opt_str(params, "userId")?;

    let (config, config_name) = load_config(&root, opt_str(params, "config")?)?;
    guard_production(&config, allow_production).map_err(snapshot_failure)?;
    let deadline = start_deadline(params)?;
    let store = session_store()?;
    let reserved = snapshot_capture::reserve(
        &store,
        &config,
        &root,
        Some(config_name.clone()),
        Some(format!("{kind:?}")),
    )
    .await
    .map_err(capture_failure)?;
    let ((token, http, user_id), reserved) = prepared_or_released(&store, reserved, async {
        let token = token_for(workspace, &config, params).await?;
        let http = http_client(&config)?;
        let user_id = match user {
            Some(user) => Some(
                within(&deadline, async {
                    snapshot_capture::resolve_user(
                        &http,
                        &config,
                        &token,
                        automation_base_override().as_deref(),
                        user,
                    )
                    .await
                    .map_err(capture_failure)
                })
                .await?,
            ),
            None => None,
        };
        Ok((token, http, user_id))
    })
    .await?;
    let started = snapshot_capture::start(
        &http,
        &token,
        &store,
        StartRequest {
            config: &config,
            configuration_name: Some(config_name),
            project_root: &root,
            client_type: client_name,
            verbosity: "SnapPoint",
            session_id,
            user_id,
            snappoints: Vec::new(),
            allow_production,
            reserved: Some(reserved),
            deadline: Some(deadline),
            profile: Some(SnapshotProfile {
                kind,
                sampling_interval,
            }),
        },
    )
    .await
    .map_err(capture_failure)?;
    Ok(json!({
        "cmd": "start",
        "debuggingContext": started.record.debugging_context,
        "attachKind": started.attach_kind,
        "profile": started.record.profile,
        "samplingIntervalMs": sampling_interval.map(|i| i as u8),
        "status": "profiling",
        "warnings": Vec::<String>::new(),
    }))
}

/// Profiling status: the snapshot status call for a profiling session.
pub(in crate::server::daemon) async fn profile_status(
    workspace: &Workspace,
    params: &Value,
) -> Result<Value, Failure> {
    let (record, outcome) = status_session(workspace, params, SessionKind::Profile).await?;
    let mut warnings = Vec::new();
    warnings.extend(outcome.save_error);
    warnings.extend(outcome.warning);
    Ok(json!({
        "cmd": "status",
        "debuggingContext": record.debugging_context,
        "status": outcome.status,
        "secondsSinceStarted": outcome.seconds_since_started,
        "warnings": warnings,
    }))
}

/// The state of a saved `.alcpuprofile`, with a sentence for the user.
async fn saved_profile_state(path: &Path) -> (Value, String) {
    match al_bc::profiling::analyze_profile_file(path, 0).await {
        Ok(result) => (
            json!(result.reading.state),
            result.reading.message().to_string(),
        ),
        Err(error) => (
            json!("invalid"),
            format!("The saved profile cannot be read: {error}"),
        ),
    }
}

/// Profiling stop: the snapshot finish call. A sampling profile comes back as
/// a zip holding `<debuggingcontext>.alcpuprofile`, which is saved beside the
/// zip and returned as `profilePath` for `analyze`. An instrumentation profile
/// is a snapshot zip. Microsoft's host turns it into a `.alcpuprofile` with
/// `al/generatecpuprofile` (CpuProfileGenerator.cs), which needs the AL
/// compilation and is not implemented here, so `profilePath` is null for it and
/// the message names `snapshot show`, which reads the zip.
///
/// `state` says what was captured: `measured`, `estimated`, `empty`, `invalid`
/// or `notConverted` (instrumentation). Every file received is kept.
pub(in crate::server::daemon) async fn profile_stop(
    workspace: &Workspace,
    params: &Value,
) -> Result<Value, Failure> {
    let (record, outcome, _) =
        finish_session(workspace, params, SessionKind::Profile, None).await?;
    let mut warnings = Vec::new();
    warnings.extend(outcome.save_error);
    let instrumentation = record.profile.as_deref() == Some("Instrumentation");
    Ok(match outcome.result {
        FinishResult::Empty => json!({
            "cmd": "stop",
            "debuggingContext": record.debugging_context,
            "status": "stopped",
            "zipPath": null,
            "bytes": 0,
            "profilePath": null,
            "state": "empty",
            "empty": true,
            "message": "The server returned no profile: no matching session ran while the profile was attached, or its request was too short to sample.",
            "warnings": warnings,
        }),
        FinishResult::Saved {
            zip,
            bytes,
            cpu_profile,
        } => {
            let (state, message) = match (&cpu_profile, instrumentation) {
                (Some(path), _) => saved_profile_state(path).await,
                (None, true) => (
                    json!("notConverted"),
                    format!(
                        "An instrumentation profile is a snapshot zip, so there is no CPU profile: converting it to a .alcpuprofile needs the AL compilation and is not implemented. Read the calls with `al-explorer snapshot show {}`, or use --kind sampling for a file `profile analyze` reads.",
                        zip.display()
                    ),
                ),
                (None, false) => (
                    json!("invalid"),
                    "The zip holds no .alcpuprofile.".to_string(),
                ),
            };
            json!({
                "cmd": "stop",
                "debuggingContext": record.debugging_context,
                "status": "stopped",
                "zipPath": zip.display().to_string(),
                "bytes": bytes,
                "profilePath": cpu_profile.map(|p| p.display().to_string()),
                "empty": state == "empty",
                "state": state,
                "message": message,
                "warnings": warnings,
            })
        }
    })
}

pub(super) async fn dispatch_snapshot(workspace: &Workspace, id: u64, params: &Value) -> Response {
    let cmd = match params.get("cmd").and_then(Value::as_str) {
        Some(cmd) => cmd,
        None => {
            return Response::error(
                id,
                error_codes::INVALID_PARAMS,
                "Missing 'cmd' parameter (expected: start, status, finish, list, show)",
            )
        }
    };
    let outcome = match cmd {
        "start" => start(workspace, params).await,
        "status" => status(workspace, params).await,
        "finish" => finish(workspace, params).await,
        "list" => list(),
        "show" => show(workspace, params).await,
        other => Err(invalid(format!(
            "Unknown snapshot command: {other} (expected: start, status, finish, list, show)"
        ))),
    };
    answer(id, outcome)
}

#[cfg(test)]
#[path = "snapshot_dispatch_tests.rs"]
mod tests;
