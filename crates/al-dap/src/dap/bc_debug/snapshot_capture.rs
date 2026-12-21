//! Snapshot capture: the steps the daemon's `snapshot` method and the native
//! DAP's `attach` with `"snapshot": "capture"` share.
//!
//! `start` groups the snappoints, calls the attach endpoint and saves a
//! `SessionRecord`. `status` polls and updates that record. `finish` downloads
//! the zip into a contained output directory and updates the record again. The
//! callers decide how to authorise, where tokens come from and how results are
//! shown. Nothing here reads a token from anywhere but its arguments, and the
//! record never holds one.
//!
//! Routes checked before writing this: the REST calls are the ones in
//! `snapshot_debugger`, the zip write is `al_bc::snapshot::save_finished_snapshot`
//! and the `.gitignore` is written with `al_bc::output_file::write_no_follow`.
//! The project containment helpers (`resolve_output_path_within_project`) are
//! `pub(crate)` in al-lsp, which al-dap cannot depend on, and al-project and
//! al-workspace hold no equivalent, so `resolve_output_dir` below canonicalises
//! the deepest existing ancestor and checks it against the canonical project
//! root.

use std::path::{Component, Path, PathBuf};

use al_bc::output_file::OutputDir;
use al_bc::snapshot::state::{
    now_secs, ContextLock, SessionRecord, SessionStore, SnappointRecord, ATTACHING_STATUS,
};

use super::automation;
use super::snapshot_debugger::{
    new_debugging_context, snapshot_attach, snapshot_endpoint_metadata, snapshot_finish,
    snapshot_status, SnapshotAttachKind, SnapshotAttachRequest, SnapshotBreakpointLocation,
    SnapshotClientType, SnapshotDebuggerError, SnapshotLine, SnapshotObjectType, SnapshotProfile,
    SnapshotProfileKind, SnapshotVerbosity, EXECUTION_CONTEXT_PROFILING,
    SAMPLE_PROFILING_MIN_API_VERSION,
};
use super::BcDebugConfig;

/// The server drops a started session that is not finished after this long.
pub const START_TIMEOUT_SECS: u64 = 600;
/// Warn from this long after the session started.
pub const START_WARN_SECS: u64 = 480;

/// Why a capture step failed. `Invalid` is something the caller asked for,
/// `Internal` is a failure on this machine, `Snapshot` is the REST layer and
/// `Gone` is a context the server has dropped, whose record is retired.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Snapshot(#[from] SnapshotDebuggerError),
    #[error("{0}")]
    Gone(String),
}

pub type Result<T> = std::result::Result<T, CaptureError>;

fn invalid(message: impl Into<String>) -> CaptureError {
    CaptureError::Invalid(message.into())
}

fn internal(message: impl Into<String>) -> CaptureError {
    CaptureError::Internal(message.into())
}

/// The `breakOnNext` choice: the wire value and its canonical name.
pub fn parse_client_type(
    text: &str,
) -> std::result::Result<(SnapshotClientType, &'static str), String> {
    let normalised = text.replace([' ', '-', '_'], "").to_ascii_lowercase();
    match normalised.as_str() {
        "webclient" => Ok((SnapshotClientType::WebClient, "WebClient")),
        "webserviceclient" => Ok((SnapshotClientType::WebServiceClient, "WebServiceClient")),
        "background" => Ok((SnapshotClientType::Background, "Background")),
        "clientservice" => Ok((SnapshotClientType::ClientService, "ClientService")),
        _ => Err(format!(
            "breakOnNext must be one of WebClient, WebServiceClient, Background, ClientService; got `{text}`"
        )),
    }
}

/// `snappoint` or `full`, any case: the wire value and its canonical name.
pub fn parse_verbosity(
    text: &str,
) -> std::result::Result<(SnapshotVerbosity, &'static str), String> {
    match text.to_ascii_lowercase().as_str() {
        "full" => Ok((SnapshotVerbosity::Full, "Full")),
        "snappoint" => Ok((SnapshotVerbosity::SnapPoint, "SnapPoint")),
        _ => Err(format!("verbosity must be snappoint or full; got `{text}`")),
    }
}

/// The wire object type for a BC object type number.
pub fn object_type(number: i32) -> Result<SnapshotObjectType> {
    Ok(match number {
        1 => SnapshotObjectType::Table,
        3 => SnapshotObjectType::Report,
        5 => SnapshotObjectType::CodeUnit,
        6 => SnapshotObjectType::XmlPort,
        8 => SnapshotObjectType::Page,
        9 => SnapshotObjectType::Query,
        14 => SnapshotObjectType::PageExtension,
        15 => SnapshotObjectType::TableExtension,
        16 => SnapshotObjectType::Enum,
        17 => SnapshotObjectType::EnumExtension,
        22 => SnapshotObjectType::ReportExtension,
        28 => SnapshotObjectType::Interface,
        other => {
            return Err(invalid(format!(
                "object type {other} cannot take a snappoint"
            )))
        }
    })
}

/// Group by `(object type, object id)` in first-seen order, lines in
/// first-seen order, identical `(line, condition)` pairs once. A missing
/// condition is the empty string, which the attach body omits.
pub fn group_snappoints(points: &[SnappointRecord]) -> Result<Vec<SnapshotBreakpointLocation>> {
    let mut groups: Vec<(i32, i32, Vec<SnapshotLine>)> = Vec::new();
    for point in points {
        let line = SnapshotLine {
            line: point.line0,
            condition: point.condition.clone().unwrap_or_default(),
        };
        match groups
            .iter_mut()
            .find(|(kind, id, _)| *kind == point.object_type && *id == point.object_id)
        {
            Some((_, _, lines)) => {
                if !lines.contains(&line) {
                    lines.push(line);
                }
            }
            None => groups.push((point.object_type, point.object_id, vec![line])),
        }
    }
    groups
        .into_iter()
        .map(|(kind, id, lines)| {
            Ok(SnapshotBreakpointLocation {
                object_type: object_type(kind)?,
                object_number: u32::try_from(id)
                    .map_err(|_| invalid(format!("object id {id} is out of range")))?,
                lines,
            })
        })
        .collect()
}

/// Dotted version split into numbers, a part that is not a number counting 0.
pub fn version_key(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.trim().parse().unwrap_or(0))
        .collect()
}

/// Equal after dropping trailing zero components, so `27.1` equals `27.1.0.0`.
fn same_version(a: &str, b: &str) -> bool {
    let trim = |mut v: Vec<u64>| {
        while v.last() == Some(&0) {
            v.pop();
        }
        v
    };
    trim(version_key(a)) == trim(version_key(b))
}

/// A warning when a version the snappoints were set against differs from the
/// environment's BaseApp version. `package_version` is the version of the
/// package a snappoint's source came from. `alpackages_base_app` is the
/// BaseApp version in `.alpackages`. Either may be absent.
pub fn version_warning(
    environment_base_app: &str,
    package_version: Option<&str>,
    alpackages_base_app: Option<&str>,
) -> Option<String> {
    let environment = environment_base_app.trim();
    let mut notes = Vec::new();
    for (label, version) in [
        ("the package the snappoint came from", package_version),
        ("the .alpackages BaseApp", alpackages_base_app),
    ] {
        if let Some(version) = version.map(str::trim) {
            if !same_version(version, environment) {
                notes.push(format!("{label} is {version}"));
            }
        }
    }
    if notes.is_empty() {
        return None;
    }
    Some(format!(
        "The environment runs BaseApp {environment} but {}. Line numbers can differ from the code the server runs, so a snappoint may land on the wrong line.",
        notes.join(" and ")
    ))
}

/// The versions the snappoints were set against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionInfo {
    /// Version of the package a snappoint's source came from.
    pub package_version: Option<String>,
    /// BaseApp version in the project's `.alpackages`.
    pub alpackages_base_app: Option<String>,
}

/// Compare the environment's BaseApp version with `info`. A failed lookup is a
/// warning, not an error. `automation_base` replaces the Automation API base
/// derived from the configuration, for a proxy or a test server. Without it an
/// OnPrem environment is not checked, because the lookup needs the SaaS API.
pub async fn environment_version_warnings(
    http: &reqwest::Client,
    config: &BcDebugConfig,
    token: &str,
    automation_base: Option<&str>,
    info: &VersionInfo,
) -> Vec<String> {
    if automation_base.is_none() && config.environment_type.eq_ignore_ascii_case("OnPrem") {
        return vec![
            "Base Application version not checked: the lookup needs a SaaS environment".to_string(),
        ];
    }
    let lookup = match automation_base {
        Some(base) => automation::base_app_version_at(http, base, token).await,
        None => automation::base_application_version(http, config, token).await,
    };
    match lookup {
        Ok(environment) => version_warning(
            &environment,
            info.package_version.as_deref(),
            info.alpackages_base_app.as_deref(),
        )
        .into_iter()
        .collect(),
        Err(error) => vec![format!("Base Application version not checked: {error}")],
    }
}

/// A user name resolved to its `userSecurityId`. A GUID is used as it is.
pub async fn resolve_user(
    http: &reqwest::Client,
    config: &BcDebugConfig,
    token: &str,
    automation_base: Option<&str>,
    user: &str,
) -> Result<String> {
    if al_bc::bc_client::is_guid(user) {
        return Ok(user.to_string());
    }
    let resolved = match automation_base {
        Some(base) => automation::resolve_user_at(http, base, token, user).await,
        None => automation::resolve_user_security_id(http, config, token, user).await,
    };
    resolved.map_err(|error| invalid(format!("userId `{user}`: {error}")))
}

/// What `start` needs besides the connection.
pub struct StartRequest<'a> {
    pub config: &'a BcDebugConfig,
    pub configuration_name: Option<String>,
    pub project_root: &'a Path,
    /// `breakOnNext`, parsed by [`parse_client_type`].
    pub client_type: &'a str,
    /// `SnapPoint` or `Full`, parsed by [`parse_verbosity`].
    pub verbosity: &'a str,
    /// -1 when not chosen by id.
    pub session_id: i64,
    pub user_id: Option<String>,
    pub snappoints: Vec<SnappointRecord>,
    pub allow_production: bool,
    /// Attach for profiling (ExecutionContext 2) instead of debugging.
    pub profile: Option<SnapshotProfile>,
    /// The record [`reserve`] wrote. `None` makes `start` reserve one itself.
    pub reserved: Option<Reserved>,
    /// No attach is sent once this has passed.
    pub deadline: Option<Deadline>,
}

pub struct Started {
    pub record: SessionRecord,
    pub attach_kind: &'static str,
}

/// How long a finish waits for another command on the same context to end.
pub const FINISH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a status waits to save its answer while another command holds
/// the context.
pub const STATUS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// The least time left at which an attach is still sent.
const MIN_ATTACH_TIME: std::time::Duration = std::time::Duration::from_secs(1);

/// The time a start must be done by, read from `clock`. The daemon passes a
/// monotonic clock, a test passes one it moves itself.
#[derive(Clone, Copy)]
pub struct Deadline {
    end: std::time::Duration,
    clock: fn() -> std::time::Duration,
}

impl Deadline {
    /// `budget` from now on `clock`.
    pub fn after(budget: std::time::Duration, clock: fn() -> std::time::Duration) -> Self {
        Self {
            end: clock().saturating_add(budget),
            clock,
        }
    }

    /// The time left, `None` once the deadline has passed.
    pub fn left(&self) -> Option<std::time::Duration> {
        self.end
            .checked_sub((self.clock)())
            .filter(|left| !left.is_zero())
    }

    /// Run `step` with the time left as its limit. `None` when no time was
    /// left or the step did not end in it.
    pub async fn run<T>(&self, step: impl std::future::Future<Output = T>) -> Option<T> {
        let left = self.left()?;
        let value = tokio::time::timeout(left, step).await.ok()?;
        // A step can end inside the real time limit and still pass the clock.
        self.left().map(|_| value)
    }
}

/// The error of a start that ran out of time before the attach was sent.
pub fn not_armed_error() -> CaptureError {
    invalid(
        "snapshot start ran out of time before the attach request, the client stops waiting before the answer could come back. The server was not armed. Run start again.",
    )
}

/// A record written for a new context before any request that can arm the
/// server, with the lock of that context.
pub struct Reserved {
    record: SessionRecord,
    _lock: ContextLock,
}

impl Reserved {
    pub fn context(&self) -> &str {
        &self.record.debugging_context
    }
}

/// Write the record of a new context with `lastStatus` `Attaching` and keep
/// its lock. A store that cannot be written stops the start here, before any
/// request is sent.
pub async fn reserve(
    store: &SessionStore,
    config: &BcDebugConfig,
    project_root: &Path,
    configuration_name: Option<String>,
    profile: Option<String>,
) -> Result<Reserved> {
    let refused = |error: &dyn std::fmt::Display| {
        invalid(format!(
            "the snapshot session store {} cannot be written: {error}. Nothing was sent to the server.",
            store.dir().display()
        ))
    };
    let debugging_context = new_debugging_context();
    let lock = store
        .lock_context(&debugging_context, FINISH_LOCK_WAIT)
        .await
        .map_err(|e| refused(&e))?;
    let record = SessionRecord {
        debugging_context,
        affinity_cookie: None,
        attach_kind: String::new(),
        created_at: now_secs(),
        project_root: project_root.to_path_buf(),
        configuration_name,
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
        last_status: Some(ATTACHING_STATUS.to_string()),
        last_status_at: Some(now_secs()),
        started_at: None,
        zip_path: None,
        finished_at: None,
        profile,
    };
    store.save(&record).map_err(|e| refused(&e))?;
    Ok(Reserved {
        record,
        _lock: lock,
    })
}

fn attach_kind_text(kind: SnapshotAttachKind) -> &'static str {
    match kind {
        SnapshotAttachKind::Undefined => "Undefined",
        SnapshotAttachKind::UserSession => "UserSession",
        SnapshotAttachKind::NextSessionForUserOnTenant => "NextSessionForUserOnTenant",
        SnapshotAttachKind::NextSessionOnTenant => "NextSessionOnTenant",
    }
}

/// Sampling profiling needs `webApiVersion` 3.0. Mirrors
/// SnapshotDebuggerAttachInitializeRequestHandler.cs:60-68: the attach is refused
/// only when the server reported a version below 3.0, and goes ahead when the
/// metadata is unavailable (the host's `serverInfo != null` test).
async fn ensure_sampling_supported(
    http: &reqwest::Client,
    config: &BcDebugConfig,
    token: &str,
    allow_production: bool,
) -> Result<()> {
    let Ok((metadata, _)) = snapshot_endpoint_metadata(http, config, token, allow_production).await
    else {
        return Ok(());
    };
    let Some(version) = metadata.web_api_version.as_deref() else {
        return Ok(());
    };
    let (mut have, mut need) = (
        version_key(version),
        version_key(SAMPLE_PROFILING_MIN_API_VERSION),
    );
    let width = have.len().max(need.len());
    have.resize(width, 0);
    need.resize(width, 0);
    if have < need {
        return Err(invalid(format!(
            "sampling profiling needs snapshot API version {SAMPLE_PROFILING_MIN_API_VERSION} or later, this environment reports {version}. Use --kind instrumentation"
        )));
    }
    Ok(())
}

/// Attach the snappoints and remember the session. With `profile` set it
/// attaches a profiling session (no snappoints) instead.
///
/// The record is reserved before the attach ([`reserve`]). When the attach
/// fails the reserved record is removed. When the attach succeeds and the
/// record cannot be updated, the error says the server is armed and names
/// the context.
pub async fn start(
    http: &reqwest::Client,
    token: &str,
    store: &SessionStore,
    request: StartRequest<'_>,
) -> Result<Started> {
    // No snappoints is valid: SnapPoint verbosity also records a method context
    // that holds an exception (Microsoft Learn, snapshot debugging), and the
    // attach body then carries an empty SourceBreakpointLocations list.
    let (client, client_name) = parse_client_type(request.client_type).map_err(invalid)?;
    let (verbosity, verbosity_name) = parse_verbosity(request.verbosity).map_err(invalid)?;
    let locations = group_snappoints(&request.snappoints)?;
    let config = request.config;
    let reserved = match request.reserved {
        Some(reserved) => reserved,
        None => {
            reserve(
                store,
                config,
                request.project_root,
                request.configuration_name.clone(),
                request.profile.map(|p| format!("{:?}", p.kind)),
            )
            .await?
        }
    };
    let context = reserved.record.debugging_context.clone();
    let drop_reserved = |error: CaptureError| {
        let removed = match store.remove(&context) {
            Ok(_) => String::new(),
            Err(remove_error) => {
                format!(", and its reserved session record could not be removed: {remove_error}")
            }
        };
        with_note(
            error,
            &format!(
                "the server did not confirm the attach of debugging context {context}{removed}. If it armed anyway, `snapshot finish --context {context}` ends it"
            ),
        )
    };

    if matches!(
        request.profile,
        Some(SnapshotProfile {
            kind: SnapshotProfileKind::Sampling,
            ..
        })
    ) {
        let checked = ensure_sampling_supported(http, config, token, request.allow_production);
        let checked = match request.deadline {
            Some(deadline) => deadline.run(checked).await.ok_or_else(not_armed_error),
            None => Ok(checked.await),
        };
        if let Err(error) = checked.and_then(|checked| checked) {
            let _ = store.remove(&context);
            return Err(error);
        }
    }

    let mut attach = SnapshotAttachRequest::new(context.clone());
    if let Some(profile) = request.profile {
        attach.execution_context = EXECUTION_CONTEXT_PROFILING;
        attach.profile = Some(profile);
    }
    attach.client_type = client;
    attach.user_id = request.user_id.clone();
    attach.locations = locations;
    attach.verbosity = verbosity;
    attach.session_id = request.session_id;
    let attaching = snapshot_attach(http, config, token, request.allow_production, &attach);
    let attached = match request.deadline {
        Some(deadline) => {
            if deadline.left().is_none_or(|left| left < MIN_ATTACH_TIME) {
                let _ = store.remove(&context);
                return Err(not_armed_error());
            }
            match deadline.run(attaching).await {
                Some(attached) => attached.map_err(|e| drop_reserved(e.into()))?,
                None => {
                    return Err(internal(format!(
                        "the attach request of debugging context {context} did not answer in the time left, so the server may be armed. `snapshot finish --context {context}` ends it"
                    )))
                }
            }
        }
        None => attaching.await.map_err(|e| drop_reserved(e.into()))?,
    };
    let attach_kind = attach_kind_text(attached.kind);

    let mut record = reserved.record.clone();
    record.affinity_cookie = attached.affinity_cookie;
    record.attach_kind = attach_kind.to_string();
    record.client_type = client_name.to_string();
    record.user_id = request.user_id;
    record.session_id = request.session_id;
    record.verbosity = verbosity_name.to_string();
    record.snappoints = request.snappoints;
    record.last_status = None;
    record.last_status_at = None;
    store.save(&record).map_err(|error| {
        internal(format!(
            "The server is armed with debugging context {context}, but its session record could not be updated: {error}. Run `snapshot finish --context {context}` from this project to end it"
        ))
    })?;
    drop(reserved);
    Ok(Started {
        record,
        attach_kind,
    })
}

/// The warning text for a started session that is close to the server's
/// 10 minute limit.
pub fn started_warning(seconds_since_started: u64) -> String {
    let left = START_TIMEOUT_SECS.saturating_sub(seconds_since_started);
    format!(
        "The session started {seconds_since_started} seconds ago. The server drops a started session after 10 minutes ({left} seconds left), so finish it now."
    )
}

pub struct StatusOutcome {
    pub status: String,
    pub seconds_since_started: Option<u64>,
    /// Set while the status is `Started` and 8 minutes or more have passed.
    /// A repeating caller shows it once.
    pub warning: Option<String>,
    pub save_error: Option<String>,
}

/// The last status of a record whose context the server no longer knows.
pub const GONE_STATUS: &str = "Gone";

/// Mark `record` as one the server has dropped, so a command without a context
/// does not select it. A record that is already finished keeps its result, and
/// a context the store does not hold gets no record. The caller holds the
/// context's lock.
fn retire(store: &SessionStore, record: &mut SessionRecord) -> Option<String> {
    let now = now_secs();
    match store.load(&record.debugging_context) {
        Ok(Some(stored)) if stored.finished_at.is_some() => {
            *record = stored;
            return None;
        }
        Ok(Some(stored)) => record.started_at = record.started_at.or(stored.started_at),
        Ok(None) => {
            record.note_status(GONE_STATUS, now);
            return None;
        }
        Err(_) => {}
    }
    record.finished_at = Some(now);
    record.note_status(GONE_STATUS, now);
    store
        .save(record)
        .err()
        .map(|error| format!("The session could not be updated: {error}"))
}

/// What a 404 on a remembered context means for the user. `save_error` says
/// why the record could not be retired.
fn gone_error(
    record: &SessionRecord,
    error: &SnapshotDebuggerError,
    save_error: Option<String>,
) -> CaptureError {
    if record.last_status.as_deref() != Some(GONE_STATUS) && record.finished_at.is_some() {
        let zip = record.zip_path.as_ref().map_or_else(
            || "with no snapshot".to_string(),
            |zip| format!("and its zip is {}", zip.display()),
        );
        return CaptureError::Gone(format!("{error}. The session was finished earlier, {zip}."));
    }
    let reason = if record.started_at.is_some() {
        "The session was seen as Started, so the captured request ended first and its capture is lost"
    } else if record.session_id == -1 {
        "The session was not seen as Started. Either nothing attached in time, or a request attached and ended between two status calls. \
A capture armed for the next session binds the first request of its client type, also one that does not reach a snappoint, \
and Business Central ends the capture with that request"
    } else {
        "The session was not seen as Started. Either nothing attached in time, or a request attached and ended between two status calls"
    };
    let state = save_error.unwrap_or_else(|| {
        if record.finished_at.is_some() {
            "The local session is retired, so it is not selected when no context is given"
        } else {
            "This machine has no session for the context"
        }
        .to_string()
    });
    let advice = if record.profile.is_some() {
        "Start a new profile"
    } else {
        "Start a new capture. A web service capture must be finished while its request runs: run `snapshot finish --wait-started <seconds>` before sending the request"
    };
    CaptureError::Gone(format!("{error}. {reason}. {state}. {advice}."))
}

/// How a finish waits for the session to bind.
#[derive(Debug, Clone, Copy)]
pub struct StartWait {
    /// The longest wait for the status `Started`.
    pub limit: std::time::Duration,
    /// The time between seeing `Started` and the finish request.
    pub after: std::time::Duration,
    /// The time between two status calls.
    pub poll: std::time::Duration,
}

impl StartWait {
    /// A request can be over in seconds, so the status is read twice a second.
    pub const POLL: std::time::Duration = std::time::Duration::from_millis(500);
}

/// Whether a later status call can succeed where this one failed.
fn is_transient(error: &CaptureError) -> bool {
    match error {
        CaptureError::Snapshot(SnapshotDebuggerError::Request { .. }) => true,
        CaptureError::Snapshot(SnapshotDebuggerError::Http { status, .. }) => {
            *status >= 500 || matches!(status, 408 | 429)
        }
        _ => false,
    }
}

/// Poll the status until the session has started, then wait `wait.after`.
/// Returns the status that ended the wait.
///
/// Business Central drops the context of a web service capture when the
/// captured request ends, so the finish has to be sent while it runs. A
/// transient error is retried until the limit.
pub async fn wait_until_started(
    http: &reqwest::Client,
    token: &str,
    store: &SessionStore,
    config: &BcDebugConfig,
    allow_production: bool,
    record: &mut SessionRecord,
    wait: StartWait,
) -> Result<String> {
    let end = std::time::Instant::now() + wait.limit;
    loop {
        let answer = status(http, token, store, config, allow_production, record).await;
        let out_of_time = std::time::Instant::now() >= end;
        match answer {
            Ok(outcome) if outcome.status == "Started" => {
                tokio::time::sleep(wait.after).await;
                return Ok(outcome.status);
            }
            // The session is over and the server still holds the result.
            Ok(outcome) if outcome.status != "Initialized" => return Ok(outcome.status),
            Ok(_) if out_of_time => {
                return Err(invalid(format!(
                    "no session started within {} s. No finish request was sent, so the capture ({}) is still waiting for a session",
                    wait.limit.as_secs(),
                    record.debugging_context
                )))
            }
            Err(error) if out_of_time || !is_transient(&error) => return Err(error),
            _ => tokio::time::sleep(wait.poll).await,
        }
    }
}

/// Poll the server, note the answer in `record` and save it. The reload,
/// merge and save run under the context's lock, so a finish that another
/// command saved is kept. While another command holds the lock past
/// [`STATUS_LOCK_WAIT`], the answer is returned and the record is not
/// written. A context the server no longer knows is retired in the store.
pub async fn status(
    http: &reqwest::Client,
    token: &str,
    store: &SessionStore,
    config: &BcDebugConfig,
    allow_production: bool,
    record: &mut SessionRecord,
) -> Result<StatusOutcome> {
    status_with(
        http,
        token,
        store,
        config,
        allow_production,
        record,
        STATUS_LOCK_WAIT,
    )
    .await
}

async fn status_with(
    http: &reqwest::Client,
    token: &str,
    store: &SessionStore,
    config: &BcDebugConfig,
    allow_production: bool,
    record: &mut SessionRecord,
    lock_wait: std::time::Duration,
) -> Result<StatusOutcome> {
    let result = match snapshot_status(
        http,
        config,
        token,
        allow_production,
        &record.debugging_context,
        record.affinity_cookie.as_deref(),
    )
    .await
    {
        Ok(result) => result,
        Err(error @ SnapshotDebuggerError::NotFound { .. }) => {
            let save_error = match store
                .lock_context(&record.debugging_context, lock_wait)
                .await
            {
                Ok(_lock) => retire(store, record),
                Err(error) => Some(format!("The session could not be updated: {error}")),
            };
            return Err(gone_error(record, &error, save_error));
        }
        Err(error) => return Err(error.into()),
    };
    let now = now_secs();
    let status = result.status.to_string();
    record.note_status(&status, now);
    let save_error = match store
        .lock_context(&record.debugging_context, lock_wait)
        .await
    {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Some(
            "The session record was not updated, because a finish or another status for this context is running".to_string(),
        ),
        Err(error) => Some(format!("The session could not be updated: {error}")),
        Ok(_lock) => {
            if let Ok(Some(stored)) = store.load(&record.debugging_context) {
                if stored.finished_at.is_some() {
                    record.finished_at = stored.finished_at;
                    record.zip_path = stored.zip_path;
                }
                if record.profile.is_none() {
                    record.profile = stored.profile;
                }
            }
            store
                .save(record)
                .err()
                .map(|error| format!("The session could not be updated: {error}"))
        }
    };
    let seconds_since_started = record.seconds_since_started(now);
    let warning = seconds_since_started
        .filter(|seconds| status == "Started" && *seconds >= START_WARN_SECS)
        .map(started_warning);
    Ok(StatusOutcome {
        status,
        seconds_since_started,
        warning,
        save_error,
    })
}

/// `requested` (relative to the project root, or absolute), or
/// `<project>/.snapshots`, when it lies inside the project root. The deepest
/// existing ancestor is canonicalised, so a symlink inside the project that
/// points out of it is refused. The directory need not exist yet. No file
/// system change is made.
pub fn resolve_output_dir(project_root: &Path, requested: Option<&Path>) -> Result<PathBuf> {
    let requested = requested.unwrap_or_else(|| Path::new(".snapshots"));
    let escapes = || {
        invalid(format!(
            "snapshot output directory '{}' is outside the project at '{}'",
            requested.display(),
            project_root.display()
        ))
    };
    let root = project_root.canonicalize().map_err(|error| {
        internal(format!(
            "cannot resolve {}: {error}",
            project_root.display()
        ))
    })?;
    let absolute = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        project_root.join(requested)
    };
    let mut normalised = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                if !normalised.pop() {
                    return Err(escapes());
                }
            }
            Component::CurDir => {}
            other => normalised.push(other.as_os_str()),
        }
    }
    let mut existing = normalised.as_path();
    let mut missing = Vec::new();
    let mut resolved = loop {
        match existing.canonicalize() {
            Ok(path) => break path,
            Err(_) => {
                // A dangling symlink cannot be canonicalised. Refuse it rather
                // than treat its name as a directory still to be created.
                if std::fs::symlink_metadata(existing).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(escapes());
                }
                missing.push(existing.file_name().ok_or_else(escapes)?);
                existing = existing.parent().ok_or_else(escapes)?;
            }
        }
    };
    for name in missing.iter().rev() {
        resolved.push(name);
    }
    if !resolved.starts_with(&root) {
        return Err(escapes());
    }
    Ok(resolved)
}

/// Open `dir`, the output directory `resolve_output_dir` returned, as an
/// [`OutputDir`]: a missing directory is created (mode 0700) and given a
/// `.gitignore` holding `*`, because snapshot zips hold customer data. On Unix
/// the open walks from the project root without following a link, so a link
/// or a file anywhere on the path below the root is refused, and later writes
/// go to the folder that was opened even if its path changes. On Windows the
/// folder is checked by path, and it must resolve to itself under the root.
async fn open_output_dir(dir: &Path, project_root: &Path) -> Result<std::sync::Arc<OutputDir>> {
    let root = project_root.canonicalize().map_err(|error| {
        internal(format!(
            "cannot resolve {}: {error}",
            project_root.display()
        ))
    })?;
    let path = dir.to_path_buf();
    let (out, created) = tokio::task::spawn_blocking(move || OutputDir::open(&root, &path))
        .await
        .map_err(|error| internal(format!("cannot open {}: {error}", dir.display())))?
        .map_err(|error| {
            invalid(format!(
                "snapshot output directory '{}' is not a real directory inside the project: {error}",
                dir.display()
            ))
        })?;
    #[cfg(not(unix))]
    ensure_resolves_to(dir, project_root)?;
    if created {
        out.write(".gitignore", b"*\n").map_err(|error| {
            internal(format!(
                "cannot write the .gitignore in {}: {error}",
                dir.display()
            ))
        })?;
    }
    Ok(std::sync::Arc::new(out))
}

/// Refuse `dir` unless `resolve_output_dir` returns it unchanged.
#[cfg(not(unix))]
fn ensure_resolves_to(dir: &Path, project_root: &Path) -> Result<()> {
    let resolved = resolve_output_dir(project_root, Some(dir))?;
    if resolved != dir {
        return Err(invalid(format!(
            "snapshot output directory '{}' resolves to '{}', which is not where it was checked",
            dir.display(),
            resolved.display()
        )));
    }
    Ok(())
}

pub enum FinishResult {
    /// The server returned no snapshot: nothing hit a snappoint, or no matching
    /// session ran.
    Empty,
    Saved {
        zip: PathBuf,
        bytes: usize,
        cpu_profile: Option<PathBuf>,
    },
}

pub struct FinishOutcome {
    pub result: FinishResult,
    pub save_error: Option<String>,
}

/// Check the output directory, then save the zip into it.
async fn save_zip(
    dir: &Path,
    record: &SessionRecord,
    zip: Vec<u8>,
    sampling: bool,
) -> Result<al_bc::snapshot::SavedSnapshot> {
    let out = open_output_dir(dir, &record.project_root).await?;
    al_bc::snapshot::save_finished_snapshot(out, &record.debugging_context, zip, sampling)
        .await
        .map_err(|error| internal(format!("cannot save the snapshot: {error}")))
}

/// Append `note` to the text of `error`. `Invalid` stays `Invalid`, because
/// `al-lsp` maps the two kinds to different responses.
fn with_note(error: CaptureError, note: &str) -> CaptureError {
    match error {
        CaptureError::Invalid(text) => invalid(format!("{text}, {note}")),
        other => internal(format!("{other}, {note}")),
    }
}

/// Where `finish` writes the zip when the session store and the output folder
/// fail. Tests replace both fields.
struct FinishPlaces<F> {
    /// Returns the third folder. Called only when the first two writes fail.
    fallback_dir: F,
    /// Writes the zip bytes into the open staging file.
    write_staging: fn(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    /// How long to wait for another command on the same context.
    lock_wait: std::time::Duration,
}

fn write_and_sync(file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Distinguishes the staging names of finish calls in one process.
static STAGING_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether `name` is a staging file name of `context`: the name of this
/// version, `.<context>.<pid>.<n>.zip.partial`, or `.<context>.zip.partial`,
/// which earlier versions used.
fn is_staging_name(name: &str, context: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.strip_prefix(context))
        .and_then(|rest| rest.strip_suffix(".zip.partial"))
        .is_some_and(|middle| middle.is_empty() || middle.starts_with('.'))
}

/// The staging files of `context` in the store dir. Called with the context's
/// lock held, so every one of them was left by an earlier finish.
fn staged_files(store: &SessionStore, context: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(store.dir()) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| is_staging_name(name, context))
        })
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

/// A new staging file `<store dir>/.<context>.<pid>.<n>.zip.partial`, created
/// empty with mode 0600. `create_new` refuses any entry at the name, a link
/// included, so no other call's file is touched.
fn create_staging_file(store: &SessionStore, context: &str) -> Result<(PathBuf, std::fs::File)> {
    let path = store.dir().join(format!(
        ".{context}.{}.{}.zip.partial",
        std::process::id(),
        STAGING_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let fail = |error: &dyn std::fmt::Display| {
        invalid(format!(
            "cannot create the staging file {} in the session store {}: {error}. The capture was not finished.",
            path.display(),
            store.dir().display()
        ))
    };
    store.ensure_dir().map_err(|e| fail(&e))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(|e| fail(&e))?;
    Ok((path, file))
}

/// Whether `path` is a regular file holding exactly `bytes`.
fn holds(path: &Path, bytes: &[u8]) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
        && std::fs::read(path).is_ok_and(|read| read == bytes)
}

fn remove_staging(path: &Path) -> Option<String> {
    match std::fs::remove_file(path) {
        Ok(()) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(format!(
            "The staging file {} could not be removed: {error}",
            path.display()
        )),
    }
}

/// Save `record` and add a failed save to `note`.
fn save_with_note(store: &SessionStore, record: &SessionRecord, note: String) -> String {
    match store.save(record) {
        Ok(_) => note,
        Err(error) => format!("{note}, and the session could not be updated: {error}"),
    }
}

/// Judge a staging file an earlier finish left, with the context's lock
/// held. A valid zip is moved to `recovery` and finish stops with an `Err`
/// that names it, so the zip stays on disk and no request is sent. Any other
/// regular file is removed. A link or other entry is refused.
fn rescue_staged_zip(
    store: &SessionStore,
    record: &mut SessionRecord,
    staging: &Path,
    recovery: &Path,
) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(staging) else {
        return Ok(());
    };
    if !meta.is_file() {
        return Err(invalid(format!(
            "cannot use the session store {}: an entry that is not a regular file is in the way at {}. The capture was not finished.",
            store.dir().display(),
            staging.display()
        )));
    }
    let bytes = std::fs::read(staging).map_err(|error| {
        invalid(format!(
            "cannot read the staging file {} left by an earlier finish: {error}. Move or delete it, then run finish again. The capture was not finished. No finish request was sent to the server.",
            staging.display()
        ))
    })?;
    if al_bc::snapshot::check_zip(&bytes).is_err() {
        return match remove_staging(staging) {
            None => Ok(()),
            Some(error) => Err(invalid(format!("{error}. The capture was not finished."))),
        };
    }
    match std::fs::symlink_metadata(recovery) {
        Ok(_) => {
            return Err(invalid(format!(
                "A snapshot zip from an earlier finish is at {}, and {} is already in use. Move one of them, then run finish again. The capture was not finished. No finish request was sent to the server.",
                staging.display(),
                recovery.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(invalid(format!(
                "cannot check the recovery path {}: {error}. The capture was not finished. No finish request was sent to the server.",
                recovery.display()
            )));
        }
    }
    if let Err(error) = std::fs::rename(staging, recovery) {
        return Err(invalid(format!(
            "The snapshot zip from an earlier finish is at {} and could not be moved to {}: {error}. The capture was not finished. No finish request was sent to the server.",
            staging.display(),
            recovery.display()
        )));
    }
    record.zip_path = Some(recovery.to_path_buf());
    // A valid zip in the staging file means the server finished the capture.
    let now = now_secs();
    record.finished_at = Some(now);
    record.last_status = Some("Finished".to_string());
    record.last_status_at = Some(now);
    let note = format!(
        "The snapshot zip from an earlier finish was kept at {}. Move it before running finish again, if you expect a new capture. No finish request was sent to the server",
        recovery.display()
    );
    Err(invalid(save_with_note(store, record, note)))
}

/// Finish the session, save the zip into `output_dir` (default
/// `<project>/.snapshots`) and update the record. The output directory is
/// checked, and a staging file is created in the session store, before the
/// server is asked to finish. A refused directory or an unwritable store
/// therefore does not cost the snapshot.
///
/// The zip is written to the staging file first, then saved to the output
/// directory. When the output save fails, the staging file is renamed to the
/// store's recovery path. When the staging write failed as well, the zip goes
/// to a private recovery folder on the runtime filesystem
/// ([`al_bc::snapshot::private_recovery_dir`]). The error names the place the
/// zip was kept, or all three places and the byte count when none could be
/// written.
pub async fn finish(
    http: &reqwest::Client,
    token: &str,
    store: &SessionStore,
    config: &BcDebugConfig,
    allow_production: bool,
    record: &mut SessionRecord,
    output_dir: Option<&Path>,
) -> Result<FinishOutcome> {
    let places = FinishPlaces {
        fallback_dir: al_bc::snapshot::private_recovery_dir,
        write_staging: write_and_sync,
        lock_wait: FINISH_LOCK_WAIT,
    };
    finish_with(
        http,
        token,
        store,
        config,
        allow_production,
        record,
        output_dir,
        places,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_with<F>(
    http: &reqwest::Client,
    token: &str,
    store: &SessionStore,
    config: &BcDebugConfig,
    allow_production: bool,
    record: &mut SessionRecord,
    output_dir: Option<&Path>,
    places: FinishPlaces<F>,
) -> Result<FinishOutcome>
where
    F: FnOnce() -> std::io::Result<PathBuf> + Send,
{
    let dir = resolve_output_dir(&record.project_root, output_dir)?;
    let context = record.debugging_context.to_ascii_lowercase();
    let recovery = store
        .recovery_path(&record.debugging_context)
        .map_err(|error| invalid(error.to_string()))?;
    // Held from the staging recovery through the last record save.
    let _lock = match store.lock_context(&context, places.lock_wait).await {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            return Err(invalid(format!(
                "a finish for this context is running, so this one stopped. Run finish again after it ends. No finish request was sent to the server ({context})"
            )))
        }
        Err(error) => {
            return Err(invalid(format!(
                "cannot lock the session in the session store {}: {error}. The capture was not finished.",
                store.dir().display()
            )))
        }
    };
    for staged in staged_files(store, &context) {
        rescue_staged_zip(store, record, &staged, &recovery)?;
    }
    let (staging, mut staging_file) = create_staging_file(store, &context)?;
    let finished = match snapshot_finish(
        http,
        config,
        token,
        allow_production,
        &record.debugging_context,
        record.affinity_cookie.as_deref(),
    )
    .await
    {
        Ok(finished) => finished,
        Err(error) => {
            drop(staging_file);
            let _ = remove_staging(&staging);
            if let SnapshotDebuggerError::NotFound { .. } = error {
                let save_error = retire(store, record);
                return Err(gone_error(record, &error, save_error));
            }
            return Err(error.into());
        }
    };
    let now = now_secs();
    record.finished_at = Some(now);
    record.last_status = Some("Finished".to_string());
    record.last_status_at = Some(now);
    let Some(zip) = finished.zip else {
        drop(staging_file);
        let staging_error = remove_staging(&staging);
        let record_error = store
            .save(record)
            .err()
            .map(|error| format!("The session could not be updated: {error}"));
        return Ok(FinishOutcome {
            result: FinishResult::Empty,
            save_error: record_error.or(staging_error),
        });
    };
    let bytes = zip.len();
    let staged = (places.write_staging)(&mut staging_file, &zip);
    drop(staging_file);
    // The cloud server sends no ETag on finish (recorded from CDX
    // 2026-10-27), so Microsoft's ETag test alone would never extract the
    // profile. The record knows the attach asked for a sampling profile.
    let sampling = finished.sampling || record.profile.as_deref() == Some("Sampling");
    // A copy, so the zip can be kept if the save fails.
    let saved = match save_zip(&dir, record, zip.clone(), sampling).await {
        Ok(saved) => saved,
        Err(error) => {
            return Err(keep_zip(
                store, record, zip, error, staged, &staging, &recovery, &dir, places,
            )
            .await)
        }
    };
    let staging_error = remove_staging(&staging);
    record.zip_path = Some(saved.zip.clone());
    let record_error = store
        .save(record)
        .err()
        .map(|error| format!("The session could not be updated: {error}"));
    let messages: Vec<String> = [saved.profile_error, record_error, staging_error]
        .into_iter()
        .flatten()
        .collect();
    let save_error = (!messages.is_empty()).then(|| messages.join(". "));
    Ok(FinishOutcome {
        result: FinishResult::Saved {
            zip: saved.zip,
            bytes,
            cpu_profile: saved.cpu_profile,
        },
        save_error,
    })
}

/// Keep a zip that could not be saved to the output folder, and point the
/// session at it. The returned error keeps the original text and names where
/// the zip is.
#[allow(clippy::too_many_arguments)]
async fn keep_zip<F>(
    store: &SessionStore,
    record: &mut SessionRecord,
    zip: Vec<u8>,
    error: CaptureError,
    staged: std::io::Result<()>,
    staging: &Path,
    recovery: &Path,
    dir: &Path,
    places: FinishPlaces<F>,
) -> CaptureError
where
    F: FnOnce() -> std::io::Result<PathBuf> + Send,
{
    let bytes = zip.len();
    let stage_error = match staged {
        Ok(()) => match std::fs::rename(staging, recovery) {
            Ok(()) => {
                record.zip_path = Some(recovery.to_path_buf());
                let note = format!("the snapshot zip was kept at {}", recovery.display());
                return with_note(error, &save_with_note(store, record, note));
            }
            Err(rename_error) if holds(staging, &zip) => {
                record.zip_path = Some(staging.to_path_buf());
                let note = format!(
                    "the snapshot zip was kept at {} (renaming it to {} failed: {rename_error})",
                    staging.display(),
                    recovery.display()
                );
                return with_note(error, &save_with_note(store, record, note));
            }
            Err(rename_error) => std::io::Error::new(
                rename_error.kind(),
                format!(
                    "the staging file could not be moved to {} ({rename_error}) and no longer holds the zip",
                    recovery.display()
                ),
            ),
        },
        Err(stage_error) => stage_error,
    };
    // The staging file holds a partial zip.
    let _ = remove_staging(staging);
    let name = format!("{}.zip", record.debugging_context.to_ascii_lowercase());
    let (shown, fallback_error) = match (places.fallback_dir)() {
        Err(dir_error) => ("none".to_string(), dir_error),
        Ok(fallback) => {
            let path = fallback.join(&name);
            match al_bc::output_file::write_no_follow(&path, zip).await {
                Ok(()) => {
                    record.zip_path = Some(path.clone());
                    let note = format!(
                        "the session store could not be written ({stage_error}), so the snapshot zip was kept at {}",
                        path.display()
                    );
                    return with_note(error, &save_with_note(store, record, note));
                }
                Err(write_error) => (path.display().to_string(), write_error),
            }
        }
    };
    internal(format!(
        "The server has finished the capture, and the snapshot zip ({bytes} bytes) could not be written to the session store ({}: {stage_error}), the output folder ({}: {error}) or the recovery folder ({shown}: {fallback_error})",
        staging.display(),
        dir.display(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A mock BC server that answers every request with `body`.
    async fn serve(body: Vec<u8>) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
        server
    }

    /// An OnPrem configuration pointing at `mock`, with a dummy tenant.
    fn config_for(mock: &MockServer) -> BcDebugConfig {
        let url = url::Url::parse(&mock.uri()).unwrap();
        BcDebugConfig {
            environment_type: "OnPrem".to_string(),
            server: Some(format!("{}://{}", url.scheme(), url.host_str().unwrap())),
            server_instance: Some("BC".to_string()),
            snapshot_port: url.port(),
            tenant: "00000000-0000-0000-0000-000000000000".to_string(),
            ..BcDebugConfig::default()
        }
    }

    fn point(kind: i32, id: i32, line0: u16, condition: Option<&str>) -> SnappointRecord {
        SnappointRecord {
            object_type: kind,
            object_id: id,
            line0,
            condition: condition.map(str::to_string),
        }
    }

    #[test]
    fn grouping_keeps_first_seen_order_and_dedupes() {
        let groups = group_snappoints(&[
            point(8, 42, 10, None),
            point(5, 80, 5, None),
            point(8, 42, 3, None),
            point(8, 42, 10, None),
            point(8, 42, 10, Some("x")),
            point(5, 80, 5, None),
            point(1, 42, 1, None),
        ])
        .unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].object_type, SnapshotObjectType::Page);
        assert_eq!(groups[0].object_number, 42);
        let lines: Vec<_> = groups[0]
            .lines
            .iter()
            .map(|l| (l.line, l.condition.as_str()))
            .collect();
        assert_eq!(lines, vec![(10, ""), (3, ""), (10, "x")]);
        assert_eq!(groups[1].lines.len(), 1);
        assert_eq!(groups[2].object_type, SnapshotObjectType::Table);
    }

    #[test]
    fn grouping_refuses_an_object_type_without_code_lines() {
        let error = group_snappoints(&[point(7, 1, 1, None)]).unwrap_err();
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
    }

    #[test]
    fn version_warning_compares_environment_to_sources() {
        assert_eq!(
            version_warning("27.1.0.0", Some("27.1.0.0"), Some("27.1")),
            None
        );
        assert_eq!(version_warning("27.1.0.0", None, None), None);
        let w = version_warning("27.1.0.0", Some("26.5.0.0"), Some("27.1.0.0")).unwrap();
        assert!(w.contains("27.1.0.0") && w.contains("26.5.0.0"), "{w}");
        assert!(!w.contains(".alpackages"), "{w}");
        let w = version_warning("27.1.0.0", None, Some("25.0.0.0")).unwrap();
        assert!(w.contains(".alpackages BaseApp is 25.0.0.0"), "{w}");
    }

    #[test]
    fn started_warning_names_the_seconds_left() {
        let text = started_warning(500);
        assert!(
            text.contains("500 seconds ago") && text.contains("100 seconds left"),
            "{text}"
        );
    }

    #[test]
    fn default_output_dir_is_inside_the_project() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        assert_eq!(
            resolve_output_dir(&root, None).unwrap(),
            root.join(".snapshots")
        );
        assert_eq!(
            resolve_output_dir(&root, Some(Path::new("out/zips"))).unwrap(),
            root.join("out/zips")
        );
    }

    #[test]
    fn output_dir_outside_the_project_is_refused() {
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        assert!(resolve_output_dir(project.path(), Some(other.path())).is_err());
        assert!(resolve_output_dir(project.path(), Some(Path::new("../x"))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn default_output_dir_that_is_a_symlink_out_of_the_project_is_refused() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join(".snapshots")).unwrap();
        let error = resolve_output_dir(project.path(), None).unwrap_err();
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
    }

    #[tokio::test]
    async fn created_output_dir_gets_a_gitignore_and_an_existing_one_does_not() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let dir = resolve_output_dir(&root, None).unwrap();
        open_output_dir(&dir, &root).await.unwrap();
        assert_eq!(std::fs::read(dir.join(".gitignore")).unwrap(), b"*\n");

        let existing = root.join("mine");
        std::fs::create_dir(&existing).unwrap();
        open_output_dir(&existing, &root).await.unwrap();
        assert!(!existing.join(".gitignore").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_created_output_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let dir = resolve_output_dir(&root, None).unwrap();
        open_output_dir(&dir, &root).await.unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "mode is {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_output_dir_is_refused() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path().join("missing"), root.join(".snapshots"))
            .unwrap();
        let error = resolve_output_dir(&root, None).unwrap_err();
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_symlink_output_dir_is_refused_by_the_open() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        let link = root.join(".snapshots");
        std::os::unix::fs::symlink(root.join("real"), &link).unwrap();
        let error = open_output_dir(&link, &root).await.unwrap_err();
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
    }

    #[tokio::test]
    async fn failed_save_keeps_the_zip_in_the_store() {
        let served = EMPTY_ZIP.to_vec();
        let server = serve(served.clone()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        // A regular file at the output directory makes the zip save fail.
        std::fs::write(root.join("out.txt"), b"not a directory").unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let ctx = "c4fbb573-e325-443c-9887-8d0574e833ee";
        let mut record = SessionRecord {
            debugging_context: ctx.to_string(),
            affinity_cookie: None,
            attach_kind: "UserSession".to_string(),
            created_at: 0,
            project_root: root.clone(),
            configuration_name: None,
            tenant: "00000000-0000-0000-0000-000000000000".to_string(),
            environment_type: "OnPrem".to_string(),
            environment_name: None,
            server: None,
            server_instance: None,
            snapshot_port: None,
            client_type: "WebClient".to_string(),
            user_id: None,
            session_id: -1,
            verbosity: "SnapPoint".to_string(),
            snappoints: Vec::new(),
            last_status: None,
            last_status_at: None,
            started_at: None,
            zip_path: None,
            finished_at: None,
            profile: None,
        };
        store.save(&record).unwrap();
        let error = finish(
            &reqwest::Client::new(),
            "token",
            &store,
            &config_for(&server),
            false,
            &mut record,
            Some(Path::new("out.txt")),
        )
        .await
        .err()
        .expect("finish fails when the zip cannot be saved");
        let recovery = store.recovery_path(ctx).unwrap();
        let text = error.to_string();
        assert!(text.contains(&recovery.display().to_string()), "{text}");
        assert_eq!(std::fs::read(&recovery).unwrap(), served);
        assert_eq!(store.load(ctx).unwrap().unwrap().zip_path, Some(recovery));
    }

    /// A minimal empty zip: the 22 byte end of central directory record.
    const EMPTY_ZIP: &[u8] =
        b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

    const CTX: &str = "c4fbb573-e325-443c-9887-8d0574e833ee";

    fn record_in(root: &Path) -> SessionRecord {
        SessionRecord {
            debugging_context: CTX.to_string(),
            affinity_cookie: None,
            attach_kind: "UserSession".to_string(),
            created_at: 0,
            project_root: root.to_path_buf(),
            configuration_name: None,
            tenant: "00000000-0000-0000-0000-000000000000".to_string(),
            environment_type: "OnPrem".to_string(),
            environment_name: None,
            server: None,
            server_instance: None,
            snapshot_port: None,
            client_type: "WebClient".to_string(),
            user_id: None,
            session_id: -1,
            verbosity: "SnapPoint".to_string(),
            snappoints: Vec::new(),
            last_status: None,
            last_status_at: None,
            started_at: None,
            zip_path: None,
            finished_at: None,
            profile: None,
        }
    }

    fn staging_in(store: &Path) -> PathBuf {
        store.join(format!(".{CTX}.zip.partial"))
    }

    fn failing_write(_: &mut std::fs::File, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::Error::other("disk full"))
    }

    /// A server whose finish must not be called.
    async fn serve_nothing() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"zip".to_vec()))
            .expect(0)
            .mount(&server)
            .await;
        server
    }

    async fn run_finish(
        server: &MockServer,
        store: &SessionStore,
        record: &mut SessionRecord,
        output: Option<&Path>,
    ) -> Result<FinishOutcome> {
        finish(
            &reqwest::Client::new(),
            "token",
            store,
            &config_for(server),
            false,
            record,
            output,
        )
        .await
    }

    #[tokio::test]
    async fn unwritable_store_refuses_finish_before_the_server_call() {
        let server = serve_nothing().await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let other = tempfile::tempdir().unwrap();
        let store_path = other.path().join("store");
        std::fs::write(&store_path, b"a file, not a folder").unwrap();
        let store = SessionStore::at(&store_path);
        let mut record = record_in(&root);
        let error = run_finish(&server, &store, &mut record, None)
            .await
            .err()
            .expect("an unwritable store refuses finish");
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
        let text = error.to_string();
        assert!(text.contains(&store_path.display().to_string()), "{text}");
        assert!(record.finished_at.is_none());
        server.verify().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_staging_link_is_refused() {
        let server = serve_nothing().await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        std::os::unix::fs::symlink(root.join("elsewhere"), staging_in(store_dir.path())).unwrap();
        let mut record = record_in(&root);
        let error = run_finish(&server, &store, &mut record, None)
            .await
            .err()
            .expect("a link at the staging name is refused");
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
        assert!(!root.join("elsewhere").exists());
        server.verify().await;
    }

    #[tokio::test]
    async fn staging_file_is_removed_after_a_good_save() {
        let served = EMPTY_ZIP.to_vec();
        let server = serve(served.clone()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let mut record = record_in(&root);
        let outcome = run_finish(&server, &store, &mut record, None)
            .await
            .unwrap();
        let FinishResult::Saved { zip, .. } = outcome.result else {
            panic!("expected a saved zip");
        };
        assert_eq!(std::fs::read(zip).unwrap(), served);
        assert!(!staging_in(store_dir.path()).exists());
        assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    }

    #[tokio::test]
    async fn stale_staging_file_does_not_block_finish() {
        let server = serve(EMPTY_ZIP.to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        std::fs::write(staging_in(store_dir.path()), b"left by a crashed run").unwrap();
        let mut record = record_in(&root);
        run_finish(&server, &store, &mut record, None)
            .await
            .unwrap();
        assert!(!staging_in(store_dir.path()).exists());
    }

    #[tokio::test]
    async fn valid_staged_zip_survives_a_retried_finish() {
        let server = serve(EMPTY_ZIP.to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        std::fs::write(staging_in(store_dir.path()), EMPTY_ZIP).unwrap();
        let mut record = record_in(&root);
        let error = run_finish(&server, &store, &mut record, None)
            .await
            .err()
            .expect("the rescued zip stops finish");
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
        let recovery = store.recovery_path(CTX).unwrap();
        let text = error.to_string();
        assert!(text.contains(&recovery.display().to_string()), "{text}");
        assert_eq!(std::fs::read(&recovery).unwrap(), EMPTY_ZIP);
        assert!(!staging_in(store_dir.path()).exists());
        assert_eq!(record.zip_path, Some(recovery.clone()));
        assert_eq!(store.load(CTX).unwrap().unwrap().zip_path, Some(recovery));
        assert!(record.finished_at.is_some());
        assert_eq!(record.last_status.as_deref(), Some("Finished"));
        let reloaded = store.load(CTX).unwrap().unwrap();
        assert!(reloaded.finished_at.is_some());
        assert_eq!(reloaded.last_status.as_deref(), Some("Finished"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn staged_zip_with_occupied_recovery_path_is_left_alone() {
        let server = serve(EMPTY_ZIP.to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let staging = staging_in(store_dir.path());
        let recovery = store.recovery_path(CTX).unwrap();
        std::fs::write(&staging, EMPTY_ZIP).unwrap();
        std::fs::write(&recovery, b"an older capture").unwrap();
        let mut record = record_in(&root);
        let error = run_finish(&server, &store, &mut record, None)
            .await
            .err()
            .expect("an occupied recovery path refuses the rescue");
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
        let text = error.to_string();
        assert!(text.contains(&staging.display().to_string()), "{text}");
        assert!(text.contains(&recovery.display().to_string()), "{text}");
        assert_eq!(std::fs::read(&staging).unwrap(), EMPTY_ZIP);
        assert_eq!(std::fs::read(&recovery).unwrap(), b"an older capture");
        assert!(record.zip_path.is_none());
        assert!(store.load(CTX).unwrap().is_none());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn record_pointing_at_staging_is_repointed() {
        let server = serve(EMPTY_ZIP.to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let staging = staging_in(store_dir.path());
        std::fs::write(&staging, EMPTY_ZIP).unwrap();
        let mut record = record_in(&root);
        record.zip_path = Some(staging.clone());
        store.save(&record).unwrap();
        let error = run_finish(&server, &store, &mut record, None)
            .await
            .err()
            .expect("the rescued zip stops finish");
        assert!(matches!(error, CaptureError::Invalid(_)), "{error}");
        let recovery = store.recovery_path(CTX).unwrap();
        assert_eq!(std::fs::read(&recovery).unwrap(), EMPTY_ZIP);
        assert!(!staging.exists());
        assert_eq!(store.load(CTX).unwrap().unwrap().zip_path, Some(recovery));
        let reloaded = store.load(CTX).unwrap().unwrap();
        assert!(reloaded.finished_at.is_some());
        assert_eq!(reloaded.last_status.as_deref(), Some("Finished"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_server_finish_leaves_no_staging_file_and_retry_works() {
        let served = EMPTY_ZIP.to_vec();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_bytes(served.clone()))
            .with_priority(2)
            .mount(&server)
            .await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let mut record = record_in(&root);
        assert!(run_finish(&server, &store, &mut record, None)
            .await
            .is_err());
        assert!(!staging_in(store_dir.path()).exists());
        assert!(record.finished_at.is_none());
        let outcome = run_finish(&server, &store, &mut record, None)
            .await
            .unwrap();
        let FinishResult::Saved { zip, .. } = outcome.result else {
            panic!("expected a saved zip");
        };
        assert_eq!(std::fs::read(zip).unwrap(), served);
    }

    #[tokio::test]
    async fn full_store_and_output_fall_back_to_the_runtime_folder() {
        let served = EMPTY_ZIP.to_vec();
        let server = serve(served.clone()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("out.txt"), b"not a directory").unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let fallback = tempfile::tempdir().unwrap();
        let fallback_path = fallback.path().to_path_buf();
        let mut record = record_in(&root);
        store.save(&record).unwrap();
        let error = finish_with(
            &reqwest::Client::new(),
            "token",
            &store,
            &config_for(&server),
            false,
            &mut record,
            Some(Path::new("out.txt")),
            FinishPlaces {
                fallback_dir: move || Ok(fallback_path),
                write_staging: failing_write,
                lock_wait: FINISH_LOCK_WAIT,
            },
        )
        .await
        .err()
        .expect("finish fails when the output save fails");
        let kept = fallback.path().join(format!("{CTX}.zip"));
        let text = error.to_string();
        assert!(text.contains(&kept.display().to_string()), "{text}");
        assert_eq!(std::fs::read(&kept).unwrap(), served);
        assert!(!staging_in(store_dir.path()).exists());
        assert_eq!(store.load(CTX).unwrap().unwrap().zip_path, Some(kept));
    }

    #[tokio::test]
    async fn all_destinations_failing_names_them_and_the_byte_count() {
        let served = EMPTY_ZIP.to_vec();
        let server = serve(served.clone()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("out.txt"), b"not a directory").unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let mut record = record_in(&root);
        let error = finish_with(
            &reqwest::Client::new(),
            "token",
            &store,
            &config_for(&server),
            false,
            &mut record,
            Some(Path::new("out.txt")),
            FinishPlaces {
                fallback_dir: || Err(std::io::Error::other("no runtime folder")),
                write_staging: failing_write,
                lock_wait: FINISH_LOCK_WAIT,
            },
        )
        .await
        .err()
        .expect("finish fails when nothing can be written");
        let text = error.to_string();
        assert!(text.contains("has finished the capture"), "{text}");
        assert!(
            text.contains(&format!("({} bytes)", served.len())),
            "{text}"
        );
        let staging_prefix = store_dir.path().join(format!(".{CTX}."));
        assert!(
            text.contains(&staging_prefix.display().to_string()) && text.contains(".zip.partial"),
            "{text}"
        );
        assert!(
            text.contains(&root.join("out.txt").display().to_string()),
            "{text}"
        );
        assert!(text.contains("recovery folder"), "{text}");
        assert!(staged_files(&store, CTX).is_empty());
    }

    #[tokio::test]
    async fn status_keeps_a_finish_saved_by_another_process() {
        let server = serve(b"Finished".to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let mut stored = record_in(&root);
        stored.finished_at = Some(5);
        stored.zip_path = Some(root.join(".snapshots").join(format!("{CTX}.zip")));
        store.save(&stored).unwrap();
        let mut stale = record_in(&root);
        status(
            &reqwest::Client::new(),
            "token",
            &store,
            &config_for(&server),
            false,
            &mut stale,
        )
        .await
        .unwrap();
        let reloaded = store.load(CTX).unwrap().unwrap();
        assert_eq!(reloaded.finished_at, Some(5));
        assert_eq!(reloaded.zip_path, stored.zip_path);
    }

    /// A finish holds the context (its lock) while a status answers. The
    /// status returns its answer with a warning and does not write the
    /// record, which the finish is about to save.
    /// A web service capture as recorded from BC 29.1: the status stays
    /// `Initialized` until a request binds, and every call answers 404 once
    /// that request has ended. `statuses` answers the status calls in order,
    /// its last entry repeats. The request ends `lasts` after the first
    /// `Started` answer.
    struct WebServiceCapture {
        statuses: Vec<(u16, &'static str)>,
        lasts: std::time::Duration,
        seen: std::sync::Mutex<(usize, Option<std::time::Instant>)>,
    }

    impl wiremock::Respond for WebServiceCapture {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let mut seen = self.seen.lock().unwrap();
            if seen.1.is_some_and(|start| start.elapsed() >= self.lasts) {
                return ResponseTemplate::new(404);
            }
            if request.url.path().ends_with("finish") {
                return ResponseTemplate::new(200).set_body_bytes(EMPTY_ZIP.to_vec());
            }
            let (code, text) = self.statuses[seen.0.min(self.statuses.len() - 1)];
            seen.0 += 1;
            if text == "Started" {
                seen.1.get_or_insert_with(std::time::Instant::now);
            }
            ResponseTemplate::new(code).set_body_string(text)
        }
    }

    /// Wait for the session on that server and finish, as the daemon does.
    /// Returns the outcome, the stored record and the operations sent.
    async fn capture_web_service(
        statuses: Vec<(u16, &'static str)>,
        lasts_ms: u64,
        limit_ms: u64,
        after_ms: u64,
    ) -> (Result<FinishOutcome>, SessionRecord, Vec<String>) {
        let ms = std::time::Duration::from_millis;
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(WebServiceCapture {
                statuses,
                lasts: ms(lasts_ms),
                seen: Default::default(),
            })
            .mount(&server)
            .await;
        let project = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let mut record = record_in(&project.path().canonicalize().unwrap());
        store.save(&record).unwrap();
        let waited = wait_until_started(
            &reqwest::Client::new(),
            "token",
            &store,
            &config_for(&server),
            false,
            &mut record,
            StartWait {
                limit: ms(limit_ms),
                after: ms(after_ms),
                poll: ms(5),
            },
        )
        .await;
        let outcome = match waited {
            Ok(_) => run_finish(&server, &store, &mut record, None).await,
            Err(error) => Err(error),
        };
        let sent = server.received_requests().await.unwrap();
        let sent = sent
            .iter()
            .filter_map(|request| request.url.path_segments()?.next_back())
            .map(str::to_string)
            .collect();
        (outcome, store.load(CTX).unwrap().unwrap(), sent)
    }

    #[tokio::test]
    async fn a_web_service_capture_is_finished_while_its_request_runs() {
        let statuses = vec![
            (200, "Initialized"),
            (503, ""),
            (200, "Initialized"),
            (200, "Started"),
        ];
        let (outcome, record, sent) = capture_web_service(statuses, 60_000, 60_000, 20).await;
        assert!(matches!(
            outcome.unwrap().result,
            FinishResult::Saved { .. }
        ));
        assert_eq!(sent, ["status", "status", "status", "status", "finish"]);
        assert!(record.zip_path.is_some());
    }

    #[tokio::test]
    async fn a_finish_after_the_request_ended_says_so_and_retires_the_record() {
        let (outcome, record, sent) =
            capture_web_service(vec![(200, "Started")], 0, 60_000, 0).await;
        let error = outcome.err().unwrap().to_string();
        assert!(error.contains("no longer knows"), "{error}");
        assert!(error.contains("request ended first"), "{error}");
        assert_eq!(sent, ["status", "finish"]);
        assert!(record.finished_at.is_some());
        assert!(record.started_at.is_some());
        assert_eq!(record.last_status.as_deref(), Some(GONE_STATUS));
    }

    #[tokio::test]
    async fn a_context_gone_before_started_was_seen_is_retired_without_that_claim() {
        let statuses = vec![(200, "Initialized"), (404, "")];
        let (outcome, record, sent) = capture_web_service(statuses, 60_000, 60_000, 0).await;
        let error = outcome.err().unwrap().to_string();
        assert!(error.contains("not seen as Started"), "{error}");
        assert!(
            error.contains("also one that does not reach a snappoint"),
            "{error}"
        );
        assert_eq!(sent, ["status", "status"]);
        assert!(record.finished_at.is_some());
    }

    #[tokio::test]
    async fn a_wait_that_runs_out_leaves_the_capture_armed() {
        for (statuses, reason) in [
            (vec![(200, "Initialized")], "no session started"),
            (vec![(503, "")], "503"),
        ] {
            let (outcome, record, sent) = capture_web_service(statuses, 60_000, 30, 0).await;
            let error = outcome.err().unwrap().to_string();
            assert!(error.contains(reason), "{error}");
            assert!(!sent.contains(&"finish".to_string()), "{sent:?}");
            assert!(record.finished_at.is_none());
        }
    }

    #[tokio::test]
    async fn a_refused_status_call_ends_the_wait_at_once() {
        let (outcome, record, sent) = capture_web_service(vec![(401, "")], 60_000, 60_000, 0).await;
        assert!(outcome.is_err());
        assert_eq!(sent, ["status"]);
        assert!(record.finished_at.is_none());
    }

    #[tokio::test]
    async fn status_while_a_finish_holds_the_context_leaves_the_record() {
        let server = serve(b"Started".to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        store.save(&record_in(&root)).unwrap();
        let record_file = store_dir.path().join(format!("{CTX}.json"));
        let before = std::fs::read(&record_file).unwrap();
        let held = store
            .lock_context(CTX, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        let mut record = record_in(&root);
        let outcome = status_with(
            &reqwest::Client::new(),
            "token",
            &store,
            &config_for(&server),
            false,
            &mut record,
            std::time::Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, "Started");
        let warning = outcome.save_error.expect("a warning");
        assert!(warning.contains("not updated"), "{warning}");
        assert_eq!(std::fs::read(&record_file).unwrap(), before);
        drop(held);
    }

    /// The store is a file, so no record can be reserved: start stops before
    /// any request.
    #[tokio::test]
    async fn start_with_an_unwritable_store_sends_nothing() {
        let server = serve_nothing().await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let other = tempfile::tempdir().unwrap();
        let store_path = other.path().join("store");
        std::fs::write(&store_path, b"a file").unwrap();
        let store = SessionStore::at(&store_path);
        let config = config_for(&server);
        let error = start(
            &reqwest::Client::new(),
            "token",
            &store,
            start_request(&config, &root),
        )
        .await
        .err()
        .expect("start refuses");
        assert!(error.to_string().contains("Nothing was sent"), "{error}");
        server.verify().await;
    }

    fn start_request<'a>(config: &'a BcDebugConfig, root: &'a Path) -> StartRequest<'a> {
        StartRequest {
            config,
            configuration_name: None,
            project_root: root,
            client_type: "WebClient",
            verbosity: "SnapPoint",
            session_id: -1,
            user_id: None,
            snappoints: Vec::new(),
            allow_production: false,
            profile: None,
            reserved: None,
            deadline: None,
        }
    }

    /// A refused attach removes the reserved record and names the context.
    #[tokio::test]
    async fn a_refused_attach_removes_the_reserved_record() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let config = config_for(&server);
        let error = start(
            &reqwest::Client::new(),
            "token",
            &store,
            start_request(&config, &root),
        )
        .await
        .err()
        .expect("start fails");
        assert!(
            error.to_string().contains("did not confirm the attach"),
            "{error}"
        );
        assert!(store.list().unwrap().is_empty());
    }

    /// The attach succeeds and the record update fails: the error says the
    /// server is armed and carries the context, and the reserved record stays
    /// so status and finish find it.
    #[tokio::test]
    async fn a_failed_update_after_the_attach_names_the_armed_context() {
        let server = serve(b"UserSession".to_vec()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let config = config_for(&server);
        let reserved = reserve(&store, &config, &root, None, None).await.unwrap();
        let context = reserved.context().to_string();
        // A non empty folder at the record name: the rename of the update fails.
        let blocker = store_dir.path().join(format!("{context}.json"));
        std::fs::remove_file(&blocker).unwrap();
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("x"), b"").unwrap();
        let mut request = start_request(&config, &root);
        request.reserved = Some(reserved);
        let error = start(&reqwest::Client::new(), "token", &store, request)
            .await
            .err()
            .expect("start fails");
        let text = error.to_string();
        assert!(text.contains("is armed"), "{text}");
        assert!(text.contains(&context), "{text}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    fn test_clock() -> std::time::Duration {
        TEST_NOW.with(|now| now.get())
    }

    thread_local! {
        static TEST_NOW: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
    }

    /// A deadline that has passed by the time of the attach: no attach is
    /// sent, the error says the server was not armed and the reserved record
    /// is removed.
    #[tokio::test]
    async fn no_attach_is_sent_after_the_deadline() {
        let server = serve_nothing().await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let config = config_for(&server);
        TEST_NOW.with(|now| now.set(std::time::Duration::ZERO));
        let deadline = Deadline::after(std::time::Duration::from_secs(45), test_clock);
        TEST_NOW.with(|now| now.set(std::time::Duration::from_secs(60)));
        let mut request = start_request(&config, &root);
        request.deadline = Some(deadline);
        let error = start(&reqwest::Client::new(), "token", &store, request)
            .await
            .err()
            .expect("start fails");
        assert!(error.to_string().contains("was not armed"), "{error}");
        assert!(store.list().unwrap().is_empty());
        server.verify().await;
    }

    /// An empty zip with a one byte comment, so its bytes differ from
    /// `EMPTY_ZIP`.
    fn other_zip() -> Vec<u8> {
        let mut bytes = EMPTY_ZIP.to_vec();
        bytes[20] = 1;
        bytes.push(b'b');
        bytes
    }

    /// A server that answers its first request with `first` only after
    /// `release` is notified, and every later request with `later` at once.
    /// `arrived` is notified when the first request is in.
    struct HeldServer {
        uri: String,
        arrived: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn held_server(first: Vec<u8>, later: Vec<u8>) -> HeldServer {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (a, r, n) = (arrived.clone(), release.clone(), requests.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (a, r, n) = (a.clone(), r.clone(), n.clone());
                let (first, later) = (first.clone(), later.clone());
                tokio::spawn(async move {
                    let mut seen = Vec::new();
                    let mut buffer = [0u8; 4096];
                    let head_end = loop {
                        let read = socket.read(&mut buffer).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        seen.extend_from_slice(&buffer[..read]);
                        if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&seen[..head_end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    while seen.len() < head_end + length {
                        let read = socket.read(&mut buffer).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        seen.extend_from_slice(&buffer[..read]);
                    }
                    let body = if n.fetch_add(1, Ordering::SeqCst) == 0 {
                        a.notify_one();
                        r.notified().await;
                        first
                    } else {
                        later
                    };
                    let mut answer = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    answer.extend_from_slice(&body);
                    let _ = socket.write_all(&answer).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        HeldServer {
            uri,
            arrived,
            release,
            requests,
        }
    }

    fn config_at(uri: &str) -> BcDebugConfig {
        let url = url::Url::parse(uri).unwrap();
        BcDebugConfig {
            environment_type: "OnPrem".to_string(),
            server: Some(format!("{}://{}", url.scheme(), url.host_str().unwrap())),
            server_instance: Some("BC".to_string()),
            snapshot_port: url.port(),
            tenant: "00000000-0000-0000-0000-000000000000".to_string(),
            ..BcDebugConfig::default()
        }
    }

    /// Two finish calls for one context overlap: the first waits for the
    /// server while the second runs. The output folder is a file, so both
    /// keep their zip in the store. The first call's zip must be on disk at
    /// the path it reports, and the second call must not touch it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overlapping_finish_calls_keep_the_first_zip() {
        let first_zip = EMPTY_ZIP.to_vec();
        let server = held_server(first_zip.clone(), other_zip()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("out.txt"), b"not a directory").unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        store.save(&record_in(&root)).unwrap();
        let config = config_at(&server.uri);

        let first = {
            let (store, config, root) = (store.clone(), config.clone(), root.clone());
            tokio::spawn(async move {
                let mut record = record_in(&root);
                let result = finish(
                    &reqwest::Client::new(),
                    "token",
                    &store,
                    &config,
                    false,
                    &mut record,
                    Some(Path::new("out.txt")),
                )
                .await;
                (result.err().map(|e| e.to_string()), record)
            })
        };
        server.arrived.notified().await;
        let mut second_record = record_in(&root);
        let second = finish_with(
            &reqwest::Client::new(),
            "token",
            &store,
            &config,
            false,
            &mut second_record,
            Some(Path::new("out.txt")),
            FinishPlaces {
                fallback_dir: al_bc::snapshot::private_recovery_dir,
                write_staging: write_and_sync,
                lock_wait: std::time::Duration::from_millis(200),
            },
        )
        .await;
        server.release.notify_one();
        let (first_error, first_record) = first.await.unwrap();

        let kept = first_record
            .zip_path
            .clone()
            .expect("the first finish names where its zip is");
        assert_eq!(
            std::fs::read(&kept).ok(),
            Some(first_zip),
            "the first finish reports {} ({first_error:?}), which does not hold its zip",
            kept.display()
        );
        let second_text = second.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(
            second_text.contains("finish for this context is running"),
            "{second_text}"
        );
        assert_eq!(
            server.requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second finish sent no request"
        );
    }

    /// The output folder's parent is replaced by a link to a folder outside
    /// the project while the finish request waits for the server. The open
    /// after the answer refuses the link, the zip is kept in the store and
    /// nothing is written outside the project.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_parent_folder_replaced_during_finish_is_not_followed() {
        let zip = EMPTY_ZIP.to_vec();
        let server = held_server(zip.clone(), zip.clone()).await;
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("snaps")).unwrap();
        std::fs::create_dir_all(root.join("out").join("snaps")).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(store_dir.path());
        let config = config_at(&server.uri);
        let finishing = {
            let (store, root) = (store.clone(), root.clone());
            tokio::spawn(async move {
                let mut record = record_in(&root);
                let result = finish(
                    &reqwest::Client::new(),
                    "token",
                    &store,
                    &config,
                    false,
                    &mut record,
                    Some(Path::new("out/snaps")),
                )
                .await;
                (result.err().map(|e| e.to_string()), record)
            })
        };
        server.arrived.notified().await;
        std::fs::rename(root.join("out"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("out")).unwrap();
        server.release.notify_one();
        let (error, record) = finishing.await.unwrap();
        assert!(
            !outside
                .path()
                .join("snaps")
                .join(format!("{CTX}.zip"))
                .exists(),
            "the zip was written outside the project"
        );
        let kept = record.zip_path.expect("the zip is kept somewhere");
        assert_eq!(std::fs::read(&kept).unwrap(), zip, "{error:?}");
        assert!(kept.starts_with(store_dir.path()), "{}", kept.display());
    }

    /// The parent is replaced after the folder was opened: the zip lands in
    /// the folder that was opened. On the base commit the same two steps
    /// (`prepare_output_dir`, then the path based save) wrote the zip outside.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_parent_folder_replaced_after_the_open_is_not_followed() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("snaps")).unwrap();
        let dir = root.join("out").join("snaps");
        let out = open_output_dir(&dir, &root).await.unwrap();
        std::fs::rename(root.join("out"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("out")).unwrap();
        al_bc::snapshot::save_finished_snapshot(out, CTX, EMPTY_ZIP.to_vec(), false)
            .await
            .unwrap();
        assert!(
            !outside
                .path()
                .join("snaps")
                .join(format!("{CTX}.zip"))
                .exists(),
            "the zip was written outside the project"
        );
        assert!(root
            .join("moved")
            .join("snaps")
            .join(format!("{CTX}.zip"))
            .exists());
    }
}
